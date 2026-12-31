//! The backups of `shelter.db` ([`database_backups`]), with a directory and with a bucket as the store.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use bytes::Bytes;
use sha2::Digest as _;
use shelter_proto::pb;
use tempfile::TempDir;
use tokio::sync::Notify;
use treat::assets::sqlx;
use treat::assets::sqlx::sqlite::SqliteConnectOptions;

use super::fake_s3::FakeS3;
use super::{TestStore, temp_project};
use crate::server::app_backups::Broken;
use crate::server::background::Background;
use crate::server::database_backups::{self, DatabaseBackups, Row, delete_all, overdue, state};
use crate::server::db;
use crate::server::error::ApiResult;
use crate::server::pack_file::PackFile;
use crate::server::secrets::{self, Lost, SecretVault};
use crate::server::storage::{
    Blobs, ProjectId, SUPERSEDED_GRACE, Storage, UPLOAD_GRACE, next_op, now_millis,
};
use crate::server::typeid;

pub(super) const MINUTE: i64 = 60 * 1000;
pub(super) const HOUR: i64 = 60 * MINUTE;
pub(super) const DAY: i64 = 24 * HOUR;

/// The files that a backup has besides the database.
pub(super) const SMALL: [(&str, &str); 4] = [
    ("auth.key", "the key of the sessions"),
    ("commit-signing.key", "the key of the commits"),
    ("nix-cache-keys/a-project/key", "the key of a binary cache"),
    ("effect-state/a-project/state", "what an effect knows"),
];

/// A server with one project. Its store is a directory, or the bucket `s3`.
pub(super) struct Server {
    pub(super) _dir: TempDir,
    pub(super) data: PathBuf,
    pub(super) s3: Option<FakeS3>,
    pub(super) storage: Arc<Storage>,
    pub(super) vault: Arc<SecretVault>,
    /// How much later it is than it is, in milliseconds.
    pub(super) later: Arc<AtomicI64>,
    pub(super) project: ProjectId,
}

pub(super) async fn servers() -> [Server; 2] {
    [
        Server::new(None).await,
        Server::new(Some(FakeS3::start().await)).await,
    ]
}

impl Server {
    pub(super) async fn new(s3: Option<FakeS3>) -> Self {
        let dir = shelter_testing::temp_dir();
        let data = dir.path().to_path_buf();
        let database = data.join("shelter.db");
        std::fs::write(&database, TestStore::shared_database().await).unwrap();
        let blobs = blobs(&data, s3.as_ref());
        let storage = Arc::new(Storage::open(&database, blobs, true).await.unwrap());
        let key = format!("{}\n", "07".repeat(32));
        for (name, text) in SMALL.into_iter().chain([("secrets.key", &*key)]) {
            let path = data.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        Self {
            project: temp_project(&storage, "alice/tools").await,
            _dir: dir,
            data,
            s3,
            storage,
            vault: Arc::new(SecretVault::from_seed([7; 32])),
            later: Arc::default(),
        }
    }

    /// The backups of a server that starts now, one each hour.
    pub(super) fn start(&self) -> DatabaseBackups {
        self.start_with(60, self.vault.clone())
    }

    /// Ends the server, and starts it again after `meanwhile`, which gets the data directory.
    pub(super) async fn restart(self, meanwhile: impl FnOnce(&Path)) -> Self {
        close(self.storage).await;
        meanwhile(&self.data);
        let blobs = blobs(&self.data, self.s3.as_ref());
        let storage = Storage::open(&self.data.join("shelter.db"), blobs, true).await;
        Self {
            storage: Arc::new(storage.unwrap()),
            ..self
        }
    }

    pub(super) fn start_with(&self, minutes: u32, vault: Arc<SecretVault>) -> DatabaseBackups {
        let mut backups = DatabaseBackups::new(self.storage.clone(), vault, minutes);
        let later = self.later.clone();
        backups.clock = Arc::new(move || now_millis() + later.load(Ordering::Relaxed));
        backups.part = 4 << 10;
        backups
    }

    pub(super) fn now(&self) -> i64 {
        now_millis() + self.later.load(Ordering::Relaxed)
    }

    pub(super) fn wait(&self, time: i64) {
        self.later.fetch_add(time, Ordering::Relaxed);
    }

    pub(super) async fn rows(&self) -> Vec<Row> {
        database_backups::rows(&self.storage).await.unwrap()
    }

    pub(super) async fn numbers(&self) -> Vec<i64> {
        self.rows().await.iter().map(|row| row.number).collect()
    }

    pub(super) fn assets(&self) -> PathBuf {
        self.data.join("assets")
    }

    /// The files of backups in the store.
    pub(super) fn files(&self) -> BTreeMap<String, Bytes> {
        let mut found = self.all_files();
        found.retain(|name, _| name.starts_with("database/"));
        found
    }

    /// All files in the store.
    pub(super) fn all_files(&self) -> BTreeMap<String, Bytes> {
        let mut found = BTreeMap::new();
        if let Some(s3) = &self.s3 {
            let names = s3.names().into_iter();
            found.extend(names.map(|name| (name.clone(), s3.get(&name))));
        } else {
            read_all(&self.assets(), &self.assets(), &mut found);
        }
        found
    }

    /// Deletes the file in the store whose bytes have the SHA-256 `id`.
    pub(super) fn lose(&self, id: &str) {
        let files = self.all_files();
        let mut files = files.iter();
        let file = files.find(|(_, bytes)| hex::encode(sha2::Sha256::digest(bytes)) == id);
        self.put(file.expect("the store has the file").0, None);
    }

    /// Writes the file `name` of the store, or deletes it.
    pub(super) fn put(&self, name: &str, bytes: Option<&Bytes>) {
        let path = self.assets().join(name);
        match (&self.s3, bytes) {
            (Some(s3), Some(bytes)) => s3.put(name, bytes.clone()),
            (Some(s3), None) => s3.remove(name),
            (None, Some(bytes)) => {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, bytes).unwrap();
            }
            (None, None) => std::fs::remove_file(path).unwrap(),
        }
    }

    /// The store fails from now on, or works again.
    pub(super) fn break_store(&self, is_broken: bool) {
        if let Some(s3) = &self.s3 {
            match is_broken {
                true => s3.refuse(|_, _| true),
                false => s3.accept(),
            }
            return;
        }
        let (there, away) = (self.assets().join("database"), self.assets().join("away"));
        if is_broken {
            std::fs::rename(&there, away).unwrap();
            std::fs::write(there, "no directory").unwrap();
        } else {
            std::fs::remove_file(&there).unwrap();
            std::fs::rename(away, there).unwrap();
        }
    }

    pub(super) async fn upload(&self, pack: &str) -> String {
        let file = PackFile::new(&pb::PackIndex::default(), pack.as_bytes());
        let stored = self.storage.put_pack(self.project, &file, None).await;
        stored.unwrap().id
    }

    /// Publishes an operation that lists the packs `ids` and no other.
    async fn list(&self, ids: &[String]) -> ApiResult<bool> {
        let last = self.storage.latest_op(self.project).await.unwrap().unwrap();
        let mut op = next_op(&last, "test".into(), "test".into());
        op.packs = ids.to_vec();
        op.timestamp_millis = self.now();
        self.storage.publish_op(self.project, &op).await
    }

    /// Publishes these packs, and no other any more.
    pub(super) async fn publish(&self, packs: &[&str]) -> Vec<String> {
        let mut ids = Vec::new();
        for pack in packs {
            ids.push(self.upload(pack).await);
        }
        assert!(self.list(&ids).await.unwrap());
        ids
    }

    /// Lets go what nobody needs, `later` milliseconds later.
    pub(super) async fn let_go(&self, later: i64) {
        self.storage
            .release_expired(self.now() + later)
            .await
            .unwrap();
        let old = sqlx::query("UPDATE treat_assets SET put_at = 0");
        old.execute(self.storage.pool()).await.unwrap();
    }

    /// Does the same, and deletes its bytes.
    pub(super) async fn clean_up(&self, later: i64) {
        self.let_go(later).await;
        let background = Background::default();
        self.storage.clean_up(&background).await.unwrap();
    }

    /// Lets all files in the store be a day older.
    pub(super) fn age(&self) {
        if let Some(s3) = &self.s3 {
            return s3.age();
        }
        for name in self.all_files().keys() {
            let day = std::time::SystemTime::now() - std::time::Duration::from_secs(24 * 60 * 60);
            filetime::set_file_mtime(self.assets().join(name), day.into()).unwrap();
        }
    }

    /// Whether the store has the bytes of the pack `id`.
    pub(super) fn has(&self, id: &str) -> bool {
        let files = self.all_files();
        let mut all = files.values();
        all.any(|bytes| hex::encode(sha2::Sha256::digest(bytes)) == id)
    }

    /// Each backup is whole and has a row, and nothing else is left of any.
    pub(super) async fn check_nothing_is_left(&self, what: &str) {
        let part = |file: &String| file.split('/').nth(2).unwrap().to_owned();
        let of = |dir: &str| -> BTreeSet<String> {
            let files = self.files();
            files
                .keys()
                .filter(|file| file.starts_with(dir))
                .map(part)
                .collect()
        };
        let rows: BTreeSet<String> = self.rows().await.into_iter().map(|row| row.name).collect();
        assert_eq!(of("database/index/"), rows, "{what}");
        assert_eq!(of("database/parts/"), rows, "{what}");
        for entry in std::fs::read_dir(&self.data).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            assert!(!name.starts_with('.'), "{what}: {name}");
        }
    }
}

/// Closes the storage of a server, which nothing else may use any more.
pub(super) async fn close(storage: Arc<Storage>) {
    assert_eq!(Arc::strong_count(&storage), 1);
    storage.assets().close().await;
    storage.pool().close().await;
}

pub(super) fn blobs(data: &Path, s3: Option<&FakeS3>) -> Blobs {
    match s3 {
        Some(s3) => s3.blobs(),
        None => Blobs::Directory(data.join("assets")),
    }
}

pub(super) fn read_all(root: &Path, dir: &Path, found: &mut BTreeMap<String, Bytes>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            read_all(root, &path, found);
        } else if let Ok(bytes) = std::fs::read(&path) {
            // What a test cut off can still delete something.
            let name = path.strip_prefix(root).unwrap().to_str().unwrap();
            found.insert(name.to_owned(), bytes.into());
        }
    }
}

/// The first value that `sql` gives in the database `file`.
pub(super) async fn ask<T>(file: &Path, sql: &'static str) -> T
where
    T: for<'r> sqlx::Decode<'r, sqlx::Sqlite> + sqlx::Type<sqlx::Sqlite> + Send + Unpin,
{
    let options = SqliteConnectOptions::new().filename(file).immutable(true);
    let pool = sqlx::SqlitePool::connect_with(options).await.unwrap();
    let found = sqlx::query_scalar(sql).fetch_one(&pool).await.unwrap();
    pool.close().await;
    found
}

#[tokio::test]
async fn a_backup_has_all_that_nobody_can_make_again() {
    for server in servers().await {
        // What a server left that was killed.
        std::fs::create_dir_all(server.data.join(".database-copy-old")).unwrap();
        let backups = server.start();
        backups.pass().await;
        let rows = server.rows().await;
        assert_eq!(rows.len(), 1);
        assert!(rows[0].number == 1 && rows[0].bytes.is_some());
        // It was read back and could be restored.
        assert!(rows[0].tested_at.is_some(), "{rows:?}");
        server.check_nothing_is_left("the first").await;

        let to = shelter_testing::temp_dir();
        backups.unpack_newest(to.path().to_owned()).await.unwrap();
        let mut found = BTreeMap::new();
        read_all(to.path(), to.path(), &mut found);
        let names: Vec<&str> = found.keys().map(String::as_str).collect();
        let mut expected: Vec<&str> = SMALL.iter().map(|(name, _)| *name).collect();
        expected.push("shelter.db");
        expected.sort_unstable();
        // The key of all is not among them.
        assert_eq!(names, expected);
        assert!(SMALL.iter().all(|(name, text)| found[*name] == *text));
        let path = "SELECT path FROM shelter_projects";
        let path: String = ask(&to.path().join("shelter.db"), path).await;
        assert_eq!(path, "alice/tools");

        // Who has only the store can read nothing of it.
        let files = server.files();
        assert!(files.len() > 3, "{:?}", files.keys());
        for (name, bytes) in &files {
            for (_, text) in SMALL
                .into_iter()
                .chain([("", "alice/tools"), ("", "SQLite format")])
            {
                let text = text.as_bytes();
                assert!(
                    !bytes.windows(text.len()).any(|part| part == text),
                    "{name}"
                );
            }
        }
    }
}

#[tokio::test]
async fn a_backup_that_someone_changed_is_refused() {
    for server in servers().await {
        let backups = server.start();
        backups.make().await.unwrap();
        backups.make().await.unwrap();
        let rows = server.rows().await;
        let [old, new] = [&rows[0].name, &rows[1].name];
        let files = server.files();
        let part = |name: &str, number: usize| format!("database/parts/{name}/{number:05}");
        let index = |name: &str| format!("database/index/{name}");
        let parts = files.keys().filter(|file| file.contains(new)).count() - 1;
        assert!(parts > 2, "{parts}");
        let get = |file: String| files[&file].clone();
        let flipped = |file: String, at: usize| {
            let mut bytes = files[&file].to_vec();
            bytes[at] ^= 1;
            Bytes::from(bytes)
        };
        let last = part(new, parts - 1);
        let changes: Vec<(&str, Vec<(String, Option<Bytes>)>)> = vec![
            (
                "a bit",
                vec![(part(new, 1), Some(flipped(part(new, 1), 99)))],
            ),
            (
                "cut",
                vec![(
                    last.clone(),
                    Some(files[&last].slice(..files[&last].len() / 2)),
                )],
            ),
            ("the last part is gone", vec![(last, None)]),
            (
                "swapped",
                vec![
                    (part(new, 0), Some(get(part(new, 1)))),
                    (part(new, 1), Some(get(part(new, 0)))),
                ],
            ),
            (
                "a part of another",
                vec![(part(new, 1), Some(get(part(old, 1))))],
            ),
            (
                "too long",
                vec![(part(new, 1), Some(vec![1; 5 << 10].into()))],
            ),
            (
                "a bit of the index",
                vec![(
                    index(new),
                    Some(flipped(index(new), files[&index(new)].len() - 9)),
                )],
            ),
            ("no index", vec![(index(new), None)]),
            (
                "the index of another",
                vec![(index(new), Some(get(index(old))))],
            ),
            (
                "all of an older one",
                (0..parts)
                    .map(|number| (part(new, number), files.get(&part(old, number)).cloned()))
                    .chain([(index(new), Some(get(index(old))))])
                    .collect(),
            ),
        ];
        backups.test_newest().await.unwrap();
        for (what, change) in changes {
            for (file, bytes) in &change {
                server.put(file, bytes.as_ref());
            }
            let error = backups.test_newest().await.expect_err(what);
            assert!(error.is::<Broken>(), "{what}: {error:#}");
            for (file, _) in &change {
                server.put(file, Some(&files[file]));
            }
        }
        backups.test_newest().await.unwrap();

        // Another key says which one is needed.
        let other = server.start_with(60, Arc::new(SecretVault::from_seed([8; 32])));
        let error = format!("{:#}", other.test_newest().await.unwrap_err());
        let needed = hex::encode(sha2::Sha256::digest(format!("{}\n", "07".repeat(32))));
        assert!(error.contains(&needed[..16]), "{error}");

        // An older one under a higher number doesn't count, nor does its number.
        let forged = new.replace("0000000002", "0000000009");
        for (file, bytes) in files.iter().filter(|(file, _)| file.contains(old)) {
            server.put(&file.replace(old, &forged), Some(bytes));
        }
        server.wait(HOUR);
        backups.pass().await;
        assert_eq!(server.numbers().await, [1, 2, 3]);
        backups.test_newest().await.unwrap();
    }
}

/// Runs `work` until it comes to `step`, and ends it there like a server that is killed.
pub(super) async fn killed_at(backups: DatabaseBackups, step: &'static str) {
    let reached = Arc::new(Notify::new());
    let tell = reached.clone();
    *backups.steps.lock() = Some(Arc::new(move |now| {
        let tell = tell.clone();
        Box::pin(async move {
            if now == step {
                tell.notify_one();
                std::future::pending().await
            }
        })
    }));
    tokio::select! {
        () = backups.pass() => panic!("it never came to {step}"),
        () = reached.notified() => {}
    }
}

#[tokio::test]
async fn a_server_that_is_killed_leaves_nothing_half_done() {
    for step in ["numbered", "copied", "sent", "indexed"] {
        for server in servers().await {
            server.start().pass().await;
            server.wait(HOUR);
            killed_at(server.start(), step).await;
            let started = server.start();
            // The one that ended is not newer than the database.
            started.check_is_newest().await.unwrap();
            started.pass().await;
            server.check_nothing_is_left(step).await;
            let expected = match step {
                // The second one was all there.
                "indexed" => vec![1, 2, 3],
                _ => vec![1, 3],
            };
            assert_eq!(server.numbers().await, expected, "{step}");
            let rows = server.rows().await;
            assert!(
                rows.iter().all(|row| row.bytes.is_some()),
                "{step}: {rows:?}"
            );
            started.test_newest().await.unwrap();
        }
    }
}

#[tokio::test]
async fn packs_stay_as_long_as_a_backup_needs_them() {
    let grace = i64::try_from(SUPERSEDED_GRACE.as_millis()).unwrap() + 1000;
    for server in servers().await {
        let old = server.publish(&["one", "two"]).await;
        let backups = server.start();
        backups.pass().await;
        // As a merge does.
        let new = server.publish(&["one and two"]).await;
        server.clean_up(grace).await;
        for id in &old {
            assert!(server.has(id));
            // Nobody can read it any more, or bring it back by its ID.
            let read = server.storage.read_pack(server.project, id, None).await;
            assert!(read.unwrap().is_none());
            let listed = server.list(std::slice::from_ref(id)).await;
            assert_eq!(listed.unwrap_err().code, "unknown_pack");
        }
        backups.test_newest().await.unwrap();

        // What came later needs no backup, but those from before are still there.
        server.wait(HOUR);
        backups.pass().await;
        server.clean_up(grace).await;
        assert!(server.has(&old[0]));
        delete_all(&server.storage).await.unwrap();
        assert!(server.files().is_empty() && server.rows().await.is_empty());
        server.clean_up(grace).await;
        assert!(!server.has(&old[0]) && !server.has(&old[1]) && server.has(&new[0]));
        // The server makes a new one, with a number that none had.
        server.wait(MINUTE);
        backups.pass().await;
        assert_eq!(server.numbers().await, [3]);
    }
}

/// As someone does who pushed a secret: `prune`, and right after it `backups delete`.
#[tokio::test]
async fn a_pruned_secret_is_gone_with_the_backups_from_before() {
    for server in servers().await {
        let secret = server.publish(&["secret"]).await;
        let backups = server.start();
        backups.pass().await;
        server.publish(&["clean"]).await;
        delete_all(&server.storage).await.unwrap();
        // The next one is there before the pack goes, but it doesn't need it.
        server.wait(MINUTE);
        backups.pass().await;
        assert_eq!(server.numbers().await, [2]);
        let grace = i64::try_from(SUPERSEDED_GRACE.as_millis()).unwrap();
        server.clean_up(grace - 2 * MINUTE).await;
        assert!(server.has(&secret[0]));
        server.clean_up(grace).await;
        assert!(!server.has(&secret[0]));
        backups.test_newest().await.unwrap();
    }
}

/// The first backup has copied the database, and nothing else says yet that it needs the pack.
#[tokio::test]
async fn a_pack_that_goes_during_a_backup_stays_for_it() {
    for server in servers().await {
        let server = Arc::new(server);
        let old = server.publish(&["one"]).await;
        let backups = server.start();
        let meanwhile = server.clone();
        *backups.steps.lock() = Some(Arc::new(move |step| {
            let server = meanwhile.clone();
            Box::pin(async move {
                if step == "copied" {
                    server.publish(&["two"]).await;
                    server.clean_up(HOUR).await;
                }
            })
        }));
        backups.make().await.unwrap();
        assert!(server.has(&old[0]));
        backups.test_newest().await.unwrap();
    }
}

#[tokio::test]
async fn without_backups_packs_go_as_soon_as_before() {
    let server = Server::new(None).await;
    let old = server.publish(&["one"]).await;
    server.publish(&["two"]).await;
    server.clean_up(HOUR).await;
    assert!(!server.has(&old[0]));
}

/// A pack that was listed, was uploaded again before it went, and never listed again.
#[tokio::test]
async fn a_pack_that_became_an_upload_again_stays_for_the_backups() {
    let server = Server::new(None).await;
    let old = server.publish(&["one"]).await;
    let backups = server.start();
    backups.pass().await;
    server.publish(&["two"]).await;
    assert_eq!(server.upload("one").await, old[0]);
    let day = i64::try_from(UPLOAD_GRACE.as_millis()).unwrap() + 1000;
    server.clean_up(day).await;
    assert!(server.has(&old[0]));
    backups.test_newest().await.unwrap();
}

#[tokio::test]
async fn nothing_goes_while_the_store_is_down() {
    for server in servers().await {
        let old = server.publish(&["one"]).await;
        // Two a day.
        let backups = server.start_with(12 * 60, server.vault.clone());
        backups.pass().await;
        let new = server.publish(&["two"]).await;
        server.break_store(true);
        for _ in 0..8 {
            server.wait(12 * HOUR);
            backups.pass().await;
            server.storage.release_expired(server.now()).await.unwrap();
        }
        assert_eq!(server.numbers().await, [1]);
        let now = state(&server.storage).await.unwrap();
        let since = now.failing_since.unwrap();
        assert!(server.now() - since > 3 * DAY, "{now:?}");
        assert!(now.error.is_some());
        assert!(overdue(&server.rows().await, &now, server.now()).is_some());

        server.break_store(false);
        server.clean_up(0).await;
        assert!(server.has(&old[0]));
        backups.test_newest().await.unwrap();
        // Then all goes on.
        server.wait(HOUR);
        backups.pass().await;
        let now = state(&server.storage).await.unwrap();
        assert!(
            now.failing_since.is_none() && now.error.is_none(),
            "{now:?}"
        );
        assert!(overdue(&server.rows().await, &now, server.now()).is_none());
        for _ in 0..16 {
            server.wait(12 * HOUR);
            backups.pass().await;
        }
        assert!(server.rows().await.iter().all(|row| row.number > 1));
        server.clean_up(0).await;
        assert!(!server.has(&old[0]) && server.has(&new[0]));
        server.check_nothing_is_left("after a week").await;
    }
}

#[tokio::test]
async fn a_damaged_backup_is_replaced() {
    for server in servers().await {
        let backups = server.start();
        backups.pass().await;
        server.wait(DAY);
        backups.make().await.unwrap();
        let name = server.rows().await[1].name.clone();
        let part = format!("database/parts/{name}/00001");
        server.put(&part, Some(&Bytes::from_static(b"damaged")));
        backups.pass().await;
        let rows = server.rows().await;
        assert!(rows[1].tested_at.is_none(), "{rows:?}");
        assert!(rows[1].error.is_some(), "{rows:?}");
        assert!(state(&server.storage).await.unwrap().error.is_some());
        // Not an hour later, but the next time that it looks.
        backups.pass().await;
        let rows = server.rows().await;
        assert_eq!(server.numbers().await, [1, 2, 3]);
        assert!(
            rows[0].tested_at.is_some() && rows[2].tested_at.is_some(),
            "{rows:?}"
        );
        assert!(state(&server.storage).await.unwrap().error.is_none());

        // If the next one is damaged, too, admins see it until one works. It isn't tried all the time.
        server.wait(DAY);
        for number in [4, 5] {
            backups.make().await.unwrap();
            let row = server.rows().await.pop().unwrap();
            assert_eq!(row.number, number);
            let part = format!("database/parts/{}/00001", row.name);
            server.put(&part, Some(&Bytes::from_static(b"damaged")));
            backups.test_newest().await.unwrap_err();
        }
        for _ in 0..2 {
            backups.pass().await;
            server.wait(MINUTE);
        }
        assert_eq!(server.rows().await.last().unwrap().number, 5);
        assert!(state(&server.storage).await.unwrap().error.is_some());
        server.wait(HOUR);
        backups.pass().await;
        assert!(server.rows().await.last().unwrap().tested_at.is_some());
        assert!(state(&server.storage).await.unwrap().error.is_none());
    }
}

#[tokio::test]
async fn a_test_finds_packs_that_are_gone() {
    for server in servers().await {
        let old = server.publish(&["one"]).await;
        let backups = server.start();
        backups.pass().await;
        // The server itself lacks it: no other backup can be better.
        server.lose(&old[0]);
        backups.test_newest().await.unwrap();
        let rows = server.rows().await;
        assert!(rows[0].tested_at.is_some());
        assert!(
            rows[0].error.as_ref().unwrap().contains("alice/tools"),
            "{rows:?}"
        );
        assert!(overdue(&rows, &state(&server.storage).await.unwrap(), server.now()).is_some());

        // Only the backup needs it, and the server doesn't any more.
        server.publish(&["two"]).await;
        let error = backups.test_newest().await.unwrap_err();
        assert!(error.is::<Broken>(), "{error:#}");
        assert!(format!("{error:#}").contains("alice/tools"), "{error:#}");
        // A project that is due to be deleted doesn't count: the first start would do that.
        let due = "INSERT INTO shelter_deletions (project_id, delete_at) VALUES (?, ?)";
        let due = sqlx::query(due).bind(server.project.as_bytes().to_vec());
        due.bind(now_millis() - 1)
            .execute(server.storage.pool())
            .await
            .unwrap();
        backups.make().await.unwrap();
        server.publish(&["three"]).await;
        let two = "SELECT pack_id FROM shelter_packs WHERE retired_at IS NOT NULL ORDER BY uploaded_at DESC";
        let two: String = sqlx::query_scalar(two)
            .fetch_one(server.storage.pool())
            .await
            .unwrap();
        server.lose(&two);
        backups.test_newest().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn writers_go_on_while_the_database_is_copied() {
    let server = Server::new(None).await;
    let pool = server.storage.pool().clone();
    let setup = "CREATE TABLE accounts (id INTEGER PRIMARY KEY, money INTEGER NOT NULL);
                 INSERT INTO accounts VALUES (1, 1000000), (2, 1000000);
                 CREATE TABLE filler (bytes BLOB);
                 WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 24)
                 INSERT INTO filler SELECT zeroblob(1 << 20) FROM n;";
    sqlx::raw_sql(setup).execute(&pool).await.unwrap();
    let copying = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicBool::new(false));
    let backups = server.start();
    let (starts, ends) = (copying.clone(), copying.clone());
    *backups.steps.lock() = Some(Arc::new(move |step| {
        match step {
            "numbered" => starts.store(true, Ordering::SeqCst),
            "copied" => ends.store(false, Ordering::SeqCst),
            _ => {}
        }
        Box::pin(async {})
    }));
    let writers: Vec<_> = (0..4)
        .map(|_| {
            let (storage, copying, done) = (server.storage.clone(), copying.clone(), done.clone());
            tokio::spawn(async move {
                let mut meanwhile = 0;
                while !done.load(Ordering::SeqCst) {
                    let mut tx = storage.write_tx().await.unwrap();
                    for (change, id) in [(-1, 1), (1, 2)] {
                        let sql = "UPDATE accounts SET money = money + ? WHERE id = ?";
                        let moved = sqlx::query(sql).bind(change).bind(id);
                        moved.execute(&mut *tx).await.unwrap();
                    }
                    tx.commit().await.unwrap();
                    meanwhile += i32::from(copying.load(Ordering::SeqCst));
                }
                meanwhile
            })
        })
        .collect();
    backups.make().await.unwrap();
    done.store(true, Ordering::SeqCst);
    let mut meanwhile = 0;
    for writer in writers {
        meanwhile += writer.await.unwrap();
    }
    assert!(meanwhile > 4, "{meanwhile} writes");
    let to = shelter_testing::temp_dir();
    backups.unpack_newest(to.path().to_owned()).await.unwrap();
    // Of one moment: the money is all there, and some of it had moved.
    let copy = to.path().join("shelter.db");
    let all: i64 = ask(&copy, "SELECT sum(money) FROM accounts").await;
    let first: i64 = ask(&copy, "SELECT money FROM accounts WHERE id = 1").await;
    assert!(all == 2_000_000 && first < 1_000_000, "{all}, {first}");
}

#[tokio::test]
async fn deleting_all_also_gives_up_the_one_that_is_being_made() {
    for step in ["copied", "indexed"] {
        for server in servers().await {
            server.start().pass().await;
            server.wait(HOUR);
            let backups = server.start();
            let storage = server.storage.clone();
            *backups.steps.lock() = Some(Arc::new(move |now| {
                let storage = storage.clone();
                Box::pin(async move {
                    if now == step {
                        delete_all(&storage).await.unwrap();
                    }
                })
            }));
            backups.pass().await;
            assert!(server.files().is_empty(), "{step}");
            let rows = server.rows().await;
            assert!(rows.iter().all(|row| row.is_deleted), "{step}: {rows:?}");
            let started = server.start();
            started.pass().await;
            assert_eq!(server.numbers().await, [3], "{step}");
            server.check_nothing_is_left(step).await;
        }
    }
}

#[tokio::test]
async fn a_backup_leaves_room_on_the_disk() {
    let server = Server::new(None).await;
    let mut backups = server.start();
    backups.free = Arc::new(|_| Ok(1 << 30));
    backups.pass().await;
    assert!(server.rows().await.is_empty() && server.files().is_empty());
    let error = state(&server.storage).await.unwrap().error.unwrap();
    assert!(error.contains("no room"), "{error}");
}

/// On a slow line, a backup would else follow the other.
#[tokio::test]
async fn a_slow_backup_is_followed_by_a_longer_pause() {
    let server = Arc::new(Server::new(None).await);
    let backups = server.start();
    let slow = server.clone();
    *backups.steps.lock() = Some(Arc::new(move |step| {
        if step == "copied" {
            slow.wait(2 * HOUR);
        }
        Box::pin(async {})
    }));
    backups.pass().await;
    server.wait(7 * HOUR);
    backups.pass().await;
    assert_eq!(server.numbers().await, [1]);
    // Without any backup, nobody waits.
    delete_all(&server.storage).await.unwrap();
    backups.pass().await;
    assert_eq!(server.numbers().await, [2]);
    // Ten hours after its start, as it took two.
    server.wait(8 * HOUR + MINUTE);
    backups.pass().await;
    assert_eq!(server.numbers().await, [2, 3]);
}

#[tokio::test]
async fn backups_follow_the_clock() {
    let server = Server::new(None).await;
    let backups = server.start();
    for _ in 0..30 {
        backups.pass().await;
        server.wait(59 * MINUTE);
        let numbers = server.numbers().await;
        backups.pass().await;
        assert_eq!(server.numbers().await, numbers);
        server.wait(MINUTE);
    }
    // The newest four, and those that passed the test of their day.
    assert_eq!(server.numbers().await, [1, 25, 27, 28, 29, 30]);
    let rows = server.rows().await;
    let tested: Vec<i64> = rows
        .iter()
        .filter(|row| row.tested_at.is_some())
        .map(|row| row.number)
        .collect();
    assert_eq!(tested, [1, 25]);
    server.check_nothing_is_left("after a day").await;

    // Without new ones, the old ones go when they are 7 days old.
    let none = server.start_with(0, server.vault.clone());
    server.wait(6 * DAY - HOUR);
    none.pass().await;
    assert_eq!(server.numbers().await, [25, 27, 28, 29, 30]);
    server.wait(DAY + HOUR);
    none.pass().await;
    assert!(server.rows().await.is_empty() && server.files().is_empty());
}

/// Without `secrets.key`, nobody can open what it encrypted. The way out deletes that, and nothing else.
#[tokio::test]
async fn a_lost_key_takes_its_secrets_and_backups_with_it() {
    for server in servers().await {
        let db = db::connect_sqlite(server.storage.pool().clone());
        let key = server.data.join("secrets.key");
        let right = format!("{}\n", "07".repeat(32));
        std::fs::write(&key, &right).unwrap();
        let vault = SecretVault::open(&server.data, &db).await.unwrap();
        server.start().pass().await;
        let id = typeid::ProjectId::from_uuid(server.project.uuid()).into_string();
        let project = "INSERT INTO projects (id, path, name, trunk_merge_role, created_at, updated_at)
                       VALUES (?, 'alice/tools', 'tools', 'maintainer', '2026-12-30', '2026-12-30')";
        super::execute(&db, project, [id.as_str().into()]).await;
        let sealed = vault.encrypt(&id, b"seed").unwrap();
        let ca_key = "INSERT INTO project_ssh_ca_keys (fingerprint, project_id, public_key, ciphertext, created_at)
                      VALUES ('SHA256:a', ?, 'key', ?, '2026-12-30')";
        super::execute(&db, ca_key, [id.as_str().into(), sealed.clone().into()]).await;
        let expected = Lost {
            ca_keys: 1,
            database_backups: 1,
            ..Lost::default()
        };
        // Nothing is lost yet.
        let error = secrets::reset(&server.storage, &db, &server.data, true).await;
        assert!(error.unwrap_err().to_string().contains("nothing is lost"));
        // Nor if nobody can say which key it is.
        std::fs::remove_file(&key).unwrap();
        std::fs::create_dir(&key).unwrap();
        let error = secrets::reset(&server.storage, &db, &server.data, true).await;
        assert!(error.unwrap_err().to_string().contains("failed to read"));
        assert!(!server.files().is_empty());
        std::fs::remove_dir(&key).unwrap();

        for other in [
            None,
            Some("cut".into()),
            Some(format!("{}\n", "08".repeat(32))),
        ] {
            if let Some(other) = other {
                std::fs::write(&key, other).unwrap();
            }
            assert!(SecretVault::open(&server.data, &db).await.is_err());
            let lost = secrets::reset(&server.storage, &db, &server.data, false).await;
            assert_eq!(lost.unwrap(), expected);
            assert!(!server.files().is_empty());
        }
        let lost = secrets::reset(&server.storage, &db, &server.data, true).await;
        assert_eq!(lost.unwrap(), expected);
        let made = SecretVault::open(&server.data, &db).await.unwrap();
        assert!(made.decrypt(&id, &sealed).is_err());
        assert!(server.files().is_empty() && server.rows().await.is_empty());
        let left = "SELECT count(*) FROM project_ssh_ca_keys";
        let left: i64 = sqlx::query_scalar(left)
            .fetch_one(server.storage.pool())
            .await
            .unwrap();
        assert_eq!(left, 0);
        // The file with the other key is still there: it may open something elsewhere.
        let kept = std::fs::read_to_string(server.data.join("secrets.key.old"));
        assert_eq!(kept.unwrap(), format!("{}\n", "08".repeat(32)));
    }
}
