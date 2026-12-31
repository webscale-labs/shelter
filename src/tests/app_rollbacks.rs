//! Which data a rollback or restore gives, what of the replaced data stays, and changes under bad conditions: no
//! place, little space, a store that is away, others who change something meanwhile
//! ([`crate::server::app_change`]).

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use tokio::time::Instant;
use treat::axum::http::StatusCode;

use super::app_access::Project;
use super::app_change::{allow, backups, two_versions};
use super::app_data::{DATA, GIB, Server, server, server_with};
use super::fake_apps::Behaviour;
use super::site_apps::{APP, apps};
use super::site_deployments::Hosted;
use super::{execute, hurried};
use crate::server::app_access::Version;
use crate::server::app_change::RollBackData::{Before, Keep};
use crate::server::app_data::{self, Disks};
use crate::server::enums::BackupKind;
use crate::server::query::scalar;
use crate::server::site_apps::Apps;

const SECOND: Duration = Duration::from_secs(1);
const CHANGED: &str = "Production changed meanwhile. Look at it and try again.";

/// The bytes that the files below `dir` take.
fn used(dir: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt as _;

    let of = |entry: std::io::Result<std::fs::DirEntry>| {
        let Ok(entry) = entry else { return 0 };
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => used(&entry.path()),
            _ => entry.metadata().map_or(0, |meta| meta.blocks() * 512),
        }
    };
    std::fs::read_dir(dir).map_or(0, |entries| entries.map(of).sum())
}

/// A server whose disk has `total` bytes, and that counts how often someone looks what is free.
async fn small_server(
    path: &'static str,
    places: usize,
    total: Arc<AtomicU64>,
) -> (Server, Arc<AtomicUsize>) {
    let looks = Arc::new(AtomicUsize::new(0));
    let looked = looks.clone();
    let on = Hosted::on_server(path, apps(), move |state, host| {
        let background = state.background.clone();
        let apps = Apps::new(super::runner::SYSTEM, places, host.clone(), background);
        let (db, dir) = (state.db.clone(), state.data_dir.clone());
        let (storage, vault) = (state.registry.shared_storage(), state.secrets.clone());
        let disks = Disks::new(db, dir.clone(), storage, vault, 4096);
        Some(apps.with_data(disks.with_free(Arc::new(move |_| {
            looked.fetch_add(1, Ordering::SeqCst);
            Ok(total.load(Ordering::SeqCst).saturating_sub(used(&dir)))
        }))))
    });
    let p = Project::of(on.await).await;
    let free = Arc::default();
    (Server { p, free }, looks)
}

impl Server {
    /// Fills the disk of production with `mib` that nothing makes smaller, after its text.
    async fn fill(&self, mib: u64) {
        use std::os::unix::fs::FileExt as _;

        let row = self.row().await.unwrap();
        let files = self.files();
        let disk = files.iter().find(|file| file.ends_with(&row.disk)).unwrap();
        let mut bytes = vec![0; usize::try_from(mib << 20).unwrap()];
        getrandom::fill(&mut bytes).unwrap();
        let file = std::fs::File::options().write(true).open(disk).unwrap();
        file.write_all_at(&bytes, 1 << 20).unwrap();
    }

    async fn hours_pass(&self, hours: u32) {
        for column in ["created_at", "tested_at", "verified_at"] {
            let sql = format!(
                "UPDATE project_app_backups
                 SET {column} = strftime('%Y-%m-%dT%H:%M:%f+00:00', {column}, '-{hours} hours')"
            );
            self.p.h.sql(&sql).await;
        }
    }

    /// Runs `sql` once a change is at `step`.
    pub(super) fn at_step(&self, step: &'static str, sql: String) {
        let db = self.p.h.r.f.state.db.clone();
        let steps: app_data::Steps = Arc::new(move |now| {
            let (sql, db) = (sql.clone(), db.clone());
            Box::pin(async move {
                if now == step {
                    execute(&db, &sql, []).await;
                }
            })
        });
        *self.p.apps().disks().unwrap().steps.lock() = Some(steps);
    }
}

#[tokio::test]
async fn before_a_version_that_came_after_a_restore_is_what_was_restored() {
    let (s, _, new, second) = two_versions("alice/after", 4).await;
    let good = backups(&s).await.remove(0);
    s.restore(good.id.as_str(), false).await.unwrap();
    // Nobody opens it before the next version.
    s.push(3, DATA, Some(&second)).await;
    let vm = s.visit().await;
    assert_eq!(vm.data.as_deref(), Some("one"));
    vm.store("changed by the third");
    s.back_to(new.id, Before, false).await.unwrap();
    assert_eq!(s.visit().await.data.as_deref(), Some("one"));
}

#[tokio::test]
async fn before_a_version_that_never_ran_is_today() {
    let (s, old, _, second) = two_versions("alice/never", 4).await;
    s.back_to(old.id, Keep, false).await.unwrap();
    s.visit().await.store("a year of visitors");
    s.push(3, DATA, Some(&second)).await;
    s.back_to(old.id, Before, false).await.unwrap();
    assert_eq!(s.p.production().await.id, old.id);
    assert_eq!(s.stored_now().await, "a year of visitors");
}

/// An older one is never taken in its place.
#[tokio::test]
async fn a_backup_from_before_that_is_gone_is_missed() {
    let (s, old, new, second) = two_versions("alice/missed", 4).await;
    // The first version has the data a second time, and loses it to the third.
    s.back_to(old.id, Keep, false).await.unwrap();
    s.visit().await.store("again");
    s.push(3, DATA, Some(&second)).await;
    s.visit().await;
    s.p.apps().back_up().await;
    let third = s.p.production().await;
    s.back_to(old.id, Before, false).await.unwrap();
    assert_eq!(s.stored_now().await, "again");
    s.back_to(third.id, Keep, false).await.unwrap();
    s.visit().await;
    s.p.apps().back_up().await;
    let last = backups(&s).await.pop().unwrap();
    let sql = format!("DELETE FROM project_app_backups WHERE id = '{}'", last.id);
    s.p.h.sql(&sql).await;
    let why = s.back_to(old.id, Before, false).await.unwrap_err();
    let expected = "There is no backup of the data from just before a newer version got it. Roll back with the data \
                    of today, or restore a backup from the list.";
    assert_eq!(why, expected);
    assert_eq!(s.p.production().await.id, third.id);
    assert_ne!(third.id, new.id);
}

#[tokio::test]
async fn what_a_restore_replaced_stays_for_a_week() {
    for large in [false, true] {
        let path = if large { "alice/photos" } else { "alice/seeks" };
        let (s, ..) = two_versions(path, 4).await;
        // As large as the disk, so that four have room.
        let size = "UPDATE project_app_backups SET stored_bytes = 1050000000
                    WHERE verified_at IS NOT NULL";
        for text in ["a", "b", "c"] {
            s.visit().await.store(text);
            s.p.apps().back_up().await;
            s.hours_pass(6).await;
        }
        s.visit().await.store("today");
        let older = backups(&s).await;
        for backup in older.iter().cycle().take(8) {
            if large {
                s.p.h.sql(size).await;
            }
            // Some have made room.
            if s.restore(backup.id.as_str(), false).await.is_ok() {
                s.visit().await;
                s.p.apps().back_up().await;
            }
        }
        let texts = s.texts().await;
        assert!(texts.contains(&"today".to_owned()), "{texts:?}");
        // Later, newer ones push it out.
        for n in 0..6 {
            s.hours_pass(48).await;
            s.visit().await.store(&format!("later {n}"));
            let last = backups(&s).await.pop().unwrap();
            s.restore(last.id.as_str(), true).await.unwrap();
            s.p.apps().back_up().await;
        }
        assert!(!s.texts().await.contains(&"today".to_owned()));
    }
}

#[tokio::test]
async fn a_rollback_needs_no_place() {
    for by_preview in [false, true] {
        let path = if by_preview {
            "alice/used2"
        } else {
            "alice/used"
        };
        let (s, old, new, second) = two_versions(path, 1).await;
        let f = &s.p.h.r.f;
        let app = if by_preview {
            let (number, _) = s.p.propose_app(&f.carol, &second, (4, "a4"), APP).await;
            s.p.h.run().await;
            s.p.apps().restart(new.id);
            s.p.h.all_stop().await;
            s.p.preview(number).await
        } else {
            new
        };
        let deadline = Instant::now() + 60 * SECOND;
        let connection = s.p.apps().open(&app, deadline).await.unwrap();
        s.back_to(old.id, Keep, false).await.unwrap();
        assert_eq!(s.p.production().await.id, old.id);
        drop(connection);
        assert_eq!(s.visit().await.data.as_deref(), Some("two"));
    }
}

/// A version that never answers has the disk while it starts.
#[tokio::test]
async fn a_rollback_leaves_a_version_that_hangs() {
    leave_a_version_that_hangs("alice/hangs", false).await;
}

#[tokio::test]
async fn a_push_leaves_a_version_that_hangs() {
    leave_a_version_that_hangs("alice/fixes", true).await;
}

async fn leave_a_version_that_hangs(path: &'static str, pushes: bool) {
    let (s, old, new, _) = two_versions(path, 4).await;
    s.p.apps().restart(new.id);
    s.p.h.all_stop().await;
    let hangs = Behaviour {
        deaf: true,
        ..Behaviour::default()
    };
    s.p.h.apps.behave(hangs);
    let (apps, app) = (s.p.apps().clone(), new.clone());
    let starts = s.p.h.apps.starts();
    let visitor = tokio::spawn(async move {
        loop {
            let _ = apps.open(&app, Instant::now() + 3 * SECOND).await.map(drop);
            tokio::time::sleep(SECOND).await;
        }
    });
    while s.p.h.apps.starts() == starts {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    s.p.h.apps.behave(Behaviour::default());
    if pushes {
        // As the job of a push does.
        let version = Version::Trunk {
            project: s.row().await.unwrap().project_id,
            commit: "commit".into(),
        };
        let (project, closure) = (new.project, Path::new("closure"));
        let tried =
            s.p.apps()
                .try_out(project, &version, &new.app, "/nix/store/fix", closure);
        assert_eq!(hurried(tried).await, Ok(()));
    } else {
        s.back_to(old.id, Keep, false).await.unwrap();
    }
    visitor.abort();
}

#[tokio::test]
async fn a_rollback_does_not_undo_what_landed_meanwhile() {
    for data in [Keep, Before] {
        let path = if data == Keep {
            "alice/lands"
        } else {
            "alice/lands2"
        };
        let (s, old, new, second) = two_versions(path, 4).await;
        s.push(3, DATA, Some(&second)).await;
        let fix = s.p.production().await;
        let to = |id: i64| {
            format!("UPDATE site_environments SET active_id = {id} WHERE proposal_id IS NULL")
        };
        s.p.h.sql(&to(new.id)).await;
        s.at_step("tried", to(fix.id));
        assert_eq!(
            s.back_to(old.id, data, false).await,
            Err(CHANGED.to_owned())
        );
        assert_eq!(s.p.production().await.id, fix.id);
        assert_eq!(s.stored_now().await, "two");
    }
}

#[tokio::test]
async fn an_app_that_stores_all_the_time_is_tested_once_a_week() {
    let s = server("alice/often", 4, Some(4096)).await;
    s.push(1, DATA, None).await;
    let (mut tests, mut tries) = (0, s.tries().len());
    for step in 0..56 {
        s.visit().await.store(&format!("{step}"));
        s.p.apps().back_up().await;
        tests += s.tries().len() - tries;
        tries = s.tries().len();
        let tested = backups(&s).await;
        let mut tested = tested.iter().filter(|backup| backup.tested_at.is_some());
        assert!(tested.next().is_some(), "none that passed a test is left");
        s.hours_pass(6).await;
    }
    assert_eq!(tests, 2);
}

#[tokio::test]
async fn without_a_place_no_backup_is_read_for_a_test() {
    let total = Arc::new(AtomicU64::new(100 * GIB));
    let (s, looks) = small_server("alice/busy", 1, total).await;
    let first = s.push(1, DATA, None).await;
    s.visit().await.store("one");
    s.push(2, DATA, Some(&first)).await;
    s.visit().await;
    s.p.apps().back_up().await;
    looks.store(0, Ordering::SeqCst);
    for _ in 0..12 {
        s.p.apps().back_up().await;
    }
    assert_eq!(looks.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_restore_leaves_the_space_that_apps_need() {
    let total = Arc::new(AtomicU64::new(100 * GIB));
    let (s, _) = small_server("alice/tight", 4, total.clone()).await;
    let first = s.push(1, DATA, None).await;
    s.visit().await.store("one");
    s.fill(60).await;
    s.push(2, DATA, Some(&first)).await;
    s.visit().await;
    s.p.apps().back_up().await;
    let dir = s.p.h.r.f.state.data_dir.clone();
    let backup = backups(&s).await.remove(0);
    // Enough for one more disk, and not for two.
    total.store(GIB + used(&dir) + (100 << 20), Ordering::SeqCst);
    let most = Arc::new(AtomicU64::new(0));
    let watch = tokio::spawn({
        let (dir, most) = (dir.clone(), most.clone());
        async move {
            loop {
                most.fetch_max(used(&dir), Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
    });
    s.p.h.apps.behave(Behaviour {
        boot: Duration::from_millis(300),
        ..Behaviour::default()
    });
    let why = s.restore(backup.id.as_str(), false).await.unwrap_err();
    watch.abort();
    assert!(why.contains("no room for a copy"), "{why}");
    assert!(total.load(Ordering::SeqCst) - most.load(Ordering::SeqCst) >= GIB);
}

/// The server's disk is full, or its store is away. Neither says anything about the backup.
#[tokio::test]
async fn a_healthy_backup_is_not_called_unreadable() {
    for full in [true, false] {
        let (s, ..) = two_versions(if full { "alice/fullt" } else { "alice/storet" }, 2).await;
        let untested = "UPDATE project_app_backups
                        SET tested_at = NULL, tested_deployment = NULL, test_error = NULL";
        s.p.h.sql(untested).await;
        let backup = backups(&s).await.remove(0);
        let away = if full {
            s.free.store(1 << 20, Ordering::SeqCst);
            None
        } else {
            let file = s.stored(backup.asset_id.as_deref().unwrap());
            let mode = std::fs::metadata(&file).unwrap().permissions();
            let none = std::os::unix::fs::PermissionsExt::from_mode(0o000);
            std::fs::set_permissions(&file, none).unwrap();
            Some((file, mode))
        };
        s.p.apps().back_up().await;
        let why = s.restore(backup.id.as_str(), true).await.unwrap_err();
        assert!(!why.contains("can't be read"), "{why}");
        assert_eq!(why.contains("full"), full, "{why}");
        s.free.store(100 * GIB, Ordering::SeqCst);
        if let Some((file, mode)) = away {
            std::fs::set_permissions(file, mode).unwrap();
        }
        let row = backups(&s).await.remove(0);
        assert_eq!((row.tested_at, row.test_error), (None, None));
        s.p.apps().back_up().await;
        assert!(backups(&s).await.remove(0).tested_at.is_some());
        // One that is broken is.
        s.damage(backup.asset_id.as_deref().unwrap());
        let why = s.restore(backup.id.as_str(), true).await.unwrap_err();
        assert!(why.contains("can't be read"), "{why}");
    }
}

#[tokio::test]
async fn maintainers_see_no_paths_of_the_server() {
    let s = server("alice/leaks", 2, Some(4096)).await;
    let first = s.push(1, DATA, None).await;
    s.visit().await.store("one");
    s.push(2, DATA, Some(&first)).await;
    s.visit().await;
    s.breaks(true);
    s.p.apps().back_up().await;
    let f = &s.p.h.r.f;
    let (_, shown) = f.get(&f.alice, "sites/data").await;
    let expected = "It could not be stored so far. The log of the server says why.";
    assert_eq!(shown["backups"][0]["error"], expected);
    s.breaks(false);
}

/// One list in `shelter.toml` serves both, so production starts without such a host.
#[tokio::test]
async fn a_host_that_only_previews_have_does_not_stop_a_rollback() {
    for data in [false, true] {
        let path = if data { "alice/lost" } else { "alice/lost2" };
        let s = server_with(path, 4, Some(4096), true).await;
        s.p.h.apps.network.store(true, Ordering::SeqCst);
        allow(&s.p, "production", "api.example.org").await;
        allow(&s.p, "preview", "api.example.org").await;
        let stores = if data { "data = true\n" } else { "" };
        let config = format!("[app]\n{stores}hosts = ['api.example.org']\n");
        let first = s.push(1, &config, None).await;
        s.visit().await;
        let old = s.p.production().await;
        s.push(2, &format!("[app]\n{stores}"), Some(&first)).await;
        s.visit().await;
        let f = &s.p.h.r.f;
        let host = "app-hosts/production/api.example.org";
        let gone = f.rest(&f.alice, "DELETE", host, &[], None).await;
        assert_eq!(gone.0, StatusCode::NO_CONTENT);
        assert_eq!(s.back_to(old.id, Keep, false).await, Ok(()));
        s.visit().await;
    }
}

#[tokio::test]
async fn a_size_that_is_raised_during_a_restore_stays() {
    let (s, ..) = two_versions("alice/raised", 4).await;
    let backup = backups(&s).await.remove(0);
    s.at_step(
        "placed",
        "UPDATE project_app_data SET size_mib = 2048".into(),
    );
    s.restore(backup.id.as_str(), false).await.unwrap();
    assert_eq!(s.row().await.unwrap().size_mib, 2048);
}

/// Its data was deleted, and what came after that has a small disk.
#[tokio::test]
async fn a_larger_backup_has_to_fit_into_the_budget() {
    let (s, ..) = two_versions("alice/larger", 4).await;
    s.p.h
        .sql("UPDATE project_app_backups SET disk_mib = 3000")
        .await;
    super::create_project(&s.p.h.r.f.app, "alice/x").await;
    let other = "INSERT INTO project_app_data (project_id, disk, size_mib, created_at)
                 SELECT id, 'x', 1024, '2026-01-01 00:00:00+00:00' FROM projects WHERE path = 'alice/x'";
    s.p.h.sql(other).await;
    let project = s.row().await.unwrap().project_id;
    let disks = s.p.apps().disks().unwrap();
    let db = &s.p.h.r.f.state.db;
    assert!(!disks.can_promise(db, &project, 3000 - 1024).await.unwrap());
    let sizes = "SELECT sum(size_mib) FROM project_app_data";
    let backup = backups(&s).await.remove(0);
    // Its file has another size than its row now, so it can't be read. What counts is why it is refused.
    let why = s.restore(backup.id.as_str(), true).await.unwrap_err();
    assert_eq!(why, "This server has no room for the data of another app.");
    let sizes: Option<i64> = scalar(db, sizes, []).await.unwrap();
    assert_eq!(sizes, Some(2048));
}
/// A backup of much data can take longer than an app has to start.
#[tokio::test]
async fn a_long_backup_does_not_keep_a_version_from_starting() {
    let (s, _, _, second) = two_versions("alice/much", 4).await;
    s.push(3, DATA, Some(&second)).await;
    let steps: app_data::Steps = Arc::new(|step| {
        Box::pin(async move {
            if step == "backing up" {
                tokio::time::sleep(300 * SECOND).await;
            }
        })
    });
    *s.p.apps().disks().unwrap().steps.lock() = Some(steps);
    let app = s.p.production().await;
    let f = &s.p.h.r.f;
    let early = hurried(s.p.apps().open(&app, Instant::now() + 60 * SECOND)).await;
    assert!(early.is_err());
    let (_, shown) = f.get(&f.alice, "sites").await;
    assert_eq!(
        shown["production"]["app"]["doing"],
        "Backing up the data before this version gets it."
    );
    // Nobody else waits for that.
    let (starts, places) = s.p.apps().free();
    assert_eq!((starts, places), (2, 4));
    let opened = hurried(s.p.apps().open(&app, Instant::now() + 600 * SECOND)).await;
    assert!(opened.is_ok(), "{:?}", s.p.log(&app));
}

/// The data of an app that is always in use takes too long to copy while it stands still.
#[tokio::test]
async fn an_app_with_much_data_stops_for_the_copy_of_a_try() {
    let (s, _, new, second) = two_versions("alice/large", 4).await;
    s.p.h.apps.behave(Behaviour {
        uncopied: true,
        ..Behaviour::default()
    });
    s.p.apps().restart(new.id);
    s.p.h.all_stop().await;
    let vm = s.visit().await;
    s.fill(1).await;
    s.hours_pass(12).await;
    for _ in 0..3 {
        s.p.apps().back_up().await;
    }
    // It isn't stopped for a backup by time, nor does it stand still for one every five minutes.
    assert!(vm.is_there());
    assert_eq!(vm.copies.load(Ordering::SeqCst), 1);
    hurried(s.push(3, DATA, Some(&second))).await;
    assert_eq!(s.failure().await, None);
    assert_ne!(s.p.production().await.id, new.id);
}

/// The old version goes online again, but its program never starts. So it didn't have the data that the newer one
/// changed, and what it had before is still that of the first time.
#[tokio::test]
async fn before_ignores_a_start_in_vain() {
    for newer_again in [true, false] {
        let path = if newer_again {
            "alice/vain1"
        } else {
            "alice/vain2"
        };
        let (s, old, new, _) = two_versions(path, 4).await;
        s.p.h.apps.behave(Behaviour {
            broken: true,
            ..Behaviour::default()
        });
        s.back_to(old.id, Keep, true).await.unwrap();
        let opened = hurried(s.p.apps().open(&old, Instant::now() + 60 * SECOND)).await;
        assert!(opened.is_err());
        s.p.h.apps.behave(Behaviour::default());
        if newer_again {
            s.back_to(new.id, Keep, true).await.unwrap();
            assert_eq!(s.visit().await.data.as_deref(), Some("two"));
            s.p.apps().back_up().await;
        }
        s.back_to(old.id, Before, false).await.unwrap();
        s.p.apps().restart(old.id);
        assert_eq!(s.visit().await.data.as_deref(), Some("one"));
    }
}

/// Nobody opened the newer version before the rollback, so today's data is what the old one had. That changes while the
/// old one is tried.
#[tokio::test]
async fn before_notices_a_version_that_starts_meanwhile() {
    let s = server("alice/meanwhile", 4, Some(4096)).await;
    let first = s.push(1, DATA, None).await;
    s.visit().await.store("one");
    let old = s.p.production().await;
    s.push(2, DATA, Some(&first)).await;
    let new = s.p.production().await;
    let (apps, host) = (s.p.apps().clone(), s.p.h.apps.clone());
    let steps: app_data::Steps = Arc::new(move |step| {
        let (apps, host, new) = (apps.clone(), host.clone(), new.clone());
        Box::pin(async move {
            if step == "tried" {
                let visit = apps.open(&new, Instant::now() + 60 * SECOND).await;
                visit.map(drop).unwrap();
                host.last().store("two");
            }
        })
    });
    *s.p.apps().disks().unwrap().steps.lock() = Some(steps);
    let back = s.back_to(old.id, Before, false).await;
    *s.p.apps().disks().unwrap().steps.lock() = None;
    assert_eq!(back, Err(CHANGED.to_owned()));
    s.p.apps().back_up().await;
    s.back_to(old.id, Before, false).await.unwrap();
    assert_eq!(s.visit().await.data.as_deref(), Some("one"));
}

/// Someone tries one backup after the other. The older ones stay, and so does what was there before, but not each of
/// the states in between.
#[tokio::test]
async fn restores_in_a_row_have_a_limit() {
    let (s, ..) = two_versions("alice/row", 4).await;
    // Four of them have room.
    let large =
        "UPDATE project_app_backups SET stored_bytes = 1000000000 WHERE verified_at IS NOT NULL";
    for day in 0..6 {
        s.visit().await.store(&format!("day {day}"));
        s.p.apps().back_up().await;
        s.p.h.sql(large).await;
        s.hours_pass(24).await;
    }
    s.visit().await.store("today");
    let by_time = async || {
        let rows = backups(&s).await.into_iter();
        let rows = rows.filter(|row| row.kind == BackupKind::Time);
        rows.map(|row| row.id.to_string()).collect::<Vec<_>>()
    };
    let mut older = Vec::new();
    for n in 0..20 {
        let there = by_time().await;
        let next = &there[n % there.len()];
        s.restore(next, true).await.unwrap();
        s.visit().await;
        s.p.apps().back_up().await;
        s.p.h.sql(large).await;
        if n == 1 {
            // Those that had no room are gone by now.
            older = by_time().await;
            assert!(older.len() >= 3, "{older:?}");
        } else if n > 1 {
            assert_eq!(by_time().await, older, "after restore {}", n + 1);
        }
    }
    assert!(s.texts().await.contains(&"today".to_owned()));
    let replaced = backups(&s).await.into_iter();
    let replaced = replaced.filter(|row| row.kind == BackupKind::Replaced);
    assert!(replaced.count() <= 12);
}
