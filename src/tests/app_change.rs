//! Changes of the data of apps ([`crate::server::app_change`]): tries on a copy, rollbacks, restores, and the
//! weekly test of a backup.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use parking_lot::Mutex;
use sea_orm::{DatabaseConnection, EntityTrait as _};
use serde_json::json;
use shelter_effects::app::AppEnd;
use treat::axum::http::StatusCode;

use super::app_access::Project;
use super::app_data::{DATA, Server, server, server_with};
use super::fake_apps::{Behaviour, FakeVm, read_disk};
use super::hurried;
use super::visibility::set_visibility;
use crate::server::app_change::{self, Change, Restore, RollBackData};
use crate::server::app_data;
use crate::server::entities::{project_app_backup, project_app_data};
use crate::server::enums::ProjectVisibility;
use crate::server::error::ApiError;
use crate::server::query::scalar;
use crate::server::site_apps::Deployed;
use crate::server::sites::{self, RollBack};

fn text(error: ApiError) -> String {
    error.message.to_string()
}

impl Server {
    pub(super) async fn back_to(
        &self,
        deployment: i64,
        data: RollBackData,
        untried: bool,
    ) -> Result<(), String> {
        let f = &self.p.h.r.f;
        let to = RollBack {
            deployment,
            data,
            untried,
        };
        let back = sites::roll_back(&f.state, &f.alice.user, f.path, to);
        hurried(back).await.map(drop).map_err(text)
    }

    pub(super) async fn restore(&self, backup: &str, untried: bool) -> Result<(), String> {
        let f = &self.p.h.r.f;
        let what = Restore {
            backup: backup.to_owned(),
            untried,
        };
        let restored = app_change::restore(&f.state, &f.alice.user, f.path, &what);
        hurried(restored).await.map(drop).map_err(text)
    }

    /// The text of production's disk.
    pub(super) async fn stored_now(&self) -> String {
        let row = self.row().await.unwrap();
        let files = self.files();
        let disk = files.iter().find(|file| file.ends_with(&row.disk));
        read_disk(disk.expect("the disk is gone"))
    }

    pub(super) fn tries(&self) -> Vec<Arc<FakeVm>> {
        let vms = self.p.h.apps.vms.lock();
        vms.iter().filter(|vm| vm.tried).cloned().collect()
    }
}

/// Two versions, of which the second is online and stored `two`. The backup has `one`, of the first.
pub(super) async fn two_versions(
    path: &'static str,
    places: usize,
) -> (Server, Deployed, Deployed, String) {
    let s = server(path, places, Some(4096)).await;
    let first = s.push(1, DATA, None).await;
    s.visit().await.store("one");
    let old = s.p.production().await;
    let second = s.push(2, DATA, Some(&first)).await;
    s.visit().await.store("two");
    s.p.apps().back_up().await;
    let new = s.p.production().await;
    assert_ne!(old.id, new.id);
    (s, old, new, second)
}

pub(super) async fn backups(s: &Server) -> Vec<project_app_backup::Model> {
    let rows = project_app_backup::Entity::find();
    let mut rows = rows.all(&s.p.h.r.f.state.db).await.unwrap();
    rows.sort_by_key(|row| row.created_at);
    rows
}

#[tokio::test]
async fn a_version_is_tried_on_a_copy_of_the_data() {
    let s = server("alice/tries", 4, Some(4096)).await;
    let first = s.push(1, DATA, None).await;
    let tried = s.tries().remove(0);
    assert_eq!(tried.data.as_deref(), Some("empty"));
    assert!(tried.provided.trial && s.files().is_empty() && s.row().await.is_none());
    let old = s.visit().await;
    assert!(!old.provided.trial);
    old.store("one");

    // While the old one runs, and one that doesn't start changes nothing.
    s.p.h.apps.behave(Behaviour {
        ends: Some(AppEnd::Exited(3)),
        ..Behaviour::default()
    });
    let second = s.push(2, DATA, Some(&first)).await;
    let tried = s.tries().remove(1);
    assert_eq!(tried.data.as_deref(), Some("one"));
    let disk = &tried.provided.disk.as_ref().unwrap().path;
    assert_ne!(disk, &old.provided.disk.as_ref().unwrap().path);
    assert!(!disk.exists() && old.is_there());
    assert_eq!((s.files().len(), &*s.stored_now().await), (1, "one"));
    assert!(s.failure().await.unwrap().contains("code 3"));

    // While it sleeps.
    s.p.h.apps.behave(Behaviour::default());
    s.p.apps().restart(s.p.production().await.id);
    s.p.h.all_stop().await;
    let third = s.push(3, DATA, Some(&second)).await;
    assert_eq!(s.tries().last().unwrap().data.as_deref(), Some("one"));
    assert_eq!(s.visit().await.data.as_deref(), Some("one"));

    // Without room for a copy, nothing goes online.
    s.free.store(1 << 20, Ordering::SeqCst);
    let online = s.p.production().await.id;
    s.push(4, DATA, Some(&third)).await;
    assert!(s.failure().await.unwrap().contains("no room for a copy"));
    assert_eq!(s.p.production().await.id, online);
}

/// The app that runs has the only place, and the disk.
#[tokio::test]
async fn a_try_needs_no_disk_of_an_app_that_waits_for_its_place() {
    let s = server("alice/narrow", 1, Some(4096)).await;
    let first = s.push(1, DATA, None).await;
    s.visit().await.store("one");
    let started = tokio::time::Instant::now();
    hurried(s.push(2, DATA, Some(&first))).await;
    assert!(started.elapsed() < Duration::from_secs(60));
    assert_eq!(s.tries().last().unwrap().data.as_deref(), Some("one"));
    assert_eq!(s.visit().await.data.as_deref(), Some("one"));
}

#[tokio::test]
async fn a_rollback_keeps_the_data_or_takes_that_from_before() {
    let (s, old, new, _) = two_versions("alice/back", 4).await;
    s.back_to(old.id, RollBackData::Keep, false).await.unwrap();
    assert_eq!(s.p.production().await.id, old.id);
    assert_eq!(s.tries().last().unwrap().data.as_deref(), Some("two"));
    assert_eq!(s.visit().await.data.as_deref(), Some("two"));

    s.back_to(new.id, RollBackData::Keep, false).await.unwrap();
    s.visit().await.store("three");
    // Its last change was that from `old` just now.
    s.back_to(old.id, RollBackData::Before, false)
        .await
        .unwrap();
    assert_eq!(s.p.production().await.id, old.id);
    assert_eq!(s.tries().last().unwrap().data.as_deref(), Some("two"));
    assert_eq!(s.visit().await.data.as_deref(), Some("two"));
    s.p.apps().back_up().await;
    let last = backups(&s).await.pop().unwrap();
    s.restore(last.id.as_str(), false).await.unwrap();
    assert_eq!(s.visit().await.data.as_deref(), Some("three"));

    // An app without data has no choice.
    let refused = s.back_to(i64::MAX, RollBackData::Before, false).await;
    refused.unwrap_err();
}

#[tokio::test]
async fn a_version_that_does_not_start_is_not_rolled_back_to() {
    let (s, old, new, _) = two_versions("alice/broken", 4).await;
    s.p.h.apps.behave(Behaviour {
        ends: Some(AppEnd::Exited(3)),
        ..Behaviour::default()
    });
    for data in [RollBackData::Keep, RollBackData::Before] {
        let why = s.back_to(old.id, data, false).await.unwrap_err();
        assert!(why.contains("code 3"), "{why}");
        assert_eq!(s.p.production().await.id, new.id);
        assert_eq!((s.files().len(), &*s.stored_now().await), (1, "two"));
    }
    s.back_to(old.id, RollBackData::Before, true).await.unwrap();
    assert_eq!(
        (s.p.production().await.id, &*s.stored_now().await),
        (old.id, "one")
    );
}

#[tokio::test]
async fn a_restore_gives_the_data_of_the_backup_and_keeps_what_was_there() {
    let (s, _, new, _) = two_versions("alice/restore", 4).await;
    let backup = backups(&s).await.remove(0);
    let vm = s.visit().await;
    s.restore(backup.id.as_str(), false).await.unwrap();
    assert!(!vm.is_there());
    assert_eq!(s.p.production().await.id, new.id);
    assert_eq!(s.visit().await.data.as_deref(), Some("one"));
    s.p.apps().back_up().await;
    let last = backups(&s).await.pop().unwrap();
    assert!(last.verified_at.is_some());
    s.restore(last.id.as_str(), false).await.unwrap();
    assert_eq!(s.visit().await.data.as_deref(), Some("two"));

    // The backup of what is there can't be made.
    s.free.store(1 << 20, Ordering::SeqCst);
    s.restore(backup.id.as_str(), true).await.unwrap_err();
    s.free.store(100 << 30, Ordering::SeqCst);
    assert_eq!(s.stored_now().await, "two");
    assert!(s.restore("abak_nothing", false).await.is_err());
    // One that can't be read any more.
    s.damage(last.asset_id.as_deref().unwrap());
    let why = s.restore(last.id.as_str(), false).await.unwrap_err();
    assert!(why.contains("can't be read"), "{why}");
    assert_eq!(s.stored_now().await, "two");

    // Neither with a disk that is gone, nor for someone else.
    s.p.apps().restart(new.id);
    s.p.h.all_stop().await;
    for file in s.files() {
        if !file.to_str().unwrap().contains("backup-") {
            std::fs::remove_file(file).unwrap();
        }
    }
    s.restore(backup.id.as_str(), false).await.unwrap();
    assert_eq!(s.visit().await.data.as_deref(), Some("one"));
    let f = &s.p.h.r.f;
    let body = json!({ "backup": backup.id.as_str() });
    for user in [&f.carol] {
        let reply = f.post(user, "sites/restore", body.clone()).await;
        assert_eq!(reply.0, StatusCode::FORBIDDEN);
        assert_eq!(f.get(user, "sites/data").await.0, StatusCode::FORBIDDEN);
    }
    let (_, shown) = f.get(&f.alice, "sites/data").await;
    assert_eq!(shown["sizeMib"], 1024);
    assert_eq!(
        shown["backups"].as_array().unwrap().len(),
        backups(&s).await.len()
    );
}

/// What a server would find that ended at a step.
struct Left {
    step: &'static str,
    dir: PathBuf,
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let to = to.join(entry.file_name());
        match entry.file_type().unwrap().is_dir() {
            true => copy_dir(&entry.path(), &to),
            false => {
                let from = std::fs::File::open(entry.path()).unwrap();
                app_data::copy_disk(&from, &to).unwrap();
            }
        }
    }
}

/// Does `change`, and at each step copies the disks and the database.
async fn watched<T>(s: &Server, work: impl Future<Output = T>) -> (T, Vec<Left>) {
    let state = &s.p.h.r.f.state;
    let left: Arc<Mutex<Vec<Left>>> = Arc::default();
    let (to, db, data) = (left.clone(), state.db.clone(), state.data_dir.clone());
    let steps: app_data::Steps = Arc::new(move |step| {
        let (to, db, data) = (to.clone(), db.clone(), data.clone());
        Box::pin(async move {
            let dir = data.join("left").join(step);
            copy_dir(&data.join("app-data"), &dir.join("app-data"));
            snapshot(&db, &dir.join("shelter.db")).await;
            to.lock().push(Left { step, dir });
        })
    });
    let disks = s.p.apps().disks().unwrap();
    *disks.steps.lock() = Some(steps);
    let done = hurried(work).await;
    *disks.steps.lock() = None;
    let left = std::mem::take(&mut *left.lock());
    (done, left)
}

async fn snapshot(db: &DatabaseConnection, to: &Path) {
    super::execute(db, "VACUUM INTO ?", [to.to_str().unwrap().into()]).await;
}

impl Left {
    /// Starts there, and gives the deployment that is online and its data.
    async fn found(&self, replaced: &str) -> (i64, String) {
        let step = self.step;
        app_data::remove_unfinished(&self.dir).await.unwrap();
        let url = format!("sqlite://{}", self.dir.join("shelter.db").display());
        let db = sea_orm::Database::connect(url).await.unwrap();
        let row = project_app_data::Entity::find().one(&db).await.unwrap();
        let row = row.unwrap();
        let dir = self.dir.join("app-data").join(row.project_id.as_str());
        let disk = dir.join(&row.disk);
        assert!(disk.exists(), "{step}: the disk is gone");
        let text = read_disk(&disk);
        let online = "SELECT active_id FROM site_environments WHERE proposal_id IS NULL";
        let online: Option<i64> = scalar(&db, online, []).await.unwrap();
        if text != replaced {
            let copies = project_app_backup::Entity::find().all(&db).await.unwrap();
            let copies = copies.iter().filter(|row| row.verified_at.is_none());
            let mut copies = copies.map(|row| dir.join(format!("backup-{}.img", row.id)));
            let is_saved = copies.any(|copy| copy.exists() && read_disk(&copy) == replaced);
            assert!(is_saved, "{step}: {replaced} is lost");
        }
        (online.unwrap(), text)
    }
}

async fn change_to(s: &Server, version: &Deployed, puts_online: bool) -> Change {
    let f = &s.p.h.r.f;
    let project = crate::server::access::maintained(&f.state, &f.alice.user, f.path, "no").await;
    Change {
        project: project.unwrap(),
        version: Some(version.clone()),
        puts_online: puts_online.then(|| f.alice.user.clone()),
        backup: Some(backups(s).await.remove(0)),
        own_data: false,
        untried: false,
        by: f.alice.user.id.clone(),
    }
}

#[tokio::test]
async fn a_server_that_ends_during_a_change_has_the_old_state_or_the_new_one() {
    for puts_online in [true, false] {
        let path = if puts_online {
            "alice/ends"
        } else {
            "alice/halts"
        };
        let (s, old, new, _) = two_versions(path, 4).await;
        let version = if puts_online { &old } else { &new };
        let change = change_to(&s, version, puts_online).await;
        let work = app_change::change(&s.p.h.r.f.state, change);
        let (done, left) = watched(&s, work).await;
        done.unwrap();
        assert!(left.len() >= 5);
        let (before, after) = ((new.id, "two".to_owned()), (version.id, "one".to_owned()));
        let mut switched = false;
        for left in &left {
            let found = left.found("two").await;
            assert!(
                found == before || found == after,
                "{}: {found:?}",
                left.step
            );
            assert!(found == after || !switched, "{}: it went back", left.step);
            switched |= found == after;
        }
        assert!(switched);
        assert_eq!(s.visit().await.data.as_deref(), Some("one"));
    }
}

/// The same without an end of the server: whoever does the change goes.
#[tokio::test]
async fn a_change_that_is_dropped_leaves_an_app_that_works() {
    for step in 0..8 {
        let (s, old, new, _) = two_versions("alice/dropped", 1).await;
        let change = change_to(&s, &old, true).await;
        let (reached, at) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(Mutex::new(0)),
        );
        let steps: app_data::Steps = {
            let reached = reached.clone();
            Arc::new(move |_| {
                let (reached, at) = (reached.clone(), at.clone());
                Box::pin(async move {
                    let is_it = {
                        let mut at = at.lock();
                        *at += 1;
                        *at > step
                    };
                    if is_it {
                        reached.notify_one();
                        std::future::pending::<()>().await;
                    }
                })
            })
        };
        let disks = s.p.apps().disks().unwrap();
        *disks.steps.lock() = Some(steps);
        hurried(async {
            tokio::select! {
                done = app_change::change(&s.p.h.r.f.state, change) => done.unwrap(),
                () = reached.notified() => {}
            }
        })
        .await;
        *disks.steps.lock() = None;
        let online = s.p.production().await.id;
        hurried(s.visit()).await;
        let data = s.stored_now().await;
        let expected = if online == old.id { "one" } else { "two" };
        assert!(online == old.id || online == new.id);
        assert_eq!(data, expected, "step {step}");
        s.back_to(old.id, RollBackData::Keep, true).await.unwrap();
    }
}

/// An app that runs stores something more while its next version is tried.
#[tokio::test]
async fn what_is_stored_during_a_try_is_not_lost() {
    let (s, old, _, _) = two_versions("alice/meanwhile", 4).await;
    let running = s.visit().await;
    let steps: app_data::Steps = Arc::new(move |step| {
        if step == "tried" {
            running.store("later");
        }
        Box::pin(async {})
    });
    let disks = s.p.apps().disks().unwrap();
    *disks.steps.lock() = Some(steps);
    s.back_to(old.id, RollBackData::Before, false)
        .await
        .unwrap();
    *disks.steps.lock() = None;
    assert_eq!(s.visit().await.data.as_deref(), Some("one"));
    s.p.apps().back_up().await;
    let last = backups(&s).await.pop().unwrap();
    s.restore(last.id.as_str(), false).await.unwrap();
    assert_eq!(s.visit().await.data.as_deref(), Some("later"));
}

#[tokio::test]
async fn a_restore_does_not_go_to_a_version_that_it_was_not_tried_with() {
    let (s, old, new, _) = two_versions("alice/raced", 4).await;
    let sql = format!(
        "UPDATE site_environments SET active_id = {} WHERE proposal_id IS NULL",
        old.id
    );
    let db = s.p.h.r.f.state.db.clone();
    let steps: app_data::Steps = Arc::new(move |step| {
        let (sql, db) = (sql.clone(), db.clone());
        Box::pin(async move {
            if step == "tried" {
                super::execute(&db, &sql, []).await;
            }
        })
    });
    let backup = backups(&s).await.remove(0);
    let disks = s.p.apps().disks().unwrap();
    *disks.steps.lock() = Some(steps);
    let why = s.restore(backup.id.as_str(), false).await.unwrap_err();
    *disks.steps.lock() = None;
    assert_eq!(
        why,
        "Production changed meanwhile. Look at it and try again."
    );
    assert_eq!(
        (s.stored_now().await, s.p.production().await.id == new.id),
        ("two".into(), false)
    );
}

/// The budget is looked at in the transaction, for a project that has no data any more.
#[tokio::test]
async fn a_restore_needs_room_for_the_data() {
    let (s, _, _, _) = two_versions("alice/room", 4).await;
    let backup = backups(&s).await.remove(0);
    s.p.apps().restart(s.p.production().await.id);
    s.p.h.all_stop().await;
    s.p.h.sql("DELETE FROM project_app_data").await;
    for path in ["alice/x", "alice/y", "alice/z"] {
        super::create_project(&s.p.h.r.f.app, path).await;
    }
    let others = "INSERT INTO project_app_data (project_id, disk, size_mib, created_at)
                  SELECT id, 'x', 1024, '2026-01-01 00:00:00+00:00' FROM projects
                  WHERE id NOT IN (SELECT project_id FROM site_environments)";
    s.p.h.sql(others).await;
    let why = s.restore(backup.id.as_str(), true).await.unwrap_err();
    assert_eq!(why, "This server has no room for the data of another app.");
    s.p.h.sql("DELETE FROM project_app_data").await;
    s.restore(backup.id.as_str(), true).await.unwrap();
    assert_eq!(s.stored_now().await, "one");
}

#[tokio::test]
async fn the_newest_backup_is_tested_each_week_and_once_for_each_version() {
    let (s, _, new, second) = two_versions("alice/weekly", 2).await;
    // The first one was there at once.
    let tested = backups(&s).await.remove(0);
    assert_eq!(tested.tested_deployment, Some(new.id));
    assert!(tested.tested_at.is_some() && tested.test_error.is_none());
    let vm = s.tries().pop().unwrap();
    assert_eq!(
        (vm.data.as_deref(), &vm.package),
        (Some("one"), &new.package)
    );
    assert!(vm.provided.trial && !vm.is_there());
    let tries = s.tries().len();
    s.p.apps().back_up().await;
    assert_eq!(s.tries().len(), tries);
    let older = async |days: u32| {
        let sql = format!(
            "UPDATE project_app_backups
             SET tested_at = strftime('%Y-%m-%d %H:%M:%f+00:00', tested_at, '-{days} days')"
        );
        s.p.h.sql(&sql).await;
    };
    // The same again says nothing new.
    older(8).await;
    s.p.apps().back_up().await;
    assert_eq!(s.tries().len(), tries);

    // Another version does, but only once a week.
    let third = s.push(3, DATA, Some(&second)).await;
    let tries = s.tries().len();
    s.p.h.apps.behave(Behaviour {
        ends: Some(AppEnd::Exited(3)),
        ..Behaviour::default()
    });
    s.p.apps().back_up().await;
    assert_eq!(s.tries().len(), tries + 1);
    let failed = backups(&s).await.pop().unwrap();
    assert!(failed.test_error.unwrap().contains("code 3"));
    s.p.apps().back_up().await;
    assert_eq!(s.tries().len(), tries + 1);
    // Not for the next version in the same week.
    s.p.h.apps.behave(Behaviour::default());
    s.push(4, DATA, Some(&third)).await;
    let tries = s.tries().len();
    s.p.apps().back_up().await;
    assert_eq!(s.tries().len(), tries);
    older(8).await;
    s.p.apps().back_up().await;
    assert_eq!(s.tries().len(), tries + 1);
}

#[tokio::test]
async fn a_test_takes_no_place_of_an_app() {
    let s = server("alice/polite", 1, Some(4096)).await;
    let first = s.push(1, DATA, None).await;
    s.visit().await.store("one");
    s.push(2, DATA, Some(&first)).await;
    let vm = s.visit().await;
    // It is idle, but it has the place.
    s.p.apps().back_up().await;
    let tries = s.tries().len();
    assert!(vm.is_there() && backups(&s).await[0].tested_at.is_none());

    // A visitor who comes during the test gets its place at once.
    s.p.apps().restart(s.p.production().await.id);
    s.p.h.all_stop().await;
    s.p.h.apps.behave(Behaviour {
        deaf: true,
        ..Behaviour::default()
    });
    let apps = s.p.apps().clone();
    let test = tokio::spawn(async move { apps.back_up().await });
    while s.tries().len() == tries {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    s.p.h.apps.behave(Behaviour::default());
    s.visit().await;
    test.await.unwrap();
    assert!(backups(&s).await[0].tested_at.is_none());
}

/// It ends once its version is offline.
#[tokio::test]
async fn a_test_of_a_version_that_goes_ends() {
    let s = server("alice/leaves", 4, Some(4096)).await;
    let first = s.push(1, DATA, None).await;
    s.visit().await.store("one");
    s.push(2, DATA, Some(&first)).await;
    s.visit().await;
    s.p.h.apps.behave(Behaviour {
        deaf: true,
        ..Behaviour::default()
    });
    let tries = s.tries().len();
    let apps = s.p.apps().clone();
    let test = tokio::spawn(async move { apps.back_up().await });
    while s.tries().len() == tries {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    s.p.h
        .sql("UPDATE site_environments SET active_id = NULL")
        .await;
    let started = tokio::time::Instant::now();
    hurried(test).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(20));
    assert!(backups(&s).await[0].tested_at.is_none());
}

const HOSTS: &str = "[app]\ndata = true\nhosts = ['api.example.org']\n";
const TRY_HOSTS: &str = "[app]\ndata = true\ntry_network = true\nhosts = ['api.example.org']\n";

pub(super) async fn allow(p: &Project, environment: &str, host: &str) {
    let f = &p.h.r.f;
    let body = json!({ "environment": environment, "host": host, "allowPrivate": false });
    let reply = f.post(&f.alice, "app-hosts", body).await;
    assert_eq!(reply.0, StatusCode::CREATED, "{reply:?}");
}

#[tokio::test]
async fn a_try_reaches_the_hosts_of_an_app_with_data_only_if_it_says_so() {
    let s = server_with("alice/network", 4, Some(4096), true).await;
    s.p.h.apps.network.store(true, Ordering::SeqCst);
    allow(&s.p, "production", "api.example.org").await;
    let hosts = |vm: &FakeVm| vm.provided.hosts.clone();

    // Without data, it always does.
    let first = s
        .push(1, "[app]\nhosts = ['api.example.org']\n", None)
        .await;
    let tried = s.tries().pop().unwrap();
    assert_eq!((hosts(&tried).len(), tried.provided.trial), (1, false));
    let second = s.push(2, HOSTS, Some(&first)).await;
    let tried = s.tries().pop().unwrap();
    assert_eq!((hosts(&tried).len(), tried.provided.trial), (0, true));
    let vm = s.visit().await;
    assert_eq!((hosts(&vm).len(), vm.provided.trial), (1, false));
    vm.store("one");
    let quiet = s.p.production().await;

    // The setting alone is another version.
    let third = s.push(3, TRY_HOSTS, Some(&second)).await;
    let loud = s.p.production().await;
    assert_ne!(loud.id, quiet.id);
    let tried = s.tries().pop().unwrap();
    assert_eq!((hosts(&tried).len(), tried.provided.trial), (1, true));
    s.visit().await;
    s.p.apps().back_up().await;
    let tested = s.tries().pop().unwrap();
    assert_eq!(
        (tested.data.as_deref(), hosts(&tested).len()),
        (Some("one"), 1)
    );

    // A rollback goes by what the older version says.
    s.back_to(quiet.id, RollBackData::Keep, false)
        .await
        .unwrap();
    assert_eq!(hosts(&s.tries().pop().unwrap()).len(), 0);
    s.back_to(loud.id, RollBackData::Before, false)
        .await
        .unwrap();
    s.back_to(loud.id, RollBackData::Keep, false).await.unwrap();
    assert_eq!(hosts(&s.tries().pop().unwrap()).len(), 1);

    // A preview gets what previews may, whatever it says.
    let f = &s.p.h.r.f;
    let (number, _) =
        s.p.propose_app(&f.carol, &third, (4, "a4"), TRY_HOSTS)
            .await;
    s.p.h.run().await;
    let vm = s.p.visit(&s.p.preview(number).await).await;
    assert_eq!((hosts(&vm).len(), vm.provided.trial), (0, false));

    // A host that is removed ends the try.
    s.p.h.apps.behave(Behaviour {
        deaf: true,
        ..Behaviour::default()
    });
    let tries = s.tries().len();
    let (undone, ()) = tokio::join!(s.back_to(loud.id, RollBackData::Keep, false), async {
        while s.tries().len() == tries {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let path = "app-hosts/production/api.example.org";
        let reply = f.rest(&f.alice, "DELETE", path, &[], None).await;
        assert_eq!(reply.0, StatusCode::NO_CONTENT);
    });
    let why = "The secrets or hosts of the app changed while it started. Try again.";
    assert_eq!(undone, Err(why.to_owned()));
    assert!(!s.tries().last().unwrap().is_there());
}

impl Server {
    /// `POST sites/<what>` by alice, and what it answers.
    async fn act(&self, what: &str, body: serde_json::Value) -> (StatusCode, serde_json::Value) {
        let f = &self.p.h.r.f;
        hurried(f.post(&f.alice, &format!("sites/{what}"), body)).await
    }

    /// The actions in the audit log, the oldest first, with who did them.
    async fn data_events(&self) -> Vec<(String, bool)> {
        let events = self.p.audit().await.into_iter();
        let events = events.filter(|event| event.action.starts_with("data_"));
        let events = events.map(|event| {
            assert_eq!(event.actor_id.as_ref(), Some(&self.p.h.r.f.alice.user.id));
            (event.action, event.backup_id.is_some())
        });
        events.collect()
    }
}

#[tokio::test]
async fn a_backup_by_hand_is_of_now() {
    let (s, ..) = two_versions("alice/by-hand", 4).await;
    let (status, shown) = s.act("backup", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["backups"][0]["kind"], "manual");
    let f = &s.p.h.r.f;
    let (_, sites) = f.get(&f.alice, "sites").await;
    let deployments = &sites["production"]["deployments"];
    assert!(deployments[0]["dataBefore"].is_null() && deployments[1]["dataBefore"].is_string());
    assert_eq!(
        (&shown["isUsed"], &shown["usedBytes"]),
        (&json!(true), &json!(3))
    );
    s.p.apps().back_up().await;
    let last = backups(&s).await.pop().unwrap();
    s.visit().await.store("three");
    s.restore(last.id.as_str(), false).await.unwrap();
    assert_eq!(s.visit().await.data.as_deref(), Some("two"));
    let events = [("data_backed_up", true), ("data_restored", true)];
    assert_eq!(
        s.data_events().await,
        events.map(|(action, id)| (action.to_owned(), id))
    );
}

#[tokio::test]
async fn deleted_data_can_come_back_for_a_week() {
    let (s, ..) = two_versions("alice/deletes", 4).await;
    let vm = s.visit().await;
    let (status, _) = s
        .act("delete-data", json!({ "project": "alice/other" }))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(vm.is_there());
    let (status, shown) = s
        .act("delete-data", json!({ "project": "alice/deletes" }))
        .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert!(!vm.is_there() && s.row().await.is_none());
    assert!(shown["sizeMib"].is_null() && shown["backups"][0]["expiresAt"].is_string());
    s.p.apps().back_up().await;
    assert!(s.files().is_empty());
    let (status, _) = s
        .act("delete-data", json!({ "project": "alice/deletes" }))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // It starts empty, and back again. What it stored meanwhile isn't lost either.
    let vm = s.visit().await;
    assert_eq!(vm.data.as_deref(), Some("empty"));
    vm.store("new");
    let all = backups(&s).await;
    assert_eq!(all.len(), 2);
    s.restore(all[1].id.as_str(), false).await.unwrap();
    assert_eq!(s.visit().await.data.as_deref(), Some("two"));
    assert!(backups(&s).await.iter().all(|row| row.expires_at.is_none()));

    let (status, _) = s
        .act("delete-data", json!({ "project": "alice/deletes" }))
        .await;
    assert_eq!(status, StatusCode::OK);
    s.p.apps().back_up().await;
    let kept = backups(&s).await.len();
    let older = async |time: &str| {
        let sql = format!(
            "UPDATE project_app_backups
             SET expires_at = strftime('%Y-%m-%dT%H:%M:%f+00:00', expires_at, '{time}')"
        );
        s.p.h.sql(&sql).await;
    };
    older("-167 hours").await;
    s.p.apps().back_up().await;
    assert_eq!(backups(&s).await.len(), kept);
    older("-2 hours").await;
    s.p.apps().back_up().await;
    assert!(backups(&s).await.is_empty());
    let left = "SELECT count(*) FROM shelter_app_backups";
    let left: Option<i64> = scalar(&s.p.h.r.f.state.db, left, []).await.unwrap();
    assert_eq!(left, Some(0));
}

#[tokio::test]
async fn a_server_that_ends_while_data_is_deleted_has_it_or_a_backup() {
    let (s, ..) = two_versions("alice/ends-deleting", 4).await;
    let f = &s.p.h.r.f;
    let body = json!({ "project": "alice/ends-deleting" });
    let work = f.post(&f.alice, "sites/delete-data", body);
    let ((status, _), left) = watched(&s, work).await;
    assert_eq!((status, left.len()), (StatusCode::OK, 3));
    for left in &left {
        app_data::remove_unfinished(&left.dir).await.unwrap();
        let url = format!("sqlite://{}", left.dir.join("shelter.db").display());
        let db = sea_orm::Database::connect(url).await.unwrap();
        let row = project_app_data::Entity::find().one(&db).await.unwrap();
        let copies = project_app_backup::Entity::find().all(&db).await.unwrap();
        let project = copies[0].project_id.clone();
        let dir = left.dir.join("app-data").join(project.as_str());
        let mut copies = copies.iter().filter(|row| row.verified_at.is_none());
        let copy = copies
            .next()
            .map(|row| dir.join(format!("backup-{}.img", row.id)));
        assert_eq!(read_disk(&copy.unwrap()), "two", "{}", left.step);
        if let Some(row) = row {
            assert_eq!(read_disk(&dir.join(row.disk)), "two", "{}", left.step);
        }
    }
}

#[tokio::test]
async fn an_admin_makes_the_data_larger() {
    let (s, _, new, _) = two_versions("alice/size", 4).await;
    let f = &s.p.h.r.f;
    let resize = async |user: &crate::server::entities::user::Model, size_mib: u32| {
        let to = app_change::Resize { size_mib };
        app_change::resize(&f.state, user, f.path, &to)
            .await
            .map(drop)
            .map_err(|error| error.code)
    };
    let mut admin = f.alice.user.clone();
    assert_eq!(resize(&admin, 2048).await, Err("forbidden"));
    admin.is_admin = true;
    assert_eq!(resize(&admin, 512).await, Err("bad_size"));
    assert_eq!(resize(&admin, 70_000).await, Err("bad_size"));
    // Three quarters of 4096.
    assert_eq!(resize(&admin, 3073).await, Err("no_app_data"));
    let vm = s.visit().await;
    assert_eq!(resize(&admin, 3072).await, Ok(()));
    s.p.stops(&vm).await;
    let vm = s.p.visit(&new).await;
    let disk = vm.provided.disk.as_ref().unwrap();
    assert_eq!(
        (disk.size_mib, disk.path.metadata().unwrap().len()),
        (3072, 3 << 30)
    );
    assert_eq!(vm.data.as_deref(), Some("two"));
}

#[tokio::test]
async fn a_download_has_the_files_and_an_entry_in_the_audit_log() {
    let (s, ..) = two_versions("alice/downloads", 1).await;
    let f = &s.p.h.r.f;
    let backup = backups(&s).await.remove(0);
    let url = format!("sites/backups/{}/files", backup.id);
    // Someone uses the only place.
    let app = s.p.production().await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let open = s.p.apps().open(&app, deadline).await.unwrap();
    let (status, why) = hurried(f.get(&f.alice, &url)).await;
    assert_eq!(
        (status, &why["code"]),
        (StatusCode::CONFLICT, &json!("no_place"))
    );
    assert!(s.data_events().await.is_empty());
    drop(open);

    let reply = hurried(f.rest_reply(&f.alice, "GET", &url, &[], None)).await;
    assert_eq!(reply.status, StatusCode::OK);
    let name = reply.headers["content-disposition"].to_str().unwrap();
    assert!(
        name.contains("alice-downloads-data-") && name.contains(".tar.zst"),
        "{name}"
    );
    assert_eq!(zstd::decode_all(&reply.body[..]).unwrap(), b"one");
    assert_eq!(
        s.data_events().await,
        [("data_downloaded".to_owned(), true)]
    );
    // It left no file, and gave its place back.
    s.p.h.all_stop().await;
    assert_eq!(s.files().len(), 1);
    s.p.h.apps.behave(Behaviour {
        boot: Duration::from_secs(5),
        ..Behaviour::default()
    });
    let given_up = tokio::time::timeout(Duration::from_millis(500), f.get(&f.alice, &url)).await;
    assert!(given_up.is_err());
    s.p.h.apps.behave(Behaviour::default());
    s.visit().await;
    assert_eq!(s.files().len(), 1);
}

#[tokio::test]
async fn only_maintainers_see_and_change_the_data() {
    let (s, ..) = two_versions("alice/rights", 4).await;
    let f = &s.p.h.r.f;
    let backup = backups(&s).await.remove(0).id;
    let files = format!("sites/backups/{backup}/files");
    let writes = [
        ("sites/backup", json!({})),
        ("sites/restore", json!({ "backup": backup.as_str() })),
        ("sites/delete-data", json!({ "project": "alice/rights" })),
        ("sites/resize-data", json!({ "sizeMib": 2048 })),
    ];
    for (visibility, expected) in [
        (ProjectVisibility::Public, StatusCode::FORBIDDEN),
        (ProjectVisibility::Members, StatusCode::FORBIDDEN),
        (ProjectVisibility::Private, StatusCode::NOT_FOUND),
    ] {
        set_visibility(&f.state, f.path, visibility).await;
        for url in ["sites/data", &files] {
            let (status, answer) = f.get(&f.bob, url).await;
            assert_eq!(status, expected, "{url}: {answer}");
        }
        for (url, body) in &writes {
            let (status, answer) = f.post(&f.bob, url, body.clone()).await;
            assert_eq!(status, expected, "{url}: {answer}");
        }
    }
    assert_eq!(s.stored_now().await, "two");
    assert!(s.data_events().await.is_empty());
    // Nor does a maintainer get what another project has.
    super::create_project(&f.app, "alice/other").await;
    let (id, user) = (backup.as_str(), &f.dave.user);
    let other = app_change::files(&f.state, user, "alice/other", id).await;
    assert_eq!(other.map(drop).unwrap_err().code, "backup_not_found");
    let what = Restore {
        backup: id.to_owned(),
        untried: true,
    };
    let other = app_change::restore(&f.state, user, "alice/other", &what).await;
    assert_eq!(other.map(drop).unwrap_err().code, "backup_not_found");
}

#[tokio::test]
async fn an_app_whose_data_is_nearly_full_says_so() {
    let s = server("alice/full", 4, Some(4096)).await;
    s.p.h.apps.behave(Behaviour {
        used: Some((1 << 30) / 10 * 9 + 10),
        ..Behaviour::default()
    });
    s.push(1, DATA, None).await;
    s.visit().await;
    let app = s.p.production().await;
    for _ in 0..2 {
        s.p.apps().back_up().await;
    }
    let line = "Its data takes 921 of 1024 MiB.";
    assert_eq!(s.p.log(&app).matches(line).count(), 1, "{}", s.p.log(&app));
    let f = &s.p.h.r.f;
    let (_, sites) = f.get(&f.alice, "sites").await;
    assert_eq!(sites["production"]["app"]["data"]["size"], 1_u64 << 30);
}

const PROMOTE: &str = "UPDATE project_collaborators SET role = 'maintainer'";
const DEMOTE: &str = "UPDATE project_collaborators SET role = 'contributor'";
const BAN: &str = "UPDATE treat_auth_accounts SET banned = TRUE
                   WHERE user_id = (SELECT id FROM users WHERE username = 'carol')";

/// Who loses the role, or is banned, while the work goes on changes nothing any more.
#[tokio::test]
async fn whoever_loses_the_role_meanwhile_deletes_no_data() {
    for (path, lost) in [("alice/demoted", DEMOTE), ("alice/banned", BAN)] {
        let (s, ..) = two_versions(path, 4).await;
        let f = &s.p.h.r.f;
        s.p.h.sql(PROMOTE).await;
        s.at_step("backed up", lost.to_owned());
        let what = app_change::Delete {
            project: path.to_owned(),
        };
        let deleted = app_change::delete(&f.state, &f.carol.user, path, &what);
        let deleted = hurried(deleted).await;
        assert_eq!(deleted.map(drop).unwrap_err().code, "forbidden", "{lost}");
        assert_eq!(s.stored_now().await, "two");
        assert!(backups(&s).await.iter().all(|row| row.expires_at.is_none()));
        assert!(s.data_events().await.is_empty());
    }
}

#[tokio::test]
async fn whoever_loses_the_role_meanwhile_replaces_no_data() {
    let (s, old, ..) = two_versions("alice/lost", 4).await;
    let (f, carol) = (&s.p.h.r.f, &s.p.h.r.f.carol.user);
    s.p.h.sql(PROMOTE).await;
    s.at_step("backed up", DEMOTE.to_owned());
    let what = Restore {
        backup: backups(&s).await.remove(0).id.to_string(),
        untried: true,
    };
    let restored = hurried(app_change::restore(&f.state, carol, f.path, &what)).await;
    assert_eq!(restored.map(drop).unwrap_err().code, "forbidden");
    for data in [RollBackData::Keep, RollBackData::Before] {
        s.p.h.sql(PROMOTE).await;
        s.at_step("tried", DEMOTE.to_owned());
        let to = RollBack {
            deployment: old.id,
            data,
            untried: true,
        };
        let back = hurried(sites::roll_back(&f.state, carol, f.path, to)).await;
        assert_eq!(back.map(drop).unwrap_err().code, "forbidden");
        assert_ne!(s.p.production().await.id, old.id);
    }
    assert_eq!(s.stored_now().await, "two");
    assert!(s.data_events().await.is_empty());
}

#[tokio::test]
async fn whoever_loses_the_role_meanwhile_downloads_nothing() {
    let (s, ..) = two_versions("alice/lost-files", 4).await;
    let f = &s.p.h.r.f;
    s.p.h.sql(PROMOTE).await;
    let backup = backups(&s).await.remove(0).id;
    s.at_step("packed", DEMOTE.to_owned());
    let files = app_change::files(&f.state, &f.carol.user, f.path, backup.as_str());
    let files = hurried(files).await;
    assert_eq!(files.map(drop).unwrap_err().code, "forbidden");
    assert!(s.data_events().await.is_empty());
}

#[tokio::test]
async fn a_second_deletion_keeps_the_date_of_the_first() {
    let (s, ..) = two_versions("alice/twice", 4).await;
    let delete = async || {
        let (status, _) = s
            .act("delete-data", json!({ "project": "alice/twice" }))
            .await;
        assert_eq!(status, StatusCode::OK);
    };
    delete().await;
    s.p.apps().back_up().await;
    let first: Vec<_> = backups(&s).await;
    let older = "UPDATE project_app_backups
                 SET expires_at = strftime('%Y-%m-%dT%H:%M:%f+00:00', expires_at, '-144 hours')";
    s.p.h.sql(older).await;
    s.visit().await.store("new");
    delete().await;
    let mut late = 0;
    for row in backups(&s).await {
        let left = row.expires_at.unwrap() - chrono::Utc::now();
        let is_new = first.iter().all(|old| old.id != row.id);
        assert_eq!(left.num_hours() > 48, is_new, "{left:?}");
        late += usize::from(is_new);
    }
    assert_eq!(late, 1);
}

/// What was packed takes the server's disk until it is sent.
#[tokio::test]
async fn a_project_has_one_download_at_a_time() {
    let (s, ..) = two_versions("alice/holds", 4).await;
    let f = &s.p.h.r.f;
    let backup = backups(&s).await.remove(0).id;
    let files = async || {
        hurried(app_change::files(
            &f.state,
            &f.alice.user,
            f.path,
            backup.as_str(),
        ))
        .await
    };
    let first = files().await.unwrap();
    assert_eq!(files().await.map(drop).unwrap_err().code, "ci_busy");
    drop(first);
    files().await.unwrap();
}
