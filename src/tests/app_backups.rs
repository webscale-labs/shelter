//! Backups of the data of apps ([`crate::server::app_backups`]), with the real store.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use clap::Parser as _;
use sea_orm::{EntityTrait as _, QueryOrder as _};

use super::app_change::{backups, two_versions};
use super::app_data::{DATA, GIB, Server, server, server_on};
use super::app_data_random::{Env, copy_production, current, environments};
use super::fake_apps::{read_disk, write_disk};
use super::fixture::ProjectFixture;
use super::paused_tokens::browser;
use super::restore::restored;
use super::{execute, guard, valid};
use crate::server::app_backups::{self, AppDataArgs, Backups};
use crate::server::app_change::{Delete, RollBackData, delete};
use crate::server::entities::project_app_backup::{Column, Entity, Model};
use crate::server::entities::{issue, project_app_data};
use crate::server::enums::BackupKind;
use crate::server::issues::{CreateIssueForm, create_issue};
use crate::server::project_data::ProjectFiles;
use crate::server::query::{column, scalar};
use crate::server::secrets::SecretVault;
use crate::server::site_apps::Deployed;
use crate::server::storage::{Blobs, Storage};

const NOT_STORED: &str = "The last backup of the data can't be stored, so no other version of the app starts with \
                          it. The log of the server says why.";
const NO_SPACE: &str = "The disk of this server has no room for a backup of the data, which other versions of the \
                        app need to start.";
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

impl Server {
    /// All backups, the oldest first.
    async fn backups(&self) -> Vec<Model> {
        let rows = Entity::find().order_by_asc(Column::CreatedAt);
        rows.all(&self.p.h.r.f.state.db).await.unwrap()
    }

    fn keeper(&self) -> Backups {
        let state = &self.p.h.r.f.state;
        let storage = state.registry.shared_storage();
        let (db, vault) = (state.db.clone(), state.secrets.clone());
        Backups::new(db, state.data_dir.clone(), storage, vault)
    }

    /// The text at the start of the disk in the backup `row`.
    async fn text(&self, row: &Model) -> anyhow::Result<String> {
        let start = Arc::new(Mutex::new(Vec::new()));
        let to = start.clone();
        let keeper = self.keeper();
        let read = keeper.read(row, move |offset, piece| {
            if offset == 0 {
                *to.lock().unwrap() = piece[..64].to_vec();
            }
            Ok(())
        });
        read.await?;
        let start = start.lock().unwrap();
        let text = start.split(|byte| *byte == 0).next().unwrap();
        Ok(String::from_utf8(text.to_vec()).unwrap())
    }

    /// The texts in all backups that count.
    pub(super) async fn texts(&self) -> Vec<String> {
        let mut texts = Vec::new();
        for row in self.backups().await {
            if row.verified_at.is_some() {
                texts.push(self.text(&row).await.unwrap());
            }
        }
        texts
    }

    /// Puts the next version online, which replaces the data `old` with `new`.
    async fn change(&self, seed: u8, parent: &mut String, old: &str, new: &str) {
        *parent = self.push(seed, DATA, Some(parent)).await;
        let vm = self.visit().await;
        assert_eq!(vm.data.as_deref(), Some(old));
        vm.store(new);
    }

    async fn sleep(&self) {
        self.p.apps().restart(self.p.production().await.id);
        self.p.h.all_stop().await;
    }

    /// Lets the last backup be older by `time`.
    async fn age(&self, time: Duration) {
        let sql = "UPDATE project_app_backups SET created_at = strftime('%Y-%m-%d %H:%M:%f+00:00', created_at, ?)";
        let time = format!("-{} seconds", time.as_secs());
        execute(&self.p.h.r.f.state.db, sql, [time.into()]).await;
    }

    fn copies(&self) -> Vec<PathBuf> {
        let is_copy = |path: &PathBuf| path.to_str().unwrap().contains("/backup-");
        self.files().into_iter().filter(is_copy).collect()
    }

    fn assets(&self) -> PathBuf {
        self.p.h.r.f.state.data_dir.join("assets")
    }

    /// Lets the store fail, or work again.
    pub(super) fn breaks(&self, broken: bool) {
        let (assets, away) = (self.assets(), self.assets().with_extension("away"));
        if broken {
            std::fs::rename(&assets, &away).unwrap();
            std::fs::write(&assets, "").unwrap();
        } else {
            std::fs::remove_file(&assets).unwrap();
            std::fs::rename(&away, &assets).unwrap();
        }
    }

    /// The file in the store with the asset `id`.
    pub(super) fn stored(&self, id: &str) -> PathBuf {
        let mut dirs = vec![self.assets()];
        // Its name begins or ends with the digest.
        let digest = id.rsplit(':').next().unwrap().to_owned();
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.to_str().unwrap().replace('/', "").contains(&digest) && path.is_file() {
                    return path;
                }
                if path.is_dir() {
                    dirs.push(path);
                }
            }
        }
        panic!("no file has {id}");
    }

    /// Changes one byte in the middle of the asset `id`.
    pub(super) fn damage(&self, id: &str) {
        let path = self.stored(id);
        let mut bytes = std::fs::read(&path).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 1;
        let mut mode = path.metadata().unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut mode, 0o600);
        std::fs::set_permissions(&path, mode).unwrap();
        std::fs::write(&path, bytes).unwrap();
    }
}

/// An app with the data `one` in production, and its commit.
async fn with_data(path: &'static str) -> (Server, String) {
    let s = server(path, 4, Some(4096)).await;
    let first = s.push(1, DATA, None).await;
    s.visit().await.store("one");
    (s, first)
}

#[tokio::test]
async fn another_version_gets_the_data_only_after_a_backup() {
    let (s, mut head) = with_data("alice/change").await;
    let first = head.clone();
    let old: Deployed = s.p.production().await;
    // The same version needs none.
    s.sleep().await;
    s.visit().await;
    assert!(s.backups().await.is_empty());

    s.change(2, &mut head, "one", "two").await;
    let backup = s.backups().await.remove(0);
    assert_eq!(backup.kind, BackupKind::Change);
    assert_eq!(backup.commit_id, Some(first));
    assert_eq!((backup.disk_mib, backup.verified_at), (1024, None));
    s.p.apps().back_up().await;
    assert_eq!(s.texts().await, ["one"]);
    let row = s.backups().await.remove(0);
    assert!(row.stored_bytes > 0 && row.stored_bytes < 10_000, "{row:?}");
    // The copy is gone.
    assert_eq!(s.files().len(), 1);

    let back = crate::server::sites::roll_back;
    let f = &s.p.h.r.f;
    back(&f.state, &f.alice.user, f.path, old.id).await.unwrap();
    assert_eq!(s.visit().await.data.as_deref(), Some("two"));
    s.p.apps().back_up().await;
    assert_eq!(s.texts().await, ["one", "two"]);
}

#[tokio::test]
async fn a_store_that_fails_costs_no_backup() {
    let (s, mut head) = with_data("alice/fails").await;
    let mut old = "one".to_owned();
    for seed in 2..=6 {
        let new = seed.to_string();
        s.change(seed, &mut head, &old, &new).await;
        s.p.apps().back_up().await;
        old = new;
    }
    let texts = ["one", "2", "3", "4", "5"];
    assert_eq!(s.texts().await, texts);

    // The next one would replace the oldest.
    head = s.push(7, DATA, Some(&head)).await;
    s.breaks(true);
    let vm = s.visit().await;
    assert_eq!(vm.data.as_deref(), Some("6"));
    vm.store("7");
    s.p.apps().back_up().await;
    s.p.apps().back_up().await;
    let rows = s.backups().await;
    assert_eq!(rows.len(), 6);
    assert!(rows[5].verified_at.is_none() && rows[5].error.is_some());
    s.breaks(false);
    assert_eq!(s.texts().await, texts);

    // The last data is in one place only, so nobody else gets it. The version that has it goes on.
    s.sleep().await;
    assert_eq!(s.visit().await.data.as_deref(), Some("7"));
    head = s.push(8, DATA, Some(&head)).await;
    s.breaks(true);
    let newer = s.p.production().await;
    // Also the next time.
    for _ in 0..2 {
        assert_eq!(s.refusal(&newer).await, NOT_STORED);
        s.p.apps().restart(newer.id);
    }
    let disk = |s: &Server| {
        let is_disk = |path: &PathBuf| !path.to_str().unwrap().contains("/backup-");
        s.files().into_iter().find(is_disk).unwrap()
    };
    assert_eq!(read_disk(&disk(&s)), "7");
    s.breaks(false);
    s.p.apps().restart(newer.id);
    assert_eq!(s.visit().await.data.as_deref(), Some("7"));
    s.p.apps().back_up().await;
    // The first one passed a test.
    assert_eq!(s.texts().await, ["one", "3", "4", "5", "6", "7"]);
    assert_eq!(s.files().len(), 1);
    let assets = "SELECT count(*) FROM shelter_app_backups";
    let assets: Option<i64> = scalar(&s.p.h.r.f.state.db, assets, []).await.unwrap();
    assert_eq!((assets, head.len()), (Some(6), 40));
}

#[tokio::test]
async fn a_backup_counts_once_it_was_read_back() {
    let (s, mut head) = with_data("alice/read").await;
    s.change(2, &mut head, "one", "two").await;
    let copy = s
        .files()
        .into_iter()
        .find(|path| path.to_str().unwrap().contains("/backup-"));
    let copy = copy.unwrap();
    let kept = copy.with_extension("kept");
    std::fs::hard_link(&copy, &kept).unwrap();
    s.p.apps().back_up().await;
    let row = s.backups().await.remove(0);
    // As if the server had ended before it read it back, and the store had lost a bit.
    std::fs::rename(&kept, &copy).unwrap();
    s.damage(row.asset_id.as_deref().unwrap());
    s.p.h
        .sql("UPDATE project_app_backups SET verified_at = NULL")
        .await;
    let project = s.backups().await[0].project_id.clone();
    assert!(s.keeper().store_waiting(&project).await.is_err());
    let row = s.backups().await.remove(0);
    assert_eq!((row.verified_at, row.asset_id), (None, None));
    assert!(copy.exists());
    s.keeper().store_waiting(&project).await.unwrap();
    assert_eq!(s.texts().await, ["one"]);
    assert!(!copy.exists());
}

#[tokio::test]
async fn a_backup_is_only_for_its_own_row() {
    let (s, mut head) = with_data("alice/own").await;
    s.change(2, &mut head, "one", "two").await;
    s.p.apps().back_up().await;
    s.change(3, &mut head, "two", "three").await;
    s.p.apps().back_up().await;
    let rows = s.backups().await;
    assert_eq!(s.text(&rows[0]).await.unwrap(), "one");
    // The key of another backup, and the row of another project, although its bytes are there.
    let swapped = Model {
        key: rows[1].key.clone(),
        ..rows[0].clone()
    };
    assert!(s.text(&swapped).await.is_err());
    super::create_project(&s.p.h.r.f.app, "alice/other").await;
    let other = "UPDATE project_app_backups SET project_id = (SELECT id FROM projects WHERE path = 'alice/other')";
    s.p.h.sql(other).await;
    let other = "UPDATE shelter_app_backups SET project_id = (
                     SELECT project_id FROM shelter_projects WHERE path = 'alice/other')";
    s.p.h.sql(other).await;
    for row in s.backups().await {
        let error = s.text(&row).await.unwrap_err().to_string();
        assert!(error.contains("authentication failed"), "{error}");
    }
}

#[tokio::test]
async fn backups_need_the_key() {
    let (s, mut head) = with_data("alice/key").await;
    s.change(2, &mut head, "one", "two").await;
    let db = &s.p.h.r.f.state.db;
    let dir = shelter_testing::temp_dir();
    let key = dir.path().join("secrets.key");
    let error = async || {
        let opened = SecretVault::open(dir.path(), db).await;
        opened.map(drop).expect_err("it opens").to_string()
    };
    let missing = error().await;
    assert!(missing.contains("is missing") && !key.exists(), "{missing}");
    std::fs::write(&key, format!("{}\n", "00".repeat(32))).unwrap();
    let other = error().await;
    assert!(other.contains("is another key"), "{other}");
    std::fs::write(&key, format!("{}\n", "07".repeat(32))).unwrap();
    SecretVault::open(dir.path(), db).await.unwrap();
}

#[tokio::test]
async fn backups_by_time_follow_the_changes() {
    let (s, _) = with_data("alice/time").await;
    let apps = s.p.apps();
    // While it runs.
    apps.back_up().await;
    assert_eq!(s.texts().await, ["one"]);
    assert_eq!(s.backups().await[0].kind, BackupKind::Time);
    s.visit().await.store("two");
    apps.back_up().await;
    s.age(Duration::from_secs(6 * 60 * 60 - 60)).await;
    apps.back_up().await;
    assert_eq!(s.backups().await.len(), 1);
    s.age(Duration::from_secs(120)).await;
    apps.back_up().await;
    assert_eq!(s.texts().await, ["one", "two"]);

    // It changed after that, and sleeps.
    s.visit().await.store("three");
    s.sleep().await;
    s.age(DAY).await;
    apps.back_up().await;
    assert_eq!(s.texts().await, ["one", "two", "three"]);
    // Nothing changes any more.
    s.age(30 * DAY).await;
    apps.back_up().await;
    assert_eq!(s.backups().await.len(), 3);

    // One that can't be stored is enough.
    s.visit().await.store("four");
    s.breaks(true);
    for _ in 0..3 {
        apps.back_up().await;
        s.age(DAY).await;
    }
    assert_eq!(s.backups().await.len(), 4);
    s.breaks(false);
    apps.back_up().await;
    assert_eq!(s.texts().await, ["one", "two", "three", "four"]);
}

#[tokio::test]
async fn a_copy_needs_space_and_the_right_size() {
    let (s, head) = with_data("alice/space").await;
    s.push(2, DATA, Some(&head)).await;
    let app = s.p.production().await;
    s.p.h.all_stop().await;
    s.free.store(GIB + 100, Ordering::SeqCst);
    // Without reflinks. With them, a copy takes none.
    if s.p.open(&app).await.is_err() {
        assert_eq!(s.p.apps().status(app.id).reason.as_deref(), Some(NO_SPACE));
        assert!(s.backups().await.is_empty());
    }
    s.free.store(100 * GIB, Ordering::SeqCst);
    s.p.apps().restart(app.id);
    let vm = s.visit().await;
    assert_eq!(vm.data.as_deref(), Some("one"));
    s.p.apps().back_up().await;
    assert_eq!(s.texts().await, ["one"]);
    // A machine that was taken over makes its file larger.
    let disk = std::fs::File::options()
        .write(true)
        .open(&vm.provided.disk.as_ref().unwrap().path)
        .unwrap();
    disk.set_len(2 * GIB).unwrap();
    s.age(DAY).await;
    s.p.apps().back_up().await;
    assert_eq!(s.texts().await, ["one"]);
}

/// A start that was given up leaves a machine that is only just ending, while nobody has the lease any more.
#[tokio::test]
async fn nobody_copies_a_disk_that_a_machine_still_has() {
    let (s, head) = with_data("alice/ending").await;
    s.push(2, DATA, Some(&head)).await;
    s.p.h.all_stop().await;
    let app = s.p.production().await;
    let disk = std::fs::File::open(&s.files()[0]).unwrap();
    disk.try_lock().unwrap();
    let apps = s.p.apps().clone();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let opened = tokio::spawn(async move { apps.open(&app, deadline).await.map(drop) });
    s.p.apps().back_up().await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!opened.is_finished() && s.backups().await.is_empty());
    write_disk(&s.files()[0], "the last words");
    drop(disk);
    opened.await.unwrap().unwrap();
    s.p.apps().back_up().await;
    assert_eq!(s.texts().await, ["the last words"]);
}

#[tokio::test]
async fn a_copy_that_waits_is_no_stray() {
    let (s, mut head) = with_data("alice/waits").await;
    s.change(2, &mut head, "one", "two").await;
    s.breaks(true);
    s.p.apps().back_up().await;
    let files = s.files();
    assert_eq!(files.len(), 2);
    for days in [0, 8, 30] {
        s.sweep(days * DAY).await;
    }
    assert_eq!(s.files(), files);
    s.breaks(false);
    s.p.apps().back_up().await;
    assert_eq!(s.texts().await, ["one"]);
}

#[tokio::test]
async fn the_backups_go_with_the_project_and_with_their_rows() {
    let (s, mut head) = with_data("alice/ends").await;
    s.change(2, &mut head, "one", "two").await;
    s.p.apps().back_up().await;
    let state = s.p.h.r.f.state.clone();
    let count = async |sql: &str| {
        let count: Option<i64> = scalar(&state.db, sql, []).await.unwrap();
        count.unwrap()
    };
    let assets = "SELECT count(*) FROM shelter_app_backups";
    s.sweep(Duration::ZERO).await;
    assert_eq!(count(assets).await, 1);
    // The way out after `secrets.key` was lost.
    s.p.h.sql("DELETE FROM project_app_backups").await;
    s.sweep(Duration::ZERO).await;
    assert_eq!(count(assets).await, 0);
    s.change(3, &mut head, "two", "three").await;
    s.p.apps().back_up().await;
    assert_eq!(count(assets).await, 1);
    super::delete_project(&state, s.p.h.r.f.path).await;
    assert_eq!(count(assets).await, 0);
    let referenced = "SELECT count(*) FROM treat_asset_references WHERE referrer = 'app-data'";
    if let Ok(left) = scalar::<i64>(&state.db, referenced, []).await {
        assert_eq!(left, Some(0));
    }
    assert!(s.backups().await.is_empty() && s.files().is_empty());
}

#[derive(clap::Parser)]
struct Options {
    #[command(flatten)]
    args: AppDataArgs,
}

fn missing() -> AppDataArgs {
    Options::parse_from(["x", "restore", "--missing"]).args
}

/// From the database, the store and the key alone, as on a new machine.
#[tokio::test]
async fn missing_data_comes_back_from_the_newest_backup_that_can_be_read() {
    let (s, mut head) = with_data("alice/lost").await;
    s.change(2, &mut head, "one", "two").await;
    s.p.apps().back_up().await;
    s.change(3, &mut head, "two", "three").await;
    s.p.apps().back_up().await;
    s.sleep().await;

    let state = &s.p.h.r.f.state;
    let restore = async |damaged: Option<String>| {
        let dir = shelter_testing::temp_dir();
        let to = dir.path().join("data");
        std::fs::create_dir(&to).unwrap();
        let copied = format!("VACUUM INTO '{}'", to.join("shelter.db").display());
        s.p.h.sql(&copied).await;
        for name in ["assets", "store-id"] {
            let from = state.data_dir.join(name);
            if !from.exists() {
                continue;
            }
            let copied = std::process::Command::new("cp")
                .arg("-a")
                .args([&from, &to.join(name)])
                .status();
            assert!(copied.unwrap().success());
        }
        std::fs::write(to.join("secrets.key"), format!("{}\n", "07".repeat(32))).unwrap();
        if let Some(damaged) = damaged {
            let path = s.stored(&damaged);
            let path = to.join(path.strip_prefix(&state.data_dir).unwrap());
            std::fs::remove_file(path).unwrap();
        }
        let blobs = || Blobs::Directory(to.join("assets"));
        // The store has the mark of the database.
        Storage::adopt(&to.join("shelter.db"), blobs())
            .await
            .unwrap();
        let storage = Storage::open(&to.join("shelter.db"), blobs(), false)
            .await
            .unwrap();
        let storage = Arc::new(storage);
        let (database, blobs) = (to.join("shelter.db"), || {
            Blobs::Directory(to.join("assets"))
        });
        app_backups::run(storage.clone(), &database, blobs(), missing())
            .await
            .unwrap();
        let db = crate::server::db::connect_sqlite(storage.pool().clone());
        let data = crate::server::entities::project_app_data::Entity::find();
        let data = data.one(&db).await.unwrap().unwrap();
        let disk = ProjectFiles::AppData
            .dir(&to, &data.project_id)
            .join(&data.disk);
        assert_eq!(disk.metadata().unwrap().len(), GIB);
        assert!(data.last_deployment.is_some());
        // Once more, there is nothing to do.
        write_disk(&disk, &format!("{} again", read_disk(&disk)));
        app_backups::run(storage, &database, blobs(), missing())
            .await
            .unwrap();
        read_disk(&disk)
    };
    assert_eq!(restore(None).await, "two again");
    let newest = s.backups().await[1].asset_id.clone();
    assert_eq!(restore(newest).await, "one again");

    // Here, the app starts with it, and without another backup.
    std::fs::remove_dir_all(ProjectFiles::AppData.root(&state.data_dir)).unwrap();
    let restored = s.keeper().restore_missing().await.unwrap();
    assert!(restored[0].from.is_some() && restored[0].unreadable.is_empty());
    assert_eq!(s.visit().await.data.as_deref(), Some("two"));
    assert_eq!(s.backups().await.len(), 2);
}

/// The store keeps a file that it lost a bit of if it gets the same bytes again.
#[tokio::test]
async fn a_backup_that_the_store_lost_is_stored_anew() {
    for lost in ["a bit", "the file"] {
        let (s, mut head) = with_data("alice/lost").await;
        s.change(2, &mut head, "one", "two").await;
        let copy = s.copies().remove(0);
        let kept = copy.with_extension("kept");
        std::fs::hard_link(&copy, &kept).unwrap();
        s.p.apps().back_up().await;
        // As if the server had ended before it read it back. The copy is the same file.
        std::fs::rename(&kept, &copy).unwrap();
        s.p.h
            .sql("UPDATE project_app_backups SET verified_at = NULL")
            .await;
        let asset = s.backups().await[0].asset_id.clone().unwrap();
        match lost {
            "a bit" => s.damage(&asset),
            _ => std::fs::remove_file(s.stored(&asset)).unwrap(),
        }
        s.p.apps().back_up().await;
        assert!(s.texts().await.is_empty(), "{lost}");
        s.p.apps().back_up().await;
        assert_eq!(s.texts().await, ["one"], "{lost}");
        assert!(s.copies().is_empty());
        s.change(3, &mut head, "two", "three").await;
    }
}

/// A store that takes connections and says nothing. Tells when it was asked.
async fn silent_store() -> (Arc<Storage>, Arc<tokio::sync::Notify>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let asked = Arc::new(tokio::sync::Notify::new());
    let heard = asked.clone();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            heard.notify_one();
            held.push(stream);
        }
    });
    let dir = shelter_testing::temp_dir();
    let blobs = Blobs::S3 {
        endpoint,
        bucket: "b".into(),
        region: "r".into(),
        access_key: "a".into(),
        secret_key: "s".into(),
    };
    let store = Storage::open(&dir.path().join("other.db"), blobs, false).await;
    (Arc::new(store.unwrap()), asked)
}

#[tokio::test]
async fn a_backup_that_takes_long_holds_nobody_else_up() {
    let (store, asked) = silent_store().await;
    let s = server_on("alice/a", 8, Some(16384), false, Some(store)).await;
    let first = s.push(1, DATA, None).await;
    s.push(2, DATA, Some(&first)).await;
    for path in ["alice/b", "alice/c", "alice/d"] {
        super::create_project(&s.p.h.r.f.app, path).await;
        copy_production(&s, path).await;
    }
    let plain =
        "UPDATE site_deployments SET app = json_remove(app, '$.data') WHERE environment_id = (
                     SELECT id FROM site_environments WHERE label = 'alice/d')";
    s.p.h.sql(plain).await;
    let envs = environments(&s).await;
    let [a, b, c, d] = &envs[..] else {
        panic!("{envs:?}")
    };
    let turn_on = async |env: &Env, index: usize| {
        let sql = format!(
            "UPDATE site_environments SET active_id = {} WHERE id = {}",
            env.deployments[index].0, env.id
        );
        s.p.h.sql(&sql).await;
    };
    let visit = async |env: &Env| s.p.visit(&current(&s, env).await.unwrap()).await;
    for env in [a, b, c] {
        turn_on(env, 0).await;
    }
    visit(b).await.store("first");
    // The next version of B starts beside its copy, which the store then holds. So the one after that waits.
    turn_on(b, 1).await;
    visit(b).await;
    let apps = s.p.apps().clone();
    let storing = tokio::spawn(async move { apps.back_up().await });
    asked.notified().await;
    turn_on(b, 0).await;
    let waits = current(&s, b).await.unwrap();
    let apps = s.p.apps().clone();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(600);
    let waits = tokio::spawn(async move { apps.open(&waits, deadline).await.map(drop) });
    tokio::time::sleep(Duration::from_secs(1)).await;
    let others = async {
        for env in [a, c] {
            visit(env).await.store("first");
            turn_on(env, 1).await;
            assert_eq!(visit(env).await.data.as_deref(), Some("first"));
        }
        visit(d).await;
    };
    let others = tokio::time::timeout(Duration::from_secs(10), others).await;
    others.expect("they wait for the backup of another app");
    assert!(!waits.is_finished());
    waits.abort();
    storing.abort();
}

#[tokio::test]
async fn one_app_is_copied_and_stored_after_the_other() {
    let (s, _) = with_data("alice/a").await;
    let mut noise = vec![0; 16 << 20];
    getrandom::fill(&mut noise).unwrap();
    for path in ["alice/b", "alice/c", "alice/d"] {
        super::create_project(&s.p.h.r.f.app, path).await;
        copy_production(&s, path).await;
    }
    s.p.h.sql("DELETE FROM project_app_data").await;
    for env in &environments(&s).await[..3] {
        let vm = s.p.visit(&current(&s, env).await.unwrap()).await;
        let path = &vm.provided.disk.as_ref().unwrap().path;
        let disk = std::fs::File::options().write(true).open(path).unwrap();
        std::os::unix::fs::FileExt::write_all_at(&disk, &noise, 1 << 20).unwrap();
    }
    let root = ProjectFiles::AppData.root(&s.p.h.r.f.state.data_dir);
    let ended = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop = ended.clone();
    let watch = std::thread::spawn(move || {
        let mut most = 0;
        while !stop.load(Ordering::SeqCst) {
            let dirs = std::fs::read_dir(&root).unwrap().flatten();
            let files = dirs.flat_map(|dir| std::fs::read_dir(dir.path()).into_iter().flatten());
            let is_copy = |name: &str| name.starts_with("backup-");
            let copies = files.flatten();
            let copies = copies.filter(|file| is_copy(&file.file_name().to_string_lossy()));
            most = most.max(copies.count());
            std::thread::sleep(Duration::from_millis(1));
        }
        most
    });
    s.p.apps().back_up().await;
    ended.store(true, Ordering::SeqCst);
    let rows = s.backups().await;
    assert!(rows.len() >= 2 && rows.iter().all(|row| row.verified_at.is_some()));
    assert_eq!(watch.join().unwrap(), 1);
}

/// The store is on the same disk here.
#[tokio::test]
async fn a_backup_needs_room_for_the_copy_and_for_what_is_stored() {
    let (s, _) = with_data("alice/small").await;
    let path = s.files().remove(0);
    let mut noise = vec![0; 32 << 20];
    getrandom::fill(&mut noise).unwrap();
    let disk = std::fs::File::options().write(true).open(path).unwrap();
    std::os::unix::fs::FileExt::write_all_at(&disk, &noise, 1 << 20).unwrap();
    s.free.store(GIB + (50 << 20), Ordering::SeqCst);
    s.p.apps().back_up().await;
    assert!(s.backups().await.is_empty());
    s.free.store(GIB + (80 << 20), Ordering::SeqCst);
    s.p.apps().back_up().await;
    assert_eq!(s.texts().await, ["one"]);
}

/// The file grows only with the next start.
#[tokio::test]
async fn a_disk_that_gets_larger_while_the_app_sleeps_has_backups() {
    let (s, _) = with_data("alice/size").await;
    s.sleep().await;
    s.p.h
        .sql("UPDATE project_app_data SET size_mib = 2048")
        .await;
    s.p.apps().back_up().await;
    assert_eq!(s.texts().await, ["one"]);
    assert_eq!(s.backups().await[0].disk_mib, 1024);
    s.visit().await.store("two");
    s.age(DAY).await;
    s.p.apps().back_up().await;
    assert_eq!(s.texts().await, ["one", "two"]);
    assert_eq!(s.backups().await[1].disk_mib, 2048);
}

/// `app-data/` can have a file system of its own, which isn't mounted.
#[tokio::test]
async fn without_its_directory_nothing_is_made_or_dropped() {
    let (s, mut head) = with_data("alice/mount").await;
    s.change(2, &mut head, "one", "two").await;
    s.sleep().await;
    let state = &s.p.h.r.f.state;
    let root = ProjectFiles::AppData.root(&state.data_dir);
    let away = root.with_extension("away");
    let (files, rows) = (s.files().len(), s.backups().await);
    assert!(files == 2 && rows.len() == 1 && rows[0].verified_at.is_none());
    let app = s.p.production().await;
    for is_there in [false, true] {
        std::fs::rename(&root, &away).unwrap();
        if is_there {
            std::fs::create_dir(&root).unwrap();
        }
        s.p.apps().restart(app.id);
        let why = "The data of apps is not on this server at the moment. Its administrator finds more in the log.";
        assert_eq!(s.refusal(&app).await, why);
        s.p.apps().back_up().await;
        s.sweep(Duration::ZERO).await;
        s.sweep(8 * DAY).await;
        assert!(s.files().is_empty());
        let left = s.backups().await;
        assert_eq!(left.len(), 1);
        assert!(left[0].verified_at.is_none());
        if is_there {
            // Neither does the command, which would make an older state the newest.
            s.keeper().restore_missing().await.map(drop).unwrap_err();
            std::fs::remove_dir(&root).unwrap();
        }
        std::fs::rename(&away, &root).unwrap();
        s.sweep(8 * DAY).await;
        assert_eq!(s.files().len(), files);
    }
    s.p.apps().restart(app.id);
    s.p.apps().back_up().await;
    assert_eq!(s.texts().await, ["one"]);
    assert_eq!(s.visit().await.data.as_deref(), Some("two"));
}

/// Only the database, the store and the key are on another machine.
#[tokio::test]
async fn a_new_machine_gets_the_data_and_the_server_starts_there() {
    let (s, _) = with_data("alice/moves").await;
    s.p.apps().back_up().await;
    s.sleep().await;
    let state = &s.p.h.r.f.state;
    let dir = shelter_testing::temp_dir();
    let dir = dir.path();
    let database = dir.join("shelter.db");
    let to = database.to_str().unwrap().into();
    execute(&state.db, "VACUUM INTO ?", [to]).await;
    let copied = std::process::Command::new("cp")
        .arg("-a")
        .args([s.assets(), dir.join("assets")])
        .status();
    assert!(copied.unwrap().success());
    std::fs::write(dir.join("secrets.key"), format!("{}\n", "07".repeat(32))).unwrap();
    let blobs = || Blobs::Directory(dir.join("assets"));
    // The store of a server has its mark. That of the data directory isn't here.
    Storage::adopt(&database, blobs()).await.unwrap();
    std::fs::remove_file(dir.join("store-id")).unwrap();
    let storage = Arc::new(Storage::open(&database, blobs(), false).await.unwrap());
    app_backups::run(storage.clone(), &database, blobs(), missing())
        .await
        .unwrap();
    storage.pool().close().await;
    // As the server does. It checks whose files these are.
    let storage = Storage::open(&database, blobs(), true).await.unwrap();
    let mut disks = Vec::new();
    for project in std::fs::read_dir(dir.join("app-data")).unwrap().flatten() {
        if project.path().is_dir() {
            let files = std::fs::read_dir(project.path()).unwrap().flatten();
            disks.extend(files.map(|file| read_disk(&file.path())));
        }
    }
    assert_eq!(disks, ["one"]);
    storage.pool().close().await;
}

/// The same with `shelter-server restore`, which needs the store and the key alone.
#[tokio::test]
async fn a_restored_server_has_projects_issues_jobs_and_the_data_of_apps() {
    let (s, _) = with_data("alice/whole").await;
    s.p.apps().back_up().await;
    s.sleep().await;
    let f = &s.p.h.r.f;
    let alice = browser(&f.state, &f.alice).await;
    let form = CreateIssueForm {
        path: f.path.into(),
        template: "question".into(),
        title: "Keep me".into(),
        body: "Also this".into(),
        answers: Vec::new(),
    };
    let form = valid(form, &f.state, &alice).await;
    let made = create_issue(&f.state, guard(&alice, &f.state).await, form).await;
    made.expect_err("a redirect to the issue");
    let all = async |f: &ProjectFixture| {
        let issues = issue::Entity::find().all(&f.state.db).await.unwrap();
        let jobs = "SELECT id || kind || status || commit_id || coalesce(manifest, '') FROM sandbox_jobs ORDER BY id";
        let jobs: Vec<String> = column(&f.state.db, jobs, []).await.unwrap();
        assert!(issues.len() == 1 && issues[0].name == "Keep me" && !jobs.is_empty());
        (issues, jobs, f.view().await.bookmarks)
    };
    let before = all(f).await;
    let after = restored(f).await;
    assert_eq!(all(&after).await, before);

    let data = project_app_data::Entity::find().one(&after.state.db);
    let data = data.await.unwrap().unwrap();
    let dir = ProjectFiles::AppData.dir(&after.state.data_dir, &data.project_id);
    assert_eq!(read_disk(&dir.join(&data.disk)), "one");
}

/// The weekly test says so, and a restore doesn't say to try again.
#[tokio::test]
async fn a_backup_whose_file_is_gone_is_called_so() {
    let (s, ..) = two_versions("alice/gonefile", 4).await;
    let untested = "UPDATE project_app_backups
                    SET tested_at = NULL, tested_deployment = NULL, test_error = NULL";
    s.p.h.sql(untested).await;
    // The store of a server has its mark.
    let assets = s.p.h.r.f.store.storage.assets_dir().unwrap().to_owned();
    let database = s.p.h.r.f.state.data_dir.join("shelter.db");
    let blobs = Blobs::Directory(assets.clone());
    Storage::adopt(&database, blobs).await.unwrap();
    let backup = backups(&s).await.remove(0);
    std::fs::remove_file(s.stored(backup.asset_id.as_deref().unwrap())).unwrap();
    let failure = s.restore(backup.id.as_str(), true).await.unwrap_err();
    assert_eq!(
        failure,
        "The backup can't be read. The log of the server says why."
    );
    s.p.apps().back_up().await;
    assert!(backups(&s).await.remove(0).test_error.is_some());

    // Without the mark of the store, nothing there says anything about a backup.
    std::fs::rename(assets.join("store-id"), assets.join("elsewhere")).unwrap();
    let failure = s.restore(backup.id.as_str(), true).await.unwrap_err();
    assert!(failure.starts_with("The backup could not be read at the moment."));
}

/// An S3 server with one bucket, in memory: what it has, by path.
async fn s3_server() -> (impl Fn() -> Blobs, Arc<Mutex<BTreeMap<String, Bytes>>>) {
    use treat::axum::http::{Method, Request, StatusCode};
    use treat::axum::response::IntoResponse as _;

    let has: Arc<Mutex<BTreeMap<String, Bytes>>> = Arc::default();
    let there = has.clone();
    let answer = move |request: Request<treat::axum::body::Body>| {
        let there = there.clone();
        async move {
            let (method, uri) = (request.method().clone(), request.uri().clone());
            let query = uri.query().unwrap_or_default().to_owned();
            let is_of_parts = query.contains("uploadId=");
            let body = treat::axum::body::to_bytes(request.into_body(), usize::MAX);
            let body = body.await.unwrap();
            let mut there = there.lock().unwrap();
            let path = uri.path().to_owned();
            match method {
                Method::POST if is_of_parts => "<CompleteMultipartUploadResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
                     <ETag>e</ETag></CompleteMultipartUploadResult>".into_response(),
                Method::POST => "<InitiateMultipartUploadResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Bucket>b</Bucket><Key>k</Key>\
                                 <UploadId>u</UploadId></InitiateMultipartUploadResult>"
                    .into_response(),
                Method::PUT => {
                    // All fits into one part.
                    assert!(!is_of_parts || query.contains("partNumber=1&"));
                    there.insert(path, body);
                    [("etag", "\"e\"")].into_response()
                }
                Method::GET => match there.get(&path) {
                    Some(bytes) => bytes.clone().into_response(),
                    None => (StatusCode::NOT_FOUND, "<Error/>").into_response(),
                },
                other => panic!("{other} {uri}"),
            }
        }
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let router = treat::axum::Router::new().fallback(answer);
    tokio::spawn(async move { treat::axum::serve(listener, router).await });
    let blobs = move || Blobs::S3 {
        endpoint: endpoint.clone(),
        bucket: "b".into(),
        region: "r".into(),
        access_key: "a".into(),
        secret_key: "s".into(),
    };
    (blobs, has)
}

/// With S3, an object that is gone is told from a store that is.
#[tokio::test]
async fn a_backup_that_is_gone_from_s3_is_called_so() {
    let (s, ..) = two_versions("alice/s3", 4).await;
    s.sleep().await;
    let state = &s.p.h.r.f.state;
    let (blobs, has) = s3_server().await;
    let database = state.data_dir.join("shelter.db");
    Storage::adopt(&database, blobs()).await.unwrap();
    let storage = Storage::open(&database, blobs(), false).await.unwrap();
    let vault = state.secrets.clone();
    let keeper = Backups::new(
        state.db.clone(),
        state.data_dir.clone(),
        Arc::new(storage),
        vault,
    );
    let data = s.row().await.unwrap();
    let disk = s.files().remove(0);
    let copied = keeper.copy(&data, BackupKind::Manual, None, async |to| {
        std::fs::File::create_new(&to)?.set_len(GIB)?;
        write_disk(&to, &read_disk(&disk));
        Ok(to)
    });
    copied.await.unwrap().unwrap();
    keeper.store_all().await.unwrap();
    let row = s.backups().await.pop().unwrap();
    assert!(row.verified_at.is_some(), "{:?}", row.error);
    assert_eq!(read_disk(&keeper.unpack(&row).await.unwrap()), "two");

    has.lock().unwrap().retain(|path, _| path == "/b/store-id");
    let gone = keeper.unpack(&row).await.unwrap_err();
    assert!(gone.is::<app_backups::Broken>(), "{gone:#}");
    has.lock().unwrap().clear();
    let away = keeper.unpack(&row).await.unwrap_err();
    assert!(!away.is::<app_backups::Broken>(), "{away:#}");
}

/// A thread that begins to copy after its work was cut off leaves no file.
#[tokio::test]
async fn a_copy_that_is_cut_off_leaves_no_file() {
    let (s, ..) = two_versions("alice/leaves", 4).await;
    s.sleep().await;
    let project = s.row().await.unwrap().project_id;
    let keeper = s.keeper();
    for turns in 0..300 {
        tokio::select! {
            biased;
            _ = keeper.copy_asleep(&project, BackupKind::Manual) => break,
            () = async {
                for _ in 0..turns {
                    tokio::task::yield_now().await;
                }
            } => {}
        }
    }
    let unfinished = || {
        let files = s.files().into_iter();
        let names = files.filter_map(|path| path.file_name()?.to_str().map(str::to_owned));
        names
            .filter(|name| name.starts_with("tmp-"))
            .collect::<Vec<_>>()
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while !unfinished().is_empty() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(unfinished(), Vec::<String>::new());
}

/// The text on the disk of the only app of `f`, a server that was restored.
async fn restored_text(f: &ProjectFixture) -> String {
    let data = project_app_data::Entity::find().one(&f.state.db);
    let data = data.await.unwrap().unwrap();
    let dir = ProjectFiles::AppData.dir(&f.state.data_dir, &data.project_id);
    read_disk(&dir.join(&data.disk))
}

/// A maintainer found that the data was broken, and took a backup. After that, there is no newer one yet.
#[tokio::test]
async fn a_restored_server_brings_nothing_back_that_someone_replaced() {
    let (s, mut head) = with_data("alice/replaced").await;
    s.change(2, &mut head, "one", "broken").await;
    s.p.apps().back_up().await;
    let good = s.backups().await.remove(0);
    assert_eq!(s.text(&good).await.unwrap(), "one");
    s.restore(good.id.as_str(), true).await.unwrap();
    assert_eq!(s.visit().await.data.as_deref(), Some("one"));
    s.p.apps().back_up().await;
    s.sleep().await;
    let f = &s.p.h.r.f;
    assert_eq!(restored_text(&restored(f).await).await, "one");

    // Once the app stored more, and that was backed up, it gets this.
    s.visit().await.store("three");
    s.age(DAY).await;
    s.p.apps().back_up().await;
    s.sleep().await;
    assert_eq!(restored_text(&restored(f).await).await, "three");
    // If that is damaged, it gets what this was made from, and not the broken one, which is newer.
    let last = s.backups().await.pop().unwrap();
    s.damage(last.asset_id.as_deref().unwrap());
    assert_eq!(restored_text(&restored(f).await).await, "one");
}

#[tokio::test]
async fn a_version_that_someone_rolled_back_to_gets_its_own_data_after_a_restore() {
    let (s, old, ..) = two_versions("alice/rolled", 4).await;
    s.back_to(old.id, RollBackData::Before, true).await.unwrap();
    assert_eq!(s.visit().await.data.as_deref(), Some("one"));
    s.p.apps().back_up().await;
    s.sleep().await;
    let after = restored(&s.p.h.r.f).await;
    let online = "SELECT active_id FROM site_environments WHERE proposal_id IS NULL";
    let online: Option<i64> = scalar(&after.state.db, online, []).await.unwrap();
    assert_eq!(online, Some(old.id));
    assert_eq!(restored_text(&after).await, "one");
}

/// Someone deleted the data for good. The app may have begun anew, but nothing of that is backed up yet.
#[tokio::test]
async fn a_restored_server_brings_no_data_back_that_someone_deleted() {
    let (s, _) = with_data("alice/deleted").await;
    s.p.apps().back_up().await;
    let f = &s.p.h.r.f;
    let what = Delete {
        project: f.path.into(),
    };
    let deleted = delete(&f.state, &f.alice.user, f.path, &what);
    super::hurried(deleted).await.unwrap();
    let rows = async |f: &ProjectFixture| {
        let rows = project_app_data::Entity::find().all(&f.state.db);
        rows.await.unwrap().len()
    };
    let after = restored(f).await;
    assert_eq!(rows(&after).await, 0);
    s.visit().await.store("new");
    s.sleep().await;
    let elsewhere = shelter_testing::temp_dir();
    let (storage, secrets) = (f.state.registry.shared_storage(), f.state.secrets.clone());
    let dir = elsewhere.path().to_owned();
    let backups = Backups::new(f.state.db.clone(), dir, storage, secrets);
    let missing = backups.restore_missing().await.unwrap();
    assert!(matches!(missing.as_slice(), [app] if app.from.is_none()));
    let said = app_backups::describe(&missing[0]).join(". ");
    assert!(
        said.contains("replaced or deleted: 2. Whoever maintains it"),
        "{said}"
    );

    // They go after a week. After a restore, an admin has to look first, as someone may have taken the data back since.
    let db = &after.state.db;
    let expire = "UPDATE project_app_backups SET expires_at = '2026-01-01 00:00:00+00:00'";
    execute(db, expire, []).await;
    let (storage, secrets) = (
        after.state.registry.shared_storage(),
        after.state.secrets.clone(),
    );
    let backups = Backups::new(db.clone(), after.state.data_dir.clone(), storage, secrets);
    backups.drop_expired().await.unwrap();
    assert!(!Entity::find().all(db).await.unwrap().is_empty());
    execute(db, "UPDATE shelter_restored SET held = 0", []).await;
    backups.drop_expired().await.unwrap();
    assert!(Entity::find().all(db).await.unwrap().is_empty());
}

/// Only `shelter.db` was lost. A newer version, which the backup doesn't know, changed the data, and that is still there.
#[tokio::test]
async fn an_older_version_gets_what_a_newer_one_left_only_after_a_backup() {
    use crate::server::app_data::Disks;
    use crate::server::database_backups::DatabaseBackups;
    use crate::server::project::Limits;
    use crate::server::restore::{Restore, RestoreArgs};
    use crate::server::storage::now_millis;

    let (s, mut head) = with_data("alice/disk").await;
    let first = s.p.production().await;
    let state = &s.p.h.r.f.state;
    let old = &state.data_dir;
    let assets = Blobs::Directory(old.join("assets"));
    Storage::adopt(&old.join("shelter.db"), assets)
        .await
        .unwrap();
    let storage = state.registry.shared_storage();
    let backups = DatabaseBackups::new(storage, state.secrets.clone(), 60);
    backups.make().await.unwrap();
    s.change(2, &mut head, "one", "two").await;
    s.sleep().await;

    let dir = shelter_testing::temp_dir();
    let data = dir.path().to_owned();
    std::fs::write(data.join("secrets.key"), format!("{}\n", "07".repeat(32))).unwrap();
    for name in ["assets", "app-data"] {
        std::os::unix::fs::symlink(old.join(name), data.join(name)).unwrap();
    }
    let said = Mutex::new(String::new());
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
        say: &|line| *said.lock().unwrap() += &(line + "\n"),
        steps: None,
    };
    restore.run().await.unwrap();
    let said = said.into_inner().unwrap();
    assert!(
        said.contains("before the app starts: alice/disk."),
        "{said}"
    );
    let store = super::TestStore::open(dir).await;
    let after = store.state(Limits::default()).await;

    // As a visit does before the first version starts.
    let (storage, secrets) = (after.registry.shared_storage(), after.secrets.clone());
    let disks = Disks::new(
        after.db.clone(),
        after.data_dir.clone(),
        storage,
        secrets,
        4096,
    );
    disks.prepare(&first, |_| {}).await.unwrap().unwrap();
    let made = Entity::find().all(&after.db).await.unwrap();
    assert!(matches!(made.as_slice(), [made] if made.kind == BackupKind::Change));
    assert_eq!(read_disk(&s.copies().pop().unwrap()), "two");
}
