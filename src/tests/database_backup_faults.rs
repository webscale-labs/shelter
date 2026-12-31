//! The backups of `shelter.db` while the store, the clock, or an operator does something odd: what a backup names stays
//! as long as the backup, and all else goes.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use shelter_proto::pb;
use shelter_testing::assert_contains;
use tempfile::TempDir;
use treat::assets::sqlx;
use treat::axum::http::Method;

use super::create_stored;
use super::database_backups::{
    DAY, HOUR, MINUTE, SMALL, Server, ask, blobs, killed_at, read_all, servers,
};
use super::fake_s3::FakeS3;
use crate::server::background::Background;
use crate::server::backup_store::{BackupStore, Name};
use crate::server::database_backups::{count, delete_all, overdue, state};
use crate::server::pack_file::PackFile;
use crate::server::secrets::{self, SecretVault};
use crate::server::storage::{Blobs, ProjectId, Storage, next_op, now_millis};
use crate::server::store_id::{self, TakeOver};
use crate::server::{db, store_guard};

const PACKS: &str = "SELECT pack_id FROM shelter_packs WHERE published = 1 AND retired_at IS NULL";

impl Server {
    pub(super) async fn in_a_bucket() -> Self {
        Self::new(Some(FakeS3::start().await)).await
    }

    fn s3(&self) -> &FakeS3 {
        self.s3.as_ref().unwrap()
    }

    /// The backup `name`, unpacked into a directory that goes with the result.
    pub(super) async fn unpacked(&self, name: &str) -> anyhow::Result<TempDir> {
        let id = store_id::load_or_create(self.storage.pool()).await?;
        let store = BackupStore::new(self.storage.files().clone(), self.vault.clone(), id);
        let (store, name) = (store.with_part(4 << 10), Name::parse(name).unwrap());
        let to = shelter_testing::temp_dir();
        let backup = store.index(&name).await?;
        store.unpack(&name, &backup, to.path().to_owned()).await?;
        Ok(to)
    }

    /// Publishes the pack `pack` in `project`, and no other.
    async fn publish_in(&self, project: ProjectId, pack: &str) -> String {
        let file = PackFile::new(&pb::PackIndex::default(), pack.as_bytes());
        let id = self
            .storage
            .put_pack(project, &file, None)
            .await
            .unwrap()
            .id;
        let last = self.storage.latest_op(project).await.unwrap().unwrap();
        let mut op = next_op(&last, "test".into(), "test".into());
        op.packs = vec![id.clone()];
        op.timestamp_millis = self.now();
        assert!(self.storage.publish_op(project, &op).await.unwrap());
        id
    }

    /// What the server does each minute, and every 10 minutes, for files that are not needed any more.
    pub(super) async fn tidy(&self) {
        let referenced = "UPDATE treat_assets AS a SET put_at = 0 WHERE EXISTS (
                              SELECT 1 FROM treat_asset_references r
                              WHERE r.namespace = a.namespace AND r.digest = a.digest)";
        let referenced = sqlx::query(referenced);
        referenced.execute(self.storage.pool()).await.unwrap();
        self.storage.release_expired(self.now()).await.unwrap();
        store_guard::pass(&self.storage, &Background::default(), self.now()).await;
    }

    /// Lets the store be gone while `meanwhile` runs: a disk that isn't mounted, or a bucket that looks empty.
    pub(super) async fn without_store(&self, meanwhile: impl AsyncFnOnce()) {
        let (assets, away) = (self.assets(), self.data.join("away"));
        let mut objects = BTreeMap::new();
        if let Some(s3) = &self.s3 {
            objects = self.all_files();
            s3.clear();
        } else {
            std::fs::rename(&assets, &away).unwrap();
            std::fs::create_dir(&assets).unwrap();
        }
        meanwhile().await;
        if let Some(s3) = &self.s3 {
            s3.clear();
            for (name, bytes) in objects {
                s3.put(&name, bytes);
            }
        } else {
            std::fs::remove_dir_all(&assets).unwrap();
            std::fs::rename(&away, &assets).unwrap();
        }
    }

    /// What admins see at the time `later` from now.
    async fn overdue_in(&self, later: i64) -> Option<String> {
        let state = state(&self.storage).await.unwrap();
        overdue(&self.rows().await, &state, self.now() + later)
    }
}

/// A disk that isn't mounted, or a bucket that looks empty, has lost nothing.
#[tokio::test]
async fn a_store_that_is_not_there_for_a_while_loses_no_backup() {
    for server in servers().await {
        let old = server.publish(&["one"]).await;
        let backups = server.start();
        for _ in 0..6 {
            backups.pass().await;
            server.wait(DAY);
        }
        backups.pass().await;
        server.publish(&["two"]).await;
        let (rows, files) = (server.rows().await, server.files());
        assert!(rows.len() >= 6, "{rows:?}");
        server.wait(HOUR);
        server
            .without_store(async || {
                backups.pass().await;
                server.start_with(0, server.vault.clone()).pass().await;
                backups.test_newest().await.unwrap_err();
                server.wait(20 * MINUTE);
                server.tidy().await;
                let error = delete_all(&server.storage).await.unwrap_err();
                assert_contains(&error.to_string(), "is not the store of this database");
            })
            .await;
        assert_eq!(server.rows().await, rows);
        assert_eq!(server.files(), files);

        server.wait(HOUR);
        backups.pass().await;
        server.tidy().await;
        let numbers = server.numbers().await;
        assert!(rows.iter().all(|row| numbers.contains(&row.number)));
        assert!(server.has(&old[0]));
    }
}

/// The server ended after it wrote the index, and before the row said so. The store fails right after the next start, so
/// that the clean-up runs before the next try.
#[tokio::test]
async fn a_backup_that_only_lacks_its_row_keeps_its_packs() {
    let server = Server::in_a_bucket().await;
    let old = server.publish(&["one"]).await;
    killed_at(server.start(), "indexed").await;
    server.publish(&["two"]).await;
    let backups = server.start();
    server
        .s3()
        .refuse(|method, name| *method == Method::GET && name.starts_with("database/index/"));
    backups.pass().await;
    server.wait(20 * MINUTE);
    server.tidy().await;
    server.s3().accept();
    backups.pass().await;
    server.wait(20 * MINUTE);
    server.tidy().await;
    assert_eq!(server.numbers().await, [1, 2]);
    let first = server.unpacked(&server.rows().await[0].name).await.unwrap();
    let named: String = ask(&first.path().join("shelter.db"), PACKS).await;
    assert_eq!(named, old[0]);
    assert!(server.has(&old[0]));
}

/// A list of a store can lack something that is there.
#[tokio::test]
async fn a_list_alone_takes_no_backup_away() {
    for hidden in ["database/", "database/index/"] {
        for step in ["indexed", "all of it"] {
            let server = Server::in_a_bucket().await;
            match step {
                "indexed" => killed_at(server.start(), step).await,
                _ => server.start().pass().await,
            }
            let (rows, files) = (server.rows().await, server.files());
            server.wait(HOUR);
            server.s3().hide(Some(hidden));
            let backups = server.start();
            backups.pass().await;
            assert!(server.rows().await == rows && server.files() == files);
            server.s3().hide(None);
            server.wait(6 * MINUTE);
            backups.pass().await;
            assert_eq!(server.numbers().await, [1, 2]);
        }
    }
}

/// `shelter-server backups delete` with `--data`, but without the options of the bucket.
#[tokio::test]
async fn a_command_with_another_store_deletes_nothing() {
    let server = Server::in_a_bucket().await;
    server.start().pass().await;
    let (rows, files) = (server.rows().await, server.files());
    let local = Blobs::Directory(server.assets());
    let command = Storage::open(&server.data.join("shelter.db"), local, false).await;
    let command = command.unwrap();
    for refused in [count(&command).await, delete_all(&command).await] {
        let why = refused.unwrap_err().to_string();
        assert_contains(&why, "is not the store of this database");
        assert_contains(&why, "the --s3 options");
    }
    assert!(server.rows().await == rows && server.files() == files);
}

/// `backups delete`, but the store fails in the middle, or someone ends the command.
#[tokio::test]
async fn a_deletion_that_is_cut_off_goes_on_later() {
    for minutes in [60, 0] {
        let server = Server::in_a_bucket().await;
        let secret = server.publish(&["secret"]).await;
        let backups = server.start();
        for _ in 0..3 {
            backups.pass().await;
            server.wait(HOUR);
        }
        server.publish(&["clean"]).await;
        let first = server.rows().await[0].name.clone();
        server
            .s3()
            .refuse(move |method, name| *method == Method::DELETE && !name.ends_with(&first));
        delete_all(&server.storage).await.unwrap_err();
        // What is left still needs its packs.
        server.wait(20 * MINUTE);
        server.tidy().await;
        assert!(server.has(&secret[0]));
        assert!(server.rows().await.iter().all(|row| row.bytes.is_none()));

        server.s3().accept();
        server
            .start_with(minutes, server.vault.clone())
            .pass()
            .await;
        let expected = if minutes == 0 { vec![] } else { vec![4] };
        assert_eq!(server.numbers().await, expected);
        server.check_nothing_is_left("a deletion").await;
        server.tidy().await;
        assert!(!server.has(&secret[0]));
    }
}

/// The server is killed after it wrote the index of a backup that someone deleted in the meantime.
#[tokio::test]
async fn a_deleted_backup_does_not_come_back() {
    for server in servers().await {
        let secret = server.publish(&["secret"]).await;
        let backups = server.start();
        let storage = server.storage.clone();
        *backups.steps.lock() = Some(Arc::new(move |step| {
            let storage = storage.clone();
            Box::pin(async move {
                match step {
                    "copied" => drop(delete_all(&storage).await.unwrap()),
                    "indexed" => std::future::pending().await,
                    _ => {}
                }
            })
        }));
        let killed = tokio::time::timeout(Duration::from_secs(2), backups.pass());
        killed.await.unwrap_err();
        let has_index = |file: &String| file.starts_with("database/index/");
        assert!(server.files().keys().any(has_index));
        server.publish(&["clean"]).await;
        server.start().pass().await;
        assert_eq!(server.numbers().await, [2]);
        server.check_nothing_is_left("a deletion").await;
        server.wait(20 * MINUTE);
        server.tidy().await;
        assert!(!server.has(&secret[0]));
    }
}

/// `reset-secrets` beside an older `shelter.db`, which doesn't know the newest backups.
#[tokio::test]
async fn a_reset_says_how_many_backups_go() {
    for server in servers().await {
        let db = db::connect_sqlite(server.storage.pool().clone());
        let key = server.data.join("secrets.key");
        SecretVault::open(&server.data, &db).await.unwrap();
        let backups = server.start();
        backups.pass().await;
        server.wait(HOUR);
        backups.pass().await;
        let old = "DELETE FROM shelter_database_backups; DELETE FROM shelter_backup_state";
        sqlx::raw_sql(old)
            .execute(server.storage.pool())
            .await
            .unwrap();
        std::fs::remove_file(&key).unwrap();
        for apply in [false, true] {
            assert!(!server.files().is_empty());
            let lost = secrets::reset(&server.storage, &db, &server.data, apply).await;
            assert_eq!(lost.unwrap().database_backups, 2);
        }
        assert!(server.files().is_empty());
    }
}

/// With `--database-backup-minutes=0`, all go after 7 days, and with them what was pruned: also what the last server was
/// making when it ended, and what the store refused to delete.
#[tokio::test]
async fn without_new_backups_nothing_stays() {
    for is_refused in [false, true] {
        for server in servers().await {
            let secret = server.publish(&["secret"]).await;
            server.start().pass().await;
            server.wait(HOUR);
            if !is_refused {
                killed_at(server.start(), "sent").await;
            }
            server.publish(&["clean"]).await;
            let none = server.start_with(0, server.vault.clone());
            server.wait(8 * DAY);
            if let Some(s3) = server.s3.as_ref().filter(|_| is_refused) {
                s3.refuse(|method, _| *method == Method::DELETE);
                none.pass().await;
                s3.accept();
                assert!(!server.files().is_empty());
                server.wait(6 * MINUTE);
            }
            none.pass().await;
            server.tidy().await;
            assert!(server.rows().await.is_empty() && server.files().is_empty());
            assert!(!server.has(&secret[0]));
        }
    }
}

/// The store takes backups, but doesn't give them back, or there is no room to unpack one.
#[tokio::test]
async fn old_backups_go_also_while_no_test_can_run() {
    let server = Server::in_a_bucket().await;
    server
        .s3()
        .refuse(|method, name| *method == Method::GET && name.starts_with("database/parts/"));
    let backups = server.start();
    for _ in 0..2 * 24 {
        backups.pass().await;
        server.wait(HOUR);
    }
    assert_eq!(server.numbers().await, [45, 46, 47, 48]);
    let why = server.overdue_in(0).await.unwrap();
    assert_contains(&why, "No backup passed a test since");
}

/// Something is wrong with the database from the first day on.
#[tokio::test]
async fn admins_hear_that_no_backup_ever_passed_a_test() {
    let server = Server::new(None).await;
    // The server works, but the check of each copy finds something.
    let odd = "CREATE TABLE odd (n INTEGER);
               INSERT INTO odd VALUES (NULL);
               PRAGMA writable_schema = ON;
               UPDATE sqlite_schema SET sql = 'CREATE TABLE odd (n INTEGER NOT NULL)' WHERE name = 'odd';
               PRAGMA writable_schema = RESET;";
    let mut connection = server.storage.pool().acquire().await.unwrap();
    sqlx::raw_sql(odd).execute(&mut *connection).await.unwrap();
    drop(connection);
    let backups = server.start();
    for hour in 0..3 * 24 {
        backups.pass().await;
        assert_eq!(server.overdue_in(0).await.is_some(), hour >= 48, "{hour}");
        server.wait(HOUR);
    }
    assert!(server.numbers().await.len() <= 4);
}

/// As after a pause of the virtual machine that the server runs in.
#[tokio::test]
async fn a_clock_that_jumps_forward_stops_no_backups() {
    let server = Arc::new(Server::new(None).await);
    let backups = server.start();
    let jumping = server.clone();
    let once = AtomicBool::new(true);
    *backups.steps.lock() = Some(Arc::new(move |step| {
        if step == "copied" && once.swap(false, Ordering::SeqCst) {
            jumping.wait(30 * DAY);
        }
        Box::pin(async {})
    }));
    backups.pass().await;
    server.wait(DAY);
    backups.pass().await;
    assert_eq!(server.numbers().await, [1, 2]);
}

/// The clock is ahead by a year for some minutes.
#[tokio::test]
async fn a_backup_from_the_future_goes_like_the_others() {
    let server = Server::new(None).await;
    let backups = server.start();
    server.publish(&["one"]).await;
    backups.pass().await;
    server.wait(365 * DAY);
    backups.pass().await;
    server.wait(-365 * DAY + MINUTE);
    // If nothing works from now on, admins hear that.
    server.break_store(true);
    backups.pass().await;
    assert_eq!(server.overdue_in(0).await, None);
    let why = server.overdue_in(4 * HOUR).await.unwrap();
    assert_contains(&why, "There is no new backup since");
    server.break_store(false);

    server.wait(6 * MINUTE);
    let secret = server.publish(&["secret"]).await;
    backups.pass().await;
    server.publish(&["clean"]).await;
    for _ in 0..8 * 24 {
        server.wait(HOUR);
        backups.pass().await;
    }
    server.wait(20 * MINUTE);
    server.tidy().await;
    let numbers = server.numbers().await;
    assert!(!numbers.contains(&2) && numbers.len() <= 11, "{numbers:?}");
    assert!(!server.has(&secret[0]));
    assert_eq!(server.overdue_in(0).await, None);
}

/// The clock is a year ahead for one look. That makes no backup old.
#[tokio::test]
async fn a_clock_that_is_ahead_costs_no_older_backup() {
    let server = Server::new(None).await;
    let backups = server.start();
    for _ in 0..6 * 24 + 3 {
        backups.pass().await;
        server.wait(HOUR);
    }
    let before = server.numbers().await;
    server.wait(365 * DAY);
    backups.pass().await;
    server.wait(-365 * DAY + MINUTE);
    backups.pass().await;
    let after = server.numbers().await;
    // Two of the newest four are others now.
    let gone = before.iter().filter(|number| !after.contains(number));
    assert!(gone.count() <= 2, "{before:?}, {after:?}");
}

/// The clock is two days ahead when the test of the day is due. The next one is a day later.
#[tokio::test]
async fn a_test_from_the_future_is_no_alarm() {
    let server = Server::new(None).await;
    let backups = server.start();
    let hours = async |count: i64| {
        for hour in 0..count {
            backups.pass().await;
            assert_eq!(server.overdue_in(0).await, None, "{hour} of {count}");
            server.wait(HOUR);
        }
    };
    hours(5 * 24 + 3).await;
    server.wait(2 * DAY);
    backups.pass().await;
    server.wait(-2 * DAY + MINUTE);
    hours(30).await;
}

/// The clock is a year behind for a day. What it makes then is no reason to delete the others.
#[tokio::test]
async fn a_clock_that_goes_back_costs_no_older_backup() {
    let server = Server::new(None).await;
    let backups = server.start();
    let days = async |count: i64| {
        for _ in 0..count * 24 {
            backups.pass().await;
            server.wait(HOUR);
        }
    };
    let tested = async || {
        let rows = server.rows().await.into_iter();
        let tested = rows.filter(|row| row.tested_at.is_some());
        tested.map(|row| row.number).collect::<Vec<i64>>()
    };
    days(6).await;
    let before = tested().await;
    assert_eq!(before.len(), 6);
    server.wait(-365 * DAY);
    days(1).await;
    server.wait(365 * DAY);
    backups.pass().await;
    let after = tested().await;
    // The oldest one was as old as one gets.
    assert!(
        before[1..].iter().all(|number| after.contains(number)),
        "{before:?}, {after:?}"
    );
}

/// The newest backup has the order to delete the project. Its wiki goes with it.
#[tokio::test]
async fn the_wiki_of_a_deleted_project_breaks_no_backup() {
    for server in servers().await {
        let wiki = create_stored(&server.storage, "alice/tools+wiki", [9; 16]).await;
        let other = create_stored(&server.storage, "alice/tools-2", [10; 16]).await;
        server.publish(&["one"]).await;
        let pages = server.publish_in(wiki, "pages").await;
        let other = server.publish_in(other, "other").await;
        let due = server.now() + 7 * DAY;
        let order = server.storage.schedule_deletion(server.project, due, None);
        order.await.unwrap();
        let backups = server.start();
        server.wait(7 * DAY - MINUTE);
        backups.make().await.unwrap();
        server.wait(2 * MINUTE);
        let deleted = server.storage.delete_due(server.project, server.now());
        assert_eq!(deleted.await.unwrap().len(), 2);
        server.clean_up(0).await;
        assert!(!server.has(&pages));
        backups.test_newest().await.unwrap();
        // A project that only begins the same doesn't go.
        server.lose(&other);
        assert!(backups.test_newest().await.is_ok());
        let rows = server.rows().await;
        assert_contains(rows[0].error.as_ref().unwrap(), "alice/tools-2");
    }
}

/// Keys that a tool puts elsewhere, or a directory that moved to a larger disk. The server follows such links, too.
#[tokio::test]
async fn files_behind_links_are_in_the_backup() {
    let server = Server::new(None).await;
    let elsewhere = shelter_testing::temp_dir();
    for name in ["commit-signing.key", "effect-state"] {
        let (there, here) = (elsewhere.path().join(name), server.data.join(name));
        std::fs::rename(&here, &there).unwrap();
        std::os::unix::fs::symlink(&there, &here).unwrap();
    }
    let backups = server.start();
    backups.make().await.unwrap();
    let to = shelter_testing::temp_dir();
    backups.unpack_newest(to.path().to_owned()).await.unwrap();
    let mut found = BTreeMap::new();
    read_all(to.path(), to.path(), &mut found);
    for (name, text) in SMALL {
        assert_eq!(found[name], text, "{name}");
    }

    // Without what is behind them, there is no backup, as nobody would notice what it lacks.
    let (state, away) = (
        elsewhere.path().join("effect-state"),
        elsewhere.path().join("away"),
    );
    std::fs::rename(&state, &away).unwrap();
    let error = backups.make().await.unwrap_err();
    assert_contains(&format!("{error:#}"), "effect-state");
    // Nor if one leads to itself.
    std::os::unix::fs::symlink(&server.data, &state).unwrap();
    let error = backups.make().await.unwrap_err();
    assert_contains(&format!("{error:#}"), "leads to itself");
}

/// An operator puts an older copy of `shelter.db` back.
#[tokio::test]
async fn an_older_database_deletes_nothing_newer() {
    for server in servers().await {
        let backups = server.start();
        backups.check_is_newest().await.unwrap();
        server.publish(&["one"]).await;
        backups.pass().await;
        let kept = server.data.join("by-hand.db");
        let copy = sqlx::query("VACUUM INTO ?").bind(kept.to_str().unwrap().to_owned());
        copy.execute(server.storage.pool()).await.unwrap();
        // The newest one is always known.
        backups.check_is_newest().await.unwrap();
        let mut packs = Vec::new();
        for number in 0..30 {
            server.wait(HOUR);
            packs.extend(server.publish(&["one", &format!("pack {number}")]).await);
            backups.pass().await;
        }
        let (numbers, files) = (server.numbers().await, server.files());
        drop(backups);
        let server = server
            .restart(|data| {
                for name in ["shelter.db-wal", "shelter.db-shm"] {
                    let _ = std::fs::remove_file(data.join(name));
                }
                std::fs::rename(&kept, data.join("shelter.db")).unwrap();
            })
            .await;
        server.age();
        let refused = server
            .start()
            .check_is_newest()
            .await
            .unwrap_err()
            .to_string();
        assert_contains(&refused, "older than its backup 31 of");
        assert_contains(&refused, "shelter-server restore");
        assert_contains(&refused, "shelter-server adopt-store");
        assert_eq!(server.files(), files);

        // An admin says that it is the right one.
        let store = blobs(&server.data, server.s3.as_ref());
        Storage::adopt(&server.data.join("shelter.db"), store)
            .await
            .unwrap();
        let server = server.restart(|_| ()).await;
        let taken = TakeOver::read(server.storage.pool()).await.unwrap();
        assert!(taken.last_number == 31 && now_millis() - taken.at < MINUTE);
        // The clock of the test is ahead.
        let now = sqlx::query("UPDATE shelter_store_owner SET taken_at = ?").bind(server.now());
        now.execute(server.storage.pool()).await.unwrap();
        let backups = server.start();
        backups.check_is_newest().await.unwrap();
        for _ in 0..23 {
            backups.pass().await;
            server.age();
            server.tidy().await;
            server.wait(HOUR);
        }
        let now = server.files();
        assert!(files.iter().all(|(name, bytes)| now[name] == bytes));
        assert!(packs.iter().rev().take(2).all(|pack| server.has(pack)));
        let after = server.numbers().await;
        assert!(after.starts_with(&numbers), "{numbers:?}, {after:?}");
        assert_eq!(after[numbers.len()], 32);

        // After a day, it is like any other.
        for _ in 0..3 {
            backups.pass().await;
            server.age();
            server.tidy().await;
            server.wait(HOUR);
        }
        assert!(!server.has(packs.last().unwrap()));
        assert!(server.numbers().await.len() <= 11);
    }
}

/// Whoever can write to the store, but has no key, can put any name there.
#[tokio::test]
async fn a_number_that_someone_made_up_does_not_count() {
    for server in servers().await {
        let id = store_id::load_or_create(server.storage.pool())
            .await
            .unwrap();
        let index = serde_json::json!({ "version": 1, "store": id, "key": "00", "sealed": "00" });
        let forged = format!("database/index/{}-0123456789abcdef", i64::MAX);
        let part = format!("database/parts/{}-0123456789abcdef/00000", i64::MAX - 1);
        server.put(&forged, Some(&index.to_string().into()));
        server.put(&part, Some(&Bytes::from_static(b"part")));
        let backups = server.start();
        backups.check_is_newest().await.unwrap();
        for _ in 0..3 {
            backups.pass().await;
            server.wait(HOUR);
        }
        assert_eq!(server.numbers().await, [1, 2, 3]);
        drop(backups);
        let store = blobs(&server.data, server.s3.as_ref());
        Storage::adopt(&server.data.join("shelter.db"), store)
            .await
            .unwrap();
        let server = server.restart(|_| ()).await;
        server.start().pass().await;
        assert_eq!(server.numbers().await, [1, 2, 3, 4]);
        // `backups delete` takes it away, too, and no later one.
        delete_all(&server.storage).await.unwrap();
        assert!(server.files().is_empty() && server.rows().await.is_empty());
        server.start().pass().await;
        assert_eq!(server.numbers().await, [5]);
    }
}

/// The server ends while it writes a part or an index.
#[tokio::test]
async fn half_a_file_goes_before_the_next_backup() {
    let server = Server::new(None).await;
    server.start().pass().await;
    for (dir, file) in [
        ("parts/0000000002-0123456789abcdef", ".new-part"),
        ("index", ".new-index"),
    ] {
        let dir = server.assets().join("database").join(dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(file), "half").unwrap();
    }
    server.wait(HOUR);
    server.start().pass().await;
    server.check_nothing_is_left("half a file").await;
    let parts = std::fs::read_dir(server.assets().join("database/parts"));
    assert_eq!(parts.unwrap().count(), 2);
}

/// Each backup and each test asks for the store ID.
#[tokio::test]
async fn the_store_id_waits_for_no_writer() {
    let server = Server::new(None).await;
    let writer = server.storage.write_tx().await.unwrap();
    let id = store_id::load_or_create(server.storage.pool());
    let id = tokio::time::timeout(Duration::from_secs(2), id).await;
    assert!(id.expect("it waits for the writer").is_ok());
    drop(writer);
}
