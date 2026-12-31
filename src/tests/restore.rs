//! `shelter-server restore` ([`crate::server::restore`]): the server of [`super::database_backups`] is lost, and comes
//! back on another machine.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use parking_lot::Mutex;
use prost::Message as _;
use sea_orm::ConnectionTrait as _;
use shelter_proto::pb;
use shelter_testing::assert_contains;
use tempfile::TempDir;
use tokio::sync::Notify;
use treat::assets::sqlx;
use treat::axum::http::Method;

use super::database_backups::{DAY, HOUR, MINUTE, SMALL, Server, blobs, close, read_all, servers};
use super::fake_s3::FakeS3;
use super::fixture::ProjectFixture;
use super::objects::Objects;
use super::{TestStore, TestUser, call, project_uri, push_request, router, update};
use crate::AppState;
use crate::server::app_data::Steps;
use crate::server::background::Background;
use crate::server::cache_storage::NewNar;
use crate::server::database_backups::{DatabaseBackups, delete_all, time};
use crate::server::enums::ProjectVisibility;
use crate::server::nar::testing::{directory, file, nar};
use crate::server::project::Limits;
use crate::server::restore::{Restore, RestoreArgs, Restored, last};
use crate::server::secrets::SecretVault;
use crate::server::site_files::Index;
use crate::server::storage::{
    APP_DATA, Blobs, CloneKind, HiddenRef, NARS, ProjectId, SITES, Storage, now_millis,
};
use crate::server::{data_lock, db, store_guard, store_id};

/// Another machine, with `secrets.key` in an empty data directory, and the store of the lost server.
struct Machine {
    dir: TempDir,
    data: PathBuf,
    s3: Option<FakeS3>,
    vault: Arc<SecretVault>,
    later: Arc<AtomicI64>,
    old_server_ends: Duration,
    project: ProjectId,
    said: Mutex<Vec<String>>,
}

impl Machine {
    /// The lost `server` can still run.
    fn of(server: &Server) -> Self {
        let dir = shelter_testing::temp_dir();
        let data = dir.path().join("data");
        std::fs::create_dir(&data).unwrap();
        std::fs::copy(server.data.join("secrets.key"), data.join("secrets.key")).unwrap();
        if server.s3.is_none() {
            std::os::unix::fs::symlink(server.assets(), data.join("assets")).unwrap();
        }
        Self {
            dir,
            data,
            s3: server.s3.clone(),
            vault: server.vault.clone(),
            later: server.later.clone(),
            old_server_ends: Duration::ZERO,
            project: server.project,
            said: Mutex::default(),
        }
    }

    fn blobs(&self) -> Blobs {
        blobs(&self.data, self.s3.as_ref())
    }

    async fn run(&self, args: &RestoreArgs, steps: Option<Steps>) -> anyhow::Result<()> {
        self.said.lock().clear();
        let restore = Restore {
            data_dir: self.data.clone(),
            blobs: &self.blobs(),
            args,
            now: now_millis() + self.later.load(Ordering::Relaxed),
            old_server_ends: self.old_server_ends,
            free: Arc::new(|_| Ok(1 << 40)),
            say: &|line| self.said.lock().push(line),
            steps,
        };
        restore.run().await
    }

    async fn try_restore(&self, number: Option<i64>) -> anyhow::Result<()> {
        let args = RestoreArgs {
            apply: true,
            number,
        };
        self.run(&args, None).await
    }

    /// Restores the backup `number`, or the newest, and starts the server.
    async fn restore(self, number: Option<i64>) -> Server {
        self.try_restore(number).await.unwrap();
        self.serve().await
    }

    /// Opens the store as the server does when it starts.
    async fn start(&self) -> anyhow::Result<Storage> {
        Storage::open(&self.data.join("shelter.db"), self.blobs(), true).await
    }

    async fn serve(self) -> Server {
        let server = Server {
            storage: Arc::new(self.start().await.unwrap()),
            _dir: self.dir,
            data: self.data,
            s3: self.s3,
            vault: self.vault,
            later: self.later,
            project: self.project,
        };
        server.start().check_is_newest().await.unwrap();
        server
    }

    /// Runs the command until it comes to `step`, and ends it there. A kill also leaves the unpacked copy.
    async fn kill_at(&self, step: &'static str) {
        let reached = Arc::new(Notify::new());
        let tell = reached.clone();
        let steps: Steps = Arc::new(move |now| {
            let tell = tell.clone();
            Box::pin(async move {
                if now == step {
                    tell.notify_one();
                    std::future::pending().await
                }
            })
        });
        let args = RestoreArgs {
            apply: true,
            number: None,
        };
        tokio::select! {
            ended = self.run(&args, Some(steps)) => panic!("it never came to {step}: {ended:?}"),
            () = reached.notified() => {}
        }
        let unpacked = self.data.join(".restore-killed");
        std::fs::create_dir(&unpacked).unwrap();
        std::fs::write(unpacked.join("shelter.db"), "half of it").unwrap();
    }

    fn said(&self) -> String {
        self.said.lock().join("\n")
    }

    /// Why nothing was restored.
    async fn refusal(&self, number: Option<i64>) -> String {
        let error = self.try_restore(number).await.unwrap_err();
        assert!(!self.data.join("shelter.db").exists());
        format!("{error:#}")
    }
}

/// The store of the server of `state` after a loss: another machine got it back from a backup that was just made.
pub(crate) async fn restore_store(state: &AppState) -> TestStore {
    let old = &state.data_dir;
    // As a server does when it starts.
    let assets = Blobs::Directory(old.join("assets"));
    Storage::adopt(&old.join("shelter.db"), assets)
        .await
        .unwrap();
    let storage = state.registry.shared_storage();
    let backups = DatabaseBackups::new(storage, state.secrets.clone(), 60);
    backups.make().await.unwrap();

    let dir = shelter_testing::temp_dir();
    let data = dir.path().to_owned();
    std::fs::write(data.join("secrets.key"), format!("{}\n", "07".repeat(32))).unwrap();
    std::os::unix::fs::symlink(old.join("assets"), data.join("assets")).unwrap();
    let restore = Restore {
        blobs: &Blobs::Directory(data.join("assets")),
        data_dir: data,
        args: &RestoreArgs {
            apply: true,
            number: None,
        },
        now: now_millis(),
        old_server_ends: Duration::ZERO,
        free: Arc::new(|_| Ok(1 << 40)),
        say: &|_| {},
        steps: None,
    };
    restore.run().await.unwrap();
    TestStore::open(dir).await
}

/// The project and the users of `f` on a server that was restored.
pub(crate) async fn restored(f: &ProjectFixture) -> ProjectFixture {
    let store = restore_store(&f.state).await;
    let state = store.state(Limits::default()).await;
    let same = |user: &TestUser| TestUser {
        user: user.user.clone(),
        token: user.token.clone(),
    };
    ProjectFixture {
        app: router(state.clone()),
        store,
        state,
        path: f.path,
        alice: same(&f.alice),
        bob: same(&f.bob),
        carol: same(&f.carol),
        dave: same(&f.dave),
    }
}

/// The packs that the last operation lists, all of which can be read.
async fn packs(server: &Server) -> Vec<String> {
    let last = server.storage.latest_op(server.project).await.unwrap();
    let packs = last.unwrap().packs;
    for pack in &packs {
        let read = server.storage.read_pack(server.project, pack, None).await;
        assert!(read.unwrap().is_some(), "{pack} can't be read");
    }
    packs
}

#[tokio::test]
async fn a_server_comes_back_from_its_store_and_the_key() {
    for server in servers().await {
        let kept = server.publish(&["one"]).await;
        server.start().pass().await;
        // What comes later is lost.
        server.wait(30 * MINUTE);
        server.publish(&["two"]).await;

        let machine = Machine::of(&server);
        // This one is newer than that of the backup.
        let state = machine.data.join("effect-state/a-project/state");
        std::fs::create_dir_all(state.parent().unwrap()).unwrap();
        std::fs::write(&state, "newer").unwrap();
        // The numbers of these are given again.
        let stale = machine.data.join("jj/07/ops");
        std::fs::create_dir_all(&stale).unwrap();
        machine.try_restore(None).await.unwrap();
        let said = machine.said();
        assert_contains(&said, "Backup 1 of");
        assert_contains(&said, "30 minutes old, works. Projects: 1, accounts: 0");
        assert_contains(&said, "effect-state/a-project/state stays as it is");
        assert!(!stale.exists());

        let again = machine.try_restore(None).await.unwrap_err().to_string();
        assert_contains(&again, "shelter.db is there");
        let started = machine.serve().await;
        for (name, text) in SMALL {
            let text = if name.starts_with("effect") {
                "newer"
            } else {
                text
            };
            let path = started.data.join(name);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text, "{name}");
            if text != "newer" {
                use std::os::unix::fs::PermissionsExt as _;
                assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
            }
        }
        assert_eq!(packs(&started).await, kept);
        let restored = last(started.storage.pool()).await.unwrap().unwrap();
        let made_at = started.rows().await[0].made_at;
        let expected = Restored {
            number: 1,
            made_at,
            restored_at: restored.restored_at,
        };
        assert_eq!(restored, expected);
        assert!(restored.restored_at - made_at >= 30 * MINUTE);

        // It goes on with its backups.
        started.wait(HOUR);
        let backups = started.start();
        backups.pass().await;
        assert_eq!(started.numbers().await, [1, 2]);
        backups.test_newest().await.unwrap();
        started.check_nothing_is_left("after a restore").await;
    }
}

#[tokio::test]
async fn without_apply_nothing_changes() {
    for server in servers().await {
        server.publish(&["one"]).await;
        server.start().pass().await;
        let files = |dir: &Path| {
            let mut found = Default::default();
            read_all(dir, dir, &mut found);
            found
        };
        // Beside the running server, which has its lock.
        let lock = data_lock::take(&server.data).unwrap();
        let here = Machine {
            data: server.data.clone(),
            ..Machine::of(&server)
        };
        let (store, data) = (server.all_files(), files(&server.data));
        here.run(&RestoreArgs::default(), None).await.unwrap();
        assert_contains(&here.said(), "Nothing was changed");
        assert_eq!(server.all_files(), store);
        assert_eq!(files(&server.data), data);
        // There, it would take the place of a database in use.
        let error = here.try_restore(None).await.unwrap_err().to_string();
        assert_contains(&error, "already serves");
        drop(lock);
        assert_eq!(files(&server.data), data);
    }
}

#[tokio::test]
async fn a_restore_that_was_killed_runs_again() {
    for step in ["tested", "owned", "prepared", "filled", "placed"] {
        for server in servers().await {
            let kept = server.publish(&["one"]).await;
            server.start().pass().await;
            let machine = Machine::of(&server);
            machine.kill_at(step).await;
            if step != "placed" {
                // Nobody can start a server by mistake that has half of it.
                assert!(machine.start().await.is_err(), "{step}");
                machine.try_restore(None).await.unwrap();
                let left = std::fs::read_dir(&machine.data).unwrap();
                for entry in left {
                    let name = entry.unwrap().file_name().into_string().unwrap();
                    assert!(!name.starts_with('.'), "{step}: {name}");
                }
            }
            let started = machine.serve().await;
            assert_eq!(packs(&started).await, kept, "{step}");
            started.wait(HOUR);
            started.start().pass().await;
            assert_eq!(started.numbers().await, [1, 2], "{step}");
        }
    }
}

#[tokio::test]
async fn the_newest_backup_that_works_is_taken() {
    for server in servers().await {
        let mut all = Vec::new();
        for pack in ["one", "two", "three"] {
            all.push(server.publish(&[pack]).await.remove(0));
            server.start().make().await.unwrap();
            server.wait(HOUR);
        }
        let part = format!("database/parts/{}/00001", server.rows().await[2].name);
        server.put(&part, Some(&Bytes::from_static(b"damaged")));
        server.lose(&all[1]);
        // One that someone made up, for a key of their own.
        let forged = "database/index/0000000009-0123456789abcdef";
        let id = store_id::of_store(server.storage.files()).await.unwrap();
        let index = serde_json::json!({ "version": 1, "store": id, "key": "0011", "sealed": "" });
        server.put(forged, Some(&index.to_string().into()));
        let machine = Machine::of(&server);
        machine.try_restore(None).await.unwrap();
        let said = machine.said();
        assert_contains(&said, "Backup 9 is skipped");
        assert_contains(&said, "Backup 3 is skipped: the backup is damaged");
        assert_contains(&said, "Backup 2 of ");
        assert_contains(&said, "files that it needs are gone, of alice/tools");
        assert_contains(&said, "Backup 1 of ");

        // Now each lacks something. Someone has to decide that.
        server.lose(&all[0]);
        let machine = Machine::of(&server);
        let error = machine.refusal(None).await;
        assert_contains(&error, "With --number 2, all comes back but alice/tools");
        let started = machine.restore(Some(2)).await;
        let read = started.storage.read_pack(started.project, &all[1], None);
        assert!(read.await.unwrap().is_none());
        // Who still has the pack makes the project whole again.
        assert_eq!(started.upload("two").await, all[1]);
        assert_eq!(packs(&started).await, all[1..2]);
    }
}

#[tokio::test]
async fn it_says_what_is_missing() {
    for server in servers().await {
        server.publish(&["one"]).await;
        let machine = Machine::of(&server);
        assert_contains(&machine.refusal(None).await, "There is no backup");
        server.start().pass().await;
        let key = machine.data.join("secrets.key");
        let needed = {
            use sha2::Digest as _;
            hex::encode(sha2::Sha256::digest(std::fs::read(&key).unwrap()))
        };

        for other in [None, Some(format!("{}\n", "08".repeat(32)))] {
            std::fs::remove_file(&key).unwrap();
            if let Some(other) = &other {
                std::fs::write(&key, other).unwrap();
            }
            let error = machine.refusal(None).await;
            assert_contains(&error, &needed[..16]);
            let why = if other.is_some() {
                "is not the key"
            } else {
                "is missing"
            };
            assert_contains(&error, why);
            std::fs::write(&key, format!("{}\n", "07".repeat(32))).unwrap();
        }
        assert_contains(&machine.refusal(Some(7)).await, "There are: 1 of ");

        // SQLite would apply the log of another database.
        let log = machine.data.join("shelter.db-wal");
        std::fs::write(&log, "").unwrap();
        assert_contains(&machine.refusal(None).await, "shelter.db-wal is there");
        std::fs::remove_file(log).unwrap();
        let id = machine.data.join("store-id");
        std::fs::write(&id, "of another server").unwrap();
        assert_contains(&machine.refusal(None).await, "belong to another server");
        std::fs::remove_file(id).unwrap();

        // Whoever can delete in the store could have deleted newer ones.
        server.wait(DAY);
        assert_contains(&machine.refusal(None).await, "--number 1");
        machine.try_restore(Some(1)).await.unwrap();
    }
}

#[tokio::test]
async fn the_old_server_ends_and_deletes_nothing() {
    for server in servers().await {
        let kept = server.publish(&["one"]).await;
        server.start().pass().await;
        let started = Machine::of(&server).restore(None).await;
        started.wait(HOUR);
        started.start().pass().await;
        let new = started.upload("new").await;

        // The old one doesn't know that yet. It would delete an upload, and what it doesn't know.
        server.upload("old").await;
        let day = server.now() + DAY + HOUR;
        server.storage.release_expired(day).await.unwrap();
        let old = sqlx::query("UPDATE treat_assets SET put_at = 0");
        old.execute(server.storage.pool()).await.unwrap();
        server.age();
        let files = server.all_files();
        // The library would do it each minute.
        let collected = server.storage.assets().collect(None, None).await;
        assert_eq!(collected.unwrap().assets, 0);
        server.start().pass().await;
        let background = Background::default();
        store_guard::pass(&server.storage, &background, server.now()).await;
        assert!(background.is_stopping());
        assert_contains(background.failure().unwrap(), "Another server took over");
        assert_eq!(server.all_files(), files);
        assert!(started.has(&new) && started.has(&kept[0]));

        // Nor does it start again, unless someone says that it is the right one. Then the other one ends.
        close(server.storage).await;
        let database = server.data.join("shelter.db");
        let open = async || {
            let blobs = blobs(&server.data, server.s3.as_ref());
            Storage::open(&database, blobs, true).await
        };
        let error = open().await.err().unwrap().to_string();
        assert_contains(&error, "adopt-store");
        Storage::adopt(&database, blobs(&server.data, server.s3.as_ref()))
            .await
            .unwrap();
        let background = Background::default();
        store_guard::pass(&started.storage, &background, started.now()).await;
        assert!(background.failure().is_some());
        open().await.unwrap();
    }
}

/// The old server still runs, and finishes a backup while the command tests the one before.
#[tokio::test]
async fn a_backup_that_comes_meanwhile_stops_no_restore() {
    for server in servers().await {
        server.publish(&["one"]).await;
        let old = Arc::new(server.start());
        old.pass().await;
        server.wait(HOUR);
        let steps: Steps = Arc::new(move |now| {
            let old = old.clone();
            Box::pin(async move {
                if now == "tested" {
                    old.make().await.unwrap();
                }
            })
        });
        let args = RestoreArgs {
            apply: true,
            number: None,
        };
        let machine = Machine::of(&server);
        machine.run(&args, Some(steps)).await.unwrap();
        let started = machine.serve().await;
        started.start().pass().await;
        assert_eq!(started.numbers().await, [1, 2, 3]);
    }
}

#[tokio::test]
async fn for_a_day_another_backup_can_still_be_taken() {
    for server in servers().await {
        let mut all = Vec::new();
        for pack in ["one", "two", "three"] {
            all.push(server.publish(&[pack]).await.remove(0));
            server.start().pass().await;
            server.wait(HOUR);
        }
        let hour = async |started: &Server| {
            started.age();
            let background = Background::default();
            store_guard::pass(&started.storage, &background, started.now()).await;
            assert!(!background.is_stopping());
            started.start().pass().await;
            started.wait(HOUR);
        };
        // The first one was the wrong one.
        let started = Machine::of(&server).restore(Some(1)).await;
        assert_eq!(packs(&started).await, all[..1]);
        for _ in 0..23 {
            hour(&started).await;
        }
        let numbers = started.numbers().await;
        assert_eq!(numbers[..4], [1, 2, 3, 4]);
        let last_number = *numbers.last().unwrap();
        assert!(all.iter().all(|pack| started.has(pack)));

        let started = Machine::of(&server).restore(Some(3)).await;
        assert_eq!(packs(&started).await, all[2..]);
        for _ in 0..23 {
            hour(&started).await;
        }
        let numbers = started.numbers().await;
        assert!(numbers.starts_with(&[1, 2, 3, 4]), "{numbers:?}");
        assert!(numbers.iter().any(|number| *number == last_number + 1));
        // Then all goes on as before.
        for _ in 0..3 {
            hour(&started).await;
        }
        let numbers = started.numbers().await;
        assert!(numbers.len() < 12 && !numbers.contains(&4), "{numbers:?}");
        assert_eq!(packs(&started).await, all[2..]);
        // Until the last backup of before goes that names it.
        assert!(started.has(&all[0]));
        delete_all(&started.storage).await.unwrap();
        started.clean_up(HOUR).await;
        assert!(!started.has(&all[0]) && started.has(&all[2]));
    }
}

/// The asset service keeps the name of the file that it had first. With a row whose file is gone, it would throw away the
/// same bytes when they come again.
#[tokio::test]
async fn a_file_that_is_gone_can_be_stored_again() {
    for server in servers().await {
        let project = server.project;
        let page = nar(directory(&[("index.html", file(b"page"))]));
        let store = async |storage: &Storage| {
            let bytes = |text: &'static str| text.as_bytes();
            let clone = storage
                .put_clone(project, CloneKind::Git, Some("view"), bytes("clone"))
                .await;
            let archive = storage.put_archive(project, bytes("archive")).await;
            let path_hash = "a".repeat(32);
            let nar = NewNar {
                path_hash: &path_hash,
                nar_hash: "nar",
                narinfo: "StorePath: /nix/store/a\n",
                deriver: Some("/nix/store/a.drv"),
                body: bytes("nar"),
            };
            let (_, nar) = storage.put_nar(project, nar, now_millis()).await.unwrap();
            let size = page.len() as u64;
            let path = "/nix/store/754mnxiiif3q5jm5qvczm0a0d50bp9zf-site";
            let index = Index::read(&*page, size, path, "site").unwrap();
            let site = storage.put_site(project, &*page, size, &index).await;
            let (tx, site) = site.unwrap();
            tx.commit().await.unwrap();
            let data = storage.put_backup(project, bytes("data")).await.unwrap();
            let tx = storage.reference_backup(project, &data).await.unwrap();
            tx.commit().await.unwrap();
            [clone.unwrap(), archive.unwrap(), nar, site, data]
        };
        let ids = store(&server.storage).await;
        let live = server.publish(&["live"]).await.remove(0);
        let (upload, hidden) = (server.upload("upload").await, server.upload("hidden").await);
        let commit = HiddenRef {
            name: "scratch".into(),
            commit: Bytes::from_static(&[7; 20]),
            packs: vec![hidden.clone()],
            expires_at: now_millis() + DAY,
        };
        let kept = server.storage.put_hidden_ref(project, 1, &commit).await;
        assert!(kept.unwrap());
        // What names these files outside of the storage.
        let row = crate::server::typeid::ProjectId::from_uuid(project.uuid()).into_string();
        let [.., nar_id, site_id, data_id] = &ids;
        for sql in [
            format!(
                "INSERT INTO projects (id, path, name, trunk_merge_role, created_at, updated_at)
                 VALUES ('{row}', 'alice/tools', 'tools', 'maintainer', '2026-12-30', '2026-12-30')"
            ),
            format!(
                "INSERT INTO site_environments (id, project_id, label, system, created_at)
                 VALUES (1, '{row}', 'tools-1', 'x86_64-linux', 0)"
            ),
            format!(
                "INSERT INTO site_deployments
                     (id, environment_id, job_id, commit_id, store_path, nar_id, spa, private_inputs, state, created_at)
                 VALUES (1, 1, 1, '07', '/nix/store/a', '{site_id}', 0, '[]', 'ready', 0),
                        (2, 1, 2, '08', '/nix/store/a', '{site_id}', 0, '[]', 'pending', 0)"
            ),
            "UPDATE site_environments SET active_id = 1".to_owned(),
            format!(
                "INSERT INTO shelter_exports (project_id, derivation, published)
                 SELECT project_id, '/nix/store/a.drv', 1 FROM shelter_nars WHERE nar_id = '{nar_id}'"
            ),
            format!(
                "INSERT INTO project_app_backups
                     (id, project_id, kind, created_at, disk_mib, changed_at, key, sha256, stored_bytes, asset_id)
                 VALUES ('backup', '{row}', 'time', '2026-12-30', 1024, 0, x'00', x'00', 4, '{data_id}')"
            ),
        ] {
            sqlx::raw_sql(sqlx::AssertSqlSafe(sql.clone()))
                .execute(server.storage.pool())
                .await
                .unwrap_or_else(|error| panic!("{sql}: {error}"));
        }
        server.start().pass().await;

        for id in ids.iter().chain([&live, &upload, &hidden]) {
            server.lose(id);
        }
        let machine = Machine::of(&server);
        machine.try_restore(Some(1)).await.unwrap();
        assert_contains(
            &machine.said(),
            "sites of these projects are offline until their next build: alice/tools",
        );
        let started = &machine.serve().await;
        let gone: Vec<&String> = ids.iter().chain([&upload, &hidden]).collect();
        let naming = rows_with(&started.storage, &gone).await;
        assert!(naming.is_empty(), "{naming:?}");
        let waits =
            "SELECT count(*) FROM site_deployments WHERE state = 'pending' AND reason IS NOT NULL";
        let left = "SELECT (SELECT count(*) FROM shelter_hidden_refs) + (SELECT count(*) FROM shelter_exports)
                        + (SELECT count(*) FROM shelter_nar_derivers)";
        let count = async |sql: &'static str| -> i64 {
            let count = sqlx::query_scalar(sql).fetch_one(started.storage.pool());
            count.await.unwrap()
        };
        assert_eq!((count(waits).await, count(left).await), (1, 0));

        // The same bytes again.
        let storage = &started.storage;
        assert_eq!(store(storage).await, ids);
        let [clone, archive, nar_id, site_id, data_id] = &ids;
        assert!(storage.read_clone(project, clone).await.unwrap().is_some());
        assert!(
            storage
                .read_archive(project, archive)
                .await
                .unwrap()
                .is_some()
        );
        for (id, referrer) in [(nar_id, NARS), (site_id, SITES), (data_id, APP_DATA)] {
            let read = storage.read_asset(project, id, referrer, None).await;
            assert!(read.unwrap().is_some(), "{referrer}");
        }
        assert_eq!(started.upload("upload").await, upload);
        assert_eq!(started.upload("live").await, live);
        assert_eq!(packs(started).await, [live]);
        // They stay as long as something needs them.
        started.clean_up(0).await;
        assert!(ids.iter().chain([&upload]).all(|id| started.has(id)));
    }
}

/// Until it has seen that it was replaced, the old server goes on deleting what the lost hour let go of.
#[tokio::test]
async fn what_the_old_server_deletes_in_its_last_minute_is_forgotten() {
    for server in servers().await {
        server.publish(&["one"]).await;
        let clone = server.storage.put_clone(
            server.project,
            CloneKind::Git,
            Some("view"),
            b"clone".as_slice(),
        );
        let clone = clone.await.unwrap();
        server.start().pass().await;
        let machine = Machine {
            old_server_ends: Duration::from_millis(500),
            ..Machine::of(&server)
        };
        let owned = Arc::new(Notify::new());
        let tell = owned.clone();
        let steps: Steps = Arc::new(move |step| {
            if step == "owned" {
                tell.notify_one();
            }
            Box::pin(async {})
        });
        let args = RestoreArgs {
            apply: true,
            number: None,
        };
        let deletes = async {
            owned.notified().await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            server.lose(&clone);
        };
        let (restored, ()) = tokio::join!(machine.run(&args, Some(steps)), deletes);
        restored.unwrap();
        let started = machine.serve().await;
        assert!(rows_with(&started.storage, &[&clone]).await.is_empty());
    }
}

/// A restored server gives the numbers of the lost operations again.
#[tokio::test]
async fn a_client_does_not_keep_a_view_from_the_lost_hour() {
    let f = ProjectFixture::new("alice/views").await;
    f.push_files(&[("README", "hi")]).await;
    let uri = format!("{}/view", super::project_uri(f.path));
    let ask = async |f: &ProjectFixture, etag: &str| {
        let user = super::user_with_token(&f.state, "alice", false)
            .await
            .bearer();
        let headers = [("authorization", &*user), ("if-none-match", etag)];
        let reply = super::send(&f.app, "GET", &uri, &headers, "").await;
        (
            reply.status.as_u16(),
            reply.headers["etag"].to_str().unwrap().to_owned(),
        )
    };
    let (status, first) = ask(&f, "none").await;
    assert_eq!((status, ask(&f, &first).await), (200, (304, first.clone())));
    let after = restored(&f).await;
    let (status, second) = ask(&after, &first).await;
    let refs = |view: pb::View| (view.op_seq, view.bookmarks);
    assert_eq!(
        (status, refs(after.view().await)),
        (200, refs(f.view().await))
    );
    assert_eq!(ask(&after, &second).await.0, 304);
}

/// Both servers went on with operation 2. Whoever has that of the old one can see it by the restores.
#[tokio::test]
async fn a_client_learns_what_a_restored_server_lost() {
    let f = ProjectFixture::new("alice/lost").await;
    f.configure(|row| row.visibility = sea_orm::Set(ProjectVisibility::Public))
        .await;
    let first = f.push_files(&[("README", "hi")]).await;
    assert_eq!(f.view().await.restores, []);
    let before = f.view().await.bookmarks;
    let after = restored(&f).await;
    f.commit_on("main", &first, 2, "lost", &[("README", "lost")])
        .await;

    let alice = super::user_with_token(&after.state, "alice", false).await;
    let mut objects = Objects::new();
    let second = objects.commit_files(3, &[&first], "new", &[("README", "new")]);
    let moved = vec![update("main", Some(&first), Some(&second))];
    let pushed = after
        .push_as(&alice, push_request(objects.finish(), moved))
        .await;
    let view = after.view().await;
    let last: Vec<u64> = view.restores.iter().map(|restore| restore.op_seq).collect();
    // One is from `restored`, which takes over the store of the old server first.
    assert_eq!((view.op_seq, last), (2, vec![1, 1]));
    assert_ne!(view.restores[0].id, view.restores[1].id);
    assert_eq!((pushed.op_seq, &pushed.restores), (2, &view.restores));
    let (_, info) = call(&after.app, "GET", &project_uri(f.path), "").await;
    let info = pb::ProjectInfo::decode(info).unwrap();
    assert_eq!((info.op_seq, &info.restores), (2, &view.restores));
    let uri = format!("{}/fetch", project_uri(f.path));
    let (_, fetched) = call(&after.app, "POST", &uri, "").await;
    let (header, _) = super::parse_fetch(&fetched);
    let mut expected = view.clone();
    expected.proposals.clear();
    assert_eq!(header.view, Some(expected));

    // Where both were the same.
    let then = super::get(&after.app, f.path, "view?op=1").await;
    assert_eq!(pb::View::decode(then).unwrap().bookmarks, before);
    let at = |op: &str| format!("{}/view?op={op}", project_uri(f.path));
    let (status, error) = super::call_err(&after.app, "GET", &at("3"), "").await;
    assert_eq!((status.as_u16(), &*error.code), (404, "unknown_operation"));
    for (uri, status) in [(at("1"), 401), (uri.replace("fetch", "view"), 200)] {
        let visitor = super::send_as(&after.app, "GET", &uri, None, "").await;
        assert_eq!(visitor.status.as_u16(), status, "{uri}");
    }
}

/// Where the database of `storage` has one of the texts `ids`.
async fn rows_with(storage: &Storage, ids: &[&String]) -> Vec<String> {
    let db = db::connect_sqlite(storage.pool().clone());
    let columns: Vec<(String, String)> = sqlx::query_as(
        "SELECT t.name, c.name FROM sqlite_schema t JOIN pragma_table_info(t.name) c
         WHERE t.type = 'table' AND t.sql NOT LIKE 'CREATE VIRTUAL%' AND c.type = 'TEXT'",
    )
    .fetch_all(storage.pool())
    .await
    .unwrap();
    assert!(columns.len() > 100);
    let ids: Vec<String> = ids.iter().map(|id| format!("'{id}'")).collect();
    let mut found = Vec::new();
    for (table, column) in columns {
        let sql = format!(
            "SELECT 1 FROM \"{table}\" WHERE \"{column}\" IN ({}) LIMIT 1",
            ids.join(", ")
        );
        let row = db.query_one_raw(crate::server::query::statement(sql, []));
        if row.await.unwrap().is_some() {
            found.push(format!("{table}.{column}"));
        }
    }
    found
}

/// The data directory was set up as the old one: with links to a larger disk.
#[tokio::test]
async fn files_go_behind_links_to_another_disk() {
    use std::os::unix::fs::{MetadataExt as _, symlink};

    let server = Server::new(None).await;
    let kept = server.publish(&["one"]).await;
    server.start().pass().await;
    let machine = Machine::of(&server);
    let device = |path: &Path| path.metadata().unwrap().dev();
    let disks = ["/dev/shm", "/tmp"].map(PathBuf::from);
    let another = |disk: &PathBuf| disk.is_dir() && device(disk) != device(&machine.data);
    let Some(disk) = disks.into_iter().find(another) else {
        return;
    };
    let disk = tempfile::tempdir_in(disk).unwrap();
    for name in ["effect-state", "jj"] {
        std::fs::create_dir(disk.path().join(name)).unwrap();
        symlink(disk.path().join(name), machine.data.join(name)).unwrap();
    }
    std::fs::create_dir_all(disk.path().join("jj/07/ops")).unwrap();
    machine.try_restore(None).await.unwrap();
    // The links stay, and what is behind the second one is gone.
    for name in ["effect-state", "jj"] {
        assert!(machine.data.join(name).is_symlink(), "{name}");
    }
    let left = |name: &str| std::fs::read_dir(disk.path().join(name)).unwrap().count();
    assert_eq!((left("effect-state"), left("jj")), (1, 0));
    let started = machine.serve().await;
    for (name, text) in SMALL {
        assert_eq!(
            std::fs::read_to_string(started.data.join(name)).unwrap(),
            text,
            "{name}"
        );
    }
    assert_eq!(packs(&started).await, kept);
}

/// The disk behind a link isn't there. The old server goes on as if nobody had tried.
#[tokio::test]
async fn a_place_that_takes_no_files_is_noticed_before_the_store_changes_hands() {
    for name in ["effect-state", "jj"] {
        for server in servers().await {
            server.publish(&["one"]).await;
            server.start().pass().await;
            let machine = Machine::of(&server);
            let place = machine.data.join(name);
            match name {
                "jj" => std::fs::write(&place, "a file").unwrap(),
                _ => std::os::unix::fs::symlink("/nowhere/else", &place).unwrap(),
            }
            let refusal = machine.refusal(None).await;
            assert_contains(&refusal, &format!("write into {}", place.display()));
            server.storage.check_owner().await.unwrap();
            std::fs::remove_file(place).unwrap();
            machine.restore(None).await;
        }
    }
}

#[tokio::test]
async fn it_lists_the_numbers_to_choose_from() {
    let server = Server::new(None).await;
    for name in ["one", "two"] {
        server.publish(&[name]).await;
        server.start().pass().await;
        server.wait(HOUR);
    }
    let made: Vec<String> = (server.rows().await.iter())
        .map(|row| time(row.made_at))
        .collect();
    let all = format!("2 of {}, 1 of {}.", made[1], made[0]);
    let machine = Machine::of(&server);
    machine.run(&RestoreArgs::default(), None).await.unwrap();
    assert_contains(&machine.said(), &all);
    let refusal = machine.refusal(Some(99)).await;
    assert_contains(&refusal, &all);
}

/// Its error comes after the store has the new owner.
#[tokio::test]
async fn an_adoption_that_fails_halfway_deletes_nothing_for_a_day() {
    let s3 = FakeS3::start().await;
    let server = Server::new(Some(s3.clone())).await;
    server.publish(&["one"]).await;
    let database = server.data.join("shelter.db");
    let old = server.data.join("old.db");
    let copy = sqlx::query("VACUUM INTO ?").bind(old.to_str().unwrap());
    copy.execute(server.storage.pool()).await.unwrap();
    let newer = server.publish(&["two"]).await;
    // Someone puts the older copy back.
    let server = server
        .restart(|data| {
            for name in ["shelter.db", "shelter.db-wal", "shelter.db-shm"] {
                let _ = std::fs::remove_file(data.join(name));
            }
            std::fs::rename(&old, data.join("shelter.db")).unwrap();
        })
        .await;
    s3.refuse(|method, name| *method == Method::GET && name.is_empty());
    let adopted = Storage::adopt(&database, blobs(&server.data, Some(&s3))).await;
    adopted.unwrap_err();
    s3.accept();
    let server = server.restart(|_| {}).await;
    server.start().check_is_newest().await.unwrap();
    server.age();
    store_guard::pass(&server.storage, &Background::default(), server.now()).await;
    assert!(server.has(&newer[0]));
}

/// Each request to the store fails once.
#[tokio::test]
async fn whatever_request_fails_the_restore_runs_again() {
    let s3 = FakeS3::start().await;
    let server = Server::new(Some(s3.clone())).await;
    let kept = server.publish(&["one", "two", "three"]).await;
    server.start().pass().await;
    let own = store_id::owner(server.storage.pool())
        .await
        .unwrap()
        .unwrap();
    for nth in 0.. {
        let machine = Machine::of(&server);
        // As before the first restore.
        let files = server.storage.files();
        store_id::write_owner(files, &own).await.unwrap();
        let (count, failed) = (AtomicI64::new(0), Arc::new(AtomicBool::new(false)));
        let tell = failed.clone();
        s3.refuse(move |_, _| {
            let fails = count.fetch_add(1, Ordering::SeqCst) == nth;
            tell.fetch_or(fails, Ordering::SeqCst);
            fails
        });
        let done = machine.try_restore(None).await;
        s3.accept();
        if !failed.load(Ordering::SeqCst) {
            done.unwrap();
            assert!(nth > 5, "{nth}");
            return;
        }
        if !machine.data.join("shelter.db").exists() {
            done.unwrap_err();
            machine.try_restore(None).await.unwrap();
        }
        assert_eq!(packs(&machine.serve().await).await, kept, "{nth}");
    }
}
