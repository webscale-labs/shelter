//! Random pushes, visitors, restarts and full disks for apps with data ([`crate::server::app_data`]): each program
//! finds what was stored last, and no two machines have the same disk.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep};

use super::app_data::{DATA, GIB, Server, server};
use super::fake_apps::{Behaviour, FakeApps, FakeVm};
use super::site_apps::APP;
use super::{create_project, pass};
use crate::server::background::Signals;
use crate::server::query::scalar;
use crate::server::site_apps::{Apps, Deployed};
use crate::server::sites::{self, Address, Content};

const SECOND: Duration = Duration::from_secs(1);

/// Gives the project `path` the production of the first one.
pub(super) async fn copy_production(s: &Server, path: &str) {
    let environment = format!(
        "INSERT INTO site_environments (project_id, label, system, created_at)
         SELECT p.id, '{path}', (SELECT system FROM site_environments LIMIT 1), 1 FROM projects p
         WHERE p.path = '{path}'"
    );
    s.p.h.sql(&environment).await;
    let name = path.rsplit('/').next().unwrap();
    let deployments = format!(
        "INSERT INTO site_deployments (environment_id, job_id, commit_id, store_path, nar_id, spa, app,
             private_inputs, state, created_at)
         SELECT (SELECT id FROM site_environments WHERE label = '{path}'), job_id, commit_id,
             store_path || '-{name}', nar_id, spa, app, private_inputs, 'ready', created_at
         FROM site_deployments WHERE state = 'ready' AND environment_id = (
             SELECT id FROM site_environments WHERE proposal_id IS NULL ORDER BY id LIMIT 1)
         ORDER BY id"
    );
    s.p.h.sql(&deployments).await;
    let online = format!(
        "UPDATE site_environments SET active_id = (SELECT max(id) FROM site_deployments d
             WHERE d.environment_id = site_environments.id) WHERE label = '{path}'"
    );
    s.p.h.sql(&online).await;
}

#[derive(Clone, Debug)]
pub(super) struct Env {
    pub(super) id: i64,
    pub(super) label: String,
    preview: bool,
    pub(super) deployments: Vec<(i64, String)>,
}

pub(super) async fn environments(s: &Server) -> Vec<Env> {
    let sql = "SELECT json_group_array(json_array(e.id, e.label, e.proposal_id IS NOT NULL,
                   (SELECT json_group_array(json_array(d.id, d.store_path)) FROM site_deployments d
                    WHERE d.environment_id = e.id AND d.state = 'ready'))) FROM site_environments e";
    let all: Option<String> = scalar(&s.p.h.r.f.state.db, sql, []).await.unwrap();
    type Row = (i64, String, i64, Vec<(i64, String)>);
    let all: Vec<Row> = serde_json::from_str(&all.unwrap()).unwrap();
    let env = |(id, label, preview, deployments): Row| Env {
        id,
        label,
        preview: preview != 0,
        deployments,
    };
    all.into_iter().map(env).collect()
}

pub(super) async fn current(s: &Server, env: &Env) -> Option<Deployed> {
    let address = match env.preview {
        true => Address::Preview(&env.label),
        false => Address::Production(&env.label),
    };
    let site = sites::find(&s.p.h.r.f.state.db, address).await.unwrap()?;
    match site.content {
        Content::App(app) => Some(app),
        _ => None,
    }
}

/// Splitmix64.
struct Random(Mutex<u64>);

impl Random {
    fn below(&self, end: u64) -> u64 {
        let mut state = self.0.lock();
        *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut bits = *state;
        bits = (bits ^ (bits >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        bits = (bits ^ (bits >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (bits ^ (bits >> 31)) % end
    }
    fn time(&self, most: Duration) -> Duration {
        Duration::from_millis(self.below(most.as_millis() as u64))
    }
    fn one_in(&self, count: u64) -> bool {
        self.below(count) == 0
    }
    fn some(&self, chance: u64, most: Duration) -> Duration {
        match self.one_in(chance) {
            true => self.time(most),
            false => Duration::ZERO,
        }
    }
    fn behaviour(&self) -> Behaviour {
        Behaviour {
            boot: self.time(2 * SECOND) + self.some(4, 20 * SECOND),
            broken: self.one_in(12),
            deaf: self.one_in(25),
            lasts: self.one_in(6).then(|| self.time(60 * SECOND)),
            stop: self.some(2, 15 * SECOND),
            formats: self.time(SECOND) + self.some(6, 20 * SECOND),
            unformatted: self.one_in(15),
            ..Behaviour::default()
        }
    }
}

/// What is known of the disks and of who is online.
#[derive(Default)]
struct Book {
    looked: usize,
    begun: usize,
    count: u64,
    stored: HashMap<PathBuf, String>,
    offline: HashMap<String, Instant>,
    /// The only disk of each project's production.
    disks: HashMap<PathBuf, PathBuf>,
    kept: usize,
    started_offline: usize,
}

impl Book {
    /// Each machine since the last look had what was stored last on its disk.
    fn look(&mut self, host: &FakeApps) {
        for (package, at) in host.begun.lock().iter().skip(self.begun) {
            self.begun += 1;
            if let Some(since) = self.offline.get(package) {
                let late = at.saturating_duration_since(*since);
                assert!(
                    late < 10 * SECOND,
                    "{package} started {late:?} after it went offline"
                );
                self.started_offline += 1;
            }
        }
        for vm in host.vms.lock().iter().skip(self.looked) {
            self.looked += 1;
            if vm.tried {
                continue;
            }
            let (Some(disk), Some(data)) = (&vm.provided.disk, &vm.data) else {
                continue;
            };
            let is_preview = disk.path.to_str().unwrap().contains("/preview-");
            assert_eq!(is_preview, vm.provided.preview, "{disk:?}");
            let project = disk.path.parent().unwrap().to_owned();
            if !is_preview {
                let only = self.disks.entry(project).or_insert(disk.path.clone());
                assert_eq!(*only, disk.path, "another disk");
            }
            match self.stored.get(&disk.path) {
                Some(stored) if stored == data => self.kept += 1,
                // It made room for another one.
                Some(_) if is_preview && data == "empty" => {
                    self.stored.remove(&disk.path);
                }
                stored => assert_eq!(stored.map_or("empty", |s| s), data, "{disk:?}"),
            }
        }
    }

    fn write(&mut self, host: &FakeApps, vm: &FakeVm) {
        self.look(host);
        if let Some(disk) = &vm.provided.disk
            && vm.is_there()
        {
            self.count += 1;
            let text = format!("{}", self.count);
            vm.store(&text);
            self.stored.insert(disk.path.clone(), text);
        }
    }
}

async fn visitor(
    (apps, host): (Apps, Arc<FakeApps>),
    app: Deployed,
    random: Arc<Random>,
    book: Arc<Mutex<Book>>,
) {
    let wait = if random.one_in(3) { 3 } else { 90 } * SECOND;
    let deadline = Instant::now() + wait;
    let opened = apps.open(&app, deadline).await;
    assert!(
        Instant::now() <= deadline + 3 * SECOND,
        "{opened:?}",
        opened = opened.err()
    );
    let Ok(connection) = opened else { return };
    let vm = {
        let vms = host.vms.lock();
        let own = vms
            .iter()
            .rev()
            .find(|vm| vm.package == app.package && vm.is_there());
        own.cloned()
    };
    if let Some(vm) = &vm {
        book.lock().write(&host, vm);
    }
    sleep(random.time(20 * SECOND)).await;
    if let Some(vm) = &vm {
        book.lock().write(&host, vm);
    }
    drop(connection);
}

async fn round(seed: u64) {
    let random = Arc::new(Random(Mutex::new(seed)));
    let places = [1, 2, 3, 4][(seed % 4) as usize];
    // Three disks of production and four of previews.
    let s = server("alice/random", places, Some(4096)).await;
    let f = &s.p.h.r.f;
    let mut trunk = None;
    for (seed, config) in [(1, DATA), (2, DATA), (3, APP), (4, DATA)] {
        trunk = Some(s.push(seed, config, trunk.as_deref()).await);
    }
    let trunk = trunk.unwrap();
    for path in ["alice/b", "alice/c"] {
        create_project(&f.app, path).await;
        copy_production(&s, path).await;
    }
    for (seed, flake) in [(5, "a5"), (6, "a6"), (7, "a7")] {
        s.p.propose_app(&f.carol, &trunk, (seed, flake), DATA).await;
        s.p.h.run().await;
    }
    // The next commit of each preview.
    s.p.h
        .sql(
            "INSERT INTO site_deployments (environment_id, job_id, commit_id, store_path, nar_id, spa, app,
                 private_inputs, state, created_at)
             SELECT environment_id, job_id, commit_id, store_path || '-next', nar_id, spa, app,
                 private_inputs, state, created_at + 1
             FROM site_deployments WHERE environment_id IN (
                 SELECT id FROM site_environments WHERE proposal_id IS NOT NULL)",
        )
        .await;
    let envs = environments(&s).await;
    assert_eq!(envs.len(), 6);
    assert!(
        envs.iter().all(|env| env.deployments.len() >= 2),
        "{envs:?}"
    );
    let host = s.p.h.apps.clone();
    let apps = s.p.apps().clone();
    let book: Arc<Mutex<Book>> = Arc::default();
    let ended = Arc::new(AtomicBool::new(false));
    let clock = tokio::spawn({
        let ended = ended.clone();
        async move {
            // Not aborted, as it could stand still for the next round.
            while !ended.load(Ordering::SeqCst) {
                sleep(Duration::from_millis(5)).await;
                pass(Duration::from_millis(250)).await;
            }
        }
    });

    let mut visitors = JoinSet::new();
    let mut known: Vec<Deployed> = Vec::new();
    let end = Instant::now() + 300 * SECOND;
    while Instant::now() < end {
        host.behave(random.behaviour());
        let env = &envs[random.below(envs.len() as u64) as usize];
        match random.below(20) {
            0..11 => {
                if let Some(app) = current(&s, env).await {
                    known.push(app.clone());
                    for _ in 0..if random.one_in(8) { 10 } else { 1 } {
                        let parts = (apps.clone(), host.clone());
                        visitors.spawn(visitor(parts, app.clone(), random.clone(), book.clone()));
                    }
                }
            }
            // Someone who asked a moment ago.
            11 if !known.is_empty() => {
                let app = known[random.below(known.len() as u64) as usize].clone();
                let parts = (apps.clone(), host.clone());
                visitors.spawn(visitor(parts, app, random.clone(), book.clone()));
            }
            12..16 => {
                let next = random.below(env.deployments.len() as u64 + 1) as usize;
                let next = env.deployments.get(next);
                let active = next.map_or("NULL".to_owned(), |(id, _)| id.to_string());
                let sql = format!(
                    "UPDATE site_environments SET active_id = {active} WHERE id = {}",
                    env.id
                );
                s.p.h.sql(&sql).await;
                let mut book = book.lock();
                book.look(&host);
                for (id, package) in &env.deployments {
                    if Some(*id) == next.map(|(id, _)| *id) {
                        book.offline.remove(package);
                    } else {
                        book.offline
                            .entry(package.clone())
                            .or_insert_with(Instant::now);
                    }
                }
            }
            16 | 17 => {
                if let Some(app) = current(&s, env).await {
                    apps.restart(app.id);
                }
            }
            18 => {
                s.sweep(Duration::ZERO).await;
                apps.back_up().await;
            }
            _ => {
                s.free.store(0, Ordering::SeqCst);
                sleep(random.time(15 * SECOND)).await;
                s.free.store(100 * GIB, Ordering::SeqCst);
            }
        }
        sleep(random.time(5 * SECOND)).await;
        book.lock().look(&host);
        assert!(!host.machines.shared_a_disk(), "two machines with one disk");
        assert!(host.machines.now() <= places);
        while let Some(done) = visitors.try_join_next() {
            done.unwrap();
        }
    }
    while let Some(done) = visitors.join_next().await {
        done.unwrap();
    }

    // Everything is well again: nothing hangs, and all have their data.
    host.behave(Behaviour::default());
    for env in &envs {
        let last = &env.deployments.last().unwrap().0;
        let sql = format!(
            "UPDATE site_environments SET active_id = {last} WHERE id = {}",
            env.id
        );
        s.p.h.sql(&sql).await;
    }
    book.lock().offline.clear();
    sleep(40 * SECOND).await;
    // A preview never takes the place of production, so those go last.
    for env in &envs {
        apps.restart(current(&s, env).await.unwrap().id);
    }
    sleep(20 * SECOND).await;
    let (previews, production): (Vec<_>, Vec<_>) = envs.iter().partition(|env| env.preview);
    for env in previews.into_iter().chain(production) {
        let app = current(&s, env).await.unwrap();
        apps.restart(app.id);
        let patience = Instant::now() + 180 * SECOND;
        let opened = loop {
            let opened = apps.open(&app, Instant::now() + 60 * SECOND).await;
            // Others were in use a moment ago.
            if opened.is_err() && Instant::now() < patience {
                sleep(3 * SECOND).await;
                continue;
            }
            break opened;
        };
        assert!(
            opened.is_ok(),
            "{:?} {:?}\n{}",
            opened.err(),
            apps.status(app.id),
            s.p.log(&app)
        );
        book.lock().look(&host);
    }
    let background = &f.state.background;
    background.stop();
    let served = background.serve(
        async {
            background.closed().await;
            Ok::<_, std::io::Error>(())
        },
        Signals::new().unwrap(),
        30 * SECOND,
    );
    served.await.unwrap();
    assert_eq!(host.machines.now(), 0);
    ended.store(true, Ordering::SeqCst);
    clock.await.unwrap();
    let book = book.lock();
    println!(
        "seed {seed}, {places} places: {} starts, {} with what was stored before, {} writes, {} began when offline",
        book.looked, book.kept, book.count, book.started_offline
    );
}

/// One round, as a process has some caches that a second one would find. For a real search, set
/// `SHELTER_APP_SEED` to one number after the other.
#[tokio::test]
async fn random_versions_find_what_was_stored_last() {
    let seed = std::env::var("SHELTER_APP_SEED");
    round(seed.map_or(1, |seed| seed.parse().unwrap())).await;
}

#[path = "app_change_random.rs"]
mod changes;
