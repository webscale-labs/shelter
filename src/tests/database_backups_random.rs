//! Random pushes, merges, prunes and deletions, while the store fails or isn't there, the clock is wrong, and the server
//! or a command ends at any step: no backup that counts names a pack that is gone, and nothing stays that neither the
//! server nor a backup needs.
//!
//! `SHELTER_BACKUP_SEEDS=from..to` runs other seeds, and `SHELTER_BACKUP_STEPS` more steps.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use sha2::Digest as _;
use shelter_proto::pb;
use treat::assets::sqlx;
use treat::assets::sqlx::sqlite::SqliteConnectOptions;
use treat::axum::http::Method;

use super::create_stored;
use super::database_backups::{DAY, HOUR, MINUTE, Server};
use super::fake_s3::FakeS3;
use crate::server::backup_store::Name;
use crate::server::database_backups::{DatabaseBackups, delete_all};
use crate::server::pack_file::PackFile;
use crate::server::storage::{ProjectId, next_op};

struct Random(u64);

impl Random {
    fn below(&mut self, end: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut bits = self.0;
        bits = (bits ^ (bits >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        bits = (bits ^ (bits >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (bits ^ (bits >> 31)) % end
    }

    fn one_in(&mut self, count: u64) -> bool {
        self.below(count) == 0
    }

    fn of<T: Copy>(&mut self, all: &[T]) -> T {
        all[self.below(all.len() as u64) as usize]
    }
}

struct Project {
    id: ProjectId,
    path: &'static str,
    /// What it lists.
    packs: Vec<String>,
    /// The text of all that it ever had.
    ever: Vec<String>,
    is_gone: bool,
}

/// What the database of a backup names.
struct Named {
    made_at: i64,
    /// The packs, by the namespace of their project.
    packs: BTreeSet<(String, String)>,
    /// When a project goes, itself or with its parent.
    due: BTreeMap<String, i64>,
}

struct World {
    server: Server,
    random: Random,
    projects: Vec<Project>,
    named: BTreeMap<String, Named>,
    log: Vec<String>,
    count: usize,
    /// How often a pack that a backup names was there.
    checked: usize,
    /// The clock was ahead once. What was due by then is gone too early.
    was_ahead: bool,
}

const PATHS: [&str; 4] = [
    "alice/tools",
    "alice/tools+wiki",
    "bob/site",
    "bob/site+wiki",
];

impl World {
    async fn new(seed: u64, s3: Option<FakeS3>) -> Self {
        let server = Server::new(s3).await;
        let mut projects = Vec::new();
        for (number, path) in PATHS.into_iter().enumerate() {
            let id = match number {
                0 => server.project,
                _ => create_stored(&server.storage, path, [20 + number as u8; 16]).await,
            };
            projects.push(Project {
                id,
                path,
                packs: Vec::new(),
                ever: Vec::new(),
                is_gone: false,
            });
        }
        Self {
            server,
            random: Random(seed),
            projects,
            named: BTreeMap::new(),
            log: vec![format!("seed {seed}")],
            count: 0,
            checked: 0,
            was_ahead: false,
        }
    }

    fn say(&mut self, what: impl Into<String>) {
        self.log.push(what.into());
    }

    fn log(&self) -> String {
        self.log.join("\n")
    }

    async fn upload(&self, project: ProjectId, text: &str) -> String {
        let file = PackFile::new(&pb::PackIndex::default(), text.as_bytes());
        let stored = self.server.storage.put_pack(project, &file, None).await;
        stored.unwrap().id
    }

    async fn list(&self, project: ProjectId, packs: &[String]) {
        let storage = &self.server.storage;
        let last = storage.latest_op(project).await.unwrap().unwrap();
        let mut op = next_op(&last, "test".into(), "test".into());
        op.packs = packs.to_vec();
        op.timestamp_millis = self.server.now();
        assert!(storage.publish_op(project, &op).await.unwrap());
    }

    /// A push, a merge of packs, a prune, or an upload.
    async fn write(&mut self) {
        let index = self.random.below(PATHS.len() as u64) as usize;
        if self.projects[index].is_gone {
            return;
        }
        let id = self.projects[index].id;
        let mut packs = self.projects[index].packs.clone();
        self.count += 1;
        let text = format!("pack {} of {}", self.count, PATHS[index]);
        let what = match self.random.below(8) {
            0..=3 => {
                packs.push(self.upload(id, &text).await);
                self.projects[index].ever.push(text);
                self.list(id, &packs).await;
                "push"
            }
            4 | 5 if packs.len() > 1 => {
                packs.truncate(self.random.below(packs.len() as u64 - 1) as usize);
                packs.push(self.upload(id, &text).await);
                self.projects[index].ever.push(text);
                self.list(id, &packs).await;
                "merge"
            }
            6 if !self.projects[index].ever.is_empty() => {
                // Someone uploads what was there already, and perhaps pushes it.
                let old = self.random.below(self.projects[index].ever.len() as u64) as usize;
                let old = self.projects[index].ever[old].clone();
                let old = self.upload(id, &old).await;
                if self.random.one_in(2) && !packs.contains(&old) {
                    packs.push(old);
                    self.list(id, &packs).await;
                }
                "again"
            }
            _ => {
                packs = vec![self.upload(id, &text).await];
                self.projects[index].ever.push(text);
                self.list(id, &packs).await;
                "prune"
            }
        };
        let short: Vec<&str> = packs.iter().map(|pack| &pack[..8]).collect();
        self.say(format!("{what} in {}: {short:?}", PATHS[index]));
        self.projects[index].packs = packs;
    }

    /// Orders, cancels and does deletions.
    async fn delete_projects(&mut self) {
        let index = self.random.below(PATHS.len() as u64) as usize;
        let storage = self.server.storage.clone();
        if !self.projects[index].is_gone && self.random.one_in(12) {
            let id = self.projects[index].id;
            if self.random.one_in(3) {
                storage.cancel_deletion(id).await.unwrap();
                self.say(format!("{} stays", PATHS[index]));
            } else {
                let due = self.server.now() + 7 * DAY;
                storage.schedule_deletion(id, due, None).await.unwrap();
                self.say(format!("{} is to go", PATHS[index]));
            }
        }
        let now = self.server.now();
        for id in storage.due_deletions(now).await.unwrap() {
            for (gone, path) in storage.delete_due(id, now).await.unwrap() {
                let mut all = self.projects.iter_mut();
                let project = all.find(|project| project.id == gone).unwrap();
                project.is_gone = true;
                project.packs.clear();
                self.say(format!("{path} is deleted"));
            }
        }
    }

    /// The namespace and the hash of all packs in the store.
    fn stored(&self) -> BTreeSet<(String, String)> {
        let of_pack = |(name, bytes): (String, bytes::Bytes)| {
            let namespace = name.split('/').next()?.strip_prefix('n')?;
            let namespace = String::from_utf8(hex::decode(namespace).ok()?).ok()?;
            Some((namespace, hex::encode(sha2::Sha256::digest(bytes))))
        };
        let files = self.server.all_files().into_iter();
        files.filter_map(of_pack).collect()
    }

    /// Reads what the backup `name` names, once.
    async fn read(&mut self, name: &str, made_at: i64) {
        if self.named.contains_key(name) {
            return;
        }
        let to = self.server.unpacked(name).await;
        let to = to.unwrap_or_else(|error| {
            panic!(
                "{name} counts, but can't be read: {error:#}\n{}",
                self.log()
            )
        });
        let options = SqliteConnectOptions::new()
            .filename(to.path().join("shelter.db"))
            .immutable(true);
        let pool = sqlx::SqlitePool::connect_with(options).await.unwrap();
        let packs: Vec<(String, String)> = sqlx::query_as(
            "SELECT lower(hex(project_id)), pack_id FROM shelter_packs WHERE published = 1 AND retired_at IS NULL",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let orders: Vec<(String, i64)> = sqlx::query_as(
            "SELECT p.path, d.delete_at FROM shelter_deletions d JOIN shelter_projects p USING (project_id)",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        pool.close().await;
        let mut due = BTreeMap::new();
        for (path, at) in orders {
            for project in &self.projects {
                if project.path == path || project.path.starts_with(&format!("{path}+")) {
                    let namespace = hex::encode(project.id.as_bytes());
                    let first = due.entry(namespace).or_insert(at);
                    *first = at.min(*first);
                }
            }
        }
        let packs = packs.into_iter().collect();
        let named = Named {
            made_at,
            packs,
            due,
        };
        self.named.insert(name.to_owned(), named);
    }

    /// The server has its packs, and no backup that counts names one that is gone.
    async fn check(&mut self) {
        let mut rows = self.server.rows().await;
        rows.retain(|row| row.bytes.is_some());
        for row in &rows {
            self.read(&row.name, row.made_at).await;
        }
        let (stored, now) = (self.stored(), self.server.now());
        let references = "SELECT namespace, digest FROM treat_asset_references";
        let references: Vec<(String, String)> = sqlx::query_as(references)
            .fetch_all(self.server.storage.pool())
            .await
            .unwrap();
        let references = BTreeSet::from_iter(references);
        assert!(self.needed().is_subset(&stored), "{}", self.log());
        for row in &rows {
            let named = &self.named[&row.name];
            for pack in &named.packs {
                let mut all = self.projects.iter();
                let project = all.find(|project| hex::encode(project.id.as_bytes()) == pack.0);
                let project = project.unwrap();
                let is_due = named.due.get(&pack.0).is_some_and(|due| *due <= now);
                // Without newer ones for a week, the last one can be from before the order.
                let is_too_old =
                    project.is_gone && (self.was_ahead || now - named.made_at >= 7 * DAY);
                if is_due || is_too_old {
                    continue;
                }
                let (has_bytes, is_kept) = (stored.contains(pack), references.contains(pack));
                assert!(
                    has_bytes && is_kept,
                    "the backup {} names the pack {} of {}; bytes: {has_bytes}, reference: {is_kept}\n{}",
                    row.number,
                    &pack.1[..8],
                    project.path,
                    self.log()
                );
                self.checked += 1;
            }
        }
    }

    /// What the server lists.
    fn needed(&self) -> BTreeSet<(String, String)> {
        let of = |project: &Project| {
            let namespace = hex::encode(project.id.as_bytes());
            let packs = project.packs.clone().into_iter();
            packs.map(move |pack| (namespace.clone(), pack))
        };
        self.projects.iter().flat_map(of).collect()
    }

    /// Lets each request of a backup to the bucket fail with some chance, of some kinds only.
    fn break_bucket(&mut self) {
        let Some(s3) = &self.server.s3 else {
            return;
        };
        let state = parking_lot::Mutex::new(Random(self.random.below(u64::MAX)));
        let (chance, kind) = (1 + self.random.below(6), self.random.below(6));
        s3.refuse(move |method, name| {
            // A push that fails is none.
            let is_of_backups = !name.starts_with('n');
            let is_meant = match kind {
                0 => true,
                1 => *method == Method::GET,
                2 => *method == Method::PUT,
                3 => *method == Method::DELETE,
                4 => name.starts_with("database/index/"),
                _ => name.starts_with("store-"),
            };
            is_of_backups && is_meant && state.lock().one_in(chance)
        });
        self.say(format!("the bucket fails: kind {kind}, one in {chance}"));
    }

    fn mend_bucket(&mut self) {
        if let Some(s3) = &self.server.s3 {
            s3.accept();
            s3.hide(None);
        }
        self.say("the store works");
    }

    async fn lose_store(&mut self, backups: &DatabaseBackups) {
        let times = 1 + self.random.below(3);
        let server = &self.server;
        server
            .without_store(async || {
                for _ in 0..times {
                    server.wait(HOUR);
                    backups.pass().await;
                    server.tidy().await;
                }
            })
            .await;
        self.say(format!("the store was not there for {times} hours"));
    }

    /// The clock is wrong for some minutes.
    async fn jump(&mut self, backups: &DatabaseBackups) {
        let time = self
            .random
            .of(&[3 * HOUR, 10 * DAY, 400 * DAY, -3 * HOUR, -10 * DAY]);
        self.was_ahead |= time > 0;
        self.server.wait(time);
        for _ in 0..1 + self.random.below(3) {
            backups.pass().await;
            self.server.wait(MINUTE);
        }
        self.server.wait(-time);
        self.say(format!("the clock was wrong by {} hours", time / HOUR));
    }

    /// Pushes and the clean-up, while a backup is made.
    async fn at_once(&mut self, backups: &DatabaseBackups) {
        self.say("at once:");
        self.server.wait(HOUR);
        let done = AtomicBool::new(false);
        let pass = async {
            backups.pass().await;
            done.store(true, Ordering::SeqCst);
        };
        let others = async {
            while !done.load(Ordering::SeqCst) {
                self.write().await;
                self.server.tidy().await;
                let pause = Duration::from_micros(self.random.below(3000));
                tokio::time::sleep(pause).await;
            }
        };
        tokio::join!(pass, others);
    }
}

/// Ends `work` after a random time, which is at any of its steps, like a server or a command that is killed.
async fn cut_off(random: &mut Random, work: impl Future) -> bool {
    let most = random.of(&[200, 2_000, 20_000]);
    let time = Duration::from_micros(random.below(most));
    tokio::time::timeout(time, work).await.is_err()
}

/// Gives how many backups were made, and how often a pack that one names was there.
async fn run(seed: u64, steps: usize, s3: Option<FakeS3>) -> (i64, usize) {
    let mut world = World::new(seed, s3).await;
    let mut backups = world.server.start();
    let mut made = 0;
    for _ in 0..steps {
        match world.random.below(24) {
            0..=5 => world.write().await,
            6..=11 => {
                let times = [MINUTE, 11 * MINUTE, HOUR, HOUR, 5 * HOUR, DAY, 3 * DAY];
                let time = world.random.of(&times);
                world.server.wait(time);
                world.say(format!("{} minutes later", time / MINUTE));
                world.delete_projects().await;
                backups.pass().await;
            }
            12 | 13 => {
                world.server.wait(HOUR);
                let is_cut = cut_off(&mut world.random, backups.pass()).await;
                world.say(format!("a pass, cut off: {is_cut}"));
                backups = world.server.start();
            }
            14 | 15 => {
                world.break_bucket();
                if let Some(s3) = &world.server.s3
                    && world.random.one_in(4)
                {
                    s3.hide(Some(world.random.of(&["database/", "database/parts/", ""])));
                    world.log.push("lists lack something".into());
                }
                for _ in 0..1 + world.random.below(4) {
                    world.server.wait(HOUR);
                    backups.pass().await;
                    if world.random.one_in(2) {
                        world.write().await;
                    }
                }
                world.mend_bucket();
            }
            16 => {
                let storage = world.server.storage.clone();
                let is_cut = cut_off(&mut world.random, delete_all(&storage)).await;
                world.say(format!("all are deleted, cut off: {is_cut}"));
            }
            17 | 18 => world.at_once(&backups).await,
            19 | 20 => world.lose_store(&backups).await,
            21 => world.jump(&backups).await,
            _ => world.say("nothing"),
        }
        world.server.tidy().await;
        world.check().await;
        let rows = world.server.rows().await;
        made = made.max(rows.last().map_or(0, |row| row.number));
    }

    // Nothing stays for ever. The last server makes backups, or none.
    world.mend_bucket();
    world.server.wait(HOUR);
    // Without new ones, nothing says that the clock was ahead when one was made.
    let minutes = match world.was_ahead {
        true => 60,
        false => world.random.of(&[60, 0]),
    };
    let last = world.server.start_with(minutes, world.server.vault.clone());
    for _ in 0..10 * 24 {
        world.server.wait(HOUR);
        last.pass().await;
    }
    drop((backups, last));
    // A file without any entry, as one that was cut off can leave, goes with the next look at all files. The server does
    // that at its start and each hour.
    world.server.age();
    world.server = world.server.restart(|_| ()).await;
    world.server.tidy().await;
    world.check().await;
    let rows = world.server.rows().await;
    let names: BTreeSet<String> = rows.iter().map(|row| row.name.clone()).collect();
    match minutes {
        0 => assert!(names.is_empty(), "{names:?}\n{}", world.log()),
        _ => assert!(names.len() <= 11, "{names:?}\n{}", world.log()),
    }
    for file in world.server.files().keys() {
        let name = file.split('/').nth(2).unwrap();
        let is_known = Name::parse(name).is_some() && names.contains(name);
        assert!(is_known, "{file} is left\n{}", world.log());
    }
    // Each backup is from after the last push.
    let (stored, needed) = (world.stored(), world.needed());
    let left: Vec<_> = stored.difference(&needed).collect();
    assert!(left.is_empty(), "nobody needs {left:?}\n{}", world.log());
    (made, world.checked)
}

#[tokio::test]
async fn random_work_and_failures_cost_no_backup_and_leave_nothing() {
    let seeds = std::env::var("SHELTER_BACKUP_SEEDS").unwrap_or_else(|_| "0..4".into());
    let (from, to) = seeds.split_once("..").unwrap();
    let steps = std::env::var("SHELTER_BACKUP_STEPS").map_or(80, |steps| steps.parse().unwrap());
    let (mut made, mut checked) = (0, 0);
    for seed in from.parse().unwrap()..to.parse().unwrap() {
        for s3 in [None, Some(FakeS3::start().await)] {
            let (backups, packs) = run(seed, steps, s3).await;
            made += backups;
            checked += packs;
        }
    }
    eprintln!("{made} backups, {checked} times a pack that a backup names was there");
}
