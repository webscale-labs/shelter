//! CI jobs that something interrupts: every one ends, and nothing it did is lost.

use std::collections::{HashMap, HashSet};
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use std::time::Duration;

use parking_lot::Mutex;
use sea_orm::{ConnectionTrait as _, TryGetable};
use shelter_proto::runner::{CompleteRequest, RunnerJobKind, RunnerJobStatus};
use shelter_runner::client::RunnerClient;
use shelter_runner::worker::execute_job;
use shelter_testing::assert_contains;
use treat::axum::extract::Request;
use treat::axum::http::StatusCode;
use treat::axum::middleware::{Next, from_fn};
use treat::axum::response::{IntoResponse as _, Response};

use super::ci_debug::vm::{self, local};
use super::execute;
use super::fixture::{ProjectFixture, stored_manifest};
use super::git_http::spawn_server;
use super::runner::{FakeVm, Runners, SYSTEM, Script, manifest, routes};
use super::{accept, hurried, refuse};
use crate::AppState;
use crate::server::ci::Runner;
use crate::server::ci_cache;
use crate::server::ci_evaluations;
use crate::server::proposals::rows;
use crate::server::query::statement;
use crate::server::{ci_automation, ci_effects};

/// Refuses to end jobs for which `when` holds.
async fn refuse_ends(f: &ProjectFixture, when: &str) {
    let end = format!(
        "UPDATE OF status ON sandbox_jobs
         WHEN OLD.status = 'running' AND NEW.status <> 'queued' AND {when}"
    );
    refuse(&f.state.db, &end).await;
}

async fn value<T: TryGetable>(f: &ProjectFixture, sql: &str) -> T {
    let row = f.state.db.query_one_raw(statement(sql, [])).await;
    row.unwrap().unwrap().try_get_by_index(0).unwrap()
}

/// The status and the log of the newest job of `kind`.
async fn newest(f: &ProjectFixture, kind: &str) -> (String, String) {
    let sql = "SELECT status, coalesce(log, '') FROM sandbox_jobs WHERE kind = ?
               ORDER BY id DESC LIMIT 1";
    let row = f.state.db.query_one_raw(statement(sql, [kind.into()]));
    let row = row.await.unwrap().expect(kind);
    (
        row.try_get_by_index(0).unwrap(),
        row.try_get_by_index(1).unwrap(),
    )
}

async fn until(what: &str, holds: impl AsyncFn() -> bool) {
    for _ in 0..1200 {
        if holds().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("waited too long: {what}");
}

/// This server's own runner, whose VMs never start. `None` without KVM.
fn dead_runner(state: &AppState) -> Option<Arc<Runner>> {
    if std::fs::File::options()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_err()
    {
        eprintln!("skipped: no KVM");
        return None;
    }
    let dir = state.data_dir.join("dead-vm");
    std::fs::create_dir(&dir).unwrap();
    let image =
        r#"{"name":"dead","kernel":"kernel","rootfs":"rootfs","kernel_format":"elf","cmdline":""}"#;
    let id = "0".repeat(64);
    for (name, text) in [
        ("image.json", image),
        ("id", id.as_str()),
        ("kernel", ""),
        ("rootfs", ""),
        ("vmm", "#!/bin/sh\nexit 1\n"),
    ] {
        std::fs::write(dir.join(name), text).unwrap();
    }
    let vmm: PathBuf = dir.join("vmm");
    std::fs::set_permissions(&vmm, std::fs::Permissions::from_mode(0o755)).unwrap();
    Some(vm::open(state, &vmm, &dir))
}

/// Pushes a commit with `files` to `main`, and gives its ID.
async fn push(f: &ProjectFixture, files: &[(&str, &str)]) -> String {
    hex::encode(f.push_files(files).await)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_of_this_server_ends_once_the_database_takes_it() {
    let Some((f, runner)) = local("alice/full", dead_runner).await else {
        return;
    };
    // Without a flake there is nothing to run.
    push(&f, &[("README", "hi")]).await;
    refuse_ends(&f, "true").await;
    let run = tokio::spawn({
        let (state, runner) = (f.state.clone(), runner.clone());
        async move { ci_automation::run_next(&state, &runner).await }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(newest(&f, "trunk").await.0, "running");
    accept(&f.state.db).await;
    assert!(run.await.unwrap().unwrap());
    assert_eq!(newest(&f, "trunk").await.0, "passed");

    // It takes everything but the result.
    let again = "UPDATE sandbox_jobs SET status = 'queued'";
    f.state.db.execute_unprepared(again).await.unwrap();
    refuse_ends(&f, "NEW.status = 'passed'").await;
    assert!(ci_automation::run_next(&f.state, &runner).await.unwrap());
    let (status, log) = newest(&f, "trunk").await;
    assert_eq!(status, "error");
    assert_contains(&log, "refused by the test");
}

/// Nothing started yet, so it waits for the database.
#[tokio::test(flavor = "multi_thread")]
async fn a_busy_database_ends_no_job_before_its_vm_starts() {
    let Some((f, runner)) = local("alice/wait", dead_runner).await else {
        return;
    };
    let commit = push(&f, &[("flake.nix", "{ outputs = _: { }; }")]).await;
    let db = &f.state.db;
    let hide = "ALTER TABLE project_secrets RENAME TO hidden";
    db.execute_unprepared(hide).await.unwrap();
    let show = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let show = "ALTER TABLE hidden RENAME TO project_secrets";
        db.execute_unprepared(show).await.unwrap();
    };
    let (ran, ()) = tokio::join!(ci_automation::run_next(&f.state, &runner), show);
    assert!(ran.unwrap());
    let (_, log) = newest(&f, "trunk").await;
    assert!(!log.contains("no such table"), "{log}");

    let project = rows::project_id(&*f.project().await);
    refuse(db, "UPDATE OF effect_secrets ON sandbox_jobs").await;
    super::execute(
        db,
        "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, target_system, effect_name, bookmark)
         VALUES (?1, 'effect', 'one', ?2, 'x86_64-linux', 'one', 'main')",
        [project.as_str().into(), commit.as_str().into()],
    )
    .await;
    ci_effects::spawn_local_pool(f.state.clone());
    until("the effect starts", async || {
        newest(&f, "effect").await.0 != "queued"
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    accept(db).await;
    until("the effect ends", async || {
        newest(&f, "effect").await.0 == "error"
    })
    .await;
    let (_, log) = newest(&f, "effect").await;
    assert!(!log.contains("refused by the test"), "{log}");

    // An effect that starts now would be cut off.
    refuse(db, "UPDATE OF effect_secrets ON sandbox_jobs").await;
    let again = "UPDATE sandbox_jobs SET status = 'queued' WHERE kind = 'effect'";
    db.execute_unprepared(again).await.unwrap();
    until("the effect starts again", async || {
        newest(&f, "effect").await.0 == "running"
    })
    .await;
    f.state.background.stop();
    accept(db).await;
    until("the effect is put back or ends", async || {
        newest(&f, "effect").await.0 != "running"
    })
    .await;
    assert_eq!(newest(&f, "effect").await.0, "queued");
    let starts = "SELECT attempt - earlier_attempts FROM sandbox_jobs WHERE kind = 'effect'";
    // Only the first time counts.
    assert_eq!(value::<i64>(&f, starts).await, 1);
    let given = "SELECT count(*) FROM sandbox_jobs WHERE effect_secrets IS NOT NULL";
    assert_eq!(value::<i64>(&f, given).await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_build_whose_vm_dies_while_the_server_stops_runs_again() {
    let Some((f, runner)) = local("alice/stop", dead_runner).await else {
        return;
    };
    let vmm = f.state.data_dir.join("dead-vm/vmm");
    std::fs::write(vmm, "#!/bin/sh\nsleep 1\nexit 1\n").unwrap();
    push(&f, &[("flake.nix", "{ outputs = _: { }; }")]).await;
    let run = tokio::spawn({
        let state = f.state.clone();
        async move { ci_automation::run_next(&state, &runner).await }
    });
    until("the build runs", async || {
        newest(&f, "trunk").await.0 == "running"
    })
    .await;
    f.state.background.stop();
    assert!(run.await.unwrap().unwrap());
    assert_eq!(newest(&f, "trunk").await.0, "running");
    ci_automation::recover(&f.state.db).await.unwrap();
    assert_eq!(newest(&f, "trunk").await.0, "queued");
}

/// It would start with little time left, and never run again once it is cut off.
#[tokio::test(flavor = "multi_thread")]
async fn an_effect_whose_inputs_are_built_while_the_server_stops_waits_again() {
    let Some((f, _)) = local("alice/inputs", dead_runner).await else {
        return;
    };
    // Its closure is not there, so it has to be built.
    let vmm = f.state.data_dir.join("dead-vm/vmm");
    std::fs::write(vmm, "#!/bin/sh\ntouch \"$0-started\"\nsleep 2\nexit 1\n").unwrap();
    let commit = push(&f, &[("flake.nix", "{ outputs = _: { }; }")]).await;
    let project = rows::project_id(&*f.project().await);
    let sql = "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, target_system, effect_name, bookmark)
               VALUES (?1, 'effect', 'one', ?2, 'x86_64-linux', 'one', 'main')";
    let values = [project.as_str().into(), commit.as_str().into()];
    execute(&f.state.db, sql, values).await;
    ci_effects::spawn_local_pool(f.state.clone());
    let started = f.state.data_dir.join("dead-vm/vmm-started");
    until("the VM for the inputs starts", async || started.exists()).await;
    f.state.background.stop();
    until("the effect is put back or ends", async || {
        newest(&f, "effect").await.0 != "running"
    })
    .await;
    let (status, log) = newest(&f, "effect").await;
    assert_eq!(status, "queued", "{log}");
    let starts = "SELECT attempt - earlier_attempts FROM sandbox_jobs WHERE kind = 'effect'";
    assert_eq!(value::<i64>(&f, starts).await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_effect_whose_vm_boots_while_the_server_stops_goes_back() {
    let Some((vmm, image)) = vm::guest_image() else {
        return;
    };
    // Boots slowly while `slow` exists.
    let runner = |state: &AppState| {
        let own = state.data_dir.join("slow-vmm");
        let script = format!(
            "#!/bin/sh\nif [ -e \"$0-slow\" ]; then touch \"$0-started\"; sleep 2; fi\nexec {} \"$@\"\n",
            vmm.display()
        );
        std::fs::write(&own, script).unwrap();
        std::fs::set_permissions(&own, std::fs::Permissions::from_mode(0o755)).unwrap();
        Some(vm::open(state, &own, &image))
    };
    let (f, runner) = local("alice/boots", runner).await.unwrap();
    let flake = r#"{ outputs = _: { herculesCI.onPush.default.outputs.effects.deploy = derivation {
        name = "deploy"; isEffect = true; system = "x86_64-linux"; builder = "/bin/sh"; args = [ "-c" "echo ran" ];
    }; }; }"#;
    push(&f, &[("flake.nix", flake)]).await;
    vm::run_jobs(&f.state, &runner).await;
    assert_eq!(newest(&f, "effect").await.0, "queued");

    let file = |name: &str| f.state.data_dir.join(format!("slow-vmm-{name}"));
    std::fs::write(file("slow"), "").unwrap();
    ci_effects::spawn_local_pool(f.state.clone());
    let started = file("started");
    until("the effect's VM starts", async || started.exists()).await;
    f.state.background.stop();
    until("the effect is put back or ends", async || {
        newest(&f, "effect").await.0 != "running"
    })
    .await;
    let (status, log) = newest(&f, "effect").await;
    assert_eq!(status, "queued", "{log}");
    let starts = "SELECT attempt - earlier_attempts FROM sandbox_jobs WHERE kind = 'effect'";
    assert_eq!(value::<i64>(&f, starts).await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_effect_that_runs_when_the_server_stops_goes_on() {
    let Some((f, runner)) = local("alice/runs", vm::runner).await else {
        return;
    };
    let flake = r#"{ outputs = _: { herculesCI.onPush.default.outputs.effects.deploy = derivation {
        name = "deploy"; isEffect = true; system = "x86_64-linux"; builder = "/bin/sh";
        args = [ "-c" "echo begun; read -t 3 < /dev/zero; echo ended" ];
    }; }; }"#;
    push(&f, &[("flake.nix", flake)]).await;
    vm::run_jobs(&f.state, &runner).await;
    ci_effects::spawn_local_pool(f.state.clone());
    until("the effect writes", async || {
        newest(&f, "effect").await.1.contains("begun")
    })
    .await;
    f.state.background.stop();
    until("the effect ends", async || {
        newest(&f, "effect").await.0 != "running"
    })
    .await;
    let (status, log) = newest(&f, "effect").await;
    assert_eq!(status, "passed", "{log}");
    assert!(log.contains("ended"), "{log}");
    let starts = "SELECT attempt - earlier_attempts FROM sandbox_jobs WHERE kind = 'effect'";
    assert_eq!(value::<i64>(&f, starts).await, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_busy_database_ends_no_build_whose_vm_runs() {
    let Some((f, runner)) = local("alice/busy", vm::runner).await else {
        return;
    };
    let flake = r#"{ outputs = _: { checks.x86_64-linux.unit = derivation {
        name = "unit"; system = "x86_64-linux"; builder = "/bin/sh"; args = [ "-c" "echo ok > $out" ];
    }; }; }"#;
    push(&f, &[("flake.nix", flake)]).await;
    let db = &f.state.db;
    let sandboxes = f.state.data_dir.join("playpen/sandboxes");
    // What the build reads next, once it knows the outputs.
    let busy = async {
        until("the VM starts", async || {
            std::fs::read_dir(&sandboxes).is_ok_and(|mut dir| dir.next().is_some())
        })
        .await;
        let hide = "ALTER TABLE projects RENAME COLUMN cache_dev_shells TO hidden";
        db.execute_unprepared(hide).await.unwrap();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        // The query lets a connection that has not seen the first change notice it, which `ALTER` alone does not.
        let show = "SELECT hidden FROM projects LIMIT 0;
                    ALTER TABLE projects RENAME COLUMN hidden TO cache_dev_shells";
        db.execute_unprepared(show).await.unwrap();
    };
    let (ran, ()) = tokio::join!(ci_automation::run_next(&f.state, &runner), busy);
    assert!(ran.unwrap());
    let (status, log) = newest(&f, "trunk").await;
    assert_eq!(status, "passed", "{log}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_effect_whose_end_was_refused_does_not_hold_up_the_next() {
    let Some((f, _)) = local("alice/stuck", dead_runner).await else {
        return;
    };
    let commit = push(&f, &[("flake.nix", "{ outputs = _: { }; }")]).await;
    let project = rows::project_id(&*f.project().await);
    refuse_ends(&f, "NEW.kind = 'effect'").await;
    for name in ["one", "two"] {
        let sql = "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, target_system, effect_name, bookmark)
                 VALUES (?1, 'effect', ?2, ?3, 'x86_64-linux', ?2, 'main')";
        execute(
            &f.state.db,
            sql,
            [project.as_str().into(), name.into(), commit.as_str().into()],
        )
        .await;
    }
    ci_effects::spawn_local_pool(f.state.clone());
    let count = async |status: &str| {
        let sql = format!(
            "SELECT count(*) FROM sandbox_jobs WHERE kind = 'effect' AND status = '{status}'"
        );
        value::<i64>(&f, &sql).await
    };
    until("the first effect runs", async || {
        count("running").await == 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!((count("running").await, count("queued").await), (1, 1));
    accept(&f.state.db).await;
    until("both effects are over", async || count("error").await == 2).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cache_jobs_without_a_vm_end_after_a_few_tries_and_the_page_says_why() {
    let Some((f, runner)) = local("alice/dead", dead_runner).await else {
        return;
    };
    let commit = push(&f, &[("flake.nix", "{ outputs = _: { }; }")]).await;
    // As the build of the push left it, before the server stopped.
    let flake = stored_manifest(&manifest(&[("packages", "app", "app")]));
    let flake = flake.replace(SYSTEM, "x86_64-linux");
    let built = "UPDATE sandbox_jobs SET status = 'passed', manifest = ? WHERE kind = 'trunk'";
    let built = statement(built, [flake.into()]);
    f.state.db.execute_raw(built).await.unwrap();
    let waiting = "SELECT count(*) FROM sandbox_jobs WHERE kind = 'cache' AND status = 'queued'";
    let registry = &f.state.registry;
    until("the project is closed", async || {
        registry.clean(Duration::ZERO).await;
        registry.loaded_count().await == 0
    })
    .await;
    ci_cache::queue_missing_cache_jobs(&f.state).await.unwrap();
    assert_eq!(registry.loaded_count().await, 0, "a look opens no project");
    for left in [1, 1, 0] {
        assert_eq!(value::<i64>(&f, waiting).await, 1);
        // Another look changes nothing while one waits.
        ci_cache::queue_missing_cache_jobs(&f.state).await.unwrap();
        assert_eq!(value::<i64>(&f, waiting).await, 1);
        assert!(ci_automation::run_next(&f.state, &runner).await.unwrap());
        assert_eq!(value::<i64>(&f, waiting).await, left);
    }
    assert_eq!(newest(&f, "cache").await.0, "error");
    ci_cache::queue_missing_cache_jobs(&f.state).await.unwrap();
    assert_eq!(value::<i64>(&f, waiting).await, 0);
    let page =
        ci_evaluations::flake_evaluation_inner(&f.state, &f.alice.user.id, f.path, &commit).await;
    let failures = page.unwrap().unwrap().cache_failures;
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].system, "x86_64-linux");
    assert!(!failures[0].log.is_empty());
}

const PACKAGES: &str = r#"{
  outputs = _: let
    build = name: text: derivation {
      inherit name; system = "x86_64-linux"; builder = "/bin/sh"; args = [ "-c" "echo ${text} > $out" ];
    };
    # Two libraries with the same contents, as in the closure of nixpkgs' htop.
    libs = "${build "lib-1" "lib"} ${build "lib-2" "lib"}";
  in {
    packages.x86_64-linux = { a = build "a" libs; b = build "b" "b"; c = build "c" "c"; d = build "d" "d"; };
  };
}"#;

/// Needs what the tests of playpen-nix need, and skips itself without it.
#[tokio::test(flavor = "multi_thread")]
async fn a_cache_job_of_this_server_makes_room_and_survives_a_restart() {
    let Some((mut f, runner)) = local("alice/cache", vm::runner).await else {
        return;
    };
    let commit = push(&f, &[("flake.nix", PACKAGES)]).await;
    vm::run_jobs(&f.state, &runner).await;
    let (status, log) = newest(&f, "trunk").await;
    assert_eq!(status, "passed", "{log}");
    let cached = "SELECT count(*) FROM shelter_nars";
    assert_eq!(value::<i64>(&f, cached).await, 6, "{log}");
    let different = "SELECT count(DISTINCT nar_hash) FROM shelter_nars";
    assert_eq!(value::<i64>(&f, different).await, 5);
    let lose = "DELETE FROM shelter_nars; DELETE FROM shelter_nar_derivers;
                DELETE FROM shelter_exports; DELETE FROM shelter_builds";
    f.state.db.execute_unprepared(lose).await.unwrap();
    ci_cache::queue_missing_cache_jobs(&f.state).await.unwrap();

    // A deployment needs the slot to build its inputs. It gets it after the package at hand.
    let run = tokio::spawn({
        let (state, runner) = (f.state.clone(), runner.clone());
        async move { ci_automation::run_next(&state, &runner).await }
    });
    until("the job runs", async || {
        newest(&f, "cache").await.0 == "running"
    })
    .await;
    let slot = runner.urgent_slot().await.unwrap();
    let packages = "SELECT count(*) FROM shelter_exports WHERE published = 1";
    let added: i64 = value(&f, cached).await;
    // `a` has three paths.
    assert!((1..=3).contains(&added), "{added}");
    drop(slot);
    assert!(run.await.unwrap().unwrap());
    // The next one adds the rest, until the server stops after another package.
    assert_eq!(newest(&f, "cache").await.0, "queued");
    assert_eq!(value::<i64>(&f, packages).await, 1);
    let run = tokio::spawn({
        let (state, runner) = (f.state.clone(), runner.clone());
        async move { ci_automation::run_next(&state, &runner).await }
    });
    until("another package is there", async || {
        value::<i64>(&f, cached).await > added
    })
    .await;
    run.abort();
    assert!(run.await.unwrap_err().is_cancelled());
    assert_eq!(newest(&f, "cache").await.0, "running");
    let stopped = Arc::downgrade(&runner);
    drop(runner);
    f.state.ci = None;
    f.app = super::router(f.state.clone());
    until("the runner is gone", async || stopped.strong_count() == 0).await;

    ci_automation::recover(&f.state.db).await.unwrap();
    let runner = vm::runner(&f.state).unwrap();
    f.state.ci = Some(runner.clone());
    ci_cache::queue_missing_cache_jobs(&f.state).await.unwrap();
    vm::run_jobs(&f.state, &runner).await;
    let (status, log) = newest(&f, "cache").await;
    assert_eq!(status, "passed", "{log}");
    assert_eq!(value::<i64>(&f, cached).await, 6);
    // Also what the interrupted job added is a build of the commit, for a release to have.
    let project = f.project().await;
    let builds = project.storage.read_builds(project.id, &commit).await;
    assert_eq!(builds.unwrap().len(), 4);
}

/// Needs what the tests of playpen-nix need, and skips itself without it.
#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_project_stops_its_job_on_this_server() {
    let Some((f, runner)) = local("alice/gone", vm::runner).await else {
        return;
    };
    let endless = r#"{ outputs = _: { checks.x86_64-linux.endless = derivation {
      name = "endless"; system = "x86_64-linux"; builder = "/bin/sh"; args = [ "-c" "while :; do :; done" ];
    }; }; }"#;
    push(&f, &[("flake.nix", endless)]).await;
    let run = tokio::spawn({
        let (state, runner) = (f.state.clone(), runner.clone());
        async move { ci_automation::run_next(&state, &runner).await }
    });
    until("the job runs", async || {
        newest(&f, "trunk").await.0 == "running"
    })
    .await;
    // Its VM starts.
    tokio::time::sleep(Duration::from_secs(2)).await;
    f.delete().await;
    let ended = tokio::time::timeout(Duration::from_secs(20), run).await;
    assert!(ended.expect("the job goes on").unwrap().unwrap());
}

/// Fails the first two requests to each path: the first one before the server sees it, and the second one
/// after that, as when the server restarts.
async fn restarting(
    seen: Arc<Mutex<HashMap<String, u32>>>,
    request: Request,
    next: Next,
) -> Response {
    let tries = {
        let mut seen = seen.lock();
        let tries = seen.entry(request.uri().path().to_owned()).or_default();
        *tries += 1;
        *tries
    };
    let lost = || StatusCode::BAD_GATEWAY.into_response();
    match tries {
        1 => lost(),
        2 => {
            next.run(request).await;
            lost()
        }
        _ => next.run(request).await,
    }
}

#[tokio::test]
async fn a_remote_job_survives_requests_that_get_lost() {
    let r = Runners::new("alice/lossy").await;
    let runner = r.enroll(true).await;
    let commit = r.commit(1, "flake", None).await;
    let vm = FakeVm::new(Script {
        manifests: HashMap::from([(
            "flake".into(),
            manifest(&[("packages", "app", "app"), ("effects", "deploy", "deploy")]),
        )]),
        ..Script::default()
    });
    let job = r.queue("trunk", &commit, None, None).await;
    let claimed = r.claim(&runner).await.unwrap();
    let seen = Arc::new(Mutex::new(HashMap::new()));
    let app = routes(r.f.state.clone()).layer(from_fn({
        let seen = seen.clone();
        move |request, next| restarting(seen.clone(), request, next)
    }));
    let (url, server) = spawn_server(app).await;
    let client = RunnerClient::new(&url, runner.token.clone()).unwrap();
    let slots = Arc::new(AtomicU32::new(1));
    hurried(execute_job(&client, &vm, &slots, claimed.clone())).await;
    server.abort();
    let log: String = r.column(job, "log").await;
    assert_eq!(r.status(job).await, "passed", "{log}");
    assert!(r.is_cached("app").await, "{log}");
    let paths: HashSet<String> = seen.lock().keys().cloned().collect();
    for part in [
        "source",
        "plan",
        "artifacts",
        "files",
        "complete",
        "heartbeat",
    ] {
        assert!(
            paths.iter().any(|path| path.contains(part)),
            "{part}: {paths:?}"
        );
    }

    // The server stopped after it moved the closure of the effect, and before it stored that the job is over.
    let running = "UPDATE sandbox_jobs SET status = 'running', lease_expires_at = 9999999999999
                   WHERE kind = 'trunk'";
    r.f.state.db.execute_unprepared(running).await.unwrap();
    let request = CompleteRequest {
        manifest_json: Some(
            manifest(&[("packages", "app", "app"), ("effects", "deploy", "deploy")]).to_string(),
        ),
        ..CompleteRequest::new(RunnerJobStatus::Passed, String::new())
    };
    let client = r.client(&runner);
    client.complete(&claimed, &request).await.unwrap();
    let log: String = r.column(job, "log").await;
    assert_eq!(r.status(job).await, "passed", "{log}");

    // A result that the database refuses for a while. After some tries the server stores an error instead,
    // which must not get in when the database just takes writes again.
    r.f.state.db.execute_unprepared(running).await.unwrap();
    let no_error = "CREATE TRIGGER no_error BEFORE UPDATE OF status ON sandbox_jobs
                    WHEN NEW.status = 'error' BEGIN SELECT RAISE(ABORT, 'no error'); END";
    r.f.state.db.execute_unprepared(no_error).await.unwrap();
    refuse_ends(&r.f, "true").await;
    hurried(async {
        tokio::join!(
            async { client.complete(&claimed, &request).await.unwrap() },
            async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                assert_eq!(r.status(job).await, "running");
                accept(&r.f.state.db).await;
            }
        )
    })
    .await;
    assert_eq!(r.status(job).await, "passed");
    let effects = "SELECT count(*) FROM sandbox_jobs WHERE kind = 'effect'";
    assert_eq!(value::<i64>(&r.f, effects).await, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cache_job_that_a_dead_runner_took_is_tried_again() {
    let r = Runners::new("alice/chain").await;
    let runner = r.enroll(true).await;
    let commit = r.commit(1, "flake", None).await;
    let vm = |dead| {
        FakeVm::new(Script {
            manifests: HashMap::from([(
                "flake".into(),
                manifest(&[("packages", "a", "a"), ("packages", "b", "b")]),
            )]),
            dead,
            ..Script::default()
        })
    };
    r.queue("trunk", &commit, None, None).await;
    r.run(&runner, &vm(false)).await;
    let lose = "DELETE FROM shelter_exports; DELETE FROM shelter_nars; DELETE FROM shelter_builds";
    r.f.state.db.execute_unprepared(lose).await.unwrap();
    ci_cache::queue_missing_cache_jobs(&r.f.state)
        .await
        .unwrap();
    let failed = r.run(&runner, &vm(true)).await;
    assert_eq!(failed.kind, RunnerJobKind::Cache);
    let next = r.run(&runner, &vm(false)).await;
    assert_eq!(next.kind, RunnerJobKind::Cache);
    assert!(r.is_cached("a").await && r.is_cached("b").await);
    assert!(r.claim(&runner).await.is_none());

    // One that added something starts the count again.
    let failures = "SELECT cache_failures FROM sandbox_jobs WHERE kind = 'cache'";
    assert_eq!(value::<i64>(&r.f, failures).await, 0);
}

/// The effect is over, but the server takes nothing until its lease is.
#[tokio::test]
async fn a_runner_says_what_an_effect_used_also_after_its_lease() {
    let r = Runners::new("alice/offline").await;
    let runner = r.enroll(true).await;
    let commit = r.commit(1, "flake", None).await;
    let job = r.queue("effect", &commit, None, Some("deploy")).await;
    let claimed = r.claim(&runner).await.unwrap();
    let away = Arc::new(Mutex::new(false));
    let app = routes(r.f.state.clone()).layer(from_fn({
        let away = away.clone();
        move |request: Request, next: Next| {
            let away = away.clone();
            async move {
                let path = request.uri().path().to_owned();
                if *away.lock() && (path.ends_with("/complete") || path.ends_with("/heartbeat")) {
                    return StatusCode::BAD_GATEWAY.into_response();
                }
                let answer = next.run(request).await;
                // The first one confirms the job.
                *away.lock() |= path.ends_with("/heartbeat");
                answer
            }
        }
    }));
    let (url, server) = spawn_server(app).await;
    let client = RunnerClient::new(&url, runner.token.clone()).unwrap();
    let slots = Arc::new(AtomicU32::new(1));
    // It ends at once, and used nothing.
    let vm = FakeVm::new(Script {
        dead: true,
        ..Script::default()
    });
    let ran = hurried(async {
        tokio::join!(execute_job(&client, &vm, &slots, claimed), async {
            tokio::time::sleep(Duration::from_secs(90)).await;
            let later = crate::server::storage::now_millis() + 120_000;
            let reaped = crate::server::ci_runner_api::reap_expired_leases(&r.f.state, later);
            assert_eq!(reaped.await.unwrap(), 1);
            *away.lock() = false;
        })
    });
    ran.await;
    server.abort();
    assert_eq!(r.status(job).await, "error");
    let unknown = "SELECT count(*) FROM sandbox_jobs WHERE effect_secrets IS NOT NULL";
    assert_eq!(value::<i64>(&r.f, unknown).await, 0);
}
