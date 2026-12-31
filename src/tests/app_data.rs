//! The stored data of apps ([`crate::server::app_data`]), from a push to the disk of a virtual machine that is
//! none. A disk has a text at its start: what the program stored last.

use std::os::unix::fs::MetadataExt as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use parking_lot::Mutex;
use sea_orm::EntityTrait as _;
use serde_json::json;
use shelter_effects::app::AppEnd;
use shelter_proto::pb;
use treat::axum::http::StatusCode;

use super::app_access::Project;
use super::app_change::{backups, two_versions};
use super::app_data_random::{copy_production, current, environments};
use super::fake_apps::{Behaviour, FakeVm, read_disk, write_disk};
use super::objects::Objects;
use super::runner::SYSTEM;
use super::site_apps::{APP, apps};
use super::site_deployments::Hosted;
use super::visibility::set_visibility;
use super::{execute, hurried, push_request, update};
use crate::server::app_change;
use crate::server::app_data::{self, Disks};
use crate::server::background::Signals;
use crate::server::entities::project_app_data;
use crate::server::enums::ProjectVisibility::{Private, Public};
use crate::server::project_data::ProjectFiles;
use crate::server::query::scalar;
use crate::server::site_apps::{AppPhase, Apps, Deployed, Unavailable};
use crate::server::storage::{ProjectPath, Storage};
use crate::server::{projects, sites};

pub(super) const DATA: &str = "[app]\ndata = true\n";
const SECOND: Duration = Duration::from_secs(1);
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
pub(super) const GIB: u64 = 1 << 30;
const NO_DATA: &str = "This server stores no data of apps.";
const NO_ROOM: &str = "This server has no room for the data of another app.";
const MISSING: &str = "The data of the app is missing on this server. Restore a backup.";

/// A project on a server with so many places, and with `budget` MiB for data.
pub(super) struct Server {
    pub(super) p: Project,
    pub(super) free: Arc<AtomicU64>,
}

pub(super) async fn server(path: &'static str, places: usize, budget: Option<u32>) -> Server {
    server_with(path, places, budget, false).await
}

/// The same, and with `network` its apps reach hosts.
pub(super) async fn server_with(
    path: &'static str,
    places: usize,
    budget: Option<u32>,
    network: bool,
) -> Server {
    server_on(path, places, budget, network, None).await
}

/// The same, with the backups in `storage`.
pub(super) async fn server_on(
    path: &'static str,
    places: usize,
    budget: Option<u32>,
    network: bool,
    storage: Option<Arc<Storage>>,
) -> Server {
    let free = Arc::new(AtomicU64::new(100 * GIB));
    let left = free.clone();
    let on = Hosted::on_server(path, apps(), move |state, host| {
        let apps = Apps::new(SYSTEM, places, host.clone(), state.background.clone());
        let apps = apps.with_network(network);
        let Some(budget) = budget else {
            return Some(apps);
        };
        let disks = Disks::new(
            state.db.clone(),
            state.data_dir.clone(),
            storage.unwrap_or_else(|| state.registry.shared_storage()),
            state.secrets.clone(),
            budget,
        );
        let disks = disks.with_free(Arc::new(move |_| Ok(left.load(Ordering::SeqCst))));
        Some(apps.with_data(disks))
    });
    Server {
        p: Project::of(on.await).await,
        free,
    }
}

impl Server {
    /// Pushes `config` to trunk with the flake `a<seed>`, and runs its job.
    pub(super) async fn push(&self, seed: u8, config: &str, parent: Option<&str>) -> String {
        let flake = format!("a{seed}");
        let commit = self.p.h.configure(seed, &flake, config, parent).await;
        self.p.h.run().await;
        commit
    }

    /// Opens production.
    pub(super) async fn visit(&self) -> Arc<FakeVm> {
        self.p.visit(&self.p.production().await).await
    }

    pub(super) async fn row(&self) -> Option<project_app_data::Model> {
        let rows = project_app_data::Entity::find();
        rows.one(&self.p.h.r.f.state.db).await.unwrap()
    }

    /// Each start that was no try.
    fn starts(&self) -> usize {
        self.p
            .h
            .apps
            .vms
            .lock()
            .iter()
            .filter(|vm| !vm.tried)
            .count()
    }

    /// The names of the files with data, in order.
    pub(super) fn files(&self) -> Vec<PathBuf> {
        let root = ProjectFiles::AppData.root(&self.p.h.r.f.state.data_dir);
        let mut files = Vec::new();
        for project in std::fs::read_dir(root).into_iter().flatten() {
            let project = project.unwrap().path();
            // Beside them is the mark of the database.
            if !project.is_dir() {
                continue;
            }
            let entries = std::fs::read_dir(project).unwrap();
            files.extend(entries.map(|entry| entry.unwrap().path()));
        }
        files.sort();
        files
    }

    fn previews(&self) -> usize {
        let is_preview = |path: &PathBuf| path.to_str().unwrap().contains("/preview-");
        self.files().into_iter().filter(is_preview).count()
    }

    pub(super) async fn sweep(&self, later: Duration) {
        let state = &self.p.h.r.f.state;
        app_data::sweep(state, SystemTime::now() + later)
            .await
            .unwrap();
    }

    /// Why the newest deployment failed.
    pub(super) async fn failure(&self) -> Option<String> {
        let sql = "SELECT reason FROM site_deployments WHERE state = 'failed' ORDER BY id DESC";
        scalar(&self.p.h.r.f.state.db, sql, []).await.unwrap()
    }

    /// Opens `app`, which doesn't start, and gives the reason.
    pub(super) async fn refusal(&self, app: &Deployed) -> String {
        let opened = self.p.open(app).await;
        assert!(
            matches!(opened, Err(Unavailable::Failed { .. })),
            "{opened:?}"
        );
        let status = self.p.apps().status(app.id);
        assert_eq!(status.state, AppPhase::Failed);
        status.reason.unwrap()
    }

    /// Adds a commit with the flake `a<seed>` to the proposal of `bookmark`, whose head is `parent`.
    async fn amend(&self, bookmark: &str, seed: u8, parent: &str) -> String {
        let f = &self.p.h.r.f;
        let parent = Bytes::from(hex::decode(parent).unwrap());
        let mut objects = Objects::new();
        let flake = format!("a{seed}");
        let files = [("flake.nix", &*flake), ("shelter.toml", DATA)];
        let commit = objects.commit_files(seed, &[&parent], "more", &files);
        let moved = update(bookmark, Some(&parent), Some(&commit));
        let request = push_request(objects.finish(), vec![moved]);
        assert!(f.push_as(&f.carol, request).await.accepted);
        self.p.h.run().await;
        hex::encode(commit)
    }

    async fn roll_back(&self, deployment: i64) -> Result<(), String> {
        let f = &self.p.h.r.f;
        let back = sites::roll_back(&f.state, &f.alice.user, f.path, deployment).await;
        back.map(drop).map_err(|error| error.message.to_string())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            assert!(!self.p.h.apps.machines.shared_a_disk());
        }
    }
}

#[tokio::test]
async fn a_server_without_a_budget_stores_no_data() {
    let s = server("alice/none", 4, None).await;
    let first = s.push(1, APP, None).await;
    let old = s.p.production().await;
    s.push(2, DATA, Some(&first)).await;
    assert_eq!(s.failure().await.as_deref(), Some(NO_DATA));
    assert_eq!(s.p.production().await.id, old.id);
    let vm = s.visit().await;
    assert!(vm.provided.disk.is_none());
    s.p.h
        .sql("DELETE FROM site_deployments WHERE state = 'failed'")
        .await;
    let f = &s.p.h.r.f;
    s.p.propose_app(&f.carol, &first, (3, "a3"), DATA).await;
    s.p.h.run().await;
    assert_eq!(s.failure().await.as_deref(), Some(NO_DATA));

    // The option was taken away while it was online.
    let config = "UPDATE site_deployments SET app = json_set(app, '$.data', json('true'))
                  WHERE state = 'ready'";
    s.p.h.sql(config).await;
    let app = s.p.production().await;
    s.p.apps().restart(app.id);
    assert_eq!(s.refusal(&app).await, NO_DATA);
    assert_eq!(s.roll_back(app.id).await, Err(NO_DATA.to_owned()));
    assert_eq!((s.files().len(), s.row().await), (0, None));
}

#[tokio::test]
async fn no_push_or_setting_loses_the_data_of_production() {
    let s = server("alice/keeps", 4, Some(4096)).await;
    let f = &s.p.h.r.f;
    let first = s.push(1, DATA, None).await;
    // A push alone needs no disk.
    assert_eq!((s.files().len(), s.row().await), (0, None));
    let vm = s.visit().await;
    assert_eq!(vm.data.as_deref(), Some("empty"));
    let disk = vm.provided.disk.clone().unwrap();
    assert_eq!(disk.size_mib, 1024);
    let meta = disk.path.metadata().unwrap();
    assert_eq!((meta.len(), meta.mode() & 0o777), (GIB, 0o600));
    for dir in disk.path.ancestors().skip(1).take(2) {
        assert_eq!(dir.metadata().unwrap().mode() & 0o777, 0o700, "{dir:?}");
    }
    vm.store("one");
    let old = s.p.production().await;
    let row = s.row().await.unwrap();
    assert_eq!(row.last_commit.as_deref(), Some(&*first));
    assert_eq!(row.last_deployment, Some(old.id));

    let expect = async |stored: &str, then: &str| {
        let vm = s.visit().await;
        assert_eq!(vm.data.as_deref(), Some(stored));
        assert_eq!(vm.provided.disk.as_ref().unwrap().path, disk.path);
        vm.store(then);
    };
    // It restarts, ends by itself, and gets another version.
    s.p.apps().restart(old.id);
    expect("one", "two").await;
    s.p.h.apps.last().end(AppEnd::Exited(1));
    s.p.wait().await;
    expect("two", "three").await;
    let second = s.push(2, DATA, Some(&first)).await;
    expect("three", "four").await;
    let row = s.row().await.unwrap();
    assert_eq!(row.last_commit.as_deref(), Some(&*second));
    s.roll_back(old.id).await.unwrap();
    expect("four", "five").await;

    // It stores none for a while, or is a site.
    let third = s.push(3, APP, Some(&second)).await;
    assert_eq!(s.visit().await.data, None);
    let fourth = s.push(4, "[site]\n", Some(&third)).await;
    s.p.h.all_stop().await;
    s.sweep(30 * DAY).await;
    let fifth = s.push(5, DATA, Some(&fourth)).await;
    expect("five", "six").await;

    // Production goes off and on, and the project gets another name and other readers.
    s.p.h.switch(false).await.unwrap();
    s.p.h.all_stop().await;
    s.sweep(30 * DAY).await;
    s.p.h.switch(true).await.unwrap();
    s.push(6, DATA, Some(&fifth)).await;
    expect("six", "seven").await;
    set_visibility(&f.state, f.path, Private).await;
    s.p.apps().restart(s.p.production().await.id);
    expect("seven", "eight").await;
    set_visibility(&f.state, f.path, Public).await;
    let moved = pb::UpdateProjectRequest {
        path: Some("alice/moved".into()),
        ..Default::default()
    };
    let path = ProjectPath::parse(f.path).unwrap();
    projects::update(&f.state, &path, Ok(None), moved)
        .await
        .unwrap();
    s.p.apps().restart(s.p.production().await.id);
    expect("eight", "nine").await;
    s.p.apps().back_up().await;
    assert_eq!(s.files(), std::slice::from_ref(&disk.path));

    // Only the end of the project ends it.
    super::delete_project(&f.state, "alice/moved").await;
    assert_eq!((s.files().len(), s.row().await), (0, None));
    s.p.h.all_stop().await;
}

#[tokio::test]
async fn one_machine_has_the_data_at_a_time() {
    one_at_a_time(4).await;
}

#[tokio::test]
async fn one_machine_has_the_data_and_the_only_place() {
    one_at_a_time(1).await;
}

async fn one_at_a_time(places: usize) {
    let s = server("alice/one", places, Some(4096)).await;
    s.p.h.apps.behave(Behaviour {
        boot: SECOND,
        stop: 15 * SECOND,
        ..Behaviour::default()
    });
    let first = s.push(1, DATA, None).await;
    let old = s.p.production().await;
    let visit_all = async |stored: &str, then: &str| {
        let app = s.p.production().await;
        let deadline = tokio::time::Instant::now() + 90 * SECOND;
        let visits = (0..50).map(|_| s.p.apps().open(&app, deadline));
        let opened = hurried(futures::future::join_all(visits)).await;
        assert!(opened.iter().all(Result::is_ok), "{:?}", s.p.log(&app));
        let vm = s.p.h.apps.last();
        assert_eq!(vm.data.as_deref(), Some(stored));
        assert_eq!(s.p.h.apps.machines.now(), 1);
        vm.store(then);
    };
    visit_all("empty", "one").await;
    hurried(s.push(2, DATA, Some(&first))).await;
    visit_all("one", "two").await;
    hurried(s.roll_back(old.id)).await.unwrap();
    visit_all("two", "three").await;
    s.p.apps().restart(old.id);
    visit_all("three", "four").await;
    // A try needs no disk, but a place.
    assert_eq!(s.p.h.apps.machines.most(), places.min(2));
    assert_eq!(s.starts(), 4);
    assert!(!s.p.h.apps.machines.shared_a_disk());
}

/// Stops a server with an app that takes `stop` to end and has a visitor, within `limit`. With `effect`, one runs that
/// never ends. Whether the app ended in time; if not, the log names it.
async fn ends_in_time(path: &'static str, stop: Duration, limit: Duration, effect: bool) -> bool {
    let s = server(path, 4, Some(4096)).await;
    s.push(1, DATA, None).await;
    s.p.h.apps.behave(Behaviour {
        stop,
        ..Behaviour::default()
    });
    let app = s.p.production().await;
    let deadline = tokio::time::Instant::now() + 60 * SECOND;
    let _open = s.p.apps().open(&app, deadline).await.unwrap();
    let background = s.p.h.r.f.state.background.clone();
    let (apps, cut_off) = (s.p.apps().clone(), Arc::new(Mutex::new(Vec::new())));
    let to = cut_off.clone();
    background.on_cut_off(move || {
        *to.lock() = apps.running();
        async {}
    });
    if effect {
        // It never ends.
        background.spawn_effects(std::future::pending());
    }
    background.stop();
    let closed = background.closed();
    let server = async {
        closed.await;
        Ok::<_, std::convert::Infallible>(())
    };
    let served = background.serve(server, Signals::new().unwrap(), limit);
    hurried(served).await.unwrap();
    let cut_off = cut_off.lock();
    assert!(cut_off.is_empty() || *cut_off == [app.id]);
    cut_off.is_empty()
}

/// A visitor with an open connection doesn't cost an app the time that its data needs, and the log names those that
/// need longer.
#[tokio::test]
async fn a_server_that_stops_gives_apps_time_for_their_data() {
    assert!(ends_in_time("alice/ends", 10 * SECOND, 40 * SECOND, true).await);
    assert!(!ends_in_time("alice/late", 25 * SECOND, 40 * SECOND, true).await);
}

/// The disk of the server is slow, and the operator gives it time.
#[tokio::test]
async fn an_app_that_writes_its_data_may_use_all_of_the_limit() {
    assert!(ends_in_time("alice/long", 45 * SECOND, 60 * SECOND, false).await);
}

#[tokio::test]
async fn an_app_that_writes_its_data_has_no_other_limit_when_the_server_stops() {
    let (lines, _logs) = Lines::listen();
    assert!(ends_in_time("alice/longest", 300 * SECOND, 600 * SECOND, false).await);
    assert!(!lines.warn("alice/longest", "may be lost"));
}

/// An app with data, whose stop takes `stop` as the disk of the server is slow. It stops already, for a deploy or
/// because nobody uses it.
async fn stops_long(path: &'static str, stop: Duration) -> (Server, Deployed) {
    let s = server(path, 4, Some(4096)).await;
    s.push(1, DATA, None).await;
    s.p.h.apps.behave(Behaviour {
        stop,
        ..Behaviour::default()
    });
    s.visit().await.store("one");
    s.p.h.apps.behave(Behaviour::default());
    let app = s.p.production().await;
    s.p.apps().restart(app.id);
    (s, app)
}

/// Meanwhile, visitors see that it starts, and nobody else gets the disk.
#[tokio::test]
async fn an_app_that_stops_alone_has_all_the_time_that_its_data_needs() {
    let (lines, _logs) = Lines::listen();
    let (s, app) = stops_long("alice/alone", 300 * SECOND).await;
    hurried(async {
        let began = tokio::time::Instant::now();
        let early = s.p.apps().open(&app, began + 3 * SECOND).await;
        assert_eq!(early.err(), Some(Unavailable::Starting));
        tokio::time::sleep(20 * SECOND).await;
        let status = s.p.apps().status(app.id);
        assert_eq!(status.state, AppPhase::Starting);
        assert!(status.doing.unwrap().contains("still stores"), "{status:?}");
        let said = "Its data is still being written to the disk of the server.";
        assert_eq!(s.p.log(&app).matches(said).count(), 1);

        let f = &s.p.h.r.f;
        let what = app_change::Delete {
            project: f.path.to_owned(),
        };
        let refused = app_change::delete(&f.state, &f.alice.user, f.path, &what).await;
        let refused = refused.map(drop).unwrap_err();
        assert_eq!(refused.code, "ci_busy");
        assert!(
            refused.message.contains("still stores"),
            "{}",
            refused.message
        );

        let opened = s.p.apps().open(&app, began + 400 * SECOND).await;
        opened.map(drop).unwrap();
        assert!(began.elapsed() > 290 * SECOND);
    })
    .await;
    assert_eq!(s.p.h.apps.last().data.as_deref(), Some("one"));
    assert!(!lines.warn("alice/alone", "may be lost"));
    assert!(!s.p.h.apps.machines.shared_a_disk());
}

/// It is tried on the data that the other version still stores.
#[tokio::test]
async fn a_rollback_does_not_try_a_version_on_half_of_the_data() {
    let (s, old, new, _) = two_versions("alice/half", 4).await;
    s.p.apps().restart(new.id);
    s.p.h.all_stop().await;
    s.p.h.apps.behave(Behaviour {
        stop: 300 * SECOND,
        ..Behaviour::default()
    });
    s.visit().await.store("three");
    s.p.h.apps.behave(Behaviour::default());
    s.p.apps().restart(new.id);
    let back = s.back_to(old.id, app_change::RollBackData::Keep, false);
    let refused = back.await.unwrap_err();
    assert!(refused.contains("still stores its data"), "{refused}");
    assert_eq!(s.p.production().await.id, new.id);
    // Without a try, it goes online, and starts once the data is there.
    s.back_to(old.id, app_change::RollBackData::Keep, true)
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + 400 * SECOND;
    let opened = hurried(s.p.apps().open(&old, deadline)).await;
    opened.map(drop).unwrap();
    assert_eq!(s.p.h.apps.last().data.as_deref(), Some("three"));
    assert!(!s.p.h.apps.machines.shared_a_disk());
}

/// Another version gets the data while a try waits for the first one to stop. Then the try has a copy of that.
#[tokio::test]
async fn a_try_looks_who_has_the_data_by_now() {
    let (s, old, new, _) = two_versions("alice/over", 4).await;
    s.p.apps().restart(new.id);
    s.p.h.all_stop().await;
    s.p.h.apps.behave(Behaviour {
        stop: 15 * SECOND,
        ..Behaviour::default()
    });
    s.visit().await.store("three");
    s.p.h.apps.behave(Behaviour::default());
    s.back_to(old.id, app_change::RollBackData::Keep, true)
        .await
        .unwrap();
    let began = tokio::time::Instant::now();
    let visitor = s.p.apps().open(&old, began + 400 * SECOND);
    let tried = async {
        // The first one has begun to stop by then.
        hurried(tokio::time::sleep(3 * SECOND)).await;
        let tried = s.back_to(new.id, app_change::RollBackData::Keep, false);
        (tried.await, began.elapsed())
    };
    let (opened, (tried, after)) = tokio::join!(visitor, tried);
    let _open = opened.unwrap();
    assert_eq!(tried, Ok(()), "after {after:?}");
    assert!(after < 60 * SECOND, "{after:?}");
    assert_eq!(s.tries().pop().unwrap().data.as_deref(), Some("three"));
}

/// A machine that is dead ends without its data, and then all goes on.
#[tokio::test]
async fn a_machine_that_died_holds_nothing_up_for_ever() {
    let (lines, _logs) = Lines::listen();
    let s = server("alice/dead", 1, Some(4096)).await;
    let first = s.push(1, DATA, None).await;
    s.p.h.apps.behave(Behaviour {
        // The machine said nothing for a minute.
        stop: 65 * SECOND,
        clings: true,
        ..Behaviour::default()
    });
    s.visit().await;
    s.p.h.apps.behave(Behaviour::default());
    hurried(s.push(2, DATA, Some(&first))).await;
    hurried(s.visit()).await;
    assert!(lines.warn("alice/dead", "may be lost"));
    assert_eq!(s.p.apps().free().1, 0);
    assert!(!s.p.h.apps.machines.shared_a_disk());
}

/// An app that stops for long is no place that is free soon, so an idle one makes room.
#[tokio::test]
async fn an_app_that_stops_for_long_does_not_keep_others_waiting() {
    let s = server("alice/room", 2, Some(8192)).await;
    s.push(1, DATA, None).await;
    for path in ["alice/room2", "alice/room3"] {
        super::create_project(&s.p.h.r.f.app, path).await;
        copy_production(&s, path).await;
    }
    let mut apps = Vec::new();
    for env in environments(&s).await {
        apps.push(current(&s, &env).await.unwrap());
    }
    let [stops, idle, new] = &apps[..] else {
        panic!("{}", apps.len())
    };
    s.p.h.apps.behave(Behaviour {
        stop: 600 * SECOND,
        ..Behaviour::default()
    });
    s.p.visit(stops).await;
    s.p.h.apps.behave(Behaviour::default());
    let idles = s.p.visit(idle).await;
    s.p.apps().restart(stops.id);
    let began = tokio::time::Instant::now();
    let opened = hurried(s.p.apps().open(new, began + 90 * SECOND)).await;
    opened.map(drop).unwrap();
    assert!(began.elapsed() < 30 * SECOND);
    assert!(!idles.is_there());
}

/// So much time passes at once, and then a few seconds for what was due.
async fn later(time: Duration) {
    super::pass(time).await;
    hurried(tokio::time::sleep(5 * SECOND)).await;
}

/// The disk of an app that stops never gets done. The log of the server says so, and a maintainer ends it.
#[tokio::test]
async fn an_app_that_never_stops_can_be_ended() {
    let (lines, _logs) = Lines::listen();
    let (s, app) = stops_long("alice/never", 24 * 60 * 60 * SECOND).await;
    let f = &s.p.h.r.f;
    let warnings = || {
        let text = String::from_utf8(lines.0.lock().clone()).unwrap();
        let said = text.lines().filter(|line| line.contains("alice/never"));
        said.filter(|line| line.contains("still storing")).count()
    };
    let force = json!({ "force": true });
    // Its next visitor waits.
    let early = s.p.apps().open(&app, tokio::time::Instant::now() + SECOND);
    assert_eq!(hurried(early).await.err(), Some(Unavailable::Starting));
    later(585 * SECOND).await;
    assert_eq!(warnings(), 0);
    let (status, answer) = f.post(&f.alice, "sites/restart", force.clone()).await;
    assert_eq!(
        (status, &answer["code"]),
        (StatusCode::CONFLICT, &json!("not_stuck"))
    );
    let (_, sites) = f.get(&f.alice, "sites").await;
    assert!(sites["production"]["app"]["storesSince"].is_null());

    later(20 * SECOND).await;
    assert_eq!(warnings(), 1);
    later(3595 * SECOND).await;
    assert_eq!(warnings(), 2);
    // An ordinary restart ends nothing.
    let (status, sites) = f.post(&f.alice, "sites/restart", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        sites["production"]["app"]["storesSince"].is_string(),
        "{sites}"
    );
    let (_, data) = f.get(&f.alice, "sites/data").await;
    assert!(data["storesSince"].is_string());
    for user in [&f.bob, &f.carol] {
        let (status, _) = f.post(user, "sites/restart", force.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    assert!(
        s.p.audit()
            .await
            .iter()
            .all(|event| event.action != "data_given_up")
    );

    let (status, sites) = f.post(&f.alice, "sites/restart", force).await;
    assert_eq!(status, StatusCode::OK, "{sites}");
    let events = s.p.audit().await;
    let event = events.iter().find(|event| event.action == "data_given_up");
    assert_eq!(event.unwrap().actor_id.as_ref(), Some(&f.alice.user.id));
    let deadline = tokio::time::Instant::now() + 60 * SECOND;
    let opened = hurried(s.p.apps().open(&app, deadline)).await;
    opened.map(drop).unwrap();
    assert!(lines.warn("alice/never", "may be lost"));
    assert!(!s.p.h.apps.machines.shared_a_disk());
    let (_, sites) = f.get(&f.alice, "sites").await;
    assert!(sites["production"]["app"]["storesSince"].is_null());
}

/// It began to stop long before the server did, and may use all of the time as well.
#[tokio::test]
async fn an_app_that_stops_already_counts_when_the_server_stops() {
    assert!(is_stored_at_a_stop("alice/first", 600 * SECOND).await);
}

#[tokio::test]
async fn an_app_that_stops_already_is_cut_off_at_the_limit() {
    assert!(!is_stored_at_a_stop("alice/second", 100 * SECOND).await);
}

async fn is_stored_at_a_stop(path: &'static str, limit: Duration) -> bool {
    let (lines, _logs) = Lines::listen();
    let (s, _) = stops_long(path, 400 * SECOND).await;
    hurried(tokio::time::sleep(100 * SECOND)).await;
    stop_server_within(&s, limit).await;
    !lines.warn(path, "may be lost")
}

#[tokio::test]
async fn an_effect_leaves_more_time_to_an_app_with_data() {
    assert!(ends_in_time("alice/both", 45 * SECOND, 120 * SECOND, true).await);
}

#[tokio::test]
async fn the_log_says_if_what_an_app_wrote_last_may_be_lost() {
    let s = server("alice/clings", 4, Some(4096)).await;
    s.push(1, DATA, None).await;
    let app = s.p.production().await;
    let said =
        "Its data was still in use when it was stopped. What it wrote and didn't sync may be lost.";
    for clings in [false, true] {
        s.p.h.apps.behave(Behaviour {
            clings,
            ..Behaviour::default()
        });
        s.visit().await;
        s.p.apps().restart(app.id);
        s.p.h.all_stop().await;
        assert_eq!(s.p.log(&app).contains(said), clings);
    }
}

/// The old version waits for the disk while the new one goes online and gets it first.
#[tokio::test]
async fn a_version_that_went_offline_while_it_waited_gets_no_data() {
    let s = server("alice/late", 4, Some(4096)).await;
    s.p.h.apps.behave(Behaviour {
        stop: 15 * SECOND,
        ..Behaviour::default()
    });
    let first = s.push(1, DATA, None).await;
    let next = s.p.production().await;
    s.push(2, DATA, Some(&first)).await;
    let old = s.p.production().await;
    s.visit().await.store("one");
    s.p.apps().restart(old.id);
    let deadline = tokio::time::Instant::now() + 60 * SECOND;
    let late = hurried(async {
        let late = s.p.apps().open(&old, deadline);
        let sql = format!(
            "UPDATE site_environments SET active_id = {} WHERE proposal_id IS NULL",
            next.id
        );
        let switch = async {
            tokio::time::sleep(SECOND).await;
            s.p.h.sql(&sql).await;
        };
        tokio::join!(late, switch).0
    });
    assert_eq!(late.await.err(), Some(Unavailable::Starting));
    let vm = s.visit().await;
    assert_eq!(vm.data.as_deref(), Some("one"));
    assert_eq!(s.starts(), 2);
}

/// The next check would stop it, but its program could write until then.
#[tokio::test]
async fn whoever_gets_the_data_looks_whether_it_is_still_online() {
    let s = server("alice/look", 4, Some(4096)).await;
    s.push(1, DATA, None).await;
    let old = s.p.production().await;
    let lease = s.p.apps().disks().unwrap().try_lease(&old).unwrap();
    let apps = s.p.apps().clone();
    let deadline = tokio::time::Instant::now() + 60 * SECOND;
    let late = tokio::spawn(async move { apps.open(&old, deadline).await.err() });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!late.is_finished());
    s.p.h
        .sql("UPDATE site_environments SET active_id = NULL")
        .await;
    drop(lease);
    assert_eq!(late.await.unwrap(), Some(Unavailable::Starting));
    assert_eq!((s.starts(), s.files().len()), (0, 0));
}

#[tokio::test]
async fn production_never_starts_empty_without_its_disk() {
    let s = server("alice/gone", 4, Some(4096)).await;
    let first = s.push(1, DATA, None).await;
    let vm = s.visit().await;
    vm.store("one");
    let disk = vm.provided.disk.clone().unwrap().path;
    let app = s.p.production().await;
    s.p.apps().restart(app.id);
    s.p.h.all_stop().await;
    let away = disk.with_extension("away");
    std::fs::rename(&disk, &away).unwrap();
    assert_eq!(s.refusal(&app).await, MISSING);
    s.push(2, DATA, Some(&first)).await;
    let newer = s.p.production().await;
    assert_eq!(s.refusal(&newer).await, MISSING);
    assert_eq!(s.files(), std::slice::from_ref(&away));
    // The file system is mounted again.
    std::fs::rename(&away, &disk).unwrap();
    s.p.apps().restart(newer.id);
    assert_eq!(s.visit().await.data.as_deref(), Some("one"));
}

#[tokio::test]
async fn each_commit_of_a_preview_starts_empty() {
    let s = server("alice/preview", 4, Some(4096)).await;
    let f = &s.p.h.r.f;
    let trunk = s.push(1, DATA, None).await;
    let production = s.visit().await;
    production.store("of visitors");
    let propose = async |seed, flake| {
        let made = s.p.propose_app(&f.carol, &trunk, (seed, flake), DATA).await;
        s.p.h.run().await;
        made
    };
    let (number, head) = propose(2, "a2").await;
    let app = s.p.preview(number).await;
    let vm = s.p.visit(&app).await;
    assert_eq!(vm.data.as_deref(), Some("empty"));
    let disk = vm.provided.disk.clone().unwrap();
    assert_eq!(disk.size_mib, 256);
    assert_eq!(disk.path.metadata().unwrap().len(), 256 << 20);
    assert_ne!(disk.path, production.provided.disk.clone().unwrap().path);
    vm.store("of a reviewer");

    // It sleeps, is closed for a while, and is checked again.
    s.p.apps().restart(app.id);
    let vm = s.p.visit(&app).await;
    assert_eq!(vm.data.as_deref(), Some("of a reviewer"));
    s.p.h.sql("UPDATE proposals SET state = 'closed'").await;
    s.p.stops(&vm).await;
    s.sweep(Duration::ZERO).await;
    s.p.h.sql("UPDATE proposals SET state = 'open'").await;
    s.p.check_again().await;
    s.p.h.run().await;
    let vm = s.p.visit(&s.p.preview(number).await).await;
    assert_eq!(vm.data.as_deref(), Some("of a reviewer"));

    // Another proposal and the next commit have nothing of it.
    let (other, _) = propose(3, "a3").await;
    let vm = s.p.visit(&s.p.preview(other).await).await;
    assert_eq!(vm.data.as_deref(), Some("empty"));
    vm.store("of another one");
    s.amend("a2", 4, &head).await;
    let next = s.p.preview(number).await;
    assert_ne!(next.id, app.id);
    let vm = s.p.visit(&next).await;
    assert_eq!(vm.data.as_deref(), Some("empty"));
    vm.store("of the next commit");
    assert_eq!(s.previews(), 3);
    s.sweep(Duration::ZERO).await;
    assert_eq!(s.previews(), 2);

    // One that is lost starts empty.
    s.p.apps().restart(next.id);
    s.p.stops(&vm).await;
    std::fs::remove_file(&vm.provided.disk.as_ref().unwrap().path).unwrap();
    let vm = s.p.visit(&next).await;
    assert_eq!(vm.data.as_deref(), Some("empty"));

    // All of them go with their deployments, but not while they run. Production keeps its own.
    s.p.h
        .sql("DELETE FROM site_environments WHERE proposal_id IS NOT NULL")
        .await;
    s.sweep(Duration::ZERO).await;
    assert!(vm.is_there() && vm.provided.disk.as_ref().unwrap().path.exists());
    s.p.wait().await;
    s.sweep(Duration::ZERO).await;
    assert_eq!(s.previews(), 0);
    s.p.apps().restart(s.p.production().await.id);
    assert_eq!(s.visit().await.data.as_deref(), Some("of visitors"));
}

#[tokio::test]
async fn an_id_that_is_given_again_gets_no_data_of_another_preview() {
    let s = server("alice/again", 4, Some(4096)).await;
    let trunk = s.push(1, DATA, None).await;
    let f = &s.p.h.r.f;
    let (number, _) = s.p.propose_app(&f.carol, &trunk, (2, "a2"), DATA).await;
    s.p.h.run().await;
    let app = s.p.preview(number).await;
    s.p.visit(&app).await.store("old");
    s.p.apps().restart(app.id);
    s.p.h.all_stop().await;
    s.p.h
        .sql("UPDATE site_deployments SET created_at = created_at + 1")
        .await;
    assert_eq!(s.p.visit(&app).await.data.as_deref(), Some("empty"));
}

#[tokio::test]
async fn previews_make_room_for_each_other_and_production_for_none() {
    // Two previews, and one app in production.
    let s = server("alice/room", 6, Some(2048)).await;
    let f = &s.p.h.r.f;
    let trunk = s.push(1, DATA, None).await;
    let mut apps = Vec::new();
    for (seed, flake) in [(2, "a2"), (3, "a3"), (4, "a4")] {
        let (number, _) = s.p.propose_app(&f.carol, &trunk, (seed, flake), DATA).await;
        s.p.h.run().await;
        apps.push(s.p.preview(number).await);
    }
    let sleep = async |app: &Deployed, vm: &FakeVm| {
        s.p.apps().restart(app.id);
        s.p.stops(vm).await;
    };
    let vm = s.p.visit(&apps[0]).await;
    vm.store("first");
    sleep(&apps[0], &vm).await;
    let second = s.p.visit(&apps[1]).await;
    second.store("second");
    // Not the one that runs, although the other one was used later.
    let path = &vm.provided.disk.as_ref().unwrap().path;
    let file = std::fs::File::options().write(true).open(path).unwrap();
    file.set_modified(SystemTime::now() + DAY).unwrap();
    let third = s.p.visit(&apps[2]).await;
    third.store("third");
    assert_eq!(s.previews(), 2);
    assert_eq!(
        read_disk(&second.provided.disk.as_ref().unwrap().path),
        "second"
    );
    // Both are in use. Production has room of its own.
    let disks = s.p.apps().disks().unwrap();
    let leases = [&apps[1], &apps[2]].map(|app| disks.try_lease(app).is_none());
    assert_eq!(leases, [true, true]);
    let production = s.visit().await;
    production.store("of visitors");
    sleep(&apps[1], &second).await;
    sleep(&apps[2], &third).await;
    // As if apps of other projects had them, since only two previews of one run at once.
    let used = [&apps[1], &apps[2]].map(|app| disks.try_lease(app).unwrap());
    let no_room = "This server has no room for the data of another preview.";
    assert_eq!(s.refusal(&apps[0]).await, no_room);
    drop(used);
    s.p.apps().restart(apps[0].id);
    let vm = s.p.visit(&apps[0]).await;
    assert_eq!(vm.data.as_deref(), Some("empty"));
    let vm = s.p.visit(&apps[2]).await;
    assert_eq!(vm.data.as_deref(), Some("third"));
    s.p.apps().restart(s.p.production().await.id);
    assert_eq!(s.visit().await.data.as_deref(), Some("of visitors"));
}

#[tokio::test]
async fn production_disks_together_stay_within_their_part() {
    let s = server("alice/first", 4, Some(2048)).await;
    let f = &s.p.h.r.f;
    assert!(
        app_data::is_mounted(&f.state.db, &f.state.data_dir)
            .await
            .unwrap()
    );
    // Another project has the only disk that fits.
    super::create_project(&f.app, "alice/other").await;
    let other = "INSERT INTO project_app_data (project_id, disk, size_mib, created_at)
                 SELECT id, 'other.img', 1024, '2026-01-01 00:00:00+00:00' FROM projects
                 WHERE path = 'alice/other'";
    s.p.h.sql(other).await;
    let first = s.push(1, APP, None).await;
    let old = s.p.production().await;
    let second = s.push(2, DATA, Some(&first)).await;
    assert_eq!(s.failure().await.as_deref(), Some(NO_ROOM));
    assert_eq!(s.p.production().await.id, old.id);

    // Room that goes between the push and the first start is noticed, too.
    s.p.h.sql("DELETE FROM project_app_data").await;
    s.push(3, DATA, Some(&second)).await;
    let app = s.p.production().await;
    s.p.h.sql(other).await;
    assert_eq!(s.refusal(&app).await, NO_ROOM);
    assert_eq!(s.roll_back(app.id).await, Err(NO_ROOM.to_owned()));
    assert_eq!(s.files().len(), 0);

    // An app that has one keeps it, also if the option got smaller.
    s.p.h.sql("DELETE FROM project_app_data").await;
    s.p.apps().restart(app.id);
    s.visit().await.store("one");
    s.p.h.sql(other).await;
    s.p.apps().restart(app.id);
    assert_eq!(s.visit().await.data.as_deref(), Some("one"));
}

#[tokio::test]
async fn a_disk_that_no_row_names_is_kept_for_a_week() {
    let s = server("alice/stray", 4, Some(4096)).await;
    let f = &s.p.h.r.f;
    s.push(1, DATA, None).await;
    let app = s.p.production().await;
    let vm = s.visit().await;
    vm.store("one");
    let disk = vm.provided.disk.clone().unwrap().path;
    let row = s.row().await.unwrap();
    s.p.apps().restart(app.id);
    s.p.h.all_stop().await;

    // An older database came back, without the row, and then the right one again.
    s.p.h.sql("DELETE FROM project_app_data").await;
    s.sweep(Duration::ZERO).await;
    s.sweep(6 * DAY).await;
    assert_eq!(read_disk(&disk), "one");
    let named = project_app_data::ActiveModel::from(row.clone());
    project_app_data::Entity::insert(named)
        .exec_without_returning(&f.state.db)
        .await
        .unwrap();
    s.sweep(8 * DAY).await;
    assert_eq!(s.files(), std::slice::from_ref(&disk));
    assert_eq!(s.visit().await.data.as_deref(), Some("one"));
    s.p.apps().restart(app.id);
    s.p.h.all_stop().await;

    // The week begins anew. The app starts with another disk meanwhile.
    s.p.h.sql("DELETE FROM project_app_data").await;
    s.sweep(8 * DAY).await;
    assert!(disk.exists());
    let vm = s.visit().await;
    assert_eq!(vm.data.as_deref(), Some("empty"));
    vm.store("two");
    s.sweep(14 * DAY).await;
    assert_eq!(read_disk(&disk), "one");
    s.sweep(15 * DAY).await;
    assert_eq!(s.files(), [vm.provided.disk.clone().unwrap().path]);

    // Also that of a project that the older database doesn't have.
    let gone = ProjectFiles::AppData
        .root(&f.state.data_dir)
        .join(crate::server::typeid::ProjectId::new().as_str());
    std::fs::create_dir(&gone).unwrap();
    std::fs::write(gone.join("x.img"), "x").unwrap();
    crate::server::project_data::sweep(&f.state).await.unwrap();
    s.sweep(Duration::ZERO).await;
    s.sweep(6 * DAY).await;
    assert!(gone.join("x.img").exists());
    s.sweep(7 * DAY).await;
    assert_eq!(std::fs::read_dir(&gone).unwrap().count(), 0);
}

#[tokio::test]
async fn a_start_that_ends_early_leaves_no_disk_that_looks_ready() {
    let s = server("alice/early", 4, Some(4096)).await;
    let state = &s.p.h.r.f.state;
    s.push(1, DATA, None).await;
    let app = s.p.production().await;
    // It can't be formatted.
    s.p.h.apps.behave(Behaviour {
        unformatted: true,
        ..Behaviour::default()
    });
    assert_eq!(s.refusal(&app).await, "Shelter could not start the app.");
    assert_eq!((s.files().len(), s.row().await), (0, None));
    // It goes offline while it is formatted.
    s.p.apps().restart(app.id);
    s.p.h.apps.behave(Behaviour {
        formats: 30 * SECOND,
        ..Behaviour::default()
    });
    s.p.h
        .sql("UPDATE site_environments SET active_id = NULL WHERE proposal_id IS NULL")
        .await;
    let opened = hurried(s.p.open(&app)).await;
    assert_eq!(opened, Err(Unavailable::Starting));
    let back = format!("UPDATE site_environments SET active_id = {}", app.id);
    s.p.h.sql(&back).await;
    let opened = async {
        let offline = async {
            tokio::time::sleep(5 * SECOND).await;
            let off = "UPDATE site_environments SET active_id = NULL";
            execute(&state.db, off, []).await;
        };
        tokio::join!(s.p.open(&app), offline).0
    };
    assert_eq!(hurried(opened).await, Err(Unavailable::Starting));
    assert_eq!((s.files().len(), s.row().await), (0, None));
    s.p.h.sql(&back).await;

    // The server ended before the disk had its name, and before it had its row.
    let id: String = scalar(&state.db, "SELECT id FROM projects", [])
        .await
        .unwrap()
        .unwrap();
    let dir = ProjectFiles::AppData.root(&state.data_dir).join(id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("tmp-x.img"), "half").unwrap();
    std::fs::write(dir.join("other.img"), "empty").unwrap();
    s.sweep(30 * DAY).await;
    assert!(dir.join("tmp-x.img").exists());
    app_data::remove_unfinished(&state.data_dir).await.unwrap();
    assert!(!dir.join("tmp-x.img").exists() && dir.join("other.img").exists());
    s.p.h.apps.behave(Behaviour::default());
    let vm = s.visit().await;
    assert_eq!(vm.data.as_deref(), Some("empty"));
    let disk = vm.provided.disk.clone().unwrap().path;
    assert_ne!(disk, dir.join("other.img"));
}

#[tokio::test]
async fn a_full_server_stops_only_the_apps_with_data() {
    let s = server("alice/full", 4, Some(4096)).await;
    let f = &s.p.h.r.f;
    let trunk = s.push(1, DATA, None).await;
    let app = s.p.production().await;
    let vm = s.visit().await;
    vm.store("one");
    let (number, _) = s.p.propose_app(&f.carol, &trunk, (2, "a2"), APP).await;
    s.p.h.run().await;
    let plain = s.p.visit(&s.p.preview(number).await).await;
    s.free.store(GIB, Ordering::SeqCst);
    s.p.wait().await;
    assert!(vm.is_there() && plain.is_there());
    s.free.store(GIB - 1, Ordering::SeqCst);
    s.p.stops(&vm).await;
    let full = "The disk of this server is full.";
    assert!(s.p.log(&app).contains(full));
    assert_eq!(s.refusal(&app).await, full);
    assert!(plain.is_there());
    s.free.store(GIB, Ordering::SeqCst);
    s.p.apps().restart(app.id);
    assert_eq!(s.visit().await.data.as_deref(), Some("one"));
}

#[tokio::test]
async fn a_disk_grows_with_a_restart_and_never_shrinks() {
    let s = server("alice/size", 4, Some(4096)).await;
    s.push(1, DATA, None).await;
    let vm = s.visit().await;
    vm.store("one");
    let path = vm.provided.disk.clone().unwrap().path;
    s.p.h
        .sql("UPDATE project_app_data SET size_mib = 2048")
        .await;
    s.p.stops(&vm).await;
    let vm = s.visit().await;
    assert_eq!(vm.provided.disk.as_ref().unwrap().size_mib, 2048);
    assert_eq!(vm.data.as_deref(), Some("one"));
    assert_eq!(path.metadata().unwrap().len(), 2 * GIB);
    s.p.wait().await;
    assert!(vm.is_there());
    s.p.h
        .sql("UPDATE project_app_data SET size_mib = 1024")
        .await;
    s.p.stops(&vm).await;
    write_disk(&path, "two");
    assert_eq!(s.visit().await.data.as_deref(), Some("two"));
    assert_eq!(path.metadata().unwrap().len(), 2 * GIB);
}

/// ext4 has a `lost+found`, which only root may read.
#[tokio::test]
async fn the_disks_can_have_a_file_system_of_their_own() {
    use std::os::unix::fs::PermissionsExt as _;

    let s = server("alice/mounted", 4, Some(4096)).await;
    let f = &s.p.h.r.f;
    let lost = ProjectFiles::AppData
        .root(&f.state.data_dir)
        .join("lost+found");
    std::fs::create_dir_all(&lost).unwrap();
    std::fs::set_permissions(&lost, std::fs::Permissions::from_mode(0o000)).unwrap();
    let trunk = s.push(1, DATA, None).await;
    s.visit().await;
    let (number, _) = s.p.propose_app(&f.carol, &trunk, (2, "a2"), DATA).await;
    s.p.h.run().await;
    let opened = s.p.open(&s.p.preview(number).await).await;
    let swept = app_data::sweep(&f.state, SystemTime::now()).await;
    let removed = app_data::remove_unfinished(&f.state.data_dir).await;
    std::fs::set_permissions(&lost, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(opened, Ok(()));
    swept.unwrap();
    removed.unwrap();
    assert!(lost.exists());
}

/// Whose turn it is to get the last disk is settled when a version goes online, not with its first visitor.
#[tokio::test]
async fn a_version_that_nobody_opened_yet_has_its_room() {
    let s = server("alice/first", 4, Some(2048)).await;
    let f = &s.p.h.r.f;
    let first = s.push(1, APP, None).await;
    let old = s.p.production().await;
    super::create_project(&f.app, "alice/other").await;
    copy_production(&s, "alice/other").await;
    let data = "UPDATE site_deployments SET app = json_set(app, '$.data', json('true'))
                WHERE store_path LIKE '%-other'";
    // It goes online after the job of this one has looked.
    let trigger =
        "CREATE TRIGGER late AFTER INSERT ON site_deployments WHEN NEW.state = 'pending' BEGIN
                       UPDATE site_deployments SET app = json_set(app, '$.data', json('true'))
                       WHERE store_path LIKE '%-other'; END";
    s.p.h.sql(trigger).await;
    let second = s.push(2, DATA, Some(&first)).await;
    s.p.h.sql("DROP TRIGGER late").await;
    assert_eq!(s.failure().await.as_deref(), Some(NO_ROOM));
    assert_eq!(s.p.production().await.id, old.id);
    // And before.
    s.p.h.sql(data).await;
    s.push(3, DATA, Some(&second)).await;
    assert_eq!(s.failure().await.as_deref(), Some(NO_ROOM));
    s.visit().await;
    let all = environments(&s).await;
    let other = all.iter().find(|env| env.label == "alice/other").unwrap();
    let other = current(&s, other).await.unwrap();
    assert_eq!(s.p.open(&other).await, Ok(()));
}

/// What the server logs.
#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Lines {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().extend(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Lines {
    /// Those of this thread, until the guard goes.
    fn listen() -> (Self, tracing::subscriber::DefaultGuard) {
        let lines = Self::default();
        let to = lines.clone();
        let logs = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || to.clone())
            .finish();
        (lines, tracing::subscriber::set_default(logs))
    }

    /// Whether a warning says `what` of the project at `path`.
    fn warn(&self, path: &str, what: &str) -> bool {
        let text = String::from_utf8(self.0.lock().clone()).unwrap();
        let mut warnings = text.lines().filter(|line| line.contains("WARN"));
        warnings.any(|line| line.contains(path) && line.contains(what))
    }
}

/// Stops the server of `s` as SIGTERM does, with 30 seconds for all.
async fn stop_server(s: &Server) {
    stop_server_within(s, 30 * SECOND).await;
}

async fn stop_server_within(s: &Server, limit: Duration) {
    let f = &s.p.h.r.f;
    s.p.apps().log_cut_off(&f.state.db);
    let background = f.state.background.clone();
    background.stop();
    let closed = background.closed();
    let server = async {
        closed.await;
        Ok::<_, std::convert::Infallible>(())
    };
    let served = background.serve(server, Signals::new().unwrap(), limit);
    hurried(served).await.unwrap();
}

/// The server stops, and an app's data didn't get to its disk, or not in time.
#[tokio::test]
async fn the_log_names_each_app_whose_data_was_not_stored() {
    let (lines, _logs) = Lines::listen();
    for (path, clings, stop, is_named) in [
        ("alice/stored", false, SECOND, false),
        ("alice/clings2", true, SECOND, true),
        ("alice/slow", false, 60 * SECOND, true),
    ] {
        let s = server(path, 4, Some(4096)).await;
        s.push(1, DATA, None).await;
        s.p.h.apps.behave(Behaviour {
            clings,
            stop,
            ..Behaviour::default()
        });
        s.visit().await.store("last words");
        lines.0.lock().clear();
        stop_server(&s).await;
        let named = lines.warn(path, "may be lost");
        assert_eq!(named, is_named, "{path}");
    }
}

/// Stops the server while `work` waits at its last step before the switch.
async fn cut_off<T>(s: &Server, work: impl Future<Output = T>) {
    let asked = Arc::new(tokio::sync::Notify::new());
    let to = asked.clone();
    let steps: app_data::Steps = Arc::new(move |step| {
        let to = to.clone();
        Box::pin(async move {
            if step == "backed up" {
                to.notify_one();
                std::future::pending::<()>().await;
            }
        })
    });
    *s.p.apps().disks().unwrap().steps.lock() = Some(steps);
    tokio::pin!(work);
    tokio::select! {
        _ = &mut work => panic!("it ended"),
        () = asked.notified() => {}
    }
    stop_server(s).await;
    assert_eq!(s.stored_now().await, "two");
}

#[tokio::test]
async fn the_log_names_a_restore_that_the_stop_cuts_off() {
    let (lines, _logs) = Lines::listen();
    let (s, ..) = two_versions("alice/cut", 4).await;
    let backup = backups(&s).await.remove(0).id;
    cut_off(&s, s.restore(backup.as_str(), true)).await;
    assert!(lines.warn("alice/cut", "restore"));
}

#[tokio::test]
async fn the_log_names_a_deletion_that_the_stop_cuts_off() {
    let (lines, _logs) = Lines::listen();
    let (s, ..) = two_versions("alice/cut-too", 4).await;
    let f = &s.p.h.r.f;
    let what = app_change::Delete {
        project: f.path.to_owned(),
    };
    cut_off(
        &s,
        app_change::delete(&f.state, &f.alice.user, f.path, &what),
    )
    .await;
    assert!(lines.warn("alice/cut-too", "deletion"));
}

#[tokio::test]
async fn a_larger_disk_leaves_the_promised_room() {
    let s = server("alice/grows", 4, Some(4096)).await;
    let f = &s.p.h.r.f;
    s.push(1, DATA, None).await;
    s.visit().await;
    super::create_project(&f.app, "alice/other").await;
    copy_production(&s, "alice/other").await;
    let mut admin = f.alice.user.clone();
    admin.is_admin = true;
    let resize = async |size_mib| {
        let to = app_change::Resize { size_mib };
        let done = app_change::resize(&f.state, &admin, f.path, &to).await;
        done.map(drop).map_err(|error| error.code)
    };
    assert_eq!(resize(3072).await, Err("no_app_data"));
    assert_eq!(resize(2048).await, Ok(()));
    let all = environments(&s).await;
    let other = all.iter().find(|env| env.label == "alice/other").unwrap();
    let other = current(&s, other).await.unwrap();
    assert_eq!(s.p.open(&other).await, Ok(()));
}
