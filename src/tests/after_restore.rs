//! What a server does by itself after `shelter-server restore` ([`crate::server::restore`]), and what the old one, which
//! may still run, does no more.

use std::time::Duration;

use bytes::Bytes;
use chrono::{Timelike as _, Utc};
use sea_orm::EntityTrait as _;
use treat::axum;

use super::backup_status::{confirm, status};
use super::database_backups::{HOUR, MINUTE, Server};
use super::fake_s3::FakeS3;
use super::fixture::ProjectFixture;
use super::objects::Objects;
use super::restore::restored;
use super::runner::Runners;
use super::{execute, project_uri, push_request, update, user_with_token};
use crate::server::background::{Background, Signals};
use crate::server::entities::project;
use crate::server::proposals::rows::project_id;
use crate::server::query::{column, scalar};
use crate::server::storage::{SUPERSEDED_GRACE, now_millis};
use crate::server::{ci_runners, ci_schedules, settings_deletion, store_guard};

/// An effect of the old server runs, and may take 10 minutes to end.
#[tokio::test]
async fn an_old_server_closes_its_port_once_it_knows_that_it_was_replaced() {
    let f = ProjectFixture::new("alice/late").await;
    let background = Background::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}{}/view",
        listener.local_addr().unwrap(),
        project_uri(f.path)
    );
    let server = axum::serve(listener, f.app.clone()).with_graceful_shutdown(background.closed());
    let (done, effect) = tokio::sync::oneshot::channel::<()>();
    background.spawn_effects(async {
        let _ = effect.await;
    });
    let serving = tokio::spawn({
        let background = background.clone();
        async move {
            let (signals, limit) = (Signals::new().unwrap(), Duration::from_secs(600));
            background.serve(server.into_future(), signals, limit).await
        }
    });
    let ask = async || {
        let new = reqwest::Client::new().get(&url);
        new.bearer_auth(&f.alice.token).send().await
    };
    assert!(ask().await.unwrap().status().is_success());

    let _new = restored(&f).await;
    store_guard::pass(&f.store.storage, &background, now_millis()).await;
    assert!(background.failure().is_some());
    let closed = async {
        while ask().await.is_ok() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let closed = tokio::time::timeout(Duration::from_secs(10), closed).await;
    closed.expect("the port is still open");
    // The effect can end meanwhile.
    assert!(!serving.is_finished());
    done.send(()).unwrap();
    serving.await.unwrap().unwrap();
}

/// The look at the store goes on while the old server deletes much there.
#[tokio::test]
async fn an_old_server_stops_deleting_once_it_knows_that_it_was_replaced() {
    let s3 = FakeS3::start().await;
    let server = Server::new(Some(s3.clone())).await;
    let old: Vec<String> = (0..100).map(|nth| nth.to_string()).collect();
    let old: Vec<&str> = old.iter().map(String::as_str).collect();
    server.publish(&old).await;
    server.publish(&["all of them"]).await;
    server
        .let_go(SUPERSEDED_GRACE.as_millis() as i64 + MINUTE)
        .await;
    let (before, background) = (s3.names().len(), Background::default());
    let stop = background.clone();
    s3.refuse(move |method, _| {
        if *method == axum::http::Method::DELETE {
            stop.fail("another server took the store over".into());
        }
        false
    });
    server.storage.clean_up(&background).await.unwrap();
    s3.accept();
    let left = s3.names().len();
    assert!(left < before && left > 50, "{left} of {before}");
    // It may still run for a while. Nothing else deletes meanwhile.
    let assets = server.storage.assets();
    assets.collect(None, None).await.unwrap();
    assert_eq!(s3.names().len(), left);
}

/// Someone wanted a project to be deleted, and may have called that off after the backup. The same with an effect.
#[tokio::test]
async fn deletions_and_effects_wait_until_an_admin_has_looked() {
    let f = ProjectFixture::new("alice/kept").await;
    f.push_files(&[("README", "hi")]).await;
    let project = f.project().await;
    let soon = now_millis() + 30 * MINUTE;
    let by = Some(f.alice.id.as_str());
    let deletion = f.store.storage.schedule_deletion(project.id, soon, by);
    deletion.await.unwrap();
    // The time after the next one is half a day away.
    let hour = (Utc::now().hour() + 12) % 24;
    let when = serde_json::json!({ "minute": [0], "hour": [hour], "day_of_week": null, "day_of_month": null });
    let schedule = "INSERT INTO ci_schedules
             (project_id, kind, target_name, when_json, next_run_at, created_at, updated_at)
         VALUES (?, 'hercules_effect', ?, ?, ?, 0, 0)";
    // The old server has run one of them, maybe in the minute before it saw that it was replaced.
    for (name, due) in [("now", now_millis()), ("later", soon)] {
        let of = [
            project_id(&project).as_str().into(),
            name.into(),
            when.to_string().into(),
            due.into(),
        ];
        execute(&f.state.db, schedule, of).await;
    }
    let after = restored(&f).await;
    let state = &after.state;
    let later = now_millis() + HOUR / 2 + 5 * MINUTE;
    let due = async || {
        let fired = ci_schedules::run_due_schedules(state, later).await.unwrap();
        let gone = settings_deletion::delete_due(state, later).await.unwrap();
        (fired, gone.len())
    };
    let effects = async || {
        let all =
            "SELECT target_name || ' ' || coalesce(last_status, '') FROM ci_schedules ORDER BY id";
        column::<String, Vec<String>>(&state.db, all, [])
            .await
            .unwrap()
    };
    assert_eq!(due().await, (0, 0));
    assert_eq!(effects().await, ["now restored", "later "]);

    let admin = user_with_token(state, "root", true).await;
    let held = status(state, &admin).await.restored.unwrap().held.unwrap();
    assert_eq!(held.deletions, [f.path]);
    // That of another restore changes nothing.
    confirm(state, &admin, "another").await;
    assert_eq!(due().await, (0, 0));
    confirm(state, &admin, &held.restore).await;
    assert!(status(state, &admin).await.restored.unwrap().held.is_none());
    assert_eq!(due().await, (1, 1));
    assert_eq!(effects().await, Vec::<String>::new());
    assert!(
        project::Entity::find()
            .one(&state.db)
            .await
            .unwrap()
            .is_none()
    );
}

/// People push again what was lost, before someone resumes the runners.
#[tokio::test(flavor = "multi_thread")]
async fn a_push_after_a_restore_is_built_once_a_runner_is_resumed() {
    let r = Runners::new("alice/again").await;
    let runner = r.enroll(true).await;
    let first = r.commit(1, "{ }", None).await;
    let r = Runners::of(restored(&r.f).await).await;
    let alice = user_with_token(&r.f.state, "alice", false).await;
    let push = async |seed: u8, parent: &str| {
        let parent = Bytes::from(hex::decode(parent).unwrap());
        let mut objects = Objects::new();
        let files = [("flake.nix", format!("{{ a = {seed}; }}"))];
        let files = files.each_ref().map(|(name, text)| (*name, text.as_str()));
        let commit = objects.commit_files(seed, &[&parent], "next", &files);
        let moved = vec![update("main", Some(&parent), Some(&commit))];
        let request = push_request(objects.finish(), moved);
        assert!(r.f.push_as(&alice, request).await.accepted);
        hex::encode(commit)
    };
    let db = &r.f.state.db;
    let builds = async |commit: &str| {
        let builds = "SELECT kind || ' ' || status FROM sandbox_jobs WHERE commit_id = ?";
        let builds = column::<String, Vec<String>>(db, builds, [commit.into()]);
        builds.await.unwrap()
    };
    let resume = async |enabled: bool| {
        let id = &runner.runner.id;
        let changed = ci_runners::set_runner_enabled(db, id, Some(&r.project), enabled);
        assert!(changed.await.unwrap());
    };
    let second = push(2, &first).await;
    assert_eq!(builds(&second).await, ["trunk queued"]);
    // While a person pauses it, pushes get no builds, as ever.
    resume(true).await;
    resume(false).await;
    let third = push(3, &second).await;
    assert_eq!(builds(&third).await, Vec::<String>::new());
    let marks = "SELECT count(*) FROM ci_restored_runners";
    assert_eq!(scalar::<i64>(db, marks, []).await.unwrap(), Some(0));
}
