//! Random deploys with a try, rollbacks with and without data, restores and backups, while the store fails, the disk
//! is full, and changes are cut off at any step ([`crate::server::app_change`]).
//!
//! Whatever happens: a program finds what was stored last, or what the backup has that was restored last. What a
//! change replaces is in a backup, and what another version gets, too. A try never gets the real disk or a host.

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::AtomicUsize;

use sea_orm::EntityTrait as _;
use tokio::sync::Notify;

use super::super::fake_apps::read_disk;
use super::*;
use crate::AppState;
use crate::server::app_access::Version;
use crate::server::app_change::{self, Change};
use crate::server::app_data;
use crate::server::entities::{project, project_app_backup, project_app_data, user};
use crate::server::enums::BackupKind;

/// The production of a project.
struct Production {
    model: project::Model,
    env: Env,
    /// All its versions, some without data.
    versions: Vec<Deployed>,
}

/// What is known of the data of a project.
#[derive(Default)]
struct Data {
    /// `None` before the first start.
    now: Option<String>,
    /// All that it ever had.
    had: HashSet<String>,
    /// The version that had it last, since the last restore.
    last: Option<i64>,
    /// Who has it, also after a restore, and what each one had when it lost it.
    owner: Option<i64>,
    lost: HashMap<i64, String>,
}

#[derive(Default)]
struct Known {
    looked: usize,
    count: u64,
    of: Vec<Data>,
    /// The texts of all backups that were ever seen.
    backups: BTreeMap<String, (usize, String)>,
    /// Those of a preview, by their paths.
    previews: HashMap<PathBuf, String>,
    /// What another version got, with its project. A backup has to have it.
    taken: Vec<(usize, String)>,
    done: BTreeMap<String, usize>,
    /// What happened to the data, in order.
    trace: Vec<String>,
}

impl Known {
    fn note(&mut self, what: impl Into<String>) {
        *self.done.entry(what.into()).or_default() += 1;
    }
}

struct World {
    state: AppState,
    apps: Apps,
    host: Arc<FakeApps>,
    random: Arc<Random>,
    known: Mutex<Known>,
    productions: Vec<Production>,
    admin: user::Model,
}

/// The change that a task does.
#[derive(Clone)]
struct Doing {
    production: usize,
    /// The text that its data gets.
    text: Option<String>,
    /// The version that has it then.
    version: Option<i64>,
    /// The step at which it is cut off.
    ends_at: Option<usize>,
    steps: Arc<AtomicUsize>,
    ended: Arc<Notify>,
}

tokio::task_local! {
    static DOING: Doing;
}

impl World {
    fn production_of(&self, package: &str) -> Option<(usize, i64)> {
        self.productions
            .iter()
            .enumerate()
            .find_map(|(index, production)| {
                let version = production
                    .versions
                    .iter()
                    .find(|version| version.package == package)?;
                Some((index, version.id))
            })
    }

    /// Each machine since the last look had what it should.
    fn look(&self) -> parking_lot::MutexGuard<'_, Known> {
        let mut known = self.known.lock();
        let vms = self.host.vms.lock();
        for vm in vms.iter().skip(known.looked) {
            known.looked += 1;
            let (Some(disk), Some(data)) = (&vm.provided.disk, &vm.data) else {
                assert!(!vm.app.data, "an app with data got no disk");
                continue;
            };
            let name = disk.path.file_name().unwrap().to_str().unwrap();
            if vm.provided.trial {
                let (index, _) = self.production_of(&vm.package).expect("a try of a preview");
                assert!(name.starts_with("tmp-"), "a try got {name}");
                assert!(vm.provided.hosts.is_empty() && !vm.provided.preview);
                let had = &known.of[index].had;
                assert!(
                    data == "empty" || had.contains(data),
                    "a try got {data}, which its project never had"
                );
                known.note("tries");
                continue;
            }
            assert!(!vm.tried, "a try without a word of it");
            if vm.provided.preview {
                assert!(name.starts_with("preview-"), "a preview got {name}");
                match known.previews.get(&disk.path) {
                    Some(stored) if stored == data => {}
                    stored => assert!(data == "empty", "{name}: {data}, not {stored:?}"),
                }
                known.previews.insert(disk.path.clone(), data.clone());
                continue;
            }
            assert!(!name.contains('-'), "production got {name}");
            let (index, id) = self.production_of(&vm.package).unwrap();
            let of = &mut known.of[index];
            let expected = of.now.get_or_insert_with(|| "empty".into()).clone();
            assert_eq!(*data, expected, "project {index}, version {id}");
            let line = format!(
                "p{index}: version {id} starts on {expected}, owner {:?}",
                of.owner
            );
            if let Some(owner) = of.owner.filter(|owner| *owner != id) {
                of.lost.insert(owner, expected.clone());
            }
            of.owner = Some(id);
            if of.last.is_some_and(|last| last != id) {
                known.taken.push((index, expected));
                known.note("starts of another version");
            }
            known.of[index].last = Some(id);
            known.trace.push(line);
            known.note("starts");
        }
        drop(vms);
        known
    }

    fn write(&self, vm: &FakeVm) {
        let mut known = self.look();
        let Some(disk) = vm.provided.disk.as_ref().filter(|_| vm.is_there()) else {
            return;
        };
        known.count += 1;
        let text = known.count.to_string();
        vm.store(&text);
        if vm.provided.preview {
            known.previews.insert(disk.path.clone(), text);
            return;
        }
        let (index, _) = self.production_of(&vm.package).unwrap();
        known.of[index].had.insert(text.clone());
        known.of[index].now = Some(text);
    }

    /// Reads the backups that are new. Gives those that are there now.
    async fn read_backups(&self) -> Vec<(usize, String)> {
        let rows = project_app_backup::Entity::find()
            .all(&self.state.db)
            .await
            .unwrap();
        let mut there = Vec::new();
        for row in rows {
            let id = row.id.to_string();
            let found = self.known.lock().backups.get(&id).cloned();
            if let Some(found) = found {
                there.push(found);
                continue;
            }
            // It can go or be stored meanwhile, or the store fails.
            let Ok(path) = self.apps.disks().unwrap().backups.unpack(&row).await else {
                continue;
            };
            let text = read_disk(&path);
            let of = |production: &Production| production.model.id == row.project_id;
            let index = self.productions.iter().position(of).unwrap();
            let mut known = self.look();
            let is_known = text == "empty" || known.of[index].had.contains(&text);
            assert!(is_known, "a backup of project {index} has {text}");
            known
                .trace
                .push(format!("p{index}: backup {:?} {id} has {text}", row.kind));
            known.backups.insert(id, (index, text.clone()));
            known.note(match row.kind {
                BackupKind::Time => "backups by time",
                _ => "backups before a change",
            });
            there.push((index, text));
        }
        there
    }

    /// At each step of a change.
    async fn step(&self, step: &'static str, doing: Doing) {
        let there = self.read_backups().await;
        if step == "switched" {
            let mut known = self.look();
            let of = &mut known.of[doing.production];
            let new = doing.text.clone().expect("only new data is switched to");
            let old = of.now.replace(new.clone());
            of.had.insert(new);
            of.last = None;
            if let (Some(owner), Some(old)) = (of.owner, &old) {
                of.lost.insert(owner, old.clone());
            }
            let line = format!(
                "p{}: switched from {old:?} of {:?} to {:?} of {:?}",
                doing.production, of.owner, of.now, doing.version
            );
            of.owner = doing.version;
            known.trace.push(line);
            if let Some(old) = old {
                let is_saved = there.contains(&(doing.production, old.clone()));
                assert!(
                    is_saved,
                    "project {}: {old} was replaced and is in no backup",
                    doing.production
                );
            }
            known.note("data replaced");
        }
        // Copies of a large disk take a while.
        sleep(self.random.some(2, 10 * SECOND)).await;
        let at = doing.steps.fetch_add(1, Ordering::SeqCst);
        if doing.ends_at == Some(at) {
            self.known.lock().note(format!("cut off after {step}"));
            doing.ended.notify_one();
            std::future::pending::<()>().await;
        }
    }

    /// Restores a backup, or rolls back with or without data.
    async fn change(self: Arc<Self>) {
        let random = &self.random;
        let index = random.below(self.productions.len() as u64) as usize;
        let production = &self.productions[index];
        let untried = random.one_in(4);
        let mut before = None;
        let (version, backup, puts_online) = if random.one_in(2) {
            let rows = project_app_backup::Entity::find()
                .all(&self.state.db)
                .await
                .unwrap();
            let mut rows: Vec<_> = rows
                .into_iter()
                .filter(|row| row.project_id == production.model.id)
                .collect();
            if rows.is_empty() {
                return;
            }
            let row = rows.swap_remove(random.below(rows.len() as u64) as usize);
            let online = self.online(production).await;
            (online.filter(|version| version.app.data), Some(row), None)
        } else {
            let version =
                &production.versions[random.below(production.versions.len() as u64) as usize];
            if !version.app.data {
                return;
            }
            let backup = if random.one_in(2) {
                let had = |world: &Self| {
                    let known = world.look();
                    let of = &known.of[index];
                    match of.owner == Some(version.id) {
                        true => (of.owner, of.now.clone()),
                        false => (of.owner, of.lost.get(&version.id).cloned()),
                    }
                };
                let first = had(self.as_ref());
                let row = app_change::before(&self.state, &production.model.id, version.id).await;
                self.read_backups().await;
                let expected = had(self.as_ref());
                match row {
                    Ok(row) => {
                        if first == expected
                            && let (Some(row), Some(text)) = (&row, &expected.1)
                        {
                            let mut known = self.known.lock();
                            if let Some((_, got)) = known.backups.get(row.id.as_str()).cloned() {
                                if got != *text {
                                    let mark = format!("p{index}: ");
                                    println!(
                                        "{}",
                                        known
                                            .trace
                                            .iter()
                                            .filter(|line| line.starts_with(&mark))
                                            .cloned()
                                            .collect::<Vec<_>>()
                                            .join("\n")
                                    );
                                    println!(
                                        "asked for version {}, got {} {got}",
                                        version.id, row.id
                                    );
                                }
                                assert_eq!(got, *text, "what version {} had before", version.id);
                                known.note("before: right");
                            }
                        }
                        if row.is_none() {
                            if first == expected {
                                assert_eq!(
                                    expected.0,
                                    Some(version.id),
                                    "whose data is that of today"
                                );
                            }
                            before = Some(version.id);
                        }
                        row
                    }
                    Err(why) => {
                        if first == expected && expected.1.is_some() {
                            self.known
                                .lock()
                                .note(format!("before: {}", &why.message[..24]));
                        }
                        return;
                    }
                }
            } else {
                None
            };
            (Some(version.clone()), backup, Some(self.admin.clone()))
        };
        self.read_backups().await;
        let text = match &backup {
            None => None,
            // One that could not be read so far.
            Some(row) => match self.known.lock().backups.get(row.id.as_str()) {
                Some((_, text)) => Some(text.clone()),
                None => return,
            },
        };
        let kind = match (&backup, &puts_online) {
            (Some(_), None) => "restore",
            (Some(_), Some(_)) => "rollback with data",
            _ => "rollback",
        };
        let doing = Doing {
            production: index,
            text,
            version: version.as_ref().map(|version| version.id),
            ends_at: random.one_in(5).then(|| random.below(8) as usize),
            steps: Arc::default(),
            ended: Arc::default(),
        };
        let ended = doing.ended.clone();
        let change = Change {
            project: production.model.clone(),
            version,
            puts_online,
            own_data: before.is_some(),
            backup,
            untried,
            by: self.admin.id.clone(),
        };
        let began = Instant::now();
        let changed = DOING.scope(doing, async {
            tokio::select! {
                done = app_change::change(&self.state, change) => done.map_err(|error| error.message.to_string()),
                () = ended.notified() => Err("cut off".into()),
            }
        });
        let changed = changed.await;
        // The try, the stop, and the backup that another version waits for.
        assert!(
            began.elapsed() < 400 * SECOND,
            "{kind} took {:?}: {changed:?}",
            began.elapsed()
        );
        let is_done = changed.is_ok();
        let how = match changed {
            Ok(()) => "done".to_owned(),
            Err(why) => why.chars().take(60).collect(),
        };
        let mut known = self.look();
        known.note(format!("{kind}: {how}"));
        if let (Some(version), true) = (before, is_done) {
            // Who had it when it went online. It may have started since.
            let is_own = known.of[index].owner == Some(version);
            assert!(is_own, "version {version} has the data of another one");
            known.note("before, with the data of today");
        }
    }

    async fn online(&self, production: &Production) -> Option<Deployed> {
        let id = "SELECT active_id FROM site_environments WHERE id = ?";
        let id: Option<Option<i64>> = scalar(&self.state.db, id, [production.env.id.into()])
            .await
            .unwrap();
        let id = id.flatten()?;
        production
            .versions
            .iter()
            .find(|version| version.id == id)
            .cloned()
    }

    async fn put_online(&self, env: i64, id: Option<i64>) {
        let sql = "UPDATE site_environments SET active_id = ? WHERE id = ?";
        super::super::execute(&self.state.db, sql, [id.into(), env.into()]).await;
    }

    /// Tries a version and puts it online, as the end of a job does.
    async fn deploy(self: Arc<Self>) {
        let random = &self.random;
        let production = &self.productions[random.below(self.productions.len() as u64) as usize];
        let version =
            production.versions[random.below(production.versions.len() as u64) as usize].clone();
        let of = Version::Trunk {
            project: production.model.id.clone(),
            commit: "commit".into(),
        };
        let sent = std::path::Path::new("closure");
        let tried = self
            .apps
            .try_out(version.project, &of, &version.app, &version.package, sent);
        let limit = if random.one_in(6) {
            random.time(30 * SECOND)
        } else {
            300 * SECOND
        };
        let Ok(tried) = tokio::time::timeout(limit, tried).await else {
            assert!(limit < 300 * SECOND, "a try never ended");
            return;
        };
        let how = match tried {
            Ok(()) => {
                self.put_online(production.env.id, Some(version.id)).await;
                "done".to_owned()
            }
            Err(why) => why.chars().take(60).collect(),
        };
        self.look().note(format!("deploy: {how}"));
    }

    async fn visitor(self: Arc<Self>, app: Deployed) {
        let wait = if self.random.one_in(3) { 3 } else { 90 } * SECOND;
        let deadline = Instant::now() + wait;
        let opened = self.apps.open(&app, deadline).await;
        assert!(
            Instant::now() <= deadline + 3 * SECOND,
            "{:?}",
            opened.err()
        );
        let Ok(connection) = opened else { return };
        let vm = {
            let vms = self.host.vms.lock();
            let own = vms
                .iter()
                .rev()
                .find(|vm| vm.package == app.package && !vm.tried && vm.is_there());
            own.cloned()
        };
        for wait in [Duration::ZERO, self.random.time(20 * SECOND)] {
            sleep(wait).await;
            if let Some(vm) = &vm {
                self.write(vm);
            }
        }
        drop(connection);
    }

    /// Lets the backups be older, and does what the server does every five minutes.
    async fn back_up(&self) {
        for column in ["created_at", "tested_at"] {
            let sql = format!(
                "UPDATE project_app_backups SET {column} = strftime('%Y-%m-%d %H:%M:%f+00:00', {column}, '-6 hours')"
            );
            super::super::execute(&self.state.db, &sql, []).await;
        }
        self.apps.back_up().await;
    }
}

/// Lets the store fail, or work again.
fn break_store(state: &AppState, broken: bool) {
    let assets = state.data_dir.join("assets");
    let away = assets.with_extension("away");
    if broken {
        std::fs::rename(&assets, &away).unwrap();
        std::fs::write(&assets, "").unwrap();
    } else {
        std::fs::remove_file(&assets).unwrap();
        std::fs::rename(&away, &assets).unwrap();
    }
}

async fn round(seed: u64) {
    let random = Arc::new(Random(Mutex::new(seed)));
    let places = [1, 2, 3, 4][(seed % 4) as usize];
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
    s.p.propose_app(&f.carol, &trunk, (5, "a5"), DATA).await;
    s.p.h.run().await;
    let envs = environments(&s).await;
    let (previews, production): (Vec<Env>, Vec<Env>) =
        envs.into_iter().partition(|env| env.preview);
    let mut productions = Vec::new();
    for (env, path) in production
        .into_iter()
        .zip(["alice/random", "alice/b", "alice/c"])
    {
        let model = crate::server::access::maintained(&f.state, &f.dave.user, path, "no")
            .await
            .unwrap();
        let mut versions = Vec::new();
        for (id, _) in &env.deployments {
            let sql = format!(
                "UPDATE site_environments SET active_id = {id} WHERE id = {}",
                env.id
            );
            s.p.h.sql(&sql).await;
            versions.push(current(&s, &env).await.unwrap());
        }
        assert!(
            versions.len() == 4 && versions.iter().filter(|version| version.app.data).count() == 3
        );
        productions.push(Production {
            model,
            env,
            versions,
        });
    }
    let host = s.p.h.apps.clone();
    let apps = s.p.apps().clone();
    let known = Known {
        // Those of the pushes.
        looked: host.vms.lock().len(),
        of: productions.iter().map(|_| Data::default()).collect(),
        ..Known::default()
    };
    let world = Arc::new(World {
        state: f.state.clone(),
        apps: apps.clone(),
        host: host.clone(),
        random: random.clone(),
        known: Mutex::new(known),
        productions,
        admin: f.dave.user.clone(),
    });
    let steps: app_data::Steps = Arc::new({
        let world = Arc::downgrade(&world);
        move |step| {
            let (world, doing) = (world.upgrade().unwrap(), DOING.try_with(Doing::clone));
            Box::pin(async move {
                // The start of an app that makes a backup is no change.
                if let Ok(doing) = doing {
                    world.step(step, doing).await;
                }
            })
        }
    });
    *apps.disks().unwrap().steps.lock() = Some(steps);
    let ended = Arc::new(AtomicBool::new(false));
    let clock = tokio::spawn({
        let ended = ended.clone();
        async move {
            while !ended.load(Ordering::SeqCst) {
                sleep(Duration::from_millis(5)).await;
                pass(Duration::from_millis(250)).await;
            }
        }
    });

    let calm = Arc::new(AtomicBool::new(false));
    let keeper = tokio::spawn({
        let (world, calm) = (world.clone(), calm.clone());
        async move {
            while !calm.load(Ordering::SeqCst) {
                sleep(world.random.time(25 * SECOND)).await;
                world.back_up().await;
            }
        }
    });
    let mut tasks = JoinSet::new();
    let end = Instant::now() + 400 * SECOND;
    let mut store_is_broken = false;
    while Instant::now() < end {
        host.behave(random.behaviour());
        let production = &world.productions[random.below(3) as usize];
        match random.below(30) {
            0..13 => {
                let app = match random.one_in(6) {
                    true => current(&s, &previews[0]).await,
                    false => world.online(production).await,
                };
                for _ in 0..if random.one_in(8) { 6 } else { 1 } {
                    if let Some(app) = app.clone() {
                        tasks.spawn(world.clone().visitor(app));
                    }
                }
            }
            // Someone who asked before.
            13 => {
                let app = production.versions[random.below(4) as usize].clone();
                tasks.spawn(world.clone().visitor(app));
            }
            14..17 => drop(tasks.spawn(world.clone().deploy())),
            17..23 => drop(tasks.spawn(world.clone().change())),
            23 => {
                // Untried, as if no place was free, or production is off.
                let next = production
                    .versions
                    .get(random.below(5) as usize)
                    .map(|version| version.id);
                world.put_online(production.env.id, next).await;
            }
            24 | 25 => {
                if let Some(app) = world.online(production).await {
                    apps.restart(app.id);
                }
            }
            26 => s.sweep(Duration::ZERO).await,
            27 | 28 => {
                store_is_broken = !store_is_broken;
                break_store(&f.state, store_is_broken);
            }
            _ => {
                s.free.store(0, Ordering::SeqCst);
                sleep(random.time(15 * SECOND)).await;
                s.free.store(100 * GIB, Ordering::SeqCst);
            }
        }
        sleep(random.time(4 * SECOND)).await;
        let there = world.read_backups().await;
        {
            let mut known = world.look();
            // What another version got has been in a backup.
            let taken = std::mem::take(&mut known.taken);
            for (index, text) in taken {
                let is_saved = known
                    .backups
                    .values()
                    .any(|(of, saved)| (*of, saved) == (index, &text));
                // It can have come between the look at the backups and now.
                if !is_saved {
                    known.note("backup seen late");
                    known.taken.push((index, text));
                }
            }
            assert!(
                known.taken.len() < 8,
                "without a backup: {:?}, there are {there:?}",
                known.taken
            );
        }
        assert!(!host.machines.shared_a_disk(), "two machines with one disk");
        assert!(host.machines.now() <= places);
        while let Some(done) = tasks.try_join_next() {
            done.unwrap();
        }
    }

    // Everything is well again.
    if store_is_broken {
        break_store(&f.state, false);
    }
    host.behave(Behaviour::default());
    while let Some(done) = tasks.join_next().await {
        done.unwrap();
    }
    calm.store(true, Ordering::SeqCst);
    keeper.await.unwrap();
    for production in &world.productions {
        world
            .put_online(production.env.id, Some(production.versions[3].id))
            .await;
        for version in &production.versions {
            apps.restart(version.id);
        }
    }
    apps.restart(current(&s, &previews[0]).await.unwrap().id);
    sleep(40 * SECOND).await;
    let open = async |app: &Deployed| {
        apps.restart(app.id);
        let patience = Instant::now() + 240 * SECOND;
        loop {
            match apps.open(app, Instant::now() + 60 * SECOND).await {
                Ok(_) => return,
                Err(_) if Instant::now() < patience => sleep(3 * SECOND).await,
                Err(why) => panic!("{why:?} {:?}\n{}", apps.status(app.id), s.p.log(app)),
            }
        }
    };
    let mut restored = 0;
    for (index, production) in world.productions.iter().enumerate() {
        let version = &production.versions[3];
        open(version).await;
        drop(world.look());
        world.back_up().await;
        // Each backup has what it should, up to three.
        let rows = project_app_backup::Entity::find()
            .all(&f.state.db)
            .await
            .unwrap();
        let rows: Vec<_> = rows
            .into_iter()
            .filter(|row| row.project_id == production.model.id)
            .collect();
        assert!(
            rows.iter().all(|row| row.verified_at.is_some()),
            "a copy still waits"
        );
        world.read_backups().await;
        for row in rows.into_iter().take(3) {
            let again = project_app_backup::Entity::find_by_id(row.id.clone())
                .one(&f.state.db)
                .await
                .unwrap();
            let Some(row) = again else {
                world.known.lock().note("replaced by newer ones");
                continue;
            };
            let text = world.known.lock().backups[row.id.as_str()].1.clone();
            let change = Change {
                project: production.model.clone(),
                version: Some(version.clone()),
                puts_online: None,
                own_data: false,
                backup: Some(row),
                untried: random.one_in(2),
                by: f.dave.user.id.clone(),
            };
            let doing = Doing {
                production: index,
                text: Some(text),
                version: Some(version.id),
                ends_at: None,
                steps: Arc::default(),
                ended: Arc::default(),
            };
            match DOING
                .scope(doing, app_change::change(&f.state, change))
                .await
            {
                Ok(()) => {
                    open(version).await;
                    drop(world.look());
                    restored += 1;
                }
                // It made room for newer ones, or idle apps have the places.
                Err(why) => {
                    assert!(
                        !why.message.contains("can't be read"),
                        "a backup that is there can't be read"
                    );
                    world
                        .known
                        .lock()
                        .note(format!("last restore: {}", why.message));
                }
            }
        }
    }
    let rows = project_app_data::Entity::find()
        .all(&f.state.db)
        .await
        .unwrap();
    let name = |path: &PathBuf| path.file_name().unwrap().to_str().unwrap().to_owned();
    let is_unfinished = |path: &PathBuf| name(path).starts_with("tmp-");
    // A thread that made one when its work was cut off still has to end.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while s.files().iter().any(is_unfinished) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
        tokio::task::yield_now().await;
    }
    let files = s.files();
    assert!(!files.iter().any(is_unfinished), "{files:?}");
    for row in &rows {
        assert!(files.iter().any(|path| name(path) == row.disk));
    }
    let named: HashSet<&str> = rows.iter().map(|row| &*row.disk).collect();
    let strays = files.iter().filter(|path| {
        let name = name(path);
        !name.contains('-') && !name.ends_with(".unused") && !named.contains(&*name)
    });
    let strays = strays.count();

    *apps.disks().unwrap().steps.lock() = None;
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
    let known = world.known.lock();
    println!(
        "seed {seed}, {places} places, {restored} restored at the end, {strays} disks without a row"
    );
    for (what, count) in &known.done {
        println!("  {count:>4} {what}");
    }
}

/// One round, as a process has some caches that a second one would find. For a real search, set
/// `SHELTER_APP_SEED` to one number after the other.
#[tokio::test]
async fn random_changes_lose_nothing() {
    let seed = std::env::var("SHELTER_APP_SEED");
    round(seed.map_or(1, |seed| seed.parse().unwrap())).await;
}
