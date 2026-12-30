//! Orders of events that broke a rule of `models/ci_jobs.qnt`, which has their numbers.

use std::time::Duration;

use sea_orm::ConnectionTrait as _;
use shelter_proto::runner::{
    CompleteRequest, CredentialHit, PollRequest, RunnerJobStatus, SshSignRef,
};

use super::runner::{Runners, SYSTEM, manifest};
use super::{accept, execute, hurried, refuse};
use crate::server::ci_evaluations;
use crate::server::ci_runner_api::reap_expired_leases;
use crate::server::ci_runners;
use crate::server::ci_schedules::{ScheduleWhen, run_due_schedules, upsert_schedule};
use crate::server::enums::{ProjectSecretKind, SecretAvailability};
use crate::server::query::{column, statement};
use crate::server::secrets::{self, UpsertProjectSecret};
use crate::server::storage::now_millis;

const DEPLOY: (&str, &str, &str) = ("effects", "deploy", "deploy");

/// Lets every lease end.
async fn reap(r: &Runners) {
    let later = now_millis() + 120_000;
    reap_expired_leases(&r.f.state, later).await.unwrap();
}

fn passed(outputs: &[(&str, &str, &str)]) -> CompleteRequest {
    CompleteRequest {
        manifest_json: Some(manifest(outputs).to_string()),
        ..CompleteRequest::new(RunnerJobStatus::Passed, String::new())
    }
}

/// The name and status of every effect, oldest first.
async fn effects(r: &Runners) -> Vec<String> {
    let sql =
        "SELECT effect_name || ' ' || status FROM sandbox_jobs WHERE kind = 'effect' ORDER BY id";
    column(&r.f.state.db, sql, []).await.unwrap()
}

/// What the audit log says of jobs, as `name action`.
async fn audit(r: &Runners) -> Vec<String> {
    let sql = "SELECT secret_name || ' ' || action FROM secret_audit_events
               WHERE actor_id IS NULL ORDER BY created_at, rowid";
    column(&r.f.state.db, sql, []).await.unwrap()
}

async fn add_secret(r: &Runners, name: &str, kind: ProjectSecretKind) -> String {
    add_secret_for(r, name, kind, SecretAvailability::TrunkEffects).await
}

/// Gives the ID of its first rule, by which a runner reports its uses.
async fn add_secret_for(
    r: &Runners,
    name: &str,
    kind: ProjectSecretKind,
    availability: SecretAvailability,
) -> String {
    let http = kind == ProjectSecretKind::HttpHeader;
    let secret = UpsertProjectSecret {
        name: name.into(),
        kind,
        header_name: http.then(|| "token".into()),
        allowed_hosts: http.then(|| "api.example".into()).into_iter().collect(),
        availability: Some(availability),
        value: "a real value".into(),
        dry_run_value: None,
    };
    let f = &r.f;
    let secret = secrets::upsert(&f.state, &f.alice.user, f.path, secret);
    format!("{}:0", secret.await.unwrap().id)
}

/// Passes on the uses of secrets `hits`, by their rules.
fn used(hits: &[&str]) -> CompleteRequest {
    let hit = |rule: &&str| CredentialHit {
        rule_id: (*rule).into(),
        hits: 1,
    };
    CompleteRequest {
        credential_hits: hits.iter().map(hit).collect(),
        ..CompleteRequest::new(RunnerJobStatus::Passed, "forged")
    }
}

fn signed(key: &str) -> SshSignRef {
    SshSignRef {
        key_id: key.into(),
        secret_id: None,
        host: Some("web1".into()),
        at_ms: 1,
    }
}

/// R13.
#[tokio::test]
async fn an_effect_whose_runner_vanishes_leaves_its_secrets_in_the_audit_log() {
    let r = Runners::new("alice/vanished").await;
    let api = add_secret(&r, "API", ProjectSecretKind::HttpHeader).await;
    let commit = r.commit(1, "flake", None).await;
    let runner = r.enroll(true).await;
    let job = r.queue("effect", &commit, None, Some("deploy")).await;
    // One that never started used nothing.
    r.claim(&runner).await.unwrap();
    reap(&r).await;
    assert_eq!(audit(&r).await, [""; 0]);

    let lease = r.start(&runner).await;
    reap(&r).await;
    assert_eq!(r.status(job).await, "error");
    assert_eq!(audit(&r).await, ["API use_unknown"]);

    // It is back, and says what it did, twice. That changes nothing else, and it names only what it had.
    let mut late = used(&[&api, "other:0"]);
    late.ssh_signs = vec![signed("forged")];
    for _ in 0..2 {
        r.client(&runner).complete(&lease, &late).await.unwrap();
    }
    assert_eq!(audit(&r).await, ["API use_unknown", "API token"]);
    assert_eq!(r.status(job).await, "error");

    // The same report in time leaves no doubt.
    r.queue("effect", &commit, None, Some("next")).await;
    let lease = r.start(&runner).await;
    late.ssh_signs.clear();
    for _ in 0..2 {
        r.client(&runner).complete(&lease, &late).await.unwrap();
    }
    assert_eq!(audit(&r).await.len(), 3);

    // Nobody waits for one for ever.
    r.queue("effect", &commit, None, Some("last")).await;
    let lease = r.start(&runner).await;
    reap(&r).await;
    let day = "UPDATE sandbox_jobs SET finished_at = finished_at - 25 * 3600 * 1000";
    r.f.state.db.execute_unprepared(day).await.unwrap();
    r.client(&runner).complete(&lease, &late).await.unwrap();
    assert_eq!(audit(&r).await.len(), 4);
}

/// R13: a report adds a limited number of short rows.
#[tokio::test]
async fn a_report_of_uses_has_limits() {
    let r = Runners::new("alice/flood").await;
    let api = add_secret(&r, "API", ProjectSecretKind::HttpHeader).await;
    let commit = r.commit(1, "flake", None).await;
    let runner = r.enroll(true).await;
    r.queue("effect", &commit, None, Some("deploy")).await;
    let lease = r.start(&runner).await;
    let nowhere = api.replace(":0", ":7");
    let mut request = used(&[&api, &api, &nowhere, &nowhere]);
    request.ssh_signs = vec![signed(&"k".repeat(5000)); 300];
    r.client(&runner).complete(&lease, &request).await.unwrap();
    let rows = audit(&r).await;
    let longest = rows.iter().map(String::len).max();
    assert_eq!((rows.len(), longest), (258, Some(255 + " ssh_sign".len())));
}

/// R13: also of a job that is no effect, and ends as its runner may no longer have it.
#[tokio::test]
async fn a_job_that_ends_without_its_runner_keeps_the_uses_it_reported() {
    let r = Runners::new("alice/fetch").await;
    let kind = ProjectSecretKind::HttpHeader;
    let fetch = add_secret_for(&r, "GITLAB", kind, SecretAvailability::SourceFetch).await;
    let commit = r.commit(1, "flake", None).await;
    let runner = r.enroll(true).await;
    let job = r.queue("scratch", &commit, None, None).await;
    r.start(&runner).await;
    reap(&r).await;
    let lease = r.start(&runner).await;
    let (id, scope) = (&runner.runner.id, Some(&r.project));
    ci_runners::set_runner_enabled(&r.f.state.db, id, scope, false)
        .await
        .unwrap();
    let client = r.client(&runner);
    client.complete(&lease, &used(&[&fetch])).await.unwrap();
    assert_eq!(r.status(job).await, "error");
    assert_eq!(audit(&r).await, ["GITLAB source_fetch"]);
}

/// R13: its runner may have built it, and fetched private inputs for that.
#[tokio::test]
async fn an_effect_records_what_it_fetched_its_sources_with() {
    let r = Runners::new("alice/sources").await;
    let kind = ProjectSecretKind::HttpHeader;
    let api = add_secret(&r, "API", kind).await;
    let fetch = add_secret_for(&r, "GITLAB", kind, SecretAvailability::SourceFetch).await;
    let commit = r.commit(1, "flake", None).await;
    let runner = r.enroll(true).await;
    r.queue("effect", &commit, None, Some("deploy")).await;
    let lease = r.start(&runner).await;
    let request = used(&[&api, &fetch]);
    r.client(&runner).complete(&lease, &request).await.unwrap();
    let mut uses = audit(&r).await;
    uses.sort();
    assert_eq!(uses, ["API token", "GITLAB source_fetch"]);
}

/// R13: the reaper ends the effect while the server works on its result.
#[tokio::test(flavor = "multi_thread")]
async fn a_report_that_meets_the_reaper_keeps_its_uses() {
    let r = Runners::new("alice/meet").await;
    let api = add_secret(&r, "API", ProjectSecretKind::HttpHeader).await;
    let commit = r.commit(1, "flake", None).await;
    let runner = r.enroll(true).await;
    r.queue("effect", &commit, None, Some("deploy")).await;
    let lease = r.start(&runner).await;
    let db = &r.f.state.db;
    let end = "UPDATE OF status ON sandbox_jobs WHEN NEW.status = 'passed'";
    refuse(db, end).await;
    let (client, request) = (r.client(&runner), used(&[&api]));
    let (completed, ()) = tokio::join!(client.complete(&lease, &request), async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let reaped = "UPDATE sandbox_jobs SET status = 'error', finished_at = ?";
        execute(db, reaped, [now_millis().into()]).await;
        accept(db).await;
    });
    completed.unwrap();
    assert_eq!(audit(&r).await, ["API token"]);
}

/// R12: the old machine hears of the takeover only later.
#[tokio::test]
async fn an_effect_of_a_runner_that_was_taken_over_holds_its_bookmark() {
    let r = Runners::new("alice/taken").await;
    let commit = r.commit(1, "flake", None).await;
    let (old, other) = (r.enroll(true).await, r.enroll(true).await);
    let first = r.queue("effect", &commit, None, Some("one")).await;
    r.queue("effect", &commit, None, Some("two")).await;
    r.start(&old).await;
    let owner = r.f.alice.user.id.as_str();
    ci_runners::take_over_runner(&r.f.state, &old.runner.id, Some(&r.project), owner)
        .await
        .unwrap();
    assert!(r.claim(&other).await.is_none(), "two effects run");
    reap(&r).await;
    assert_eq!(r.status(first).await, "error");
    assert!(r.claim(&other).await.is_some());
}

/// R11: also if the newer push has no effects, which the older one would bring back.
#[tokio::test]
async fn an_older_build_that_passes_last_deploys_nothing() {
    let r = Runners::new("alice/older").await;
    let commit = r.commit(1, "flake", None).await;
    let builders = [r.enroll(false).await, r.enroll(false).await];
    for _ in 0..2 {
        r.queue("trunk", &commit, None, None).await;
    }
    let older = r.start(&builders[0]).await;
    let newer = r.start(&builders[1]).await;
    let client = r.client(&builders[1]);
    client.complete(&newer, &passed(&[])).await.unwrap();
    let client = r.client(&builders[0]);
    client.complete(&older, &passed(&[DEPLOY])).await.unwrap();
    assert_eq!(r.status(older.job_id.parse().unwrap()).await, "passed");
    assert_eq!(effects(&r).await, [""; 0]);
}

/// R1.
#[tokio::test]
async fn a_claim_that_nobody_confirms_is_no_try() {
    let r = Runners::new("alice/polls").await;
    let commit = r.commit(1, "flake", None).await;
    let runner = r.enroll(true).await;
    for kind in ["effect", "trunk"] {
        let job = r.queue(kind, &commit, None, Some("deploy")).await;
        for _ in 0..2 {
            r.claim(&runner).await.unwrap();
            reap(&r).await;
            assert_eq!(r.status(job).await, "queued", "{kind}");
        }
        r.start(&runner).await;
        reap(&r).await;
        let expected = if kind == "effect" { "error" } else { "queued" };
        assert_eq!(r.status(job).await, expected);
        if kind == "trunk" {
            r.start(&runner).await;
            reap(&r).await;
            assert_eq!(r.status(job).await, "error");
        }
    }

    // A runner that never does says why nothing runs.
    let job = r.queue("effect", &commit, None, Some("stuck")).await;
    let mut claims = 0;
    while r.claim(&runner).await.is_some() {
        claims += 1;
        assert!(claims < 10, "it never ends");
        reap(&r).await;
    }
    assert_eq!((claims, &*r.status(job).await), (5, "error"));
    let log: String = r.column(job, "log").await;
    assert!(log.contains("never confirmed"), "{log}");
}

/// R10: an effect is there once its build has passed, and never before.
#[tokio::test]
async fn effects_follow_the_end_of_their_build() {
    let r = Runners::new("alice/ends").await;
    let commit = r.commit(1, "flake", None).await;
    let runner = r.enroll(false).await;
    let build = r.queue("trunk", &commit, None, None).await;
    let lease = r.start(&runner).await;
    let end = "UPDATE OF status ON sandbox_jobs WHEN NEW.status = 'passed'";
    refuse(&r.f.state.db, end).await;
    let (client, request) = (r.client(&runner), passed(&[DEPLOY]));
    hurried(client.complete(&lease, &request)).await.unwrap();
    accept(&r.f.state.db).await;
    assert_eq!(r.status(build).await, "error");
    assert_eq!(effects(&r).await, [""; 0]);
}

/// R10: it waits again, and by then a newer push has replaced it.
#[tokio::test]
async fn an_effect_that_never_started_is_replaced_by_a_newer_push() {
    let r = Runners::new("alice/replaced").await;
    let commit = r.commit(1, "flake", None).await;
    let (builder, runner) = (r.enroll(false).await, r.enroll(true).await);
    let push = async |commit: &str| {
        r.queue("trunk", commit, None, None).await;
        let lease = r.start(&builder).await;
        let client = r.client(&builder);
        client.complete(&lease, &passed(&[DEPLOY])).await.unwrap();
    };
    push(&commit).await;
    r.claim(&runner).await.unwrap();
    push(&r.commit(2, "newer", Some(&commit)).await).await;
    assert_eq!(effects(&r).await, ["deploy running", "deploy queued"]);
    reap(&r).await;
    assert_eq!(effects(&r).await, ["deploy superseded", "deploy queued"]);
}

/// A database that is busy for a moment ends no job.
#[tokio::test]
async fn a_job_that_could_not_be_prepared_waits_again() {
    let r = Runners::new("alice/busy").await;
    add_secret(&r, "KUBECONFIG", ProjectSecretKind::File).await;
    let commit = r.commit(1, "flake", None).await;
    let runner = r.enroll(true).await;
    let job = r.queue("effect", &commit, None, Some("deploy")).await;
    refuse(&r.f.state.db, "INSERT ON secret_audit_events").await;
    let claimed = r.try_claim(&runner.token, SYSTEM).await;
    assert!(!matches!(claimed, Ok(Some(_))));
    assert_eq!(r.status(job).await, "queued");
    accept(&r.f.state.db).await;
    r.start(&runner).await;

    // Until the end if it stays so.
    let job = r.queue("effect", &commit, None, Some("next")).await;
    reap(&r).await;
    refuse(&r.f.state.db, "INSERT ON secret_audit_events").await;
    for _ in 0..5 {
        let _ = r.try_claim(&runner.token, SYSTEM).await;
    }
    assert_eq!(r.status(job).await, "error");
    let log: String = r.column(job, "log").await;
    assert!(log.contains("refused by the test"), "{log}");
}

/// A schedule whose trunk can't be read is due until it can.
#[tokio::test]
async fn a_schedule_runs_once_trunk_can_be_read_again() {
    let r = Runners::new("alice/nightly").await;
    let commit = r.commit(1, "flake", None).await;
    r.enroll(false).await;
    let db = &r.f.state.db;
    r.queue("trunk", &commit, None, None).await;
    let day = 24 * 3600 * 1000;
    let when = ScheduleWhen::from_hercules_json(&serde_json::json!({ "hour": 3, "minute": 0 }));
    let (kind, when) = ("reproducibility", when.unwrap());
    upsert_schedule(db, &r.project, kind, "packages", &when, true, 0)
        .await
        .unwrap();
    db.execute_unprepared(
        "UPDATE sandbox_jobs SET status = 'passed';
         UPDATE projects SET path = 'alice/elsewhere'",
    )
    .await
    .unwrap();
    assert_eq!(run_due_schedules(&r.f.state, day).await.unwrap(), 0);
    let status: Vec<String> = column(db, "SELECT last_status FROM ci_schedules", [])
        .await
        .unwrap();
    assert_eq!(status, ["error"]);
    let back = statement("UPDATE projects SET path = ?", [r.f.path.into()]);
    db.execute_raw(back).await.unwrap();
    assert_eq!(run_due_schedules(&r.f.state, day).await.unwrap(), 1);
    let queued = "SELECT kind FROM sandbox_jobs WHERE status = 'queued'";
    let queued: Vec<String> = column(db, queued, []).await.unwrap();
    assert_eq!(queued, [kind]);
}

/// R4: the server has the result, and can't store it before the runner is paused.
#[tokio::test(flavor = "multi_thread")]
async fn a_result_does_not_count_once_its_runner_is_paused() {
    let r = Runners::new("alice/paused").await;
    let commit = r.commit(1, "flake", None).await;
    let runner = r.enroll(true).await;
    let build = r.queue("trunk", &commit, None, None).await;
    let lease = r.start(&runner).await;
    let db = &r.f.state.db;
    let end = "UPDATE OF status ON sandbox_jobs WHEN NEW.status = 'passed'";
    refuse(db, end).await;
    let (client, request) = (r.client(&runner), passed(&[]));
    let (completed, ()) = tokio::join!(client.complete(&lease, &request), async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let (id, scope) = (&runner.runner.id, Some(&r.project));
        ci_runners::set_runner_enabled(db, id, scope, false)
            .await
            .unwrap();
        accept(db).await;
    });
    completed.unwrap();
    assert_eq!(r.status(build).await, "queued");
}

/// R10: the newest push has the commit of an effect that nobody confirms.
#[tokio::test]
async fn an_effect_of_the_newest_commit_is_not_replaced() {
    let r = Runners::new("alice/back").await;
    let commit = r.commit(1, "flake", None).await;
    let (builder, runner) = (r.enroll(false).await, r.enroll(true).await);
    let push = async |commit: &str| {
        let build = r.queue("trunk", commit, None, None).await;
        let lease = r.start(&builder).await;
        let client = r.client(&builder);
        client.complete(&lease, &passed(&[DEPLOY])).await.unwrap();
        build
    };
    push(&commit).await;
    r.claim(&runner).await.unwrap();
    push(&r.commit(2, "other", Some(&commit)).await).await;
    let newest = push(&commit).await;
    reap(&r).await;
    assert_eq!(effects(&r).await, ["deploy queued", "deploy superseded"]);

    // It is the one of the newest push from now on, so a new run of that build queues no other.
    let lease = r.start(&runner).await;
    let done = CompleteRequest::new(RunnerJobStatus::Passed, String::new());
    r.client(&runner).complete(&lease, &done).await.unwrap();
    let again = "UPDATE sandbox_jobs SET status = 'queued' WHERE id = ?";
    execute(&r.f.state.db, again, [newest.into()]).await;
    let lease = r.start(&builder).await;
    let client = r.client(&builder);
    client.complete(&lease, &passed(&[DEPLOY])).await.unwrap();
    assert_eq!(effects(&r).await, ["deploy passed", "deploy superseded"]);
}

/// R6: whoever takes a runner over gets its token, also if its jobs can't be taken away yet.
#[tokio::test]
async fn a_takeover_gives_the_token_although_the_database_is_busy() {
    let r = Runners::new("alice/token").await;
    let commit = r.commit(1, "flake", None).await;
    let runner = r.enroll(true).await;
    let build = r.queue("trunk", &commit, None, None).await;
    let check = r.queue("scratch", &commit, None, None).await;
    // Both start for the second time.
    for _ in 0..2 {
        reap(&r).await;
        r.start(&runner).await;
        r.start(&runner).await;
    }
    let (state, db) = (&r.f.state, &r.f.state.db);
    refuse(db, "UPDATE OF status ON sandbox_jobs").await;
    let owner = r.f.alice.user.id.as_str();
    let id = &runner.runner.id;
    let taken = ci_runners::take_over_runner(state, id, Some(&r.project), owner);
    let taken = tokio::time::timeout(Duration::from_secs(10), taken);
    let taken = hurried(taken).await.expect("it waits for ever").unwrap();
    accept(db).await;
    assert!(r.claim(&taken).await.is_none());
    hurried(async {
        while r.status(check).await == "running" {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    reap(&r).await;
    assert_eq!(r.status(check).await, "error");
    // A build that was taken from its runner always waits again.
    assert_eq!(r.status(build).await, "queued");
}

/// R1: idle runners don't use up the claims of a job that can't be prepared.
#[tokio::test(flavor = "multi_thread")]
async fn a_job_that_could_not_be_prepared_wakes_no_runner() {
    let r = Runners::new("alice/idle").await;
    let commit = r.commit(1, "flake", None).await;
    let runner = r.enroll(true).await;
    let db = &r.f.state.db;
    refuse(db, "UPDATE OF effect_secrets ON sandbox_jobs").await;
    let mut idle = tokio::task::JoinSet::new();
    for _ in 0..5 {
        let client = r.client(&r.enroll(true).await);
        idle.spawn(async move {
            let request = PollRequest {
                wait_secs: Some(20),
                ..PollRequest::new(vec![SYSTEM.into()])
            };
            let _ = client.poll(&request).await;
        });
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let job = r.queue("effect", &commit, None, Some("deploy")).await;
    assert!(r.try_claim(&runner.token, SYSTEM).await.is_err());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(r.column::<i64>(job, "unconfirmed").await, 1);
}

/// Settings that can't be read are an error of the server, which may pass.
#[tokio::test]
async fn deploy_settings_that_cannot_be_read_end_no_effect() {
    let r = Runners::new("alice/settings").await;
    let commit = r.commit(1, "flake", None).await;
    let runner = r.enroll(true).await;
    let job = r.queue("effect", &commit, None, Some("deploy")).await;
    let db = &r.f.state.db;
    execute(
        db,
        "INSERT INTO project_deploy_settings
             (project_id, deploy_bookmarks, ssh_principals, known_hosts, allowed_deploy_hosts,
              effect_timeout_secs, dry_run_ssh_enabled, dry_run_ssh_principals, updated_at)
         VALUES (?, '5', '[]', '', '[]', 600, 0, '[]', '2026-01-01 00:00:00+00:00')",
        [r.project.as_str().into()],
    )
    .await;
    assert!(r.try_claim(&runner.token, SYSTEM).await.is_err());
    assert_eq!(r.status(job).await, "queued");
}

/// R15: trunk moved back to a commit that was deployed before, while no runner took its build.
#[tokio::test(flavor = "multi_thread")]
async fn a_rerun_of_what_trunk_is_now_deploys_it() {
    let r = Runners::new("alice/moved").await;
    let (web, _, context) = super::auth::signed_in_leah(&r.f.store).await;
    let (builder, runner) = (r.enroll(false).await, r.enroll(true).await);
    let other = r.commit(1, "flake", None).await;
    let trunk = r.commit(2, "flake", Some(&other)).await;
    let done = CompleteRequest::new(RunnerJobStatus::Passed, String::new());
    let build_and_deploy = async || {
        for (runner, request) in [(&builder, &passed(&[DEPLOY])), (&runner, &done)] {
            let lease = r.start(runner).await;
            let client = r.client(runner);
            client.complete(&lease, request).await.unwrap();
        }
    };
    for commit in [&trunk, &other] {
        r.queue("trunk", commit, None, None).await;
        build_and_deploy().await;
    }
    // The operation that moved it back is newer than both pushes.
    let older =
        "UPDATE sandbox_jobs SET trunk_seq = trunk_seq / 2, job_key = trunk_seq / 2 || ':' || id";
    r.f.state.db.execute_unprepared(older).await.unwrap();
    let viewer = super::guard(&context, &web).await;
    ci_evaluations::run_trunk_checks(&web, viewer, r.f.path.into(), trunk.clone())
        .await
        .unwrap();
    build_and_deploy().await;
    let deployed = "SELECT commit_id FROM sandbox_jobs WHERE kind = 'effect' ORDER BY id";
    let deployed: Vec<String> = column(&r.f.state.db, deployed, []).await.unwrap();
    assert_eq!(deployed, [trunk.as_str(), &other, &trunk]);
}
