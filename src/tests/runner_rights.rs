//! Who may have a runner work for a project, and what happens to its jobs, its caches and the checks once
//! they may not: through the runner API, with the client of `shelter-runner`.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use sea_orm::{ActiveModelTrait as _, ConnectionTrait as _, EntityTrait as _, Set, Unchanged};
use serde_json::json;
use shelter_proto::runner::{
    ClaimedJob, CompleteRequest, HeartbeatRequest, PollAnswer, PollRequest, ProgressRequest,
    RunnerFileKind, RunnerJobStatus,
};
use shelter_runner::client::{RunnerClient, refused_status};
use shelter_runner::worker::{WorkerConfig, WorkerPool, execute_job};
use treat::axum::body::{Body, Bytes, to_bytes};
use treat::axum::http::{HeaderMap, StatusCode, header};
use treat::axum::response::IntoResponse as _;
use treat::form::ValidatedForm;

use super::git_http::spawn_server;
use super::objects::Objects;
use super::runner::{FakeVm, Runners, SYSTEM, Script, bundle, drv, manifest};
use super::visibility::signed_in_member;
use super::{TestUser, guard, update};
use crate::server::ci::{self, CheckStatus, Followed};
use crate::server::ci_evaluations;
use crate::server::ci_options::clear_build_cache;
use crate::server::ci_runner_api::{self, reap_expired_leases};
use crate::server::ci_runner_files;
use crate::server::ci_runners::{self, CreatedCiRunner, RunnerStop};
use crate::server::entities::user;
use crate::server::enums::ProjectRole;
use crate::server::query::statement;
use crate::server::storage::now_millis;

/// The status of the server's refusal, `None` for an answer.
fn refused<T>(answer: anyhow::Result<T>) -> Option<u16> {
    let error = answer.err()?;
    Some(
        refused_status(&error)
            .expect("the server answered")
            .as_u16(),
    )
}

async fn enroll(r: &Runners, own: bool, owner: &TestUser) -> CreatedCiRunner {
    let scope = own.then_some(&r.project);
    let systems = [SYSTEM.to_owned()];
    let owner = owner.user.id.as_str();
    ci_runners::create_runner(&r.f.state.db, scope, "arm", &systems, &[], 1, owner)
        .await
        .unwrap()
}

async fn stop(r: &Runners, own: bool) -> Option<RunnerStop> {
    let scope = own.then_some(&r.project);
    let runners = ci_runners::list_runners(&r.f.state.db, scope)
        .await
        .unwrap();
    runners.into_iter().next().unwrap().stopped
}

/// The lease of `job` gives and takes nothing, and the job ends as if the runner had vanished.
async fn assert_cut_off(r: &Runners, client: &RunnerClient, job: &ClaimedJob) {
    let (id, token) = (&job.job_id, &job.lease_token);
    assert_eq!(refused(client.download_source(job).await), Some(409));
    assert_eq!(refused(client.plan(job, "{}").await), Some(409));
    let dir = shelter_testing::temp_dir();
    let file = dir.path().join("export.tar");
    std::fs::write(&file, bundle(&[&drv("app")])).unwrap();
    assert_eq!(
        refused(client.upload_artifacts(job, &file).await),
        Some(409)
    );
    let kind = RunnerFileKind::EffectClosure;
    assert_eq!(
        refused(client.upload_file(job, kind, "x", &file).await),
        Some(409)
    );
    let beat = client
        .heartbeat(id, token, &HeartbeatRequest::default())
        .await;
    assert!(beat.unwrap().cancelled);
    let progress = ProgressRequest {
        log_reset: Some("forged".into()),
        ..ProgressRequest::default()
    };
    assert!(
        client
            .progress(id, token, &progress)
            .await
            .unwrap()
            .cancelled
    );
    let row = id.parse().unwrap();
    assert_eq!(r.column::<Option<String>>(row, "log").await, None);
    let passed = CompleteRequest::new(RunnerJobStatus::Passed, "forged");
    client.complete(job, &passed).await.unwrap();
    assert_eq!(r.status(row).await, "queued");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_runner_stops_with_the_rights_of_who_registered_it() {
    let r = Runners::new("alice/rights").await;
    let (f, db) = (&r.f, &r.f.state.db);
    let commit = r.commit(1, "flake", None).await;
    f.collaborate(&f.bob, ProjectRole::Maintainer, false).await;
    let own = enroll(&r, true, &f.bob).await;
    let shared = enroll(&r, false, &f.dave).await;
    let role = async |role: &str| {
        let body = Some(json!({ "role": role }));
        let (status, _) = f
            .rest(&f.alice, "PATCH", "collaborators/bob", &[], body)
            .await;
        assert_eq!(status, StatusCode::OK);
    };
    let admin = async |is_admin| {
        let dave = user::ActiveModel {
            id: Unchanged(f.dave.user.id.clone()),
            is_admin: Set(is_admin),
            ..Default::default()
        };
        dave.update(db).await.unwrap();
    };
    let job = async |runner: &CreatedCiRunner| {
        db.execute_unprepared("DELETE FROM sandbox_jobs")
            .await
            .unwrap();
        r.queue("trunk", &commit, None, None).await;
        r.claim(runner).await.expect("a job is queued")
    };
    let after = async |runner: &CreatedCiRunner, job: &ClaimedJob, own, why| {
        assert_cut_off(&r, &r.client(runner), job).await;
        let error = r.try_claim(&runner.token, SYSTEM).await.unwrap_err();
        assert!(
            format!("{error:#}").contains("may no longer do that"),
            "{error:#}"
        );
        assert_eq!(refused_status(&error).unwrap().as_u16(), 403);
        assert_eq!(stop(&r, own).await, Some(why));
    };

    // An admin of the project is one of its maintainers.
    role("admin").await;
    let lease = job(&own).await;
    role("contributor").await;
    after(&own, &lease, true, RunnerStop::NotMaintainer).await;

    role("maintainer").await;
    assert_eq!(stop(&r, true).await, None);
    let lease = job(&own).await;
    f.state.auth.ban(&f.bob.user.id).await.unwrap();
    after(&own, &lease, true, RunnerStop::Banned).await;
    f.state.auth.unban(&f.bob.user.id).await.unwrap();

    let lease = job(&own).await;
    let (status, _) = f
        .rest(&f.alice, "DELETE", "collaborators/bob", &[], None)
        .await;
    assert_eq!(status, StatusCode::OK);
    after(&own, &lease, true, RunnerStop::NotMaintainer).await;
    // An invite that waits for its answer gives no rights.
    f.collaborate(&f.bob, ProjectRole::Admin, true).await;
    assert_eq!(stop(&r, true).await, Some(RunnerStop::NotMaintainer));

    let lease = job(&shared).await;
    admin(false).await;
    // Not even in a project of their own.
    after(&shared, &lease, false, RunnerStop::NotAdmin).await;
    admin(true).await;
    let lease = job(&shared).await;
    f.state.auth.ban(&f.dave.user.id).await.unwrap();
    after(&shared, &lease, false, RunnerStop::Banned).await;
    f.state.auth.unban(&f.dave.user.id).await.unwrap();

    let lease = job(&shared).await;
    user::Entity::delete_by_id(f.dave.user.id.clone())
        .exec(db)
        .await
        .unwrap();
    after(&shared, &lease, false, RunnerStop::AccountGone).await;
}

/// The rights end while the upload is on its way.
#[tokio::test(flavor = "multi_thread")]
async fn an_upload_that_ends_after_the_rights_publishes_nothing() {
    let r = Runners::new("alice/upload").await;
    let f = &r.f;
    let commit = r.commit(1, "flake", None).await;
    f.collaborate(&f.bob, ProjectRole::Maintainer, false).await;
    let runner = enroll(&r, true, &f.bob).await;
    r.queue("trunk", &commit, None, None).await;
    let job = r.claim(&runner).await.unwrap();
    let tar = bundle(&[&drv("app")]);
    let send = async |during: &(dyn Fn() -> futures::future::BoxFuture<'static, ()> + Sync)| {
        let mut headers = HeaderMap::new();
        let token = format!("Bearer {}", job.lease_token).parse().unwrap();
        headers.insert(header::AUTHORIZATION, token);
        let (first, second) = tar.split_at(600);
        let (first, second) = (
            Bytes::copy_from_slice(first),
            Bytes::copy_from_slice(second),
        );
        let during = during();
        let body = Body::from_stream(futures::stream::unfold(
            Some((first, Some((during, second)))),
            |next| async move {
                let (chunk, rest) = next?;
                let next = match rest {
                    Some((during, second)) => {
                        during.await;
                        Some((second, None))
                    }
                    None => None,
                };
                Some((std::io::Result::Ok(chunk), next))
            },
        ));
        let reply = ci_runner_files::handle_artifacts(&f.state, headers, &job.job_id, body).await;
        let reply = reply.into_response();
        let status = reply.status();
        let body = to_bytes(reply.into_body(), 1 << 20).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    };
    let demote = || -> futures::future::BoxFuture<'static, ()> {
        let db = f.state.db.clone();
        Box::pin(async move {
            db.execute_unprepared("UPDATE project_collaborators SET role = 'contributor'")
                .await
                .unwrap();
        })
    };
    let (status, body) = send(&demote).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.contains("runner_disabled"), "{body}");
    let role = "UPDATE project_collaborators SET role = 'maintainer'";
    f.state.db.execute_unprepared(role).await.unwrap();
    let (status, body) = send(&|| Box::pin(async {})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("\"published\":1"), "it is the first: {body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn another_maintainer_takes_a_runner_over() {
    let r = Runners::new("alice/team").await;
    let (f, db) = (&r.f, &r.f.state.db);
    let commit = r.commit(1, "flake", None).await;
    f.collaborate(&f.bob, ProjectRole::Maintainer, false).await;
    let runner = enroll(&r, true, &f.bob).await;
    r.queue("trunk", &commit, None, None).await;
    let lease = r.claim(&runner).await.unwrap();
    let (status, _) = f
        .rest(&f.alice, "DELETE", "collaborators/bob", &[], None)
        .await;
    assert_eq!(status, StatusCode::OK);

    let (web, leah, context) = signed_in_member(&f.store).await;
    let take = async || {
        let viewer = guard(&context, &web).await;
        let (path, id) = (f.path.to_owned(), runner.runner.id.clone());
        ci_runners::take_over_project_ci_runner(&web, viewer, path, id).await
    };
    f.collaborate(&leah, ProjectRole::Contributor, false).await;
    assert_eq!(take().await.err().unwrap().code, "forbidden");
    let role = "UPDATE project_collaborators SET role = 'maintainer'";
    db.execute_unprepared(role).await.unwrap();
    let taken = take().await.unwrap();
    assert_eq!(
        (&taken.runner.id, taken.runner.stopped),
        (&runner.runner.id, None)
    );
    assert_eq!(taken.runner.owner.as_deref(), Some(leah.username.as_str()));

    // Bob still has the old token and the machine with the lease: both are worthless.
    let id: i64 = lease.job_id.parse().unwrap();
    assert_eq!(r.status(id).await, "queued");
    assert_eq!(refused(r.try_claim(&runner.token, SYSTEM).await), Some(401));
    let old = r.client(&runner);
    assert_eq!(refused(old.download_source(&lease).await), Some(401));
    let passed = CompleteRequest::new(RunnerJobStatus::Passed, "forged");
    assert_eq!(refused(old.complete(&lease, &passed).await), Some(401));
    let next = r.claim(&taken).await.expect("the job goes on");
    assert_eq!(next.job_id, lease.job_id);

    // A runner of all projects is for server admins.
    let shared = enroll(&r, false, &f.dave).await;
    let viewer = guard(&context, &web).await;
    let refused = ci_runners::take_over_instance_ci_runner(&web, viewer, shared.runner.id).await;
    assert_eq!(refused.err().unwrap().code, "forbidden");
}

/// Polls with `body` through the handler itself, so that the body can take its time.
async fn poll_with(r: &Runners, token: &str, body: Body) -> (u16, String) {
    let mut headers = HeaderMap::new();
    let token = format!("Bearer {token}").parse().unwrap();
    headers.insert(header::AUTHORIZATION, token);
    let reply = ci_runner_api::handle_poll(&r.f.state, headers, body).await;
    let reply = reply.into_response();
    let status = reply.status().as_u16();
    let body = to_bytes(reply.into_body(), 1 << 20).await.unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

/// Whoever has the old machine may have a poll open while the runner is taken over.
#[tokio::test]
async fn an_open_poll_ends_with_its_token() {
    let r = Runners::new("alice/open").await;
    let f = &r.f;
    let commit = r.commit(1, "flake", None).await;
    f.collaborate(&f.bob, ProjectRole::Maintainer, false).await;
    let runner = enroll(&r, true, &f.bob).await;
    let id = &runner.runner.id;
    let alice = f.alice.user.id.as_str();
    let job = r.queue("trunk", &commit, None, None).await;
    let lease = r.claim(&runner).await.unwrap();
    let request = PollRequest {
        wait_secs: Some(20),
        max_jobs: 2,
        ..PollRequest::new(vec![SYSTEM.into()])
    };
    let old = r.client(&runner);
    let (answer, taken) = tokio::join!(old.poll(&request), async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let taken = ci_runners::take_over_runner(&f.state, id, Some(&r.project), alice).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        super::pass(Duration::from_secs(20)).await;
        taken.unwrap()
    });
    assert_eq!(answer.unwrap(), None, "the job of its lease waits again");
    assert_eq!(r.status(job).await, "queued");
    assert_eq!(refused(old.download_source(&lease).await), Some(401));

    // The token is good when the request starts, and no more once it has arrived.
    let forged = serde_json::to_vec(&PollRequest::new(vec!["foo-linux".into()])).unwrap();
    let (state, project) = (f.state.clone(), r.project.clone());
    let (runner_id, alice_id) = (id.clone(), alice.to_owned());
    let body = Body::from_stream(futures::stream::once(async move {
        ci_runners::take_over_runner(&state, &runner_id, Some(&project), &alice_id)
            .await
            .unwrap();
        std::io::Result::Ok(Bytes::from(forged))
    }));
    let (status, body) = poll_with(&r, &taken.token, body).await;
    assert_eq!(status, 401, "{body}");
    let systems = ci_runners::check_systems(&f.state.db, &r.project, false).await;
    assert_eq!(systems.unwrap(), [SYSTEM]);
}

/// Proposals wait for the systems of a stopped runner, so it can't say what these are.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_runner_does_not_change_what_is_checked() {
    let r = Runners::new("alice/systems").await;
    let f = &r.f;
    f.collaborate(&f.bob, ProjectRole::Maintainer, false).await;
    let own = enroll(&r, true, &f.bob).await;
    let shared = enroll(&r, false, &f.dave).await;
    f.state.auth.ban(&f.bob.user.id).await.unwrap();
    f.state.auth.ban(&f.dave.user.id).await.unwrap();
    for runner in [&own, &shared] {
        for system in ["foo-linux", "x86_64-linux"] {
            let polled = r.try_claim(&runner.token, system).await;
            assert_eq!(refused(polled), Some(403));
        }
    }
    let base = r.commit(1, "flake", None).await;
    propose(&r, &base).await;
    let sql =
        "SELECT group_concat(DISTINCT target_system) FROM sandbox_jobs WHERE kind = 'proposal'";
    let row = f.state.db.query_one_raw(statement(sql, [])).await;
    let systems: String = row.unwrap().unwrap().try_get_by_index(0).unwrap();
    assert_eq!(systems, SYSTEM);
}

/// The rights go while the request for a deploy certificate arrives, and someone else has the runner.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_request_of_an_old_lease_gets_no_certificate() {
    let r = Runners::new("alice/late").await;
    let f = &r.f;
    let commit = r.commit(1, "flake", None).await;
    let runner = enroll(&r, true, &f.alice).await;
    r.queue("effect", &commit, None, Some("deploy")).await;
    let lease = r.claim(&runner).await.unwrap();
    let (state, project) = (f.state.clone(), r.project.clone());
    let (id, alice) = (runner.runner.id.clone(), f.alice.user.id.to_string());
    let body = Body::from_stream(futures::stream::once(async move {
        ci_runners::take_over_runner(&state, &id, Some(&project), &alice)
            .await
            .unwrap();
        std::io::Result::Ok(Bytes::from(r#"{ "public_key": "ssh-ed25519 AAAA" }"#))
    }));
    let mut headers = HeaderMap::new();
    let token = format!("Bearer {}", lease.lease_token).parse().unwrap();
    headers.insert(header::AUTHORIZATION, token);
    let reply = ci_runner_api::handle_ssh_cert(&f.state, headers, &lease.job_id, body).await;
    assert_eq!(reply.into_response().status(), StatusCode::UNAUTHORIZED);
}

/// Three large uploads for a project hold all its places, but not that of a state file.
#[tokio::test(flavor = "multi_thread")]
async fn state_files_of_effects_do_not_wait_for_bundles() {
    let r = Runners::new("alice/lanes").await;
    let f = &r.f;
    let commit = r.commit(1, "flake", None).await;
    let upload = |lease: ClaimedJob| {
        let mut headers = HeaderMap::new();
        let token = format!("Bearer {}", lease.lease_token).parse().unwrap();
        headers.insert(header::AUTHORIZATION, token);
        let state = f.state.clone();
        tokio::spawn(async move {
            let body = Body::from_stream(futures::stream::pending::<std::io::Result<Bytes>>());
            ci_runner_files::handle_artifacts(&state, headers, &lease.job_id, body).await
        })
    };
    let mut uploads = Vec::new();
    for _ in 0..3 {
        r.queue("trunk", &commit, None, None).await;
        let runner = enroll(&r, true, &f.alice).await;
        uploads.push(upload(r.claim(&runner).await.unwrap()));
    }
    let runner = enroll(&r, true, &f.alice).await;
    r.queue("effect", &commit, None, Some("deploy")).await;
    let effect = r.claim(&runner).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let dir = shelter_testing::temp_dir();
    let file = dir.path().join("state");
    std::fs::write(&file, "{}").unwrap();
    let client = r.client(&runner);
    let sent = client.upload_file(&effect, RunnerFileKind::EffectState, "state", &file);
    let sent = tokio::time::timeout(Duration::from_secs(10), sent).await;
    sent.expect("it has a place of its own").unwrap();
    for upload in uploads {
        assert!(!upload.is_finished());
        upload.abort();
    }
}

/// An operator adds a runner before the server has ever run.
#[tokio::test]
async fn the_command_line_registers_a_runner_in_a_new_data_directory() {
    use crate::server::ci_runners::{RunnerArgs, RunnerCommand, run_cli};

    let store = super::TestStore::new().await;
    let create = RunnerCommand::Create {
        name: "first".into(),
        project: None,
        systems: vec![SYSTEM.into()],
        labels: Vec::new(),
        concurrency: 1,
        trusted_for_effects: false,
    };
    for command in [create, RunnerCommand::List { project: None }] {
        run_cli(store.storage.clone(), RunnerArgs { command })
            .await
            .unwrap();
    }
    let db = crate::server::db::connect_sqlite(store.storage.pool().clone());
    let runners = ci_runners::list_runners(&db, None).await.unwrap();
    assert_eq!((runners.len(), runners[0].stopped), (1, None));
}

/// A label that no runner has: whoever waits for a check or an evaluation learns why there is none.
#[tokio::test(flavor = "multi_thread")]
async fn a_label_that_no_runner_has_says_why_nothing_runs() {
    let r = Runners::new("alice/label").await;
    let (f, db) = (&r.f, &r.f.state.db);
    enroll(&r, true, &f.alice).await;
    let base = r.commit(1, "flake", None).await;
    ci_runners::set_required_labels(db, &r.project, &["big-ram".into()])
        .await
        .unwrap();
    let tip = propose(&r, &base).await;
    let (web, _, context) = super::auth::signed_in_leah(&f.store).await;
    let viewer = async || guard(&context, &web).await;
    let path = || f.path.to_owned();
    let check = ci::proposal_check(&web, viewer().await, path(), 1, tip.clone())
        .await
        .unwrap();
    assert!(!check.enabled && check.notice.unwrap().contains("labels"));
    let (_, detail) = f.rest(&f.alice, "GET", "proposals/1", &[], None).await;
    let form = ci::RunProposalCheckForm {
        path: path(),
        number: 1,
        commit: tip.clone(),
        group: detail["groups"][0]["id"].as_str().unwrap().to_owned(),
        private_inputs: String::new(),
    };
    let form = ValidatedForm::validate(form, &web, &context).await.unwrap();
    let run = ci::run_proposal_check(&web, viewer().await, form).await;
    assert!(run.is_err(), "it would queue nothing");
    let page = ci_evaluations::evaluate_flake(&web, viewer().await, path(), tip).await;
    let page = page.unwrap();
    assert_eq!(format!("{:?}", page.status), "Disabled");
    assert!(page.log.unwrap().contains("labels"));

    // The same on a server whose own runner is the only one.
    db.execute_unprepared("DELETE FROM ci_runners")
        .await
        .unwrap();
    let why = ci_runners::missing_runner(db, &r.project, true).await;
    assert!(why.unwrap().unwrap().contains("labels"));
}

#[tokio::test(flavor = "multi_thread")]
async fn clearing_a_build_cache_reaches_a_runner_that_is_offline() {
    let r = Runners::new("alice/cache").await;
    let (f, db) = (&r.f, &r.f.state.db);
    let commit = r.commit(1, "flake", None).await;
    let vm = FakeVm::new(Script {
        manifests: HashMap::from([("flake".into(), manifest(&[]))]),
        ..Script::default()
    });
    // It has never worked, so there is nothing on it.
    enroll(&r, false, &f.dave).await;
    let online = enroll(&r, true, &f.alice).await;
    let offline = enroll(&r, true, &f.alice).await;
    let mut before = Vec::new();
    for runner in [&online, &offline] {
        r.queue("trunk", &commit, None, None).await;
        let job = r.claim(runner).await.unwrap();
        before.push(job.project_cache_key.clone());
        // What it saves now would be in the new cache.
        let data = f.state.data_dir.clone();
        let refusal = clear_build_cache(&f.store.storage, db, &data, &f.project_path()).await;
        assert!(refusal.unwrap_err().to_string().contains("1 running"));
        execute_job(&r.client(runner), &vm, &Arc::new(AtomicU32::new(1)), job).await;
    }
    assert_eq!(before[0], before[1]);
    vm.calls();
    db.execute_raw(statement(
        "UPDATE ci_runners SET last_seen_at = 1, name = 'gone' WHERE id = ?",
        [offline.runner.id.as_str().into()],
    ))
    .await
    .unwrap();
    // This one can only wait for the runner that is gone.
    let paused = "UPDATE ci_runners SET enabled = 0 WHERE name = 'arm'";
    db.execute_unprepared(paused).await.unwrap();
    let waiting = r.queue("trunk", &commit, None, None).await;
    let data = &f.state.data_dir;
    let cleared = clear_build_cache(&f.store.storage, db, data, &f.project_path())
        .await
        .unwrap();
    assert_eq!((cleared.local, cleared.waiting), (false, 1));
    let report = cleared.report(&f.project_path());
    assert!(
        report.contains("  arm [paused]") && report.contains("  gone [offline]"),
        "{report}"
    );
    assert!(report.contains("1 queued trunk job"), "{report}");
    let left = async || {
        let left = ci_runners::runners_to_clear(db, r.project.as_str())
            .await
            .unwrap();
        left.into_iter()
            .map(|runner| runner.name)
            .collect::<Vec<_>>()
    };
    assert_eq!(left().await, ["arm", "gone"]);

    // The real worker deletes the old cache, says so, and builds in another one.
    let config = WorkerConfig {
        labels: Vec::new(),
        concurrency: 1,
        poll_wait_secs: 1,
    };
    let pool = WorkerPool::new(r.client(&offline), vm.clone(), config);
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let pool = tokio::spawn(async move { pool.run(stopped).await });
    let done = async {
        while left().await != ["arm"] || r.status(waiting).await != "passed" {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), done)
        .await
        .unwrap();
    stop.send_replace(true);
    pool.await.unwrap();
    assert!(vm.calls().contains(&"clear before 1".to_owned()));

    // A runner that never deletes anything doesn't get the old cache either. The server may not have
    // noticed yet that the last poll of the other one is over, which would take the job.
    let resumed = "UPDATE ci_runners SET enabled = (name = 'arm')";
    db.execute_unprepared(resumed).await.unwrap();
    r.queue("trunk", &commit, None, None).await;
    let client = r.client(&online);
    let mut poll = PollRequest {
        wait_secs: Some(0),
        ..PollRequest::new(vec![SYSTEM.into()])
    };
    let Some(PollAnswer::ClearCaches { clears }) = client.poll(&poll).await.unwrap() else {
        panic!("the runner is not told to delete its old caches");
    };
    assert!(clears[0].covers(&before[0]));
    poll.clearing = clears;
    let Some(PollAnswer::Job(job)) = client.poll(&poll).await.unwrap() else {
        panic!("a job is queued");
    };
    assert_ne!(job.project_cache_key, before[0]);
    assert!(!poll.clearing[0].covers(&job.project_cache_key));
    assert_eq!(left().await, ["arm"]);
}

/// Opens proposal #1 of `feature` on `base`; gives its tip.
async fn propose(r: &Runners, base: &str) -> String {
    let mut objects = Objects::new();
    let parent = bytes::Bytes::from(hex::decode(base).unwrap());
    let tip = objects.commit_files(2, &[&parent], "flake", &[("flake.nix", "flake")]);
    r.f.push(objects, vec![update("feature", None, Some(&tip))])
        .await;
    let input =
        json!({ "title": "t", "body": "", "cuts": [], "source": { "bookmark": "feature" } });
    r.f.propose(&r.f.alice, input).await;
    hex::encode(tip)
}

#[tokio::test(flavor = "multi_thread")]
async fn required_checks_stay_required_without_a_runner_that_works() {
    let r = Runners::new("alice/gate").await;
    let (f, db) = (&r.f, &r.f.state.db);
    f.configure(|row| {
        row.trunk_merge_checks_pass = Set(true);
        row.trunk_merge_approvals_required = Set(0);
    })
    .await;
    f.collaborate(&f.bob, ProjectRole::Maintainer, false).await;
    let runner = enroll(&r, true, &f.bob).await;
    assert!(r.claim(&runner).await.is_none());
    let base = r.commit(1, "flake", None).await;
    let pause = async |paused: bool| {
        let id = &runner.runner.id;
        let changed = ci_runners::set_runner_enabled(db, id, Some(&r.project), !paused).await;
        assert!(changed.unwrap());
    };
    pause(true).await;
    let tip = propose(&r, &base).await;
    let gate = async || {
        let (_, detail) = f.rest(&f.alice, "GET", "proposals/1", &[], None).await;
        let body = json!({ "head_commit_id": tip, "groups": 1, "strategy": "rebase" });
        let dry = [("dry_run", "true")];
        let merge = f.rest(&f.alice, "POST", "proposals/1/merge", &dry, Some(body));
        let status = &detail["groups"][0]["gates"]["checks"]["status"];
        (status.as_str().unwrap().to_owned(), merge.await.0.as_u16())
    };
    let (web, _, context) = super::auth::signed_in_leah(&f.store).await;
    let notice = async || {
        let viewer = guard(&context, &web).await;
        let check = ci::proposal_check(&web, viewer, f.path.to_owned(), 1, tip.clone());
        let check = check.await.unwrap();
        (check.enabled, check.notice.unwrap_or_default())
    };
    let pending = || ("pending".to_owned(), 409);
    assert_eq!(gate().await, pending());
    let (enabled, why) = notice().await;
    assert!(
        enabled && why.contains("aarch64-linux are paused or stopped"),
        "{why}"
    );

    // Losing its maintainer switches nothing off either.
    pause(false).await;
    let (status, _) = f
        .rest(&f.alice, "DELETE", "collaborators/bob", &[], None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(gate().await, pending());
    assert!(notice().await.1.contains("paused or stopped"));

    // The check that waited runs once there is a runner again.
    f.collaborate(&f.bob, ProjectRole::Maintainer, false).await;
    assert_eq!(notice().await, (true, String::new()));
    let vm = FakeVm::new(Script {
        manifests: HashMap::from([("flake".into(), manifest(&[]))]),
        ..Script::default()
    });
    r.run(&runner, &vm).await;
    assert_eq!(gate().await, ("passed".to_owned(), 200));

    // Whoever removes the runner can't waive the check of the next commit with that.
    ci_runners::delete_runner(db, &runner.runner.id, Some(&r.project))
        .await
        .unwrap();
    db.execute_unprepared("DELETE FROM sandbox_jobs")
        .await
        .unwrap();
    assert_eq!(gate().await, ("missing".to_owned(), 409));
    let (enabled, why) = notice().await;
    assert!(
        !enabled && why.contains("No CI runner takes this project's jobs"),
        "{why}"
    );
    // A project admin can.
    f.configure(|row| row.trunk_merge_checks_pass = Set(false))
        .await;
    assert_eq!(gate().await, ("not_required".to_owned(), 200));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_runner_waits_with_the_server_and_an_old_one_is_told_to_update() {
    let r = Runners::new("alice/poll").await;
    let db = &r.f.state.db;
    let runner = enroll(&r, true, &r.f.alice).await;
    let enable = async |enabled| {
        ci_runners::set_runner_enabled(db, &runner.runner.id, Some(&r.project), enabled)
            .await
            .unwrap();
    };
    enable(false).await;
    let poll = PollRequest {
        wait_secs: Some(1),
        ..PollRequest::new(vec![SYSTEM.into()])
    };
    let started = Instant::now();
    assert_eq!(r.client(&runner).poll(&poll).await.unwrap(), None);
    assert!(started.elapsed() >= Duration::from_secs(1));

    let commit = r.commit(1, "flake", None).await;
    let job = r.queue("trunk", &commit, None, None).await;
    enable(true).await;
    // The first runners sent no version. Those of version 3 leave out what is empty in their results.
    for protocol in [0, 3] {
        let old = json!({ "protocol": protocol, "systems": [SYSTEM], "wait_secs": 0 });
        let (status, body) = poll_with(&r, &runner.token, Body::from(old.to_string())).await;
        assert_eq!(status, StatusCode::UPGRADE_REQUIRED.as_u16(), "{protocol}");
        assert!(body.contains("Update shelter-runner"), "{body}");
    }
    assert_eq!(r.status(job).await, "queued");
    let listed = ci_runners::list_runners(db, Some(&r.project))
        .await
        .unwrap();
    assert!(listed[0].outdated);
}

/// A server that doesn't hold polls open, such as an older one with a paused runner.
#[tokio::test(flavor = "multi_thread")]
async fn a_runner_does_not_poll_in_a_tight_loop() {
    let polls = Arc::new(AtomicU32::new(0));
    let counted = polls.clone();
    let route = treat::axum::routing::post(move || async move {
        counted.fetch_add(1, Ordering::Relaxed);
        StatusCode::NO_CONTENT
    });
    let app = treat::axum::Router::new().route("/api/v1/runner/poll", route);
    let (url, server) = spawn_server(app).await;
    let config = WorkerConfig {
        labels: Vec::new(),
        concurrency: 1,
        poll_wait_secs: 25,
    };
    let client = RunnerClient::new(&url, "shlr_x".into()).unwrap();
    let pool = WorkerPool::new(client, FakeVm::new(Script::default()), config);
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let pool = tokio::spawn(async move { pool.run(stopped).await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    stop.send_replace(true);
    pool.await.unwrap();
    server.abort();
    assert_eq!(polls.load(Ordering::Relaxed), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_commit_with_submodules_is_refused_like_by_the_server() {
    let r = Runners::new("alice/submodule").await;
    let runner = enroll(&r, true, &r.f.alice).await;
    let mut objects = Objects::new();
    let flake = objects.raw(shelter_proto::ObjectKind::File, b"flake");
    let entries: [(&str, &str, &[u8]); 2] =
        [("100644", "flake.nix", &flake), ("160000", "lib", &[7; 20])];
    let tree = objects.tree_entries(&entries);
    let commit = objects.commit(1, &[], &tree, "submodule");
    r.f.push(objects, vec![update("main", None, Some(&commit))])
        .await;
    r.f.state
        .db
        .execute_unprepared("DELETE FROM sandbox_jobs")
        .await
        .unwrap();
    let job = r.queue("trunk", &hex::encode(commit), None, None).await;
    r.run(&runner, &FakeVm::new(Script::default())).await;
    assert_eq!(r.status(job).await, "error");
    let log: String = r.column(job, "log").await;
    assert!(log.contains("does not fetch submodules"), "{log}");
}

#[tokio::test(flavor = "multi_thread")]
async fn who_follows_a_run_sees_it_change_its_runner() {
    use futures::StreamExt as _;

    let r = Runners::new("alice/moves").await;
    let runner = enroll(&r, true, &r.f.alice).await;
    let commit = r.commit(1, "flake", None).await;
    let job = r.queue("scratch", &commit, None, None).await;
    let _lease = r.claim(&runner).await.unwrap();
    let (state, user) = (&r.f.state, &r.f.alice.user.id);
    let events = ci::follow_run(state, user, &r.project, Followed::Scratch(job), &commit)
        .await
        .unwrap();
    let mut events = std::pin::pin!(events);
    let mut next = async || {
        let event = tokio::time::timeout(Duration::from_secs(10), events.next()).await;
        let run = event.unwrap().unwrap().snapshot.expect("a snapshot");
        (run.status, run.runner_name)
    };
    assert_eq!(next().await, (CheckStatus::Running, Some("arm".to_owned())));
    let reaped = reap_expired_leases(state, now_millis() + 120_000).await;
    assert_eq!(reaped.unwrap(), 1);
    assert_eq!(next().await, (CheckStatus::Queued, None));
    let rename = "UPDATE ci_runners SET name = 'other'";
    state.db.execute_unprepared(rename).await.unwrap();
    let _lease = r.claim(&runner).await.unwrap();
    assert_eq!(
        next().await,
        (CheckStatus::Running, Some("other".to_owned()))
    );
}
