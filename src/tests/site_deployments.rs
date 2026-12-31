//! Production sites from the jobs of trunk ([`crate::server::sites`]), with the real runner and a virtual
//! machine that is none.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;
use std::time::Duration;

use sea_orm::ConnectionTrait as _;
use serde_json::{Value, json};
use shelter_proto::ObjectKind;
use shelter_proto::runner::{
    ClaimedJob, CompleteRequest, RunnerFileKind, RunnerJobStatus, SITE_FILE, SiteExport,
};
use shelter_runner::client::refused_status;
use shelter_runner::worker::execute_job;
use treat::axum::Router;
use treat::axum::body::Body;
use treat::axum::http::StatusCode;

use super::ci_debug::vm;
use super::fake_apps::FakeApps;
use super::fixture::ProjectFixture;
use super::objects::Objects;
use super::runner::{FakeVm, RemoteVms, Runners, Script, drv, manifest, output_of};
use super::sites::domains;
use super::visibility::set_visibility;
use super::{accept, code, create_project, execute, hurried, refuse, send, update};
use crate::AppState;
use crate::server::ci_evaluations;
use crate::server::ci_runner_api::{end_abandoned_jobs, reap_expired_leases};
use crate::server::ci_runners::{self, CreatedCiRunner};
use crate::server::client_address::TrustedProxies;
use crate::server::enums::ProjectVisibility::{Members, Private, Public};
use crate::server::error::ApiResult;
use crate::server::nar::testing::{directory, file, link, nar};
use crate::server::query::{column, scalar};
use crate::server::site_apps::Apps;
use crate::server::site_listener;
use crate::server::sites::{self, HostingSettings};
use crate::server::storage::now_millis;

/// A project whose site is hosted, a runner of its own, and what builds it.
pub(super) struct Hosted {
    pub(super) r: Runners,
    pub(super) runner: CreatedCiRunner,
    pub(super) vm: Arc<FakeVm>,
    pub(super) listener: Router,
    /// The server as leah, an admin, uses it in a browser.
    pub(super) web: AppState,
    pub(super) context: Arc<treat::RequestContext>,
    /// The machines of its apps.
    pub(super) apps: Arc<FakeApps>,
}

/// The flakes that the tests push, by the contents of `flake.nix`, with the derivation of their site.
pub(super) fn script() -> Script {
    let site = |name| manifest(&[("packages", "site", name)]);
    let mut manifests: HashMap<String, Value> = (1..=12)
        .map(|n| (format!("v{n}"), site(&*format!("site-{n}").leak())))
        .collect();
    manifests.insert(
        "v1 and more".into(),
        manifest(&[("packages", "site", "site-1"), ("packages", "app", "app")]),
    );
    manifests.insert(
        "v2 and more".into(),
        manifest(&[("packages", "site", "site-2"), ("packages", "app", "app")]),
    );
    manifests.insert("none".into(), manifest(&[("packages", "app", "app")]));
    Script {
        manifests,
        ..Script::default()
    }
}

/// Hosts the sites of the server of `f`, whose project becomes public.
pub(super) async fn hosting(f: &mut ProjectFixture) -> Router {
    set_visibility(&f.state, f.path, Public).await;
    f.state.hosting = Some(domains());
    f.app = super::router(f.state.clone());
    site_listener::router(f.state.clone(), domains(), TrustedProxies::default())
}

/// The status and the page at `/` of the production site.
pub(super) async fn page(f: &ProjectFixture, listener: &Router) -> (u16, String) {
    let label = "SELECT label FROM site_environments WHERE proposal_id IS NULL";
    let label: Option<String> = scalar(&f.state.db, label, []).await.unwrap();
    let host = format!("{}.sites.test", label.unwrap_or("none".into()));
    let reply = send(listener, "GET", "/", &[("host", &host)], Body::empty()).await;
    let text = String::from_utf8(reply.body.to_vec()).unwrap();
    (reply.status.as_u16(), text)
}

impl Hosted {
    pub(super) async fn new(path: &'static str) -> Self {
        Self::with(path, script()).await
    }

    pub(super) async fn with(path: &'static str, script: Script) -> Self {
        Self::with_apps(path, script, None, false).await
    }

    pub(super) async fn with_apps(
        path: &'static str,
        script: Script,
        system: Option<&'static str>,
        network: bool,
    ) -> Self {
        let apps = |state: &AppState, host: &Arc<FakeApps>| {
            host.network.store(network, Ordering::SeqCst);
            let background = state.background.clone();
            Some(Apps::new(system?, 4, host.clone(), background).with_network(network))
        };
        Self::on_server(path, script, apps).await
    }

    /// On a server with the apps that `apps` gives.
    pub(super) async fn on_server(
        path: &'static str,
        script: Script,
        apps: impl FnOnce(&AppState, &Arc<FakeApps>) -> Option<Apps>,
    ) -> Self {
        let mut f = ProjectFixture::new(path).await;
        let host = FakeApps::of(&f.state);
        f.state.apps = apps(&f.state, &host);
        let listener = hosting(&mut f).await;
        let (mut web, _, context) = super::auth::signed_in_leah(&f.store).await;
        web.hosting = Some(domains());
        web.apps = f.state.apps.clone();
        let r = Runners::of(f).await;
        Self {
            runner: r.enroll(true).await,
            r,
            vm: FakeVm::new(script),
            listener,
            web,
            context,
            apps: host,
        }
    }

    pub(super) async fn switch(&self, on: bool) -> ApiResult<HostingSettings> {
        let viewer = super::guard(&self.context, &self.web).await;
        sites::set_production(&self.web, viewer, self.r.f.path.into(), on).await
    }

    async fn open_to_everyone(&self, everyone: bool) {
        let viewer = super::guard(&self.context, &self.web).await;
        let path = self.r.f.path.to_owned();
        let opened = sites::open_production(&self.web, viewer, path, everyone).await;
        assert_eq!(opened.unwrap().everyone, everyone);
    }

    /// Pushes a commit with `flake` to trunk, which queues its job.
    pub(super) async fn push(&self, seed: u8, flake: &str, parent: Option<&str>) -> String {
        self.push_files(seed, &[("flake.nix", flake)], parent).await
    }

    pub(super) async fn push_files(
        &self,
        seed: u8,
        files: &[(&str, &str)],
        parent: Option<&str>,
    ) -> String {
        let mut objects = Objects::new();
        let parent = parent.map(|parent| bytes::Bytes::from(hex::decode(parent).unwrap()));
        let parents: Vec<&bytes::Bytes> = parent.iter().collect();
        let commit = objects.commit_files(seed, &parents, "c", files);
        let moved = update("main", parent.as_ref(), Some(&commit));
        self.r.f.push(objects, vec![moved]).await;
        hex::encode(commit)
    }

    /// Runs the next job of trunk, and those that only fill the cache. Gives what the VM did.
    pub(super) async fn run(&self) -> Vec<String> {
        while let Some(job) = self.r.claim(&self.runner).await {
            self.execute(&self.runner, job, &self.vm).await;
        }
        let mut calls = self.vm.calls();
        calls.retain(|call| call.starts_with("site ") || call.starts_with("check "));
        calls
    }

    pub(super) async fn execute(
        &self,
        runner: &CreatedCiRunner,
        job: ClaimedJob,
        vm: &Arc<FakeVm>,
    ) {
        let active = Arc::new(AtomicU32::new(1));
        execute_job(&self.r.client(runner), vm, &active, job).await;
    }

    pub(super) async fn page(&self) -> (u16, String) {
        page(&self.r.f, &self.listener).await
    }

    pub(super) async fn shows(&self, text: &str) {
        assert_eq!(self.page().await, (200, text.to_owned()));
    }

    /// Production as `GET sites` gives it.
    pub(super) async fn production(&self) -> Value {
        let (status, sites) = self.r.f.get(&self.r.f.bob, "sites").await;
        assert_eq!(status, StatusCode::OK, "{sites}");
        sites["production"].clone()
    }

    /// The state of each deployment, newest first, with its reason.
    pub(super) async fn deployments(&self) -> Vec<(String, String)> {
        let production = self.production().await;
        let deployments = production["deployments"].as_array().unwrap();
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        deployments
            .iter()
            .map(|deployment| (text(&deployment["state"]), text(&deployment["reason"])))
            .collect()
    }

    pub(super) async fn count(&self, table: &str) -> i64 {
        let sql = format!("SELECT count(*) FROM {table}");
        scalar(&self.r.f.state.db, sql, []).await.unwrap().unwrap()
    }

    pub(super) async fn sql(&self, sql: &str) {
        execute(&self.r.f.state.db, sql, []).await;
    }

    async fn deploy(&self) -> (StatusCode, Value) {
        self.r
            .f
            .post(&self.r.f.alice, "sites/deploy", json!({}))
            .await
    }

    async fn rerun(&self, commit: &str) -> ApiResult<()> {
        let viewer = super::guard(&self.context, &self.web).await;
        let path = self.r.f.path.to_owned();
        ci_evaluations::run_trunk_checks(&self.web, viewer, path, commit.to_owned()).await
    }

    /// Gives `commit` an input that not everyone may read.
    async fn restrict(&self, commit: &str) {
        let sql = "INSERT INTO ci_restricted_inputs (project_id, commit_id, input)
                   VALUES (?, ?, 'source_fetch')";
        let values = [self.r.project.as_str().into(), commit.into()];
        execute(&self.r.f.state.db, sql, values).await;
    }

    /// Ends the lease of the job that started last.
    async fn lose_lease(&self) {
        self.sql(
            "UPDATE sandbox_jobs SET lease_expires_at = 0
             WHERE id = (SELECT max(id) FROM sandbox_jobs WHERE status = 'running')",
        )
        .await;
        let state = &self.r.f.state;
        assert_eq!(reap_expired_leases(state, now_millis()).await.unwrap(), 1);
    }

    pub(super) async fn statuses(&self) -> Vec<String> {
        let sql = "SELECT status FROM sandbox_jobs WHERE kind = 'trunk' ORDER BY id";
        column(&self.r.f.state.db, sql, []).await.unwrap()
    }
}

pub(super) fn ready(count: usize) -> Vec<(String, String)> {
    vec![("ready".to_owned(), String::new()); count]
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_deploys_its_site_unless_that_is_unchanged() {
    let h = Hosted::new("alice/web").await;
    let first = h.push(1, "v1", None).await;
    // Without hosting, a job has no site.
    assert_eq!(h.run().await, ["check site-1"]);
    assert_eq!(h.production().await, Value::Null);

    // Switching it on builds what trunk has already.
    let settings = h.switch(true).await.unwrap();
    let url = settings.production.unwrap();
    assert!(
        url.starts_with("https://web-") && url.ends_with(".sites.test"),
        "{url}"
    );
    let nothing = (404, "Nothing is deployed here yet.".to_owned());
    assert_eq!(h.page().await, nothing);
    assert_eq!(h.run().await, ["check site-1", "site site-1"]);
    h.shows("site-1").await;
    // Again, that changes nothing, also not the address.
    assert_eq!(
        h.switch(true).await.unwrap().production.as_ref(),
        Some(&url)
    );
    assert_eq!(h.run().await, Vec::<String>::new());

    let same = h.push(2, "v1 and more", Some(&first)).await;
    assert_eq!(h.run().await, ["check app"]);
    assert_eq!(h.deployments().await, ready(1));
    h.push(3, "v2", Some(&same)).await;
    assert_eq!(h.run().await, ["check site-2", "site site-2"]);
    h.shows("site-2").await;
    assert_eq!(h.deployments().await, ready(2));
    let production = h.production().await;
    assert_eq!(production["url"], url);
    let active = production["deployments"].as_array().unwrap().iter();
    let active: Vec<&Value> = active.map(|deployment| &deployment["active"]).collect();
    assert_eq!(active, [true, false]);
    assert_eq!(production["deployments"][1]["commitId"], first);

    // Off, the address is gone, and so are the files.
    assert_eq!(h.switch(false).await.unwrap().production, None);
    assert_eq!(h.page().await.0, 401);
    assert_eq!(h.count("shelter_site_nars").await, 0);
    let again = h.switch(true).await.unwrap().production;
    assert_ne!(again, Some(url));
}

/// The server's own runner has both in one directory.
#[tokio::test(flavor = "multi_thread")]
async fn a_site_and_a_code_index_of_that_name_have_files_of_their_own() {
    let h = Hosted::new("alice/index").await;
    h.switch(true).await.unwrap();
    h.push(1, "v1", None).await;
    let job = h.r.start(&h.runner).await;
    let evaluated = manifest(&[("packages", "site", "site-1"), ("scip", "site", "index")]);
    let client = h.r.client(&h.runner);
    let plan = client.plan(&job, &evaluated.to_string()).await.unwrap();
    assert!(plan.site.is_some());
    let [index] = &plan.scip[..] else {
        panic!("{:?}", plan.scip);
    };
    assert_ne!(index.name, SITE_FILE);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_older_job_that_ends_late_changes_nothing() {
    let h = Hosted::new("alice/late").await;
    h.switch(true).await.unwrap();
    let first = h.push(1, "v1", None).await;
    let late = h.r.start(&h.runner).await;
    let second = h.push(2, "v2", Some(&first)).await;
    assert_eq!(h.run().await, ["check site-2", "site site-2"]);
    h.execute(&h.runner, late, &h.vm).await;
    assert_eq!(h.statuses().await, ["passed", "passed"]);
    h.shows("site-2").await;
    assert_eq!(h.deployments().await, ready(1));

    // The newer one finds its site unchanged and sends nothing. Then the older one puts another one
    // online before the newer one ends, which has to build its site after all.
    let third = h.push(3, "v3", Some(&second)).await;
    let older = h.r.start(&h.runner).await;
    h.push(4, "v2", Some(&third)).await;
    let newer = h.r.start(&h.runner).await;
    let client = h.r.client(&h.runner);
    let evaluated = script().manifests["v2"].to_string();
    let plan = client.plan(&newer, &evaluated).await.unwrap();
    assert_eq!(plan.site, None);
    h.execute(&h.runner, older, &h.vm).await;
    h.shows("site-3").await;
    let mut passed = CompleteRequest::new(RunnerJobStatus::Passed, String::new());
    passed.manifest_json = Some(evaluated);
    client.complete(&newer, &passed).await.unwrap();
    h.shows("site-3").await;
    assert_eq!(h.statuses().await[3], "queued");
    h.vm.calls();
    assert_eq!(h.run().await, ["check site-2", "site site-2"]);
    h.shows("site-2").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_that_began_before_hosting_runs_again() {
    let h = Hosted::new("alice/began").await;
    h.push(1, "v1", None).await;
    let job = h.r.start(&h.runner).await;
    let client = h.r.client(&h.runner);
    let evaluated = script().manifests["v1"].to_string();
    assert_eq!(client.plan(&job, &evaluated).await.unwrap().site, None);
    h.switch(true).await.unwrap();
    let mut passed = CompleteRequest::new(RunnerJobStatus::Passed, String::new());
    passed.manifest_json = Some(evaluated);
    client.complete(&job, &passed).await.unwrap();
    assert_eq!(h.statuses().await, ["queued"]);
    assert_eq!(h.run().await, ["check site-1", "site site-1"]);
    h.shows("site-1").await;
}

#[tokio::test]
async fn a_failed_job_leaves_the_old_site() {
    let h = Hosted::new("alice/failed").await;
    h.switch(true).await.unwrap();
    let first = h.push(1, "v1", None).await;
    h.run().await;
    let second = h.push(2, "v2", Some(&first)).await;
    let failing = FakeVm::new(Script {
        check: Some(RunnerJobStatus::Failed),
        ..script()
    });
    let job = h.r.start(&h.runner).await;
    h.execute(&h.runner, job, &failing).await;
    assert_eq!(h.statuses().await, ["passed", "failed"]);
    h.shows("site-1").await;

    // The runner has sent the site, but not the end of the job.
    let viewer = super::guard(&h.context, &h.web).await;
    let path = h.r.f.path.to_owned();
    let rerun = ci_evaluations::run_trunk_checks(&h.web, viewer, path, second);
    rerun.await.unwrap();
    let job = h.r.start(&h.runner).await;
    // Nothing that ends a job gets in: its site is stored, and doesn't go online by itself.
    refuse(&h.r.f.state.db, "UPDATE OF status ON sandbox_jobs").await;
    hurried(async {
        tokio::join!(h.execute(&h.runner, job, &h.vm), async {
            let pending = "site_deployments WHERE state = 'pending' AND nar_id IS NOT NULL";
            while h.count(pending).await == 0 {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
            h.shows("site-1").await;
            assert_eq!(h.deployments().await, ready(1));
            accept(&h.r.f.state.db).await;
        })
    })
    .await;
    h.shows("site-2").await;
    assert_eq!(h.count("site_deployments").await, 2);
}

/// What a server that stopped in between left goes with the next job.
#[tokio::test(flavor = "multi_thread")]
async fn a_site_whose_job_never_ended_is_never_online() {
    let h = Hosted::new("alice/stopped").await;
    h.switch(true).await.unwrap();
    let first = h.push(1, "v1", None).await;
    h.run().await;
    h.push(2, "v2", Some(&first)).await;
    let job = h.r.start(&h.runner).await;
    // As after `ingest`, with the job still running.
    h.sql(
        "INSERT INTO site_deployments (environment_id, job_id, commit_id, store_path, nar_id, spa,
             private_inputs, state, created_at)
         SELECT environment_id, job_id + 1, commit_id, 'other', nar_id, spa, private_inputs, 'pending', 0
         FROM site_deployments",
    )
    .await;
    h.shows("site-1").await;
    assert_eq!(h.deployments().await, ready(1));
    let end = now_millis() + 3_600_000;
    let reaped = reap_expired_leases(&h.r.f.state, end).await;
    assert_eq!(reaped.unwrap(), 1);
    h.shows("site-1").await;
    let client = h.r.client(&h.runner);
    let late = client.upload_file(
        &job,
        RunnerFileKind::Site,
        SITE_FILE,
        std::path::Path::new("Cargo.toml"),
    );
    assert_eq!(
        refused_status(&late.await.unwrap_err()),
        Some(StatusCode::UNAUTHORIZED)
    );
    assert_eq!(h.run().await, ["check site-2", "site site-2"]);
    h.shows("site-2").await;
    assert_eq!(h.count("site_deployments").await, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_trusted_runners_build_production() {
    let h = Hosted::new("alice/trust").await;
    let db = &h.r.f.state.db;
    let other = h.r.enroll(false).await;
    let trust = async |trusted: bool| {
        ci_runners::set_runner_effects_trust(db, &other.runner.id, trusted)
            .await
            .unwrap();
    };
    let disable_own = "UPDATE ci_runners SET enabled = 0 WHERE scope_project_id IS NOT NULL";
    h.sql(disable_own).await;
    let refused = h.switch(true).await.err().unwrap();
    assert_eq!(
        refused.message,
        "No runner of this project may deploy. Allow one to run effects, or add one for the project."
    );
    assert_eq!(h.production().await, Value::Null);

    // An untrusted runner builds trunk while production is off, and loses the job when it goes on.
    let first = h.push(1, "v1", None).await;
    let job = h.r.start(&other).await;
    h.sql("UPDATE ci_runners SET enabled = 1").await;
    h.switch(true).await.unwrap();
    let client = h.r.client(&other);
    let nar_file = shelter_testing::temp_dir();
    let nar_file = nar_file.path().join("nar");
    let forged = nar(directory(&[("index.html", file(b"forged"))]));
    std::fs::write(&nar_file, forged).unwrap();
    let upload = async |job: &ClaimedJob| {
        let kind = RunnerFileKind::Site;
        let sent = client.upload_file(job, kind, SITE_FILE, &nar_file).await;
        sent.map_err(|error| refused_status(&error).unwrap())
    };
    assert_eq!(upload(&job).await, Err(StatusCode::CONFLICT));
    h.execute(&other, job, &h.vm).await;
    assert_eq!(h.statuses().await, ["queued"]);
    assert_eq!(h.page().await.0, 404);
    assert!(h.r.claim(&other).await.is_none());
    h.run().await;
    h.shows("site-1").await;

    // The binary cache keeps the first package it gets, so that is no job for it either.
    h.r.queue("cache", &first, None, None).await;
    assert!(h.r.claim(&other).await.is_none());
    h.sql("DELETE FROM sandbox_jobs WHERE kind = 'cache'").await;

    // Trust that ends after the upload counts for nothing.
    trust(true).await;
    let second = h.push(2, "v2", Some(&first)).await;
    let job = h.r.start(&other).await;
    assert_eq!(upload(&job).await, Ok(()));
    trust(false).await;
    let mut passed = CompleteRequest::new(RunnerJobStatus::Passed, String::new());
    passed.manifest_json = Some(script().manifests["v2"].to_string());
    passed.site = Some(SiteExport::Sent {
        store_path: output_of(&drv("site-2")),
    });
    client.complete(&job, &passed).await.unwrap();
    assert_eq!(h.statuses().await, ["passed", "queued"]);
    h.shows("site-1").await;
    h.run().await;
    h.shows("site-2").await;

    // Without a site, it gets trunk's jobs again. It may never send one.
    h.switch(false).await.unwrap();
    h.push(3, "v3", Some(&second)).await;
    let job = h.r.start(&other).await;
    assert_eq!(upload(&job).await, Err(StatusCode::FORBIDDEN));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_upload_ends_at_the_limit() {
    let h = Hosted::new("alice/limit").await;
    h.switch(true).await.unwrap();
    h.push(1, "v1", None).await;
    let job = h.r.start(&h.runner).await;
    let max = RunnerFileKind::Site.max_bytes();
    assert_eq!(max, 512 << 20);
    let dir = shelter_testing::temp_dir();
    let path = dir.path().join("large");
    let large = std::fs::File::create(&path).unwrap();
    let client = h.r.client(&h.runner);
    large.set_len(max + 1).unwrap();
    let kind = RunnerFileKind::Site;
    let sent = client.upload_file(&job, kind, SITE_FILE, &path).await;
    let status = refused_status(&sent.unwrap_err());
    assert_eq!(status, Some(StatusCode::PAYLOAD_TOO_LARGE));
    // Another name gives no more room.
    large.set_len(1).unwrap();
    client.upload_file(&job, kind, "a", &path).await.unwrap();
    large.set_len(max).unwrap();
    let sent = client.upload_file(&job, kind, SITE_FILE, &path).await;
    let status = refused_status(&sent.unwrap_err());
    assert_eq!(status, Some(StatusCode::PAYLOAD_TOO_LARGE));
    client.upload_file(&job, kind, "a", &path).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_holds_until_the_site_changes() {
    let h = Hosted::new("alice/back").await;
    h.switch(true).await.unwrap();
    let first = h.push(1, "v1", None).await;
    h.run().await;
    let second = h.push(2, "v2", Some(&first)).await;
    h.run().await;
    let f = &h.r.f;
    let oldest = h.production().await["deployments"][1]["id"].clone();
    let back = async |user, deployment: Value| {
        let body = json!({ "deployment": deployment });
        f.post(user, "sites/rollback", body).await
    };
    for (user, deployment, status) in [
        (&f.bob, oldest.clone(), StatusCode::FORBIDDEN),
        (&f.alice, json!(1000), StatusCode::NOT_FOUND),
        (&f.alice, oldest.clone(), StatusCode::OK),
    ] {
        assert_eq!(back(user, deployment).await.0, status);
    }
    h.shows("site-1").await;

    // Trunk still has the same site.
    let mut manifests = script().manifests;
    let more = manifest(&[("packages", "site", "site-2"), ("packages", "app", "app")]);
    manifests.insert("v2 and more".into(), more);
    let vm = FakeVm::new(Script {
        manifests,
        ..Script::default()
    });
    let third = h.push(3, "v2 and more", Some(&second)).await;
    let job = h.r.start(&h.runner).await;
    h.execute(&h.runner, job, &vm).await;
    h.shows("site-1").await;

    // By hand, trunk's site is built and sent again.
    let forbidden = f.post(&f.bob, "sites/deploy", json!({})).await;
    assert_eq!(forbidden.0, StatusCode::FORBIDDEN);
    assert_eq!(h.deploy().await.0, StatusCode::OK);
    h.shows("site-1").await;
    assert_eq!(h.statuses().await[2], "queued");
    assert_eq!(h.deploy().await.0, StatusCode::CONFLICT);
    let job = h.r.start(&h.runner).await;
    h.execute(&h.runner, job, &vm).await;
    h.shows("site-2").await;
    assert_eq!(h.deployments().await, ready(3));

    assert_eq!(back(&f.alice, oldest).await.0, StatusCode::OK);
    h.push(4, "v3", Some(&third)).await;
    h.run().await;
    h.shows("site-3").await;
    // Hosting is off.
    h.switch(false).await.unwrap();
    let gone = back(&f.alice, json!(1)).await;
    for (status, body) in [h.deploy().await, gone] {
        assert_eq!(
            (status, code(&body)),
            (StatusCode::NOT_FOUND, "site_not_found")
        );
    }
}

/// See D in the review of the CI job model: trunk moves back while no runner takes its build.
#[tokio::test(flavor = "multi_thread")]
async fn a_rerun_shows_what_trunk_is_now() {
    let h = Hosted::new("alice/rerun").await;
    h.switch(true).await.unwrap();
    let first = h.push(1, "v1", None).await;
    h.run().await;
    let second = h.push(2, "v2", Some(&first)).await;
    h.run().await;
    h.sql("UPDATE ci_runners SET enabled = 0").await;
    let id = |commit: &str| bytes::Bytes::from(hex::decode(commit).unwrap());
    let (from, to) = (id(&second), id(&first));
    h.r.f.push_move(Objects::new(), "main", &from, &to).await;
    h.sql("UPDATE ci_runners SET enabled = 1").await;
    assert_eq!(h.run().await, Vec::<String>::new());
    // The build of the newest push is not that of trunk.
    assert!(h.rerun(&second).await.is_err());
    h.shows("site-2").await;
    h.rerun(&first).await.unwrap();
    assert_eq!(h.run().await, ["check site-1", "site site-1"]);
    h.shows("site-1").await;

    // Another default bookmark: its commit has an older job, which now is the one that counts.
    let third = h.push(3, "v3", Some(&first)).await;
    h.r.f
        .push_new(Objects::new(), &[("stable", &id(&second))])
        .await;
    let late = h.r.start(&h.runner).await;
    h.r.f.set_trunk("stable").await;
    h.execute(&h.runner, late, &h.vm).await;
    h.shows("site-1").await;
    h.rerun(&second).await.unwrap();
    h.run().await;
    h.shows("site-2").await;
    h.r.f.set_trunk("main").await;
    h.rerun(&third).await.unwrap();
    h.run().await;
    h.shows("site-3").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_site_that_is_none_does_not_fail_the_job() {
    let mut script = script();
    let large = usize::try_from(shelter_proto::runner::MAX_SITE_BYTES).unwrap() + 1;
    script.sites = HashMap::from([
        (drv("site-2"), nar(file(b"a file"))),
        (
            drv("site-3"),
            nar(directory(&[(
                "assets",
                directory(&[("logo.svg", link(b"/nix/store/x"))]),
            )])),
        ),
        (drv("site-4"), vec![0; large]),
    ]);
    script.broken = vec![drv("site-5")];
    let h = Hosted::with("alice/none", script).await;
    h.switch(true).await.unwrap();
    let mut last = h.push(1, "v1", None).await;
    h.run().await;
    let config = "[site]\npackage = \"docs\"\n";
    for (seed, flake, config, reason) in [
        (2, "none", "", "Trunk has no package `site`."),
        (3, "v2", "", "The package `site` is a file, not a folder."),
        (
            4,
            "v3",
            "",
            "`assets/logo.svg` links to another store path. Copy the file into the output, for example \
             with `cp -L`.",
        ),
        (5, "v4", "", "The site has 257 MiB. The limit is 256 MiB."),
        (6, "v5", "", "it is broken"),
        (7, "v6", config, "Trunk has no package `docs`."),
        (8, "v6", "[sites]\n", "`shelter.toml`: unknown key `sites`."),
    ] {
        let mut files = vec![("flake.nix", flake)];
        if !config.is_empty() {
            files.push(("shelter.toml", config));
        }
        last = h.push_files(seed, &files, Some(&last)).await;
        h.run().await;
        assert_eq!(h.statuses().await.last().unwrap(), "passed", "{flake}");
        // The last one that failed, and what is still online.
        let failed = ("failed".to_owned(), reason.to_owned());
        assert_eq!(h.deployments().await, [vec![failed], ready(1)].concat());
        h.shows("site-1").await;
    }
    // Back to the site that is online, which is unchanged. Nothing failed any more.
    last = h.push(9, "v1 and more", Some(&last)).await;
    h.run().await;
    assert_eq!(h.deployments().await, ready(1));

    // What the same package is served as is a change, too.
    let files = [
        ("flake.nix", "v1"),
        ("shelter.toml", "[site]\nspa = true\n"),
    ];
    h.push_files(10, &files, Some(&last)).await;
    assert_eq!(h.run().await, ["check ", "site site-1"]);
    assert_eq!(h.deployments().await, ready(2));
    let spa = "SELECT d.spa FROM site_deployments d JOIN site_environments e ON e.active_id = d.id";
    let spa: Option<bool> = scalar(&h.r.f.state.db, spa, []).await.unwrap();
    assert_eq!(spa, Some(true));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_private_input_keeps_a_site_from_everyone() {
    let h = Hosted::new("alice/inputs").await;
    let f = &h.r.f;
    create_project(&f.app, "alice/secret").await;
    super::set_owner(&f.state, "alice/secret", &f.alice).await;
    set_visibility(&f.state, "alice/secret", Private).await;
    h.switch(true).await.unwrap();
    let first = h.push(1, "v1", None).await;
    h.run().await;
    let private = async |commit: &str| {
        let sql = "INSERT INTO ci_restricted_inputs (project_id, commit_id, input)
                   SELECT ?, ?, id FROM projects WHERE path = 'alice/secret'";
        let values = [h.r.project.as_str().into(), commit.into()];
        execute(&f.state.db, sql, values).await;
    };
    let second = h.push(2, "v2", Some(&first)).await;
    private(&second).await;
    h.run().await;
    h.shows("site-1").await;
    let newest = async |user| {
        let (_, sites) = f.get(user, "sites").await;
        let newest = &sites["production"]["deployments"][0];
        (newest["state"].clone(), newest["privateInputs"].clone())
    };
    // Only who can read the input learns its name.
    assert_eq!(newest(&f.bob).await, (json!("waiting"), json!([])));
    let named = (json!("waiting"), json!(["alice/secret"]));
    assert_eq!(newest(&f.alice).await, named);

    // For readers alone it needs nobody's word. It stays with them when others may come.
    set_visibility(&f.state, f.path, Members).await;
    let third = h.push(3, "v3", Some(&second)).await;
    private(&third).await;
    h.run().await;
    assert_eq!(newest(&f.bob).await, (json!("ready"), json!([])));
    assert_eq!(h.page().await.0, 401);
    h.open_to_everyone(true).await;
    assert_eq!(h.page().await.0, 401);
    // Without such an input, the switch opens it.
    let fourth = h.push(4, "v4", Some(&third)).await;
    h.run().await;
    h.shows("site-4").await;
    h.open_to_everyone(false).await;
    assert_eq!(h.page().await.0, 401);

    // One that everyone may read keeps nobody out, until that changes.
    set_visibility(&f.state, f.path, Public).await;
    set_visibility(&f.state, "alice/secret", Public).await;
    let fifth = h.push(5, "v5", Some(&fourth)).await;
    private(&fifth).await;
    h.run().await;
    h.shows("site-5").await;
    set_visibility(&f.state, "alice/secret", Private).await;
    assert_eq!(h.page().await.0, 401);
    let sixth = h.push(6, "v6", Some(&fifth)).await;
    private(&sixth).await;
    h.run().await;
    assert_eq!(newest(&f.alice).await, named);
}

#[tokio::test(flavor = "multi_thread")]
async fn ten_deployments_stay_and_the_oldest_go_first() {
    let h = Hosted::new("alice/many").await;
    h.switch(true).await.unwrap();
    let mut last = h.push(1, "v1", None).await;
    h.run().await;
    for n in 2..=11u8 {
        last = h.push(n, &format!("v{n}"), Some(&last)).await;
        h.run().await;
        let kept = usize::from(n).min(10);
        assert_eq!(h.deployments().await.len(), kept);
        assert_eq!(h.count("shelter_site_nars").await, i64::from(n.min(10)));
    }
    h.shows("site-11").await;

    // All but the one online and the new one are too much together.
    h.sql("UPDATE shelter_site_nars SET size = 1 << 29").await;
    h.push(12, "v12", Some(&last)).await;
    h.run().await;
    h.shows("site-12").await;
    assert_eq!(h.deployments().await, ready(4));

    // The one online leaves no room.
    h.sql("UPDATE shelter_site_nars SET size = 2 << 30").await;
    let head = h.r.f.bookmark("main").await.unwrap();
    h.push(13, "v1", Some(&hex::encode(head))).await;
    h.run().await;
    h.shows("site-12").await;
    let reason = "The project's sites have no room for this one.".to_owned();
    let failed = ("failed".to_owned(), reason);
    assert_eq!(h.deployments().await, [vec![failed], ready(1)].concat());
}

/// The result of a job whose flake evaluated to `manifest`.
pub(super) fn passed(manifest: &Value) -> CompleteRequest {
    let mut passed = CompleteRequest::new(RunnerJobStatus::Passed, String::new());
    passed.manifest_json = Some(manifest.to_string());
    passed
}

/// A file with the NAR of a site whose page is `text`.
fn page_nar(text: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = shelter_testing::temp_dir();
    let path = dir.path().join("nar");
    let page = nar(directory(&[("index.html", file(text.as_bytes()))]));
    std::fs::write(&path, page).unwrap();
    (dir, path)
}

/// A runner loses its job right after the server stored its site: it may no longer have it, or someone took
/// it over.
#[tokio::test(flavor = "multi_thread")]
async fn the_site_of_a_runner_that_lost_its_job_never_goes_online() {
    for (path, taken_over) in [("alice/distrusted", false), ("alice/taken", true)] {
        let h = Hosted::new(path).await;
        let db = &h.r.f.state.db;
        let other = h.r.enroll(taken_over).await;
        let trust = async |trusted| {
            ci_runners::set_runner_effects_trust(db, &other.runner.id, trusted)
                .await
                .unwrap();
        };
        if !taken_over {
            trust(true).await;
        }
        h.switch(true).await.unwrap();
        let first = h.push(1, "v1", None).await;
        h.run().await;
        let second = h.push(2, "v2", Some(&first)).await;
        let older = h.r.start(&h.runner).await;
        h.push(3, "v1 and more", Some(&second)).await;
        let job = h.r.start(&other).await;
        let client = h.r.client(&other);
        let evaluated = script().manifests["v1 and more"].clone();
        let (_dir, forged) = page_nar("forged");
        let kind = RunnerFileKind::Site;
        client
            .upload_file(&job, kind, SITE_FILE, &forged)
            .await
            .unwrap();
        let mut result = passed(&evaluated);
        result.site = Some(SiteExport::Sent {
            store_path: output_of(&drv("site-1")),
        });
        refuse(db, "UPDATE OF status ON sandbox_jobs").await;
        let lose = async {
            let stored = "site_deployments WHERE state = 'pending' AND nar_id IS NOT NULL";
            while h.count(stored).await == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            if taken_over {
                let who = h.r.f.dave.user.id.as_str();
                let scope = Some(&h.r.project);
                ci_runners::take_over_runner(&h.r.f.state, &other.runner.id, scope, who)
                    .await
                    .unwrap();
            } else {
                trust(false).await;
            }
            accept(db).await;
        };
        // The runner would send its result again for a minute, or gets an answer as soon as it lost its job.
        let send = async {
            let _ = client.complete(&job, &result).await;
            std::future::pending::<()>().await;
        };
        tokio::select! {
            () = lose => {}
            () = send => {}
        }
        loop {
            let status = h.statuses().await.remove(2);
            assert_ne!(status, "passed", "the result has counted");
            if status == "queued" {
                break;
            }
            let ends = "UPDATE sandbox_jobs SET lease_expires_at = 0
                        WHERE id = (SELECT max(id) FROM sandbox_jobs) AND status = 'running'";
            h.sql(ends).await;
            reap_expired_leases(&h.r.f.state, now_millis())
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let again = h.r.start(&h.runner).await;
        let own = h.r.client(&h.runner);
        let planned = own.plan(&again, &evaluated.to_string()).await.unwrap();
        assert_eq!(planned.site, None);
        h.execute(&h.runner, older, &h.vm).await;
        h.shows("site-2").await;
        own.complete(&again, &passed(&evaluated)).await.unwrap();
        h.shows("site-2").await;
        h.run().await;
        h.shows("site-1").await;
        assert_eq!(h.statuses().await, ["passed"; 3]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_newest_push_wins_whatever_the_order_of_its_jobs() {
    // The index of a push may come late, after a maintainer started the checks of the next one.
    let h = Hosted::new("alice/lag").await;
    h.switch(true).await.unwrap();
    let first = h.push(1, "v1", None).await;
    h.run().await;
    let second = h.push(2, "v2", Some(&first)).await;
    h.push(3, "v3", Some(&second)).await;
    h.sql("UPDATE sandbox_jobs SET id = id + 10 WHERE CAST(job_key AS INTEGER) = 2")
        .await;
    assert_eq!(
        h.run().await,
        ["check site-3", "site site-3", "check site-2", "site site-2"]
    );
    h.shows("site-3").await;

    // The default bookmark changes and changes back, while an old build still runs.
    let h = Hosted::new("alice/there-and-back").await;
    h.switch(true).await.unwrap();
    let first = h.push(1, "v1", None).await;
    let late = h.r.start(&h.runner).await;
    h.push(2, "v2", Some(&first)).await;
    h.run().await;
    let mut objects = Objects::new();
    let stable = objects.commit_files(9, &[], "c", &[("flake.nix", "v3")]);
    h.r.f.push_new(objects, &[("stable", &stable)]).await;
    h.r.f.set_trunk("stable").await;
    h.rerun(&hex::encode(&stable)).await.unwrap();
    h.run().await;
    h.shows("site-3").await;
    h.r.f.set_trunk("main").await;
    h.execute(&h.runner, late, &h.vm).await;
    h.shows("site-3").await;
}

/// The checks that "Deploy trunk" started have no say any more, whether they end later or failed.
#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_holds_after_a_deploy_by_hand() {
    for (path, check) in [
        ("alice/meanwhile", RunnerJobStatus::Passed),
        ("alice/afterwards", RunnerJobStatus::Failed),
    ] {
        let h = Hosted::new(path).await;
        h.switch(true).await.unwrap();
        let first = h.push(1, "v1", None).await;
        h.run().await;
        let second = h.push(2, "v2", Some(&first)).await;
        h.run().await;
        assert_eq!(h.deploy().await.0, StatusCode::OK);
        let job = h.r.start(&h.runner).await;
        let vm = FakeVm::new(Script {
            check: Some(check),
            ..script()
        });
        let back = async || {
            let oldest = h.production().await["deployments"][1]["id"].clone();
            let body = json!({ "deployment": oldest });
            let (status, _) = h.r.f.post(&h.r.f.alice, "sites/rollback", body).await;
            assert_eq!(status, StatusCode::OK);
        };
        if check == RunnerJobStatus::Passed {
            back().await;
            h.execute(&h.runner, job, &vm).await;
        } else {
            h.execute(&h.runner, job, &vm).await;
            back().await;
        }
        h.shows("site-1").await;
        h.push(3, "v2 and more", Some(&second)).await;
        h.run().await;
        h.shows("site-1").await;
    }
}

/// What passed stays passed for the order of the pushes, whatever becomes of its job afterwards.
#[tokio::test(flavor = "multi_thread")]
async fn a_rerun_of_the_newest_push_lets_no_older_one_win() {
    // It ends without an evaluation.
    let h = Hosted::new("alice/rerun").await;
    h.switch(true).await.unwrap();
    let first = h.push(1, "v1", None).await;
    let late = h.r.start(&h.runner).await;
    h.push(2, "v2", Some(&first)).await;
    h.run().await;
    assert_eq!(h.deploy().await.0, StatusCode::OK);
    let job = h.r.start(&h.runner).await;
    let failed = CompleteRequest::new(RunnerJobStatus::Failed, "no evaluation".to_owned());
    let client = h.r.client(&h.runner);
    client.complete(&job, &failed).await.unwrap();
    h.execute(&h.runner, late, &h.vm).await;
    h.shows("site-2").await;

    // It is for another bookmark at the same commit.
    let h = Hosted::new("alice/same-commit").await;
    h.switch(true).await.unwrap();
    let first = h.push(1, "v1", None).await;
    let late = h.r.start(&h.runner).await;
    let second = h.push(2, "v2", Some(&first)).await;
    h.run().await;
    let tip = hex::decode(&second).unwrap().into();
    h.r.f.push_new(Objects::new(), &[("stable", &tip)]).await;
    h.r.f.set_trunk("stable").await;
    assert_eq!(h.deploy().await.0, StatusCode::OK);
    h.run().await;
    h.r.f.set_trunk("main").await;
    h.execute(&h.runner, late, &h.vm).await;
    h.shows("site-2").await;
}

/// A build that no runner takes holds no other up, and has not passed.
#[tokio::test(flavor = "multi_thread")]
async fn a_newer_push_without_a_runner_does_not_count() {
    let h = Hosted::new("alice/released").await;
    let db = &h.r.f.state.db;
    h.switch(true).await.unwrap();
    let alice = h.r.f.alice.user.id.as_str();
    let intel = ["x86_64-linux".to_owned()];
    let intel = ci_runners::create_runner(db, Some(&h.r.project), "intel", &intel, &[], 1, alice)
        .await
        .unwrap();
    let first = h.push(1, "v1", None).await;
    let job = h.r.start(&h.runner).await;
    h.push(2, "v2", Some(&first)).await;
    while let Some(job) = h.r.claim_for(&intel, "x86_64-linux").await {
        h.execute(&intel, job, &h.vm).await;
    }
    let asks = async |labels: &[String]| {
        ci_runners::set_required_labels(db, &h.r.project, labels)
            .await
            .unwrap();
    };
    asks(&["none".to_owned()]).await;
    end_abandoned_jobs(&h.r.f.state).await.unwrap();
    let released = "sandbox_jobs WHERE status = 'queued' AND effects_ready <> 0";
    assert_eq!(h.count(released).await, 1);
    asks(&[]).await;
    h.execute(&h.runner, job, &h.vm).await;
    h.shows("site-1").await;
    h.run().await;
    h.shows("site-2").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_site_opens_again_once_its_private_input_is_gone() {
    let h = Hosted::new("alice/removed").await;
    let f = &h.r.f;
    create_project(&f.app, "alice/lib").await;
    set_visibility(&f.state, "alice/lib", Public).await;
    h.switch(true).await.unwrap();
    let first = h.push(1, "v2", None).await;
    let input = "INSERT INTO ci_restricted_inputs (project_id, commit_id, input)
                 SELECT ?, ?, id FROM projects WHERE path = 'alice/lib'";
    let of = [h.r.project.as_str().into(), first.as_str().into()];
    execute(&f.state.db, input, of).await;
    h.run().await;
    h.shows("site-2").await;
    set_visibility(&f.state, "alice/lib", Private).await;
    assert_eq!(h.page().await.0, 401);
    h.push(2, "v2 and more", Some(&first)).await;
    h.run().await;
    h.shows("site-2").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_without_its_site_runs_again_with_tries_of_its_own() {
    let h = Hosted::new("alice/tries").await;
    h.push(1, "v1", None).await;
    h.r.start(&h.runner).await;
    h.lose_lease().await;
    let job = h.r.start(&h.runner).await;
    let client = h.r.client(&h.runner);
    let evaluated = script().manifests["v1"].clone();
    h.switch(true).await.unwrap();
    // As it was planned before production went on.
    client.complete(&job, &passed(&evaluated)).await.unwrap();
    assert_eq!(h.statuses().await, ["queued"]);
    // That run may lose a runner, too.
    h.r.start(&h.runner).await;
    h.lose_lease().await;
    assert_eq!(h.statuses().await, ["queued"]);
    assert_eq!(h.run().await, ["check site-1", "site site-1"]);
    h.shows("site-1").await;

    // A runner that never sends a site gets the job once more, and then the page says so.
    let trunk = h.r.f.bookmark("main").await.unwrap();
    h.push(2, "v2", Some(&hex::encode(trunk))).await;
    let evaluated = script().manifests["v2"].clone();
    for (status, deployments) in [("queued", 1), ("passed", 2)] {
        let job = h.r.start(&h.runner).await;
        client.complete(&job, &passed(&evaluated)).await.unwrap();
        assert_eq!(h.statuses().await[1], status);
        assert_eq!(h.deployments().await.len(), deployments);
    }
    let failed = (
        "failed".to_owned(),
        "The checks passed without the site.".to_owned(),
    );
    assert_eq!(h.deployments().await, [vec![failed], ready(1)].concat());
    h.shows("site-1").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_busy_database_does_not_fail_a_build_with_a_site() {
    let h = Hosted::new("alice/busy").await;
    h.switch(true).await.unwrap();
    h.push(1, "v1", None).await;
    let job = h.r.start(&h.runner).await;
    let db = &h.r.f.state.db;
    refuse(db, "INSERT ON site_deployments").await;
    tokio::join!(h.execute(&h.runner, job, &h.vm), async {
        // Less than all tries take.
        tokio::time::sleep(Duration::from_millis(600)).await;
        accept(db).await;
    });
    assert_eq!(h.statuses().await, ["passed"]);
    h.shows("site-1").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn nobody_puts_a_site_with_a_private_input_online_for_everyone() {
    let h = Hosted::new("alice/unasked").await;
    let f = &h.r.f;
    set_visibility(&f.state, f.path, Members).await;
    h.switch(true).await.unwrap();
    let first = h.push(1, "v1", None).await;
    h.restrict(&first).await;
    h.run().await;
    h.push(2, "v2", Some(&first)).await;
    h.run().await;
    h.open_to_everyone(true).await;
    h.shows("site-2").await;
    let oldest = h.production().await["deployments"][1]["id"].clone();
    let back = async || {
        let body = json!({ "deployment": oldest });
        f.post(&f.alice, "sites/rollback", body).await
    };
    let (status, body) = back().await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "private_inputs")
    );
    h.shows("site-2").await;
    // For readers alone it may.
    h.open_to_everyone(false).await;
    assert_eq!(back().await.0, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_site_that_nobody_may_build_says_so() {
    let h = Hosted::new("alice/nobody").await;
    let db = &h.r.f.state.db;
    h.r.enroll(false).await;
    h.switch(true).await.unwrap();
    h.push(1, "v1", None).await;
    h.run().await;
    assert_eq!(h.production().await["problem"], Value::Null);
    let own = &h.runner.runner.id;
    assert!(
        ci_runners::delete_runner(db, own, Some(&h.r.project))
            .await
            .unwrap()
    );
    let alice = h.r.f.alice.user.id.as_str();
    let why = "No runner of this project may deploy. Allow one to run effects, or add one for the project.";
    let refused = async || {
        let (status, body) = h.deploy().await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::BAD_REQUEST, "no_trusted_runner")
        );
        assert_eq!(h.production().await["problem"], why);
    };
    refused().await;
    // One of its own for another system doesn't help.
    let systems = ["x86_64-linux".to_owned()];
    ci_runners::create_runner(db, Some(&h.r.project), "intel", &systems, &[], 1, alice)
        .await
        .unwrap();
    refused().await;
    h.shows("site-1").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn production_that_went_on_without_checks_starts_them_the_next_time() {
    let h = Hosted::new("alice/half").await;
    h.push(1, "v1", None).await;
    h.run().await;
    let db = &h.r.f.state.db;
    refuse(db, "UPDATE ON sandbox_jobs").await;
    assert!(h.switch(true).await.is_err());
    accept(db).await;
    h.switch(true).await.unwrap();
    assert_eq!(h.run().await, ["check site-1", "site site-1"]);
    h.shows("site-1").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_late_job_takes_no_room() {
    let h = Hosted::new("alice/room").await;
    h.switch(true).await.unwrap();
    let first = h.push(1, "v1", None).await;
    h.run().await;
    let second = h.push(2, "v2", Some(&first)).await;
    h.run().await;
    let third = h.push(3, "v3", Some(&second)).await;
    let late = h.r.start(&h.runner).await;
    let newest = h.push(4, "v4", Some(&third)).await;
    h.restrict(&newest).await;
    h.run().await;
    // The three fill the space.
    h.sql("UPDATE shelter_site_nars SET size = (2 << 30) / 3")
        .await;
    let kept = h.deployments().await;
    assert_eq!(kept.len(), 3);
    assert_eq!(kept[0].0, "waiting");
    h.execute(&h.runner, late, &h.vm).await;
    assert_eq!(h.deployments().await, kept);
    assert_eq!(h.count("shelter_site_nars").await, 3);
}

/// A server that no longer hosts sites builds trunk on any runner again.
#[tokio::test(flavor = "multi_thread")]
async fn without_hosting_any_runner_builds_trunk() {
    let mut h = Hosted::new("alice/unhosted").await;
    h.switch(true).await.unwrap();
    h.push(1, "v1", None).await;
    let db = h.r.f.state.db.clone();
    let own = h.runner.runner.id.clone();
    ci_runners::delete_runner(&db, &own, Some(&h.r.project))
        .await
        .unwrap();
    h.runner = h.r.enroll(false).await;
    assert!(h.r.claim(&h.runner).await.is_none());
    // The server starts again without the options.
    h.r.f.state.hosting = None;
    sites::set_hosted(&db, false).await.unwrap();
    h.r.start(&h.runner).await;
}

/// The files of a runner that nobody trusts any more are replaced, although the site has the same store path.
#[tokio::test(flavor = "multi_thread")]
async fn deploying_trunk_takes_new_files_of_the_same_site() {
    let h = Hosted::new("alice/anew").await;
    h.switch(true).await.unwrap();
    let first = h.push(1, "v1", None).await;
    h.run().await;
    let page = nar(directory(&[("index.html", file(b"anew"))]));
    let other = FakeVm::new(Script {
        sites: HashMap::from([(drv("site-1"), page)]),
        ..script()
    });
    // A push of the same site takes none.
    h.push(2, "v1 and more", Some(&first)).await;
    let job = h.r.start(&h.runner).await;
    h.execute(&h.runner, job, &other).await;
    h.shows("site-1").await;
    assert_eq!(h.deploy().await.0, StatusCode::OK);
    let job = h.r.start(&h.runner).await;
    h.execute(&h.runner, job, &other).await;
    h.shows("anew").await;
    assert_eq!(h.deployments().await, ready(2));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_error_keeps_its_end() {
    let h = Hosted::new("alice/reason").await;
    h.switch(true).await.unwrap();
    h.push(1, "v1", None).await;
    let job = h.r.start(&h.runner).await;
    let mut result = passed(&script().manifests["v1"]);
    let error = format!(
        "exited with status 1\n{}error: the reason",
        "é\n".repeat(4000)
    );
    result.site = Some(SiteExport::Failed { error });
    let client = h.r.client(&h.runner);
    client.complete(&job, &result).await.unwrap();
    let (_, reason) = h.deployments().await.remove(0);
    assert!(
        reason.ends_with("error: the reason") && reason.len() <= 2048,
        "{reason}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_config_has_at_most_64_kib() {
    let h = Hosted::new("alice/config").await;
    h.switch(true).await.unwrap();
    let config = |bytes: usize| {
        let config = "[site]\nspa = true\n#";
        format!("{config}{}", "#".repeat(bytes - config.len()))
    };
    let (largest, larger) = (config(64 << 10), config((64 << 10) + 1));
    let files = |config| [("flake.nix", "v1"), ("shelter.toml", config)];
    let first = h.push_files(1, &files(&largest), None).await;
    h.run().await;
    assert_eq!(h.deployments().await, ready(1));
    h.push_files(2, &files(&larger), Some(&first)).await;
    h.run().await;
    let reason = "`shelter.toml` is not a regular file of at most 64 KiB.".to_owned();
    assert_eq!(h.deployments().await[0], ("failed".to_owned(), reason));
}

/// A static x86-64 program that makes a directory, or with two arguments a link to the first one, as the
/// sandbox's shell can only write files.
pub(super) const MKDIR: &[u8] =
    b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0\x02\0\x3e\0\x01\0\0\0\x78\0\x40\0\0\0\0\0\
    \x40\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\x40\0\x38\0\x01\0\0\0\0\0\0\0\
    \x01\0\0\0\x05\0\0\0\0\0\0\0\0\0\0\0\0\0\x40\0\0\0\0\0\0\0\x40\0\0\0\0\0\
    \x96\0\0\0\0\0\0\0\x96\0\0\0\0\0\0\0\0\x10\0\0\0\0\0\0\
    \x58\x5f\x5f\x5e\x3c\x03\x74\x0a\x6a\x53\x58\xbe\xed\x01\0\0\xeb\x03\x6a\x58\x58\
    \x0f\x05\x89\xc7\x6a\x3c\x58\x0f\x05";

/// Pushes a flake with a site to `f` and opens it, once `run` has run the jobs.
async fn a_real_site(f: &ProjectFixture, listener: &Router, run: impl AsyncFn()) {
    let sql = "INSERT INTO site_environments (project_id, label, system, created_at)
               SELECT id, 'real', 'x86_64-linux', 0 FROM projects WHERE path = ?";
    execute(&f.state.db, sql, [f.path.into()]).await;
    let flake = r#"{ outputs = { self }: { packages.x86_64-linux.docs = derivation {
        name = "docs"; system = "x86_64-linux"; builder = "/bin/sh"; outputs = [ "out" "log" ];
        args = [ "-c" "${self}/mkdir $out; read page < ${self}/page; echo $page > $out/index.html; echo built > $log" ];
    }; }; }"#;
    let mut objects = Objects::new();
    let files: [(&str, &str, &[u8]); 4] = [
        ("100644", "flake.nix", flake.as_bytes()),
        ("100755", "mkdir", MKDIR),
        ("100644", "page", b"hello from a VM\n"),
        ("100644", "shelter.toml", b"[site]\npackage = \"docs\"\n"),
    ];
    let files = files.map(|(mode, name, body)| (mode, name, objects.raw(ObjectKind::File, body)));
    let entries = files
        .each_ref()
        .map(|(mode, name, id)| (*mode, *name, &id[..]));
    let tree = objects.tree_entries(&entries);
    let commit = objects.commit(1, &[], &tree, "site");
    f.push_new(objects, &[("main", &commit)]).await;
    run().await;
    let log = "SELECT coalesce(max(reason), '') || max(j.log) FROM sandbox_jobs j
               LEFT JOIN site_deployments d ON d.job_id = j.id";
    let log: Option<String> = scalar(&f.state.db, log, []).await.unwrap();
    let shown = page(f, listener).await;
    assert_eq!(shown, (200, "hello from a VM\n".to_owned()), "{log:?}");
}

/// Needs what the tests of playpen-nix need, and skips itself without it.
#[tokio::test(flavor = "multi_thread")]
async fn a_site_comes_out_of_a_real_vm() {
    let Some((mut local, runner)) = vm::local("alice/here", vm::runner).await else {
        return;
    };
    let mut remote = ProjectFixture::new("alice/there").await;
    let here = hosting(&mut local).await;
    let there = hosting(&mut remote).await;
    let r = Runners::of(remote).await;
    let vms = RemoteVms::new(&r).await;
    // It serves all projects, so it needs an admin's word.
    r.f.state
        .db
        .execute_unprepared("UPDATE ci_runners SET trusted_for_effects = 1")
        .await
        .unwrap();
    tokio::join!(
        a_real_site(&local, &here, async || vm::run_jobs(&local.state, &runner)
            .await),
        a_real_site(&r.f, &there, async || vms.run_jobs(&r).await),
    );
}
