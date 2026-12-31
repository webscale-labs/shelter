//! The remote runner of `shelter-runner` against the server's API: both sides are the real ones, only
//! the virtual machine is not.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::{Value, json};
use shelter_effects::{Cgroups, SandboxConfig, SessionInputs};
use shelter_proto::runner::{
    CacheClear, ClaimedJob, CompleteRequest, CredentialHit, HeartbeatRequest, PollAnswer,
    PollRequest, ReproOutcome, ReproOutput, ReproStatus, RunnerJobKind, RunnerJobStatus, ScipBuild,
    SiteBuild, SiteExport, SshSignRef,
};
use shelter_runner::archive::extract_source_tar_gz;
use shelter_runner::backend::{
    CheckOutcome, EvalFailure, EvalOutput, PlaypenBackend, ProgressCallback, SandboxBackend,
    SandboxSession,
};
use shelter_runner::client::RunnerClient;
use shelter_runner::worker::{WorkerConfig, WorkerPool, execute_job};
use shelter_testing::assert_contains;
use tokio::io::{AsyncWrite, AsyncWriteExt as _};
use tokio::task::JoinHandle;
use treat::axum::Router;
use treat::axum::routing::{get, post};

use super::ci_debug::vm;
use super::execute;
use super::fixture::{ProjectFixture, stored_manifest};
use super::git_http::spawn_server;
use super::objects::Objects;
use super::update;
use crate::AppState;
use crate::routes::{
    route_2d9cae85cbfdbe04 as artifacts, route_4affca31fdc23472 as ssh_cert,
    route_5ef337c3b79c885b as poll, route_64df8e1741b999c6 as complete,
    route_279f73d1adc5d192 as progress, route_680bfd26a557094d as files,
    route_3585d7fd995e8b96 as trees, route_c583274e8086eb04 as source,
    route_db9a9e89f25766a6 as plan, route_fab36407db010d73 as heartbeat,
};
use crate::server::ci;
use crate::server::ci_automation;
use crate::server::ci_effects;
use crate::server::ci_evaluations;
use crate::server::ci_options::clear_build_cache;
use crate::server::ci_repro;
use crate::server::ci_runner_api::{end_abandoned_jobs, reap_expired_leases};
use crate::server::ci_runners::{self, CreatedCiRunner};
use crate::server::lock_update::auto_merge::finished_checks_passed;
use crate::server::nar::testing::{directory, file, nar, program};
use crate::server::nix_cache;
use crate::server::project_data::ProjectFiles;
use crate::server::proposals::rows;
use crate::server::query::{column, statement};
use crate::server::storage::now_millis;
use crate::server::typeid::ProjectId;
use sea_orm::{ConnectionTrait as _, Set, TryGetable};

pub(super) const SYSTEM: &str = "aarch64-linux";

/// What the virtual machine does.
#[derive(Default)]
pub(super) struct Script {
    /// By the contents of the checkout's `flake.nix`.
    pub(super) manifests: HashMap<String, Value>,
    pub(super) check: Option<RunnerJobStatus>,
    /// Checks run until they are stopped, with output now and then.
    pub(super) endless: bool,
    /// The derivations whose rebuild differs.
    pub(super) unstable: Vec<String>,
    /// What does not build on its own.
    pub(super) broken: Vec<String>,
    /// What fails the checks that build it.
    pub(super) failing: Vec<String>,
    /// The NARs of sites and the closures of apps, by derivation. The page of another one is the name of its
    /// derivation, and an app is that of [`app_closure`].
    pub(super) sites: HashMap<String, Vec<u8>>,
    /// No VM starts.
    pub(super) dead: bool,
}

pub(super) struct FakeVm {
    scratch: tempfile::TempDir,
    script: Script,
    /// What the job asked of the VM, in order.
    pub(super) calls: Arc<Mutex<Vec<String>>>,
}

impl FakeVm {
    pub(super) fn new(script: Script) -> Arc<Self> {
        Arc::new(Self {
            scratch: shelter_testing::temp_dir(),
            script,
            calls: Arc::default(),
        })
    }

    pub(super) fn calls(&self) -> Vec<String> {
        std::mem::take(&mut *self.calls.lock())
    }
}

#[async_trait]
impl SandboxBackend for FakeVm {
    fn system(&self) -> &str {
        SYSTEM
    }

    fn image_id(&self) -> &str {
        "image"
    }

    fn scratch_dir(&self) -> &Path {
        self.scratch.path()
    }

    fn collect_caches(&self) -> anyhow::Result<()> {
        self.calls.lock().push("collect".into());
        Ok(())
    }

    fn clear_caches(&self, clear: &CacheClear) -> anyhow::Result<()> {
        self.calls
            .lock()
            .push(format!("clear before {}", clear.generation));
        Ok(())
    }

    async fn start(&self, inputs: SessionInputs<'_>) -> anyhow::Result<Box<dyn SandboxSession>> {
        anyhow::ensure!(!self.script.dead, "the VM does not start");
        for tree in inputs.pinned_trees {
            let mut names: Vec<String> = std::fs::read_dir(&tree.path)?
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            self.calls.lock().push(format!("tree {}", names.join(" ")));
        }
        let flake = std::fs::read_to_string(inputs.source.join("flake.nix"))?;
        Ok(Box::new(FakeSession {
            manifest: self.script.manifests[&flake].clone(),
            check: self.script.check.unwrap_or(RunnerJobStatus::Passed),
            endless: self.script.endless,
            unstable: self.script.unstable.clone(),
            broken: self.script.broken.clone(),
            failing: self.script.failing.clone(),
            sites: self.script.sites.clone(),
            calls: self.calls.clone(),
        }))
    }
}

struct FakeSession {
    manifest: Value,
    check: RunnerJobStatus,
    endless: bool,
    unstable: Vec<String>,
    broken: Vec<String>,
    failing: Vec<String>,
    sites: HashMap<String, Vec<u8>>,
    calls: Arc<Mutex<Vec<String>>>,
}

/// Says when it is dropped, like the VM that stops then.
struct Stops(Arc<Mutex<Vec<String>>>);

impl Drop for Stops {
    fn drop(&mut self) {
        self.0.lock().push("stopped".into());
    }
}

fn names(packages: &[&str]) -> String {
    let names = packages
        .iter()
        .map(|drv| &drv[drv.find('-').unwrap() + 1..drv.len() - 4]);
    names.collect::<Vec<_>>().join(" ")
}

#[async_trait]
impl SandboxSession for FakeSession {
    async fn evaluate(&self) -> Result<EvalOutput, EvalFailure> {
        Ok(EvalOutput {
            manifest: self.manifest.to_string().into_bytes(),
            diagnostics: "evaluated\n".into(),
            duration_ms: Some(1200),
            peak_rss_bytes: Some(4096),
        })
    }

    async fn check_streaming(
        &self,
        packages: &[&str],
        package_limit: Option<Duration>,
        on_update: ProgressCallback<'_>,
    ) -> CheckOutcome {
        let limited = if package_limit.is_some() {
            " limited"
        } else {
            ""
        };
        self.calls
            .lock()
            .push(format!("check{limited} {}", names(packages)));
        let graph = json!({
            "summary": { "total": 1, "running": 0, "succeeded": 1, "failed": 0, "substituted": 0,
                         "truncated_nodes": false },
            "nodes": [{ "id": 1, "kind": "build", "label": "demo", "status": "succeeded",
                        "started_ms": 5, "log_lines": ["hello"], "log_truncated": false, "phases": [] }],
            "diagnostics": [],
        })
        .to_string();
        let _stops = Stops(self.calls.clone());
        if self.endless {
            loop {
                on_update("building\n", Some(&graph));
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        let breaks = packages
            .iter()
            .any(|drv| self.failing.iter().any(|failing| failing == drv));
        CheckOutcome {
            status: if breaks {
                RunnerJobStatus::Failed
            } else {
                self.check
            },
            log: "checked\n".into(),
            report_json: Some(
                json!({ "summary": { "passed": 1, "failed": 0, "skipped": 0, "error": 0, "flaky": 0 },
                        "results": [{ "check": "unit", "name": "a", "status": "passed" }] })
                .to_string(),
            ),
            graph_json: Some(graph),
        }
    }

    async fn build(&self, derivation: &str, _: Duration) -> anyhow::Result<()> {
        self.calls
            .lock()
            .push(format!("build {}", names(&[derivation])));
        anyhow::ensure!(
            !self.broken.iter().any(|drv| drv == derivation),
            "it is broken"
        );
        Ok(())
    }

    async fn snapshots(&self, packages: &[&str]) -> anyhow::Result<String> {
        let snapshots: Vec<Value> = packages
            .iter()
            .map(|drv| {
                let path = output_of(drv);
                json!({ "deriver": drv, "snapshot": {
                    "version": 1, "path": path, "selected": [],
                    "closure": [{ "path": path, "narSize": 12, "references": [] }],
                }})
            })
            .collect();
        Ok(json!({ "snapshots": snapshots }).to_string())
    }

    async fn build_scip(&self, _: &ScipBuild, _: &Path) -> anyhow::Result<()> {
        anyhow::bail!("no indices here")
    }

    async fn rebuild(
        &self,
        derivation: &str,
        _: Duration,
        _: u64,
        nars: &Path,
    ) -> anyhow::Result<ReproOutcome> {
        self.calls
            .lock()
            .push(format!("rebuild {}", names(&[derivation])));
        let differs = self.unstable.iter().any(|drv| drv == derivation);
        if differs {
            for (rebuilt, body) in [(false, "one"), (true, "two")] {
                let name = ReproOutput::nar_name(derivation, 0, rebuilt).unwrap();
                std::fs::write(nars.join(name), nar_of(body))?;
            }
        }
        Ok(ReproOutcome {
            derivation: derivation.into(),
            status: if differs {
                ReproStatus::Differs
            } else {
                ReproStatus::Reproducible
            },
            outputs: vec![ReproOutput {
                name: "out".into(),
                store_path: output_of(derivation),
                original_hash: "same".into(),
                rebuilt_hash: if differs { "other" } else { "same" }.into(),
                has_nars: differs,
            }],
            log: String::new(),
        })
    }

    fn fetch_credential_hits(&self) -> Vec<CredentialHit> {
        Vec::new()
    }

    async fn export_nars(
        &self,
        packages: &[&str],
        out: &mut (dyn AsyncWrite + Unpin + Send),
    ) -> anyhow::Result<u64> {
        self.calls
            .lock()
            .push(format!("export {}", names(packages)));
        let tar = bundle(packages);
        out.write_all(&tar).await?;
        Ok(tar.len() as u64)
    }

    async fn set_repository(&self, repository: &Value) -> anyhow::Result<()> {
        let branch = repository["branch"].as_str().unwrap();
        self.calls.lock().push(format!("branch {branch}"));
        Ok(())
    }

    async fn export_effect(&self, derivation: &str, target: &Path) -> anyhow::Result<()> {
        self.calls
            .lock()
            .push(format!("effect {}", names(&[derivation])));
        anyhow::ensure!(
            !self.broken.iter().any(|drv| drv == derivation),
            "it is broken"
        );
        std::fs::write(target, format!("closure of {derivation}"))?;
        Ok(())
    }

    async fn export_site(&self, site: &SiteBuild, target: &Path) -> SiteExport {
        let name = names(&[&site.derivation]);
        self.calls.lock().push(format!("site {name}"));
        if self.broken.contains(&site.derivation) {
            let error = "it is broken".to_owned();
            return SiteExport::Failed { error };
        }
        let made = || match site.closure {
            true => app_closure(&name),
            false => nar(directory(&[("index.html", file(name.as_bytes()))])),
        };
        let nar = self.sites.get(&site.derivation).cloned();
        let nar = nar.unwrap_or_else(made);
        let bytes = nar.len() as u64;
        if bytes > site.max_bytes() {
            return SiteExport::TooLarge { bytes };
        }
        std::fs::write(target, nar).unwrap();
        SiteExport::Sent {
            store_path: output_of(&site.derivation),
        }
    }

    async fn close(self: Box<Self>) {}
}

pub(super) fn drv(name: &str) -> String {
    let letter = name.bytes().map(u32::from).sum::<u32>() % 10;
    format!("/nix/store/{}-{name}.drv", letter.to_string().repeat(32))
}

/// The store path of the only output of a derivation.
pub(super) fn output_of(drv: &str) -> String {
    let name = names(&[drv]);
    format!("/nix/store/{}-{name}", path_hash(&name))
}

fn path_hash(name: &str) -> String {
    let hash = blake3::hash(name.as_bytes()).to_hex();
    hash[..32].replace('e', "0")
}

/// A NAR of a single file.
fn nar_of(body: &str) -> Vec<u8> {
    let mut nar = Vec::new();
    for text in [
        "nix-archive-1",
        "(",
        "type",
        "regular",
        "contents",
        body,
        ")",
    ] {
        nar.extend((text.len() as u64).to_le_bytes());
        nar.extend(text.as_bytes());
        nar.resize(nar.len().next_multiple_of(8), 0);
    }
    nar
}

/// What `NixSession::export` writes for `packages`.
pub(super) fn bundle(packages: &[&str]) -> Vec<u8> {
    let packages = packages.iter();
    let paths: Vec<_> = packages
        .map(|drv| (output_of(drv), Vec::new(), Some(*drv), nar_of(drv)))
        .collect();
    export_of(&paths)
}

/// The closure of the app that the derivation [`drv`] of `name` builds: its program `bin/app`, and a store
/// path that it refers to.
pub(super) fn app_closure(name: &str) -> Vec<u8> {
    let app = nar(directory(&[(
        "bin",
        directory(&[("app", program(name.as_bytes()))]),
    )]));
    let library = output_of(&drv("library"));
    export_of(&[
        (library.clone(), Vec::new(), None, nar_of("library")),
        (output_of(&drv(name)), vec![library], None, app),
    ])
}

/// What `NixSession::export` writes for store paths: the path, its references, its deriver and its NAR.
pub(super) fn export_of(paths: &[(String, Vec<String>, Option<&str>, Vec<u8>)]) -> Vec<u8> {
    let mut nars = std::collections::BTreeMap::new();
    let mut entries = Vec::new();
    for (path, references, deriver, nar) in paths {
        let hash = nix_cache::nar_hash(nar);
        entries.push(
            json!({ "nar_hash": hash, "store_path": path, "nar_size": nar.len(),
                               "references": references, "deriver": deriver }),
        );
        nars.insert(hash, nar);
    }
    let manifest = json!({ "entries": entries }).to_string().into_bytes();
    let mut tar = tar::Builder::new(Vec::new());
    let mut add = |name: String, bytes: &[u8]| {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, name, bytes).unwrap();
    };
    add("manifest.json".into(), &manifest);
    for (hash, nar) in &nars {
        add(format!("nar/{hash}.nar"), nar);
    }
    tar.into_inner().unwrap()
}

/// A manifest with outputs `(kind, name)`, each with the derivation [`drv`] of the last item.
pub(super) fn manifest(outputs_of: &[(&str, &str, &str)]) -> Value {
    let outputs: Vec<Value> = outputs_of
        .iter()
        .map(|(kind, name, built)| {
            let fingerprint = (*kind == "effects").then_some(r#"{"trigger":"push"}"#);
            json!({ "kind": kind, "system": SYSTEM, "name": name, "derivation": drv(built),
                    "fingerprint": fingerprint })
        })
        .collect();
    let stats = json!({ "allocated_bytes": 1, "thunks": 2, "function_calls": 3 });
    let drv_outputs: serde_json::Map<String, Value> = outputs_of
        .iter()
        .filter(|(kind, _, _)| ["packages", "devShells"].contains(kind))
        .map(|(_, _, built)| (drv(built), json!({ "out": output_of(&drv(built)) })))
        .collect();
    json!({ "description": "demo", "stats": stats, "outputs": outputs, "drv_outputs": drv_outputs })
}

pub(super) struct Runners {
    pub(super) f: ProjectFixture,
    pub(super) project: ProjectId,
    pub(super) url: String,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Runners {
    fn drop(&mut self) {
        self.server.abort();
    }
}

pub(super) fn routes(state: AppState) -> Router {
    let jobs = "/api/v1/runner/jobs/{id}";
    macro_rules! with_params {
        ($route:ident :: $method:ident, $query:ident, $($field:ident),+) => {
            $query(
                |state: treat::axum::extract::State<Arc<AppState>>,
                 headers: treat::axum::http::HeaderMap,
                 treat::axum::extract::Path(params): treat::axum::extract::Path<
                    HashMap<String, String>,
                >| async move {
                    let params = $route::Params { $($field: params[stringify!($field)].clone()),+ };
                    $route::$method::handler(state, headers, params).await
                },
            )
        };
        ($route:ident :: $method:ident, $query:ident, $($field:ident),+ ; body) => {
            $query(
                |state: treat::axum::extract::State<Arc<AppState>>,
                 headers: treat::axum::http::HeaderMap,
                 treat::axum::extract::Path(params): treat::axum::extract::Path<
                    HashMap<String, String>,
                >,
                 body: treat::axum::body::Body| async move {
                    let params = $route::Params { $($field: params[stringify!($field)].clone()),+ };
                    $route::$method::handler(state, headers, params, body).await
                },
            )
        };
    }
    use treat::axum::routing::put;
    Router::new()
        .route("/api/v1/runner/poll", post(poll::post::handler))
        .route(
            &format!("{jobs}/source"),
            with_params!(source::get, get, id),
        )
        .route(
            &format!("{jobs}/trees/{{idx}}"),
            with_params!(trees::get, get, id, idx),
        )
        .route(
            &format!("{jobs}/plan"),
            with_params!(plan::post, post, id; body),
        )
        .route(
            &format!("{jobs}/heartbeat"),
            with_params!(heartbeat::post, post, id; body),
        )
        .route(
            &format!("{jobs}/progress"),
            with_params!(progress::post, post, id; body),
        )
        .route(
            &format!("{jobs}/artifacts"),
            with_params!(artifacts::post, post, id; body),
        )
        .route(
            &format!("{jobs}/complete"),
            with_params!(complete::post, post, id; body),
        )
        .route(
            &format!("{jobs}/ssh-cert"),
            with_params!(ssh_cert::post, post, id; body),
        )
        .route(
            &format!("{jobs}/files/{{kind}}/{{name}}"),
            with_params!(files::get, get, id, kind, name)
                .merge(with_params!(files::put, put, id, kind, name; body)),
        )
        .layer(treat::axum::extract::DefaultBodyLimit::disable())
        .with_state(Arc::new(state))
}

impl Runners {
    pub(super) async fn new(path: &'static str) -> Self {
        Self::of(ProjectFixture::new(path).await).await
    }

    pub(super) async fn of(f: ProjectFixture) -> Self {
        let project = rows::project_id(&*f.project().await);
        let (url, server) = spawn_server(routes(f.state.clone())).await;
        Self {
            f,
            project,
            url,
            server,
        }
    }

    /// A runner of the project alone, or of the server.
    pub(super) async fn enroll(&self, own: bool) -> CreatedCiRunner {
        let scope = own.then_some(&self.project);
        let user = if own { &self.f.alice } else { &self.f.dave };
        let user = user.user.id.as_str();
        let systems = [SYSTEM.to_owned()];
        ci_runners::create_runner(&self.f.state.db, scope, "arm", &systems, &[], 1, user)
            .await
            .unwrap()
    }

    pub(super) fn client(&self, runner: &CreatedCiRunner) -> RunnerClient {
        RunnerClient::new(&self.url, runner.token.clone()).unwrap()
    }

    pub(super) async fn claim(&self, runner: &CreatedCiRunner) -> Option<ClaimedJob> {
        self.claim_for(runner, SYSTEM).await
    }

    /// Claims the next job, which the runner starts.
    pub(super) async fn start(&self, runner: &CreatedCiRunner) -> ClaimedJob {
        let job = self.claim(runner).await.expect("a job is queued");
        let beat = HeartbeatRequest::default();
        let client = self.client(runner);
        let beat = client.heartbeat(&job.job_id, &job.lease_token, &beat).await;
        assert!(!beat.unwrap().cancelled);
        job
    }

    pub(super) async fn claim_for(
        &self,
        runner: &CreatedCiRunner,
        system: &str,
    ) -> Option<ClaimedJob> {
        self.try_claim(&runner.token, system).await.unwrap()
    }

    /// Polls once with the runner token `token`. The error is the server's refusal.
    pub(super) async fn try_claim(
        &self,
        token: &str,
        system: &str,
    ) -> anyhow::Result<Option<ClaimedJob>> {
        let request = PollRequest {
            wait_secs: Some(0),
            ..PollRequest::new(vec![system.into()])
        };
        let client = RunnerClient::new(&self.url, token.to_owned()).unwrap();
        Ok(client.poll(&request).await?.map(|answer| match answer {
            PollAnswer::Job(job) => *job,
            PollAnswer::ClearCaches { clears } => panic!("asked to clear {clears:?}"),
        }))
    }

    /// Claims the next job and runs it to its end in `vm`.
    pub(super) async fn run(&self, runner: &CreatedCiRunner, vm: &Arc<FakeVm>) -> ClaimedJob {
        let job = self.claim(runner).await.expect("a job is queued");
        let active = Arc::new(AtomicU32::new(1));
        execute_job(&self.client(runner), vm, &active, job.clone()).await;
        assert_eq!(active.load(Ordering::Relaxed), 1);
        job
    }

    /// Queues a job for [`SYSTEM`] and gives its ID.
    pub(super) async fn queue(
        &self,
        kind: &str,
        commit: &str,
        before: Option<&str>,
        name: Option<&str>,
    ) -> i64 {
        self.f
            .state
            .db
            .query_one_raw(statement(
                "INSERT INTO sandbox_jobs
                     (project_id, kind, job_key, commit_id, before_commit, target_system, effect_name, bookmark)
                 VALUES (?1, ?2, (SELECT count(*) + 1 FROM sandbox_jobs) || ':x', ?3, ?4, ?5, ?6,
                         CASE WHEN ?2 IN ('trunk', 'effect') THEN 'main' END)
                 RETURNING id",
                [
                    self.project.as_str().into(),
                    kind.into(),
                    commit.into(),
                    before.into(),
                    SYSTEM.into(),
                    name.into(),
                ],
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get_by_index(0)
            .unwrap()
    }

    pub(super) async fn column<T: TryGetable>(&self, job: i64, column: &str) -> T {
        let sql = format!("SELECT {column} FROM sandbox_jobs WHERE id = ?");
        let row = self.f.state.db.query_one_raw(statement(sql, [job.into()]));
        row.await.unwrap().unwrap().try_get_by_index(0).unwrap()
    }

    pub(super) async fn status(&self, job: i64) -> String {
        self.column(job, "status").await
    }

    /// Pushes a commit whose `flake.nix` is `flake` on `parent` to `main`.
    pub(super) async fn commit(&self, seed: u8, flake: &str, parent: Option<&str>) -> String {
        let mut objects = Objects::new();
        let parent = parent.map(|parent| bytes::Bytes::from(hex::decode(parent).unwrap()));
        let parents: Vec<&bytes::Bytes> = parent.iter().collect();
        let commit = objects.commit_files(seed, &parents, flake, &[("flake.nix", flake)]);
        self.f
            .push(
                objects,
                vec![update("main", parent.as_ref(), Some(&commit))],
            )
            .await;
        // Tests queue the jobs they are about themselves.
        let queued = "DELETE FROM sandbox_jobs WHERE status = 'queued'";
        self.f.state.db.execute_unprepared(queued).await.unwrap();
        hex::encode(commit)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_trunk_build_publishes_what_changed_and_deploys_it() {
    let r = Runners::new("alice/trunk").await;
    let runner = r.enroll(true).await;
    let old = r.commit(1, "old", None).await;
    let new = r.commit(2, "new", Some(&old)).await;
    execute(
        &r.f.state.db,
        "UPDATE projects SET cache_dev_shells = 1 WHERE id = ?",
        [r.project.as_str().into()],
    )
    .await;
    let script = Script {
        manifests: HashMap::from([
            (
                "old".into(),
                manifest(&[("packages", "app", "app-1"), ("packages", "lib", "lib")]),
            ),
            (
                "new".into(),
                manifest(&[
                    ("packages", "app", "app-2"),
                    ("packages", "lib", "lib"),
                    ("devShells", "default", "shell"),
                    ("effects", "deploy", "deploy"),
                    ("effects", "again", "deploy"),
                    ("effects", "between", "other"),
                ]),
            ),
        ]),
        ..Script::default()
    };
    let vm = FakeVm::new(script);

    let first = r.queue("trunk", &old, None, None).await;
    r.run(&runner, &vm).await;
    assert_eq!(r.status(first).await, "passed");
    // Everything is new in the first build.
    assert_eq!(
        vm.calls(),
        [
            "branch main",
            "check lib app-1",
            "stopped",
            "export lib app-1"
        ]
    );

    let second = r.queue("trunk", &new, Some(&old), None).await;
    r.run(&runner, &vm).await;
    let log: String = r.column(second, "log").await;
    assert_eq!(r.status(second).await, "passed", "{log}");
    assert_eq!(
        vm.calls(),
        [
            "branch main",
            "check app-2",
            "stopped",
            "export app-2",
            "build shell",
            "export shell",
            "effect deploy",
            "effect other",
        ]
    );
    let project = r.f.project().await;
    let builds = project.storage.read_builds(project.id, &new).await.unwrap();
    assert!(
        builds
            .iter()
            .any(|build| build.attr == "app" && build.system == SYSTEM)
    );
    let all = project
        .storage
        .read_all_builds(project.id, &new)
        .await
        .unwrap();
    assert!(
        all.iter()
            .any(|build| build.kind == "devShells" && build.attr == "default")
    );
    // The Flake page asks for the shell's closure by this name (`closureAttr` in src/lib/flake.ts).
    let closures = project.storage.read_closure_snapshots(project.id, &new);
    let shell = (SYSTEM.to_owned(), "devShells.default".to_owned());
    assert!(closures.await.unwrap().contains_key(&shell));
    let stats: String = r.column(second, "eval_stats").await;
    assert_contains(&stats, r#""durationMs":1200"#);
    assert!(
        r.column::<Option<String>>(second, "build_graph")
            .await
            .unwrap()
            .contains("startedMs")
    );
    let changes: String = r.column(second, "changes").await;
    assert_contains(&changes, "app");
    // Two effects share a derivation, with another between them. Each has the closure the runner sent.
    for effect in ["deploy", "other"] {
        let derivation = drv(effect);
        let file =
            ci_effects::effect_closure_file(&r.f.state.data_dir, &r.project, &new, &derivation);
        assert_eq!(
            std::fs::read_to_string(file.unwrap()).unwrap(),
            format!("closure of {derivation}")
        );
    }
    let uploads = ProjectFiles::RunnerUploads.dir(&r.f.state.data_dir, &r.project);
    assert_eq!(std::fs::read_dir(uploads).unwrap().count(), 0);
}

/// A project whose pushes evaluate to `flakes`, and its commits, each with one of them.
async fn pushes(
    path: &'static str,
    flakes: &[&[(&str, &str, &str)]],
    failing: &[&str],
) -> (Runners, CreatedCiRunner, Arc<FakeVm>, Vec<String>) {
    let r = Runners::new(path).await;
    let runner = r.enroll(true).await;
    let mut commits: Vec<String> = Vec::new();
    let mut manifests = HashMap::new();
    for (seed, outputs) in (1..).zip(flakes) {
        let flake = format!("flake {seed}");
        let parent = commits.last().map(String::as_str);
        let commit = r.commit(seed, &flake, parent).await;
        commits.push(commit);
        manifests.insert(flake, manifest(outputs));
    }
    let vm = FakeVm::new(Script {
        manifests,
        failing: failing.iter().map(|name| drv(name)).collect(),
        ..Script::default()
    });
    (r, runner, vm, commits)
}

impl Runners {
    /// Runs the build of the push of `commits[at]`. Gives its status and what it built.
    async fn build(
        &self,
        (runner, vm): (&CreatedCiRunner, &Arc<FakeVm>),
        kind: &str,
        commits: &[String],
        at: usize,
    ) -> (String, String) {
        let before = at.checked_sub(1).map(|at| commits[at].as_str());
        let job = self.queue(kind, &commits[at], before, None).await;
        self.run(runner, vm).await;
        let checks = vm
            .calls()
            .into_iter()
            .find(|call| call.starts_with("check"));
        (self.status(job).await, checks.unwrap())
    }

    async fn effects(&self) -> Vec<String> {
        let sql = "SELECT commit_id FROM sandbox_jobs WHERE kind = 'effect' ORDER BY id";
        column(&self.f.state.db, sql, []).await.unwrap()
    }
}

fn ended(status: &str, checks: &str) -> (String, String) {
    (status.to_owned(), checks.to_owned())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_broken_package_keeps_trunk_failing_until_it_builds() {
    const DEPLOY: (&str, &str, &str) = ("effects", "deploy", "deploy");
    const LIB: (&str, &str, &str) = ("packages", "lib", "lib-1");
    let broken = [("packages", "app", "app-2"), LIB, DEPLOY];
    let flakes: [&[_]; 8] = [
        &[("packages", "app", "app-1"), LIB, DEPLOY],
        &broken,
        // Pushes of something else.
        &broken,
        &[
            ("packages", "app", "app-2"),
            ("packages", "lib", "lib-2"),
            DEPLOY,
        ],
        // What failed is gone, but the last change of the other package has no build that passed.
        &[("packages", "lib", "lib-2"), DEPLOY],
        &[("packages", "lib", "lib-2"), DEPLOY],
        &broken,
        &[
            ("packages", "app", "app-1"),
            ("packages", "lib", "lib-2"),
            DEPLOY,
        ],
    ];
    let (r, runner, vm, commits) = pushes("alice/red", &flakes, &["app-2"]).await;
    let mut deployed = Vec::new();
    for (at, (status, checks)) in [
        ("passed", "check app-1 lib-1"),
        ("failed", "check app-2"),
        ("failed", "check app-2"),
        ("failed", "check app-2 lib-2"),
        ("passed", "check lib-2"),
        ("passed", "check "),
        ("failed", "check app-2 lib-1"),
        ("passed", "check app-1 lib-2"),
    ]
    .into_iter()
    .enumerate()
    {
        let built = r.build((&runner, &vm), "trunk", &commits, at).await;
        assert_eq!(sorted(built), ended(status, checks), "push {at}");
        if status == "passed" {
            deployed.push(commits[at].clone());
        }
        // Only a build that passes deploys.
        assert_eq!(r.effects().await, deployed, "push {at}");
        let done = "UPDATE sandbox_jobs SET status = 'passed' WHERE kind = 'effect'";
        r.f.state.db.execute_unprepared(done).await.unwrap();
    }
}

/// With the names of what it built in order.
fn sorted((status, checks): (String, String)) -> (String, String) {
    let mut names: Vec<&str> = checks.strip_prefix("check ").unwrap().split(' ').collect();
    names.sort_unstable();
    (status, format!("check {}", names.join(" ")))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_build_makes_up_for_every_earlier_one_that_has_not_passed() {
    let old = [("packages", "app", "app-1"), ("packages", "lib", "lib-1")];
    let new = [("packages", "app", "app-2"), ("packages", "lib", "lib-1")];
    let flakes: [&[_]; 3] = [&old, &new, &new];
    // How the second push stands when the third is built, and whether that builds the package too.
    for (path, status, ready, again) in [
        ("alice/late", "timed_out", 0, true),
        ("alice/lost", "error", 0, true),
        ("alice/slow", "running", 0, true),
        ("alice/gone", "superseded", 0, true),
        ("alice/good", "passed", 1, false),
        // It passed, and then someone ran it again.
        ("alice/rerun", "failed", 1, false),
    ] {
        let (r, runner, vm, commits) = pushes(path, &flakes, &[]).await;
        r.build((&runner, &vm), "trunk", &commits, 0).await;
        let second = r.queue("trunk", &commits[1], Some(&commits[0]), None).await;
        execute(
            &r.f.state.db,
            "UPDATE sandbox_jobs SET status = ?, effects_ready = ? WHERE id = ?",
            [status.into(), ready.into(), second.into()],
        )
        .await;
        // The push before was evaluated, as its proposal or a visit to its page does.
        let evaluated = r.queue("eval", &commits[1], None, None).await;
        r.run(&runner, &vm).await;
        assert_eq!(r.status(evaluated).await, "passed");
        vm.calls();
        let checks = if again { "check app-2" } else { "check " };
        let built = r.build((&runner, &vm), "trunk", &commits, 2).await;
        assert_eq!(built, ended("passed", checks), "{status} {ready}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deploy_bookmark_makes_up_for_its_own_builds() {
    let old = [("packages", "app", "app-1")];
    let new = [
        ("packages", "app", "app-2"),
        ("effects", "deploy", "deploy"),
    ];
    let (r, runner, vm, commits) = pushes("alice/branches", &[&old, &new, &new], &["app-2"]).await;
    let vm = (&runner, &vm);
    r.build(vm, "trunk", &commits, 0).await;
    for commit in &commits[1..] {
        r.queue("eval", commit, None, None).await;
        r.run(vm.0, vm.1).await;
    }
    vm.1.calls();
    let failed = ended("failed", "check app-2");
    assert_eq!(r.build(vm, "deploy", &commits, 1).await, failed);
    assert_eq!(r.build(vm, "deploy", &commits, 2).await, failed);
    assert_eq!(r.effects().await, [""; 0]);
    // Trunk is there now, and has not built the package since its own last build passed.
    assert_eq!(r.build(vm, "trunk", &commits, 2).await, failed);
    // Another deploy bookmark has no builds yet.
    let bookmark = async |name: &str| {
        let sql = "UPDATE sandbox_jobs SET bookmark = ? WHERE kind = 'deploy' AND bookmark IS NULL";
        execute(&r.f.state.db, sql, [name.into()]).await;
    };
    bookmark("live").await;
    let other = r
        .queue("deploy", &commits[2], Some(&commits[1]), None)
        .await;
    bookmark("other").await;
    r.run(vm.0, vm.1).await;
    assert_eq!(r.status(other).await, "passed");
    assert!(vm.1.calls().contains(&"check ".to_owned()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_package_that_broke_in_a_push_without_a_build_fails_the_next_one() {
    let old = [("packages", "app", "app-1"), ("packages", "lib", "lib-1")];
    let new = [("packages", "app", "app-2"), ("packages", "lib", "lib-1")];
    let (r, runner, vm, commits) = pushes("alice/gap", &[&old, &new, &new], &["app-2"]).await;
    let vm = (&runner, &vm);
    r.build(vm, "trunk", &commits, 0).await;
    // The runner was paused then, but someone looked at the page.
    r.queue("eval", &commits[1], None, None).await;
    r.run(vm.0, vm.1).await;
    vm.1.calls();
    let built = r.build(vm, "trunk", &commits, 2).await;
    assert_eq!(built, ended("failed", "check app-2"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deploy_bookmark_builds_only_what_changed_since_its_last_good_build() {
    let old = [("packages", "app", "app-1"), ("packages", "lib", "lib-1")];
    let new = [("packages", "app", "app-2"), ("packages", "lib", "lib-1")];
    let (r, runner, vm, commits) = pushes("alice/own", &[&old, &new, &new], &["app-2"]).await;
    let vm = (&runner, &vm);
    // Its commits were never on trunk.
    let mut before = None;
    for (commit, status, built) in [
        (&commits[0], "passed", "check app-1 lib-1"),
        (&commits[1], "failed", "check app-2"),
        (&commits[2], "failed", "check app-2"),
    ] {
        let job = r
            .queue("deploy", commit, before.replace(&**commit), None)
            .await;
        let sql = "UPDATE sandbox_jobs SET bookmark = 'live' WHERE id = ?";
        execute(&r.f.state.db, sql, [job.into()]).await;
        r.run(vm.0, vm.1).await;
        let checks =
            vm.1.calls()
                .into_iter()
                .find(|call| call.starts_with("check "));
        assert_eq!(
            sorted((r.status(job).await, checks.unwrap())),
            ended(status, built)
        );
    }
}

impl Runners {
    /// Runs the cache jobs that wait, and gives what they tried to build.
    async fn fill_cache(&self, (runner, vm): (&CreatedCiRunner, &Arc<FakeVm>)) -> Vec<String> {
        let waits = "SELECT id FROM sandbox_jobs WHERE kind = 'cache' AND status = 'queued'";
        let mut built = Vec::new();
        for _ in 0..10 {
            let waiting: Vec<i64> = column(&self.f.state.db, waits, []).await.unwrap();
            if waiting.is_empty() {
                return built;
            }
            assert_eq!(self.run(runner, vm).await.kind, RunnerJobKind::Cache);
            let calls = vm.calls().into_iter();
            built.extend(calls.filter_map(|call| Some(call.strip_prefix("build ")?.to_owned())));
        }
        panic!("cache jobs have no end: {built:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_cache_gets_the_good_packages_of_a_trunk_that_fails() {
    const APP: (&str, &str, &str) = ("packages", "app", "app-2");
    let lib = |name| ("packages", "lib", name);
    let flakes: [&[_]; 5] = [
        &[("packages", "app", "app-1"), lib("lib-1")],
        &[APP, lib("lib-1")],
        &[APP, lib("lib-2")],
        &[APP, lib("lib-2")],
        &[lib("lib-2")],
    ];
    let (r, runner, _, commits) = pushes("alice/good", &flakes, &[]).await;
    let manifests = (1..).zip(flakes);
    let vm = FakeVm::new(Script {
        manifests: manifests
            .map(|(seed, outputs)| (format!("flake {seed}"), manifest(outputs)))
            .collect(),
        broken: vec![drv("app-2")],
        failing: vec![drv("app-2")],
        ..Script::default()
    });
    let vm = (&runner, &vm);
    let mut tries = 0;
    for at in 0..4 {
        r.build(vm, "trunk", &commits, at).await;
        let built = r.fill_cache(vm).await;
        tries += built.iter().filter(|name| *name == "app-2").count();
        assert_eq!(
            built.contains(&"lib-2".to_owned()),
            at == 2,
            "push {at}: {built:?}"
        );
        // Later pushes don't start over with what is broken.
        assert_eq!(tries, if at == 0 { 0 } else { 3 }, "push {at}");
    }
    assert!(r.is_cached("lib-2").await && !r.is_cached("app-2").await);

    // A release takes only packages of a commit that passed.
    let project = r.f.project().await;
    let builds = async |commit: &str| {
        let builds = project.storage.read_builds(project.id, commit).await;
        let builds = builds.unwrap().into_iter().map(|build| build.attr);
        builds.collect::<Vec<_>>()
    };
    assert_eq!(builds(&commits[2]).await, [""; 0]);
    // But its page knows the closure.
    let closures = project
        .storage
        .read_closure_snapshots(project.id, &commits[2]);
    assert_eq!(closures.await.unwrap().len(), 1);
    let built = r.build(vm, "trunk", &commits, 4).await;
    assert_eq!(built, ended("passed", "check lib-2"));
    assert_eq!(builds(&commits[4]).await, ["lib"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_package_that_takes_too_long_for_a_build_gets_a_job_of_its_own() {
    let old = [("packages", "app", "app-1")];
    let new = [("packages", "app", "app-2")];
    let (r, runner, fast, commits) = pushes("alice/slow", &[&old, &new], &[]).await;
    r.build((&runner, &fast), "trunk", &commits, 0).await;
    for (status, built) in [
        // The machine may be at fault.
        (RunnerJobStatus::Error, &[][..]),
        (RunnerJobStatus::TimedOut, &["app-2"][..]),
    ] {
        let slow = FakeVm::new(Script {
            manifests: HashMap::from([("flake 2".into(), manifest(&new))]),
            check: Some(status),
            ..Script::default()
        });
        r.build((&runner, &slow), "trunk", &commits, 1).await;
        assert_eq!(r.fill_cache((&runner, &slow)).await, built, "{status:?}");
    }
    assert!(r.is_cached("app-2").await);
}

impl Runners {
    pub(super) async fn is_cached(&self, name: &str) -> bool {
        let project = self.f.project().await;
        let hash = path_hash(name);
        let read = project.storage.read_narinfo(project.id, &hash).await;
        read.unwrap().is_some()
    }

    /// Removes the package `name` from the cache as the cleanup of an older server did, which kept no
    /// record of what trunk needs.
    async fn lose(&self, name: &str) {
        let hash = path_hash(name);
        self.f
            .state
            .db
            .execute_unprepared(&format!(
                "DELETE FROM shelter_nars WHERE path_hash = '{hash}';
                 DELETE FROM shelter_nar_derivers WHERE path_hash = '{hash}';
                 DELETE FROM shelter_exports"
            ))
            .await
            .unwrap();
        assert!(!self.is_cached(name).await);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_trunk_build_adds_unchanged_packages_that_the_cache_lost() {
    let r = Runners::new("alice/lost").await;
    let runner = r.enroll(true).await;
    let flake = |app| {
        manifest(&[
            ("packages", "app", app),
            ("packages", "lib", "lib"),
            ("packages", "tool", "tool"),
            ("effects", "deploy", "deploy"),
        ])
    };
    let vm = FakeVm::new(Script {
        manifests: HashMap::from([
            ("one".into(), flake("app-1")),
            ("two".into(), flake("app-2")),
        ]),
        ..Script::default()
    });
    let old = r.commit(1, "one", None).await;
    let new = r.commit(2, "two", Some(&old)).await;
    r.queue("trunk", &old, None, None).await;
    r.run(&runner, &vm).await;
    assert!(r.is_cached("lib").await);
    vm.calls();

    // A push that changes another package. Its deployment doesn't wait for the repair.
    r.lose("lib").await;
    let build = r.queue("trunk", &new, Some(&old), None).await;
    r.run(&runner, &vm).await;
    let log: String = r.column(build, "log").await;
    assert_eq!(
        vm.calls()[1..],
        ["check app-2", "stopped", "export app-2", "effect deploy"],
        "{log}"
    );
    let effects = async || {
        let sql = "SELECT count(*) FROM sandbox_jobs WHERE kind = 'effect'";
        let row = r.f.state.db.query_one_raw(statement(sql, [])).await;
        let count: i64 = row.unwrap().unwrap().try_get_by_index(0).unwrap();
        count
    };
    assert!(effects().await > 0);
    // Effects run first.
    let drop_effects = async || {
        let sql = "UPDATE sandbox_jobs SET status = 'passed' WHERE kind = 'effect'";
        r.f.state.db.execute_unprepared(sql).await.unwrap();
    };
    drop_effects().await;
    let repair = async || {
        let job = r.run(&runner, &vm).await;
        assert_eq!(job.kind, RunnerJobKind::Cache);
        let id = job.job_id.parse().unwrap();
        let log: String = r.column(id, "log").await;
        assert_eq!(r.status(id).await, "passed", "{log}");
        // Only what was lost.
        assert_eq!(vm.calls()[1..], ["build lib", "export lib"], "{log}");
        assert!(r.is_cached("lib").await, "{log}");
        assert!(r.claim(&runner).await.is_none(), "{log}");
    };
    repair().await;
    // It belongs to this commit's build now, so that a release can have it.
    let project = r.f.project().await;
    let builds = project.storage.read_builds(project.id, &new).await.unwrap();
    let built: Vec<_> = builds.iter().map(|build| build.attr.as_str()).collect();
    // So does what the cache still has, since the records of that were lost too.
    assert_eq!(built, ["app", "lib", "tool"]);

    // A project without pushes: a maintainer starts the build of trunk again.
    r.lose("lib").await;
    let deployed = effects().await;
    assert!(deployed > 0);
    // As the push of the commit would have named the job.
    let key = format!("UPDATE sandbox_jobs SET job_key = '2:{SYSTEM}' WHERE id = {build}");
    r.f.state.db.execute_unprepared(&key).await.unwrap();
    let (web, _, context) = super::auth::signed_in_leah(&r.f.store).await;
    let rerun = async |commit: &str| {
        let viewer = super::guard(&context, &web).await;
        let path = r.f.path.to_owned();
        ci_evaluations::run_trunk_checks(&web, viewer, path, commit.to_owned()).await
    };
    let offered = async |commit: &str| {
        let viewer = super::guard(&context, &web).await;
        let path = r.f.path.to_owned();
        let page = ci_evaluations::flake_evaluation(&web, viewer, path, commit.to_owned());
        page.await.unwrap().unwrap().can_run_checks
    };
    assert_eq!((offered(&old).await, offered(&new).await), (false, true));
    assert_eq!(rerun(&old).await.unwrap_err().code, "stale_state");
    rerun(&new).await.unwrap();
    assert_eq!(rerun(&new).await.unwrap_err().code, "ci_busy");
    assert!(!offered(&new).await);
    vm.calls();
    r.run(&runner, &vm).await;
    assert_eq!(r.status(build).await, "passed");
    assert_eq!(effects().await, deployed, "it deployed again");
    vm.calls();
    repair().await;
    // Nothing is missing any more.
    r.queue("trunk", &new, Some(&new), None).await;
    r.run(&runner, &vm).await;
    drop_effects().await;
    assert!(r.claim(&runner).await.is_none());
    let calls = vm.calls();
    assert!(
        !calls.iter().any(|call| call.starts_with("export")),
        "{calls:?}"
    );
}

/// A push queues a job for each system, and nothing takes that of the other one.
#[tokio::test(flavor = "multi_thread")]
async fn trunk_checks_start_again_although_another_system_waits_for_its_runner() {
    let r = Runners::new("alice/waiting").await;
    let runner = r.enroll(true).await;
    let commit = r.commit(1, "flake", None).await;
    let db = &r.f.state.db;
    let failed = r.queue("trunk", &commit, None, None).await;
    let other = r.queue("trunk", &commit, None, None).await;
    db.execute_unprepared(&format!(
        "UPDATE sandbox_jobs SET job_key = '1:{SYSTEM}', status = 'failed', attempt = 2,
             manifest = '{}' WHERE id = {failed};
         UPDATE sandbox_jobs SET job_key = '1', target_system = 'x86_64-linux' WHERE id = {other}",
        stored_manifest(&manifest(&[]))
    ))
    .await
    .unwrap();
    let (web, _, context) = super::auth::signed_in_leah(&r.f.store).await;
    let offered = async || {
        let viewer = super::guard(&context, &web).await;
        let page = ci_evaluations::flake_evaluation(&web, viewer, r.f.path.into(), commit.clone());
        page.await.unwrap().unwrap().can_run_checks
    };
    let start = async || {
        let viewer = super::guard(&context, &web).await;
        ci_evaluations::run_trunk_checks(&web, viewer, r.f.path.into(), commit.clone()).await
    };
    assert!(offered().await);
    start().await.unwrap();
    assert_eq!(r.status(failed).await, "queued");
    assert_eq!(r.status(other).await, "queued");
    assert!(!offered().await);
    assert_eq!(start().await.unwrap_err().code, "ci_busy");
    // It has all its tries again.
    for expected in ["queued", "error"] {
        r.start(&runner).await;
        reap_expired_leases(&r.f.state, now_millis() + 120_000)
            .await
            .unwrap();
        assert_eq!(r.status(failed).await, expected);
    }
    let log: String = r.column(failed, "log").await;
    assert_contains(&log, "ran 2 times");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_package_that_the_cache_cannot_get_is_tried_a_few_times() {
    let r = Runners::new("alice/stubborn").await;
    let runner = r.enroll(true).await;
    let commit = r.commit(1, "flake", None).await;
    let vm = FakeVm::new(Script {
        manifests: HashMap::from([("flake".into(), manifest(&[("packages", "lib", "lib")]))]),
        broken: vec![drv("lib")],
        ..Script::default()
    });
    // The commit was evaluated before, so that nothing changed for the build.
    execute(
        &r.f.state.db,
        "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, status, manifest)
         VALUES (?, 'eval', 'e', ?, 'passed', ?)",
        [
            r.project.as_str().into(),
            commit.as_str().into(),
            stored_manifest(&manifest(&[("packages", "lib", "lib")])).into(),
        ],
    )
    .await;
    let project = r.f.project().await;
    for _ in 0..2 {
        r.queue("trunk", &commit, Some(&commit), None).await;
        r.run(&runner, &vm).await;
        for _ in 0..3 {
            vm.calls();
            assert_eq!(r.run(&runner, &vm).await.kind, RunnerJobKind::Cache);
            assert!(vm.calls().contains(&"build lib".to_owned()));
        }
        assert!(r.claim(&runner).await.is_none());
        // A push doesn't start over, but a maintainer does.
        r.queue("trunk", &commit, Some(&commit), None).await;
        r.run(&runner, &vm).await;
        assert!(r.claim(&runner).await.is_none());
        project.storage.retry_exports(project.id).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn additions_to_the_cache_give_way_and_only_count_what_they_tried() {
    let r = Runners::new("alice/yields").await;
    let runner = r.enroll(true).await;
    let commit = r.commit(1, "flake", None).await;
    let flake = manifest(&[
        ("packages", "a", "a"),
        ("packages", "b", "b"),
        ("packages", "c", "c"),
    ]);
    let vm = FakeVm::new(Script {
        manifests: HashMap::from([("flake".into(), flake)]),
        broken: vec![drv("a"), drv("b"), drv("c")],
        ..Script::default()
    });
    let cache = r.queue("cache", &commit, None, None).await;
    // A check waits, and the runner has one place.
    r.queue("trunk", &commit, None, None).await;
    let sql = format!("UPDATE sandbox_jobs SET status = 'running' WHERE id <> {cache}");
    r.f.state.db.execute_unprepared(&sql).await.unwrap();
    let job = r.claim(&runner).await.unwrap();
    let sql = format!("UPDATE sandbox_jobs SET status = 'queued' WHERE id <> {cache}");
    r.f.state.db.execute_unprepared(&sql).await.unwrap();
    let busy = "UPDATE ci_runners SET active_jobs = 1";
    r.f.state.db.execute_unprepared(busy).await.unwrap();
    let active = Arc::new(AtomicU32::new(1));
    execute_job(&r.client(&runner), &vm, &active, job).await;
    let builds = vm
        .calls()
        .iter()
        .filter(|call| call.starts_with("build"))
        .count();
    assert_eq!(builds, 1);
    let sql = "SELECT count(*), sum(tries) FROM shelter_exports";
    let row = r.f.state.db.query_one_raw(statement(sql, [])).await;
    let row = row.unwrap().unwrap();
    assert_eq!(row.try_get_by_index::<i64>(0).unwrap(), 1);
    assert_eq!(row.try_get_by_index::<i64>(1).unwrap(), 1);
}

/// Two systems, and two runners for one of them.
#[tokio::test(flavor = "multi_thread")]
async fn cache_jobs_follow_the_effects_of_all_systems_and_are_of_the_newest_commit() {
    let r = Runners::new("alice/order").await;
    let runner = r.enroll(true).await;
    let db = &r.f.state.db;
    let user = r.f.alice.user.id.as_str();
    let x86 = ["x86_64-linux".to_owned()];
    let intel = ci_runners::create_runner(db, Some(&r.project), "intel", &x86, &[], 1, user)
        .await
        .unwrap();
    let old = r.commit(1, "old", None).await;
    let new = r.commit(2, "new", Some(&old)).await;
    let flake = manifest(&[
        ("packages", "a", "a"),
        ("packages", "b", "b"),
        ("effects", "deploy", "deploy"),
    ]);
    let vm = FakeVm::new(Script {
        manifests: HashMap::from([("old".into(), flake.clone()), ("new".into(), flake)]),
        ..Script::default()
    });
    let active = || Arc::new(AtomicU32::new(1));
    let queued = async || {
        let sql = "SELECT group_concat(commit_id) FROM sandbox_jobs
                   WHERE kind = 'cache' AND status = 'queued'";
        let row = db.query_one_raw(statement(sql, [])).await;
        let commits: Option<String> = row.unwrap().unwrap().try_get_by_index(0).unwrap();
        commits
    };
    // A push builds for both. Its packages are lost before the second system is done.
    let push = async |commit: &str, seq: i64| {
        let arm = r.queue("trunk", commit, None, None).await;
        let other = r.queue("trunk", commit, None, None).await;
        db.execute_unprepared(&format!(
            "UPDATE sandbox_jobs SET job_key = '{seq}:{SYSTEM}' WHERE id = {arm};
             UPDATE sandbox_jobs SET job_key = '{seq}', target_system = 'x86_64-linux'
             WHERE id = {other}"
        ))
        .await
        .unwrap();
        r.run(&runner, &vm).await;
        assert_eq!(r.status(arm).await, "passed");
        db.execute_unprepared("DELETE FROM shelter_exports; DELETE FROM shelter_nars")
            .await
            .unwrap();
        let before = queued().await;
        assert_ne!(before.as_deref(), Some(commit), "before the effects");
        let job = r.claim_for(&intel, "x86_64-linux").await.unwrap();
        execute_job(&r.client(&intel), &vm, &active(), job).await;
        assert_eq!(r.status(other).await, "passed");
    };
    push(&old, 1).await;
    assert_eq!(queued().await.as_deref(), Some(&*old));
    let effect = r.claim(&runner).await.unwrap();
    assert_eq!(effect.kind, RunnerJobKind::Effect);
    let end = "UPDATE sandbox_jobs SET status = 'passed' WHERE kind = 'effect'";
    db.execute_unprepared(end).await.unwrap();

    // The job of the old commit runs while the new one passes on another runner. Then it ends with
    // something left, as an effect waits.
    let running = r.claim(&runner).await.unwrap();
    assert_eq!(running.kind, RunnerJobKind::Cache);
    push(&new, 2).await;
    assert_eq!(queued().await.as_deref(), Some(&*new));
    let waits = "UPDATE ci_runners SET active_jobs = 1;
                 UPDATE sandbox_jobs SET status = 'superseded' WHERE kind = 'trunk' AND status = 'queued'";
    db.execute_unprepared(waits).await.unwrap();
    vm.calls();
    execute_job(&r.client(&runner), &vm, &active(), running).await;
    let calls = vm.calls();
    let built = calls.iter().filter(|call| call.starts_with("build"));
    assert_eq!(built.count(), 1, "an effect waits: {calls:?}");
    assert_eq!(queued().await.as_deref(), Some(&*new));
}

/// What breaks the VM may be any of the packages before.
#[tokio::test(flavor = "multi_thread")]
async fn a_failure_counts_only_in_a_new_vm_and_the_page_says_why() {
    let r = Runners::new("alice/broken").await;
    let runner = r.enroll(true).await;
    let commit = r.commit(1, "flake", None).await;
    let names = ["a", "b", "c", "d"];
    let packages: Vec<_> = names
        .iter()
        .map(|name| ("packages", *name, *name))
        .collect();
    let vm = FakeVm::new(Script {
        manifests: HashMap::from([("flake".into(), manifest(&packages))]),
        broken: names[1..].iter().map(|name| drv(name)).collect(),
        ..Script::default()
    });
    r.queue("trunk", &commit, None, None).await;
    r.run(&runner, &vm).await;
    let db = &r.f.state.db;
    db.execute_unprepared("DELETE FROM shelter_exports; DELETE FROM shelter_nars")
        .await
        .unwrap();
    r.queue("cache", &commit, None, None).await;
    let tries = async || {
        let sql = "SELECT coalesce(sum(tries), 0) FROM shelter_exports";
        let row = db.query_one_raw(statement(sql, [])).await;
        let tries: i64 = row.unwrap().unwrap().try_get_by_index(0).unwrap();
        tries
    };
    // They are tried in the order of their derivations. "b" is the first to fail in a VM that others
    // used, so the next job starts with it.
    for (built, expected) in [(&["d", "a", "b"][..], 1), (&["b", "c"], 2)] {
        vm.calls();
        assert_eq!(r.run(&runner, &vm).await.kind, RunnerJobKind::Cache);
        let calls = vm.calls();
        let builds = calls.iter().filter_map(|call| call.strip_prefix("build "));
        assert_eq!(builds.collect::<Vec<_>>(), built);
        assert_eq!(tries().await, expected);
    }
    let user = &r.f.alice.user.id;
    let page = ci_evaluations::flake_evaluation_inner(&r.f.state, user, r.f.path, &commit);
    let outputs = page.await.unwrap().unwrap().outputs;
    let failed: Vec<_> = outputs
        .iter()
        .filter_map(|output| output.cache_error.as_deref())
        .collect();
    assert_eq!(failed.len(), 2);
    assert!(
        failed
            .iter()
            .all(|error| error.contains("It does not build: ")),
        "{failed:?}"
    );
    // It ends, however many fail.
    let left = "SELECT 1 FROM sandbox_jobs WHERE kind = 'cache' AND status = 'queued'";
    let mut jobs = 0;
    while db
        .query_one_raw(statement(left, []))
        .await
        .unwrap()
        .is_some()
    {
        jobs += 1;
        assert!(jobs < 20);
        r.run(&runner, &vm).await;
    }
    assert_eq!(tries().await, 9);
    assert!(r.is_cached("a").await);
}

#[tokio::test(flavor = "multi_thread")]
async fn clearing_the_build_cache_ends_the_additions_to_the_binary_cache() {
    let r = Runners::new("alice/cleared").await;
    let runner = r.enroll(true).await;
    let commit = r.commit(1, "flake", None).await;
    let db = &r.f.state.db;
    let packages = [
        ("packages", "a", "a"),
        ("packages", "b", "b"),
        ("packages", "c", "c"),
    ];
    let vm = FakeVm::new(Script {
        manifests: HashMap::from([("flake".into(), manifest(&packages))]),
        ..Script::default()
    });
    let empty_cache = "DELETE FROM shelter_exports; DELETE FROM shelter_nars";
    let trunk = async || {
        r.queue("trunk", &commit, None, None).await;
        r.run(&runner, &vm).await;
        db.execute_unprepared(empty_cache).await.unwrap();
        vm.calls();
    };
    trunk().await;
    let clear = async || {
        let path = r.f.project_path();
        clear_build_cache(&r.f.store.storage, db, &r.f.state.data_dir, &path).await
    };
    let cache_jobs = async || {
        let sql = "SELECT count(*) FROM sandbox_jobs WHERE kind = 'cache' AND status = 'queued'";
        let row = db.query_one_raw(statement(sql, [])).await;
        let count: i64 = row.unwrap().unwrap().try_get_by_index(0).unwrap();
        count
    };

    // One runs, but hasn't started its first package.
    r.queue("cache", &commit, None, None).await;
    let job = r.claim(&runner).await.unwrap();
    assert_eq!(job.kind, RunnerJobKind::Cache);
    let refusal = clear().await.unwrap_err().to_string();
    assert_contains(&refusal, "1 running job(s) that add packages");
    let active = Arc::new(AtomicU32::new(1));
    execute_job(&r.client(&runner), &vm, &active, job).await;
    let calls = vm.calls();
    let built = calls.iter().filter(|call| call.starts_with("build"));
    assert_eq!(built.count(), 0, "{calls:?}");
    assert_eq!(cache_jobs().await, 0);
    clear().await.unwrap();
    // The runner has deleted its old files.
    let deleted = "DELETE FROM ci_cache_clears";
    db.execute_unprepared(deleted).await.unwrap();

    // The next build of trunk goes on with it, and one that only waits holds nothing up.
    r.queue("trunk", &commit, Some(&commit), None).await;
    r.run(&runner, &vm).await;
    assert_eq!(cache_jobs().await, 1);
    clear().await.unwrap();
    assert_eq!(cache_jobs().await, 0);
    db.execute_unprepared(deleted).await.unwrap();
    assert!(r.claim(&runner).await.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dev_shell_that_does_not_build_fails_no_trunk_but_an_effect_does() {
    let r = Runners::new("alice/shell").await;
    let runner = r.enroll(true).await;
    let commit = r.commit(1, "flake", None).await;
    r.f.state
        .db
        .execute_unprepared("UPDATE projects SET cache_dev_shells = 1")
        .await
        .unwrap();
    let script = |broken: &str| Script {
        manifests: HashMap::from([(
            "flake".into(),
            manifest(&[
                ("devShells", "default", "shell"),
                ("effects", "deploy", "deploy"),
            ]),
        )]),
        broken: vec![drv(broken)],
        ..Script::default()
    };
    let job = r.queue("trunk", &commit, None, None).await;
    r.run(&runner, &FakeVm::new(script("shell"))).await;
    assert_eq!(r.status(job).await, "passed");
    let log: String = r.column(job, "log").await;
    assert_contains(&log, "dev shell is not cached");

    let job = r.queue("trunk", &commit, None, None).await;
    r.run(&runner, &FakeVm::new(script("deploy"))).await;
    assert_eq!(r.status(job).await, "failed");
    let effects = "SELECT count(*) FROM sandbox_jobs WHERE kind = 'effect' AND trunk_seq > 1";
    let queued =
        r.f.state
            .db
            .query_one_raw(statement(effects, []))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(queued.try_get_by_index::<i64>(0).unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn evaluations_and_rebuilds_are_stored_like_those_of_the_server() {
    let r = Runners::new("alice/repro").await;
    // Neither takes secrets, so any runner may have these jobs.
    let runner = r.enroll(false).await;
    let commit = r.commit(1, "flake", None).await;
    let mut outputs = manifest(&[
        ("packages", "app", "app"),
        ("packages", "default", "app"),
        ("packages", "lib", "lib"),
    ]);
    let vm = FakeVm::new(Script {
        manifests: HashMap::from([("flake".into(), outputs.clone())]),
        unstable: vec![drv("app")],
        ..Script::default()
    });
    let eval = r.queue("eval", &commit, None, None).await;
    r.run(&runner, &vm).await;
    assert_eq!(r.status(eval).await, "passed");
    vm.calls();

    let rebuilds = async || {
        let job = r
            .queue("reproducibility", &commit, None, Some("packages"))
            .await;
        r.run(&runner, &vm).await;
        let log: String = r.column(job, "log").await;
        assert_eq!(r.status(job).await, "failed", "{log}");
        assert_contains(&log, "Rebuilt packages.app, default: different");
        vm.calls()
    };
    assert_eq!(
        rebuilds().await,
        ["branch main", "rebuild app", "rebuild lib"]
    );
    // What waited longest goes first, as a run may end before the last.
    r.f.state
        .db
        .execute_unprepared("DELETE FROM shelter_reproducibility_results WHERE output_name = 'lib'")
        .await
        .unwrap();
    assert_eq!(
        rebuilds().await,
        ["branch main", "rebuild lib", "rebuild app"]
    );
    let alice = &r.f.alice.user.id;
    let view = ci_repro::get_reproducibility_inner(&r.f.state, alice, &r.project, "alice/repro");
    let results = view.await.unwrap().results;
    let found: Vec<_> = results
        .iter()
        .map(|result| {
            (
                &*result.output_name,
                &*result.status,
                result.diff_files.len(),
            )
        })
        .collect();
    assert_eq!(
        found,
        [
            ("app", "differs", 1),
            ("default", "differs", 1),
            ("lib", "reproducible", 0)
        ]
    );
    assert!(results[0].outputs[0].rebuilt_nar_url.is_some());

    // An output that fails to evaluate fails the evaluation, on whichever runner.
    outputs["outputs"][0]["error"] = json!("no such attribute");
    outputs["outputs"][0]["derivation"] = Value::Null;
    let vm = FakeVm::new(Script {
        manifests: HashMap::from([("flake".into(), outputs)]),
        ..Script::default()
    });
    let eval = r.queue("eval", &commit, None, None).await;
    r.run(&runner, &vm).await;
    assert_eq!(r.status(eval).await, "failed");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_proposal_check_keeps_its_report_graph_and_closures() {
    let r = Runners::new("alice/props").await;
    let runner = r.enroll(false).await;
    let base = r.commit(1, "old", None).await;
    let vm = FakeVm::new(Script {
        manifests: HashMap::from([
            (
                "old".into(),
                manifest(&[("packages", "app", "app-1"), ("packages", "lib", "lib")]),
            ),
            (
                "new".into(),
                manifest(&[("packages", "app", "app-2"), ("packages", "lib", "lib")]),
            ),
        ]),
        ..Script::default()
    });
    r.queue("trunk", &base, None, None).await;
    r.run(&runner, &vm).await;
    vm.calls();

    let mut objects = Objects::new();
    let parent = bytes::Bytes::from(hex::decode(&base).unwrap());
    let tip = objects.commit_files(2, &[&parent], "new", &[("flake.nix", "new")]);
    r.f.push_new(objects, &[("feature", &tip)]).await;
    let tip = hex::encode(tip);
    let input =
        json!({ "title": "t", "body": "", "cuts": [], "source": { "bookmark": "feature" } });
    r.f.propose(&r.f.alice, input).await;
    r.f.state
        .db
        .execute_unprepared("DELETE FROM sandbox_jobs WHERE kind <> 'trunk'")
        .await
        .unwrap();
    let proposal: String =
        r.f.state
            .db
            .query_one_raw(statement("SELECT id FROM proposals", []))
            .await
            .unwrap()
            .unwrap()
            .try_get_by_index(0)
            .unwrap();
    let job = r.queue("proposal", &tip, Some(&base), None).await;
    execute(
        &r.f.state.db,
        "UPDATE sandbox_jobs SET proposal_id = ? WHERE id = ?",
        [proposal.as_str().into(), job.into()],
    )
    .await;
    let claimed = r.run(&runner, &vm).await;
    assert_eq!(claimed.kind, RunnerJobKind::ProposalCheck);
    // Only what differs from trunk, with a time limit of its own. Nothing is published.
    assert_eq!(
        vm.calls(),
        ["branch main", "check limited app-2", "stopped"]
    );
    let row =
        r.f.state
            .db
            .query_one_raw(statement(
                "SELECT status, report, build_graph FROM sandbox_jobs WHERE id = ?",
                [job.into()],
            ))
            .await
            .unwrap()
            .unwrap();
    let column = |index| {
        row.try_get_by_index::<Option<String>>(index)
            .unwrap()
            .unwrap()
    };
    assert_eq!(column(0), "passed");
    assert!(column(1).contains("unit"));
    assert!(column(2).contains("startedMs"));
    let project = r.f.project().await;
    let closures = project
        .storage
        .read_closure_snapshots(project.id, &tip)
        .await
        .unwrap();
    assert_eq!(closures.len(), 1, "{closures:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_scratch_run_fails_with_its_checks_and_a_deploy_build_publishes_nothing() {
    let r = Runners::new("alice/kinds").await;
    let runner = r.enroll(true).await;
    let commit = r.commit(1, "flake", None).await;
    let outputs = manifest(&[("packages", "app", "app"), ("effects", "deploy", "deploy")]);
    let script = |check| Script {
        manifests: HashMap::from([("flake".into(), outputs.clone())]),
        check: Some(check),
        ..Script::default()
    };
    let job = r.queue("scratch", &commit, None, None).await;
    let vm = FakeVm::new(script(RunnerJobStatus::Failed));
    r.run(&runner, &vm).await;
    assert_eq!(r.status(job).await, "failed");
    assert_eq!(vm.calls(), ["branch main", "check ", "stopped"]);
    assert!(
        r.column::<Option<String>>(job, "build_graph")
            .await
            .is_some()
    );

    let job = r.queue("deploy", &commit, None, None).await;
    let db = &r.f.state.db;
    let bookmark = "UPDATE sandbox_jobs SET bookmark = 'staging' WHERE kind = 'deploy'";
    db.execute_unprepared(bookmark).await.unwrap();
    let vm = FakeVm::new(script(RunnerJobStatus::Passed));
    r.run(&runner, &vm).await;
    assert_eq!(r.status(job).await, "passed");
    assert_eq!(
        vm.calls(),
        ["branch staging", "check app", "stopped", "effect deploy"]
    );
    let project = r.f.project().await;
    assert!(
        project
            .storage
            .read_all_builds(project.id, &commit)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn who_follows_a_queued_run_sees_it_start() {
    use futures::StreamExt as _;

    let r = Runners::new("alice/live").await;
    let runner = r.enroll(true).await;
    let commit = r.commit(1, "new", None).await;
    let job = r.queue("scratch", &commit, None, None).await;
    let (state, user) = (&r.f.state, &r.f.alice.user.id);
    let followed = ci::Followed::Scratch(job);
    let events = ci::follow_run(state, user, &r.project, followed, &commit)
        .await
        .unwrap();
    let mut events = std::pin::pin!(events);
    let first = events.next().await.unwrap().snapshot.unwrap();
    assert_eq!(first.status, ci::CheckStatus::Queued);
    let _lease = r.claim(&runner).await.unwrap();
    let started = events
        .next()
        .await
        .unwrap()
        .snapshot
        .expect("it says that the run started");
    assert_eq!(started.status, ci::CheckStatus::Running);
    assert_eq!(started.target_system.as_deref(), Some(SYSTEM));
    assert_eq!(started.runner_name.as_deref(), Some("arm"));
}

/// How the checks of the head of `#1` stand for its page, for the merge gate, and for the merge of
/// lockfile updates, which waits while it is `None`.
async fn checks_of(
    r: &Runners,
    (state, context): (&AppState, &treat::RequestContext),
    commit: &str,
) -> (String, String, Option<bool>) {
    let viewer = super::guard(context, state).await;
    let path = r.f.path.to_owned();
    let check = ci::proposal_check(state, viewer, path, 1, commit.to_owned());
    let shown = check.await.unwrap().run.unwrap();
    let (_, detail) = r.f.get(&r.f.alice, "proposals/1").await;
    let gate = &detail["groups"][0]["gates"]["checks"]["status"];
    let body = json!({ "head_commit_id": commit, "groups": 1, "strategy": "rebase" });
    let dry = [("dry_run", "true")];
    let merge =
        r.f.rest(&r.f.alice, "POST", "proposals/1/merge", &dry, Some(body));
    let (status, preview) = merge.await;
    let open = *gate == "passed" || *gate == "not_configured";
    let expected = if open { 200 } else { 409 };
    assert_eq!(status, expected, "{preview}");
    let shown = format!("{:?}", shown.status).to_lowercase() + " " + shown.log.trim();
    let lock = finished_checks_passed(state, &r.project, commit).await;
    (shown, gate.as_str().unwrap().to_owned(), lock)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_proposal_passes_once_the_checks_of_every_system_have() {
    let r = Runners::new("alice/both").await;
    r.f.configure(|row| {
        row.trunk_merge_checks_pass = Set(true);
        row.trunk_merge_approvals_required = Set(0);
    })
    .await;
    let db = &r.f.state.db;
    let arm = r.enroll(true).await;
    let systems = ["x86_64-linux".to_owned()];
    let user = r.f.alice.user.id.as_str();
    let intel = ci_runners::create_runner(db, Some(&r.project), "intel", &systems, &[], 1, user)
        .await
        .unwrap();
    let base = r.commit(1, "old", None).await;
    let mut objects = Objects::new();
    let parent = bytes::Bytes::from(hex::decode(&base).unwrap());
    let tip = objects.commit_files(2, &[&parent], "new", &[("flake.nix", "new")]);
    r.f.push_new(objects, &[("feature", &tip)]).await;
    let tip = hex::encode(tip);
    let input =
        json!({ "title": "t", "body": "", "cuts": [], "source": { "bookmark": "feature" } });
    r.f.propose(&r.f.alice, input).await;
    let drop_evaluations = "DELETE FROM sandbox_jobs WHERE kind = 'eval'";
    db.execute_unprepared(drop_evaluations).await.unwrap();

    let vm = |check| {
        FakeVm::new(Script {
            manifests: HashMap::from([
                ("old".into(), manifest(&[])),
                ("new".into(), manifest(&[])),
            ]),
            check: Some(check),
            ..Script::default()
        })
    };
    let run = async |runner: &CreatedCiRunner, check| {
        let system = runner.runner.systems[0].as_str();
        let job = r
            .claim_for(runner, system)
            .await
            .expect("a check is queued");
        assert_eq!(job.target_system, system);
        let active = Arc::new(AtomicU32::new(1));
        execute_job(&r.client(runner), &vm(check), &active, job).await;
    };
    // Someone with a browser session on the same database.
    let (web, _, context) = super::auth::signed_in_leah(&r.f.store).await;
    let state = async || checks_of(&r, (&web, &context), &tip).await;
    let pending = |shown: &str| (shown.to_owned(), "pending".to_owned(), None);
    assert_eq!(state().await, pending("queued "));
    run(&arm, RunnerJobStatus::Passed).await;
    // One system says nothing about the other.
    assert_eq!(state().await, pending("queued "));
    run(&intel, RunnerJobStatus::Failed).await;
    let failed = || {
        (
            "failed checked".to_owned(),
            "failed".to_owned(),
            Some(false),
        )
    };
    assert_eq!(state().await, failed());

    // Checking again checks every system again, once.
    let again = async || {
        let viewer = super::guard(&context, &web).await;
        let (_, detail) = r.f.get(&r.f.alice, "proposals/1").await;
        let form = ci::RunProposalCheckForm {
            path: r.f.path.to_owned(),
            number: 1,
            commit: tip.clone(),
            group: detail["groups"][0]["id"].as_str().unwrap().to_owned(),
            private_inputs: String::new(),
        };
        let form = super::valid(form, &web, &context).await;
        ci::run_proposal_check(&web, viewer, form).await
    };
    again().await.unwrap();
    assert!(again().await.is_err(), "they are queued already");
    assert_eq!(state().await, pending("queued "));
    run(&intel, RunnerJobStatus::Passed).await;
    assert_eq!(state().await, pending("queued "));
    run(&arm, RunnerJobStatus::Failed).await;
    assert_eq!(state().await, failed());

    let enable = async |runner: &CreatedCiRunner, enabled| {
        ci_runners::set_runner_enabled(db, &runner.runner.id, Some(&r.project), enabled)
            .await
            .unwrap();
    };
    let remove = async |runner: &CreatedCiRunner| {
        ci_runners::delete_runner(db, &runner.runner.id, Some(&r.project))
            .await
            .unwrap();
    };
    // Without any runner the page says why there is no result.
    again().await.unwrap();
    remove(&arm).await;
    remove(&intel).await;
    assert_eq!(end_abandoned_jobs(&r.f.state).await.unwrap(), 2);
    let (shown, gate, lock) = state().await;
    assert!(shown.starts_with("error No CI runner for"), "{shown}");
    // Whoever removes the runners doesn't waive the check with that.
    assert_eq!((gate.as_str(), lock), ("missing", Some(false)));
    let arm = r.enroll(true).await;
    let intel = ci_runners::create_runner(db, Some(&r.project), "intel", &systems, &[], 1, user)
        .await
        .unwrap();

    again().await.unwrap();
    assert_eq!(end_abandoned_jobs(&r.f.state).await.unwrap(), 0);
    run(&arm, RunnerJobStatus::Passed).await;
    assert_eq!(state().await, pending("queued "));
    // A system that has no runner any more can't hold the proposal up, nor once its job has ended.
    // A paused one may come back.
    enable(&intel, false).await;
    assert_eq!(end_abandoned_jobs(&r.f.state).await.unwrap(), 0);
    assert_eq!(state().await, pending("queued "));
    remove(&intel).await;
    let passed = || ("passed checked".to_owned(), "passed".to_owned(), Some(true));
    assert_eq!(state().await, passed());
    assert_eq!(end_abandoned_jobs(&r.f.state).await.unwrap(), 1);
    assert_eq!(state().await, passed());
    let viewer = super::guard(&context, &web).await;
    let check = ci::proposal_check(&web, viewer, r.f.path.to_owned(), 1, tip.clone());
    let runs = check.await.unwrap().system_runs.into_iter();
    let runs: Vec<_> = runs
        .map(|run| (run.system, run.runner_name, run.no_runner))
        .collect();
    assert_eq!(
        runs,
        [
            (SYSTEM.to_owned(), Some("arm".to_owned()), false),
            ("x86_64-linux".to_owned(), None, true),
        ]
    );
    let body = json!({ "head_commit_id": tip, "groups": 1, "strategy": "rebase" });
    let (status, merged) = r.f.post(&r.f.alice, "proposals/1/merge", body).await;
    assert_eq!(status, 200, "{merged}");
}

#[tokio::test]
async fn an_effect_that_waits_for_another_one_is_not_abandoned() {
    let r = Runners::new("alice/waits").await;
    let runner = r.enroll(true).await;
    let commit = r.commit(1, "flake", None).await;
    let running = r.queue("effect", &commit, Some("main"), Some("a")).await;
    let waiting = r.queue("effect", &commit, Some("main"), Some("b")).await;
    let db = &r.f.state.db;
    let start = "UPDATE sandbox_jobs SET status = 'running' WHERE id = ?";
    execute(db, start, [running.into()]).await;
    assert_eq!(end_abandoned_jobs(&r.f.state).await.unwrap(), 0);
    ci_runners::delete_runner(db, &runner.runner.id, Some(&r.project))
        .await
        .unwrap();
    assert_eq!(end_abandoned_jobs(&r.f.state).await.unwrap(), 1);
    let status: String = r.column(waiting, "status").await;
    assert_eq!(status, "error");
}

#[tokio::test(flavor = "multi_thread")]
async fn builds_and_evaluations_survive_the_gap_between_two_runners() {
    let r = Runners::new("alice/gap").await;
    let state = &r.f.state;
    let db = &state.db;
    let old = r.enroll(true).await;
    let systems = ["x86_64-linux".to_owned()];
    let user = r.f.alice.user.id.as_str();
    let intel = ci_runners::create_runner(db, Some(&r.project), "intel", &systems, &[], 1, user)
        .await
        .unwrap();
    let commit = r.commit(1, "flake", None).await;
    let (web, _, context) = super::auth::signed_in_leah(&r.f.store).await;
    let visit = async || {
        let viewer = super::guard(&context, &web).await;
        let path = r.f.path.to_owned();
        let page = ci_evaluations::evaluate_flake(&web, viewer, path, commit.clone());
        format!("{:?}", page.await.unwrap().status)
    };
    let remove = async |runner: &CreatedCiRunner| {
        ci_runners::delete_runner(db, &runner.runner.id, Some(&r.project))
            .await
            .unwrap();
        end_abandoned_jobs(state).await.unwrap()
    };

    // An evaluation moves to the other system, and goes when there is none.
    assert_eq!(visit().await, "Queued");
    let system = async || {
        let sql = "SELECT group_concat(target_system) FROM sandbox_jobs WHERE kind = 'eval'";
        let row = db.query_one_raw(statement(sql, [])).await;
        let systems: Option<String> = row.unwrap().unwrap().try_get_by_index(0).unwrap();
        systems
    };
    assert_eq!(system().await.as_deref(), Some("x86_64-linux"));
    assert_eq!(remove(&intel).await, 1);
    assert_eq!(system().await.as_deref(), Some(SYSTEM));
    assert_eq!(remove(&old).await, 1);
    assert_eq!(system().await, None);
    assert_eq!(visit().await, "Disabled");

    // Nothing goes while the runner is only paused, and what it ran waits again.
    let pause = async |runner: &CreatedCiRunner, paused: bool| {
        ci_runners::set_runner_enabled(db, &runner.runner.id, Some(&r.project), !paused)
            .await
            .unwrap();
        end_abandoned_jobs(state).await.unwrap()
    };
    let paused = r.enroll(true).await;
    let first = r.queue("trunk", &commit, None, None).await;
    let scratch = r.queue("scratch", &commit, None, None).await;
    let endless = FakeVm::new(Script {
        manifests: HashMap::from([("flake".into(), manifest(&[]))]),
        endless: true,
        ..Script::default()
    });
    // More often than a job that fails to run gets another try.
    for _ in 0..3 {
        tokio::join!(r.run(&paused, &endless), async {
            while !(endless.calls.lock().iter()).any(|call| call.starts_with("check")) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            pause(&paused, true).await;
        });
        endless.calls();
        assert_eq!(pause(&paused, true).await, 0);
        assert_eq!(r.status(first).await, "queued");
        assert_eq!(r.status(scratch).await, "queued");
        pause(&paused, false).await;
        assert_eq!(visit().await, "Queued");
    }
    assert_eq!(remove(&paused).await, 1);
    assert_eq!(r.status(scratch).await, "error");
    db.execute_unprepared("DELETE FROM sandbox_jobs")
        .await
        .unwrap();

    // A build waits, and the next runner has it.
    let build = r.queue("trunk", &commit, None, None).await;
    assert_eq!(end_abandoned_jobs(state).await.unwrap(), 0);
    let status: String = r.column(build, "status").await;
    assert_eq!(status, "queued");
    let new = r.enroll(true).await;
    assert_eq!(visit().await, "Queued");
    let vm = FakeVm::new(Script {
        manifests: HashMap::from([("flake".into(), manifest(&[]))]),
        ..Script::default()
    });
    let job = r.claim(&new).await.unwrap();
    assert_eq!(job.job_id, build.to_string());
    let active = Arc::new(AtomicU32::new(1));
    execute_job(&r.client(&new), &vm, &active, job).await;
    assert_eq!(visit().await, "Passed");

    // The build of a system without a runner doesn't hide what the others found.
    execute(
        db,
        "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, target_system)
         VALUES (?, 'trunk', '99', ?, 'x86_64-linux')",
        [r.project.as_str().into(), commit.as_str().into()],
    )
    .await;
    assert_eq!(end_abandoned_jobs(state).await.unwrap(), 0);
    assert_eq!(visit().await, "Passed");
}

/// Starts the real worker, for one job at a time; `true` in the channel stops it.
pub(super) fn start_pool(
    client: RunnerClient,
    vm: Arc<FakeVm>,
    poll_wait_secs: u64,
) -> (tokio::sync::watch::Sender<bool>, JoinHandle<()>) {
    let config = WorkerConfig {
        labels: Vec::new(),
        concurrency: 1,
        poll_wait_secs,
    };
    let pool = WorkerPool::new(client, vm, config);
    let (stop, stopped) = tokio::sync::watch::channel(false);
    (stop, tokio::spawn(async move { pool.run(stopped).await }))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_runner_collects_its_caches_when_it_starts_and_after_a_job() {
    let r = Runners::new("alice/caches").await;
    let runner = r.enroll(true).await;
    let commit = r.commit(1, "flake", None).await;
    let vm = FakeVm::new(Script {
        manifests: HashMap::from([("flake".into(), manifest(&[]))]),
        ..Script::default()
    });
    r.queue("trunk", &commit, None, None).await;
    let (stop, pool) = start_pool(r.client(&runner), vm.clone(), 1);
    let collected = || {
        vm.calls
            .lock()
            .iter()
            .filter(|call| *call == "collect")
            .count()
    };
    let both = async {
        while collected() < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), both)
        .await
        .unwrap();
    stop.send_replace(true);
    pool.await.unwrap();
    let calls = vm.calls();
    assert_eq!(calls.first().unwrap(), "collect");
    assert_eq!(calls.last().unwrap(), "collect");
    assert!(calls.len() > 2, "{calls:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn rebuilds_make_room_for_a_build() {
    let r = Runners::new("alice/room").await;
    let runner = r.enroll(true).await;
    let commit = r.commit(1, "flake", None).await;
    let outputs = manifest(&[("packages", "app", "app"), ("packages", "lib", "lib")]);
    let vm = FakeVm::new(Script {
        manifests: HashMap::from([("flake".into(), outputs)]),
        ..Script::default()
    });
    let rebuilds = r
        .queue("reproducibility", &commit, None, Some("packages"))
        .await;
    let job = r.claim(&runner).await.unwrap();
    let trunk = r.queue("trunk", &commit, None, None).await;
    let active = Arc::new(AtomicU32::new(1));
    execute_job(&r.client(&runner), &vm, &active, job).await;
    assert_eq!(vm.calls(), ["branch main", "rebuild app"]);
    let log: String = r.column(rebuilds, "log").await;
    assert_contains(&log, "Other jobs wait; 1 derivation(s)");
    let next = r.claim(&runner).await.unwrap();
    assert_eq!(next.job_id, trunk.to_string());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_stops_when_its_runner_is_disabled_or_loses_the_lease() {
    let r = Runners::new("alice/stop").await;
    let commit = r.commit(1, "flake", None).await;
    let vm = FakeVm::new(Script {
        manifests: HashMap::from([("flake".into(), manifest(&[]))]),
        endless: true,
        ..Script::default()
    });
    let runner = r.enroll(true).await;
    let job = r.queue("scratch", &commit, None, None).await;
    let started = async || {
        while !vm.calls.lock().iter().any(|call| call.starts_with("check")) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        vm.calls();
    };
    let db = &r.f.state.db;
    tokio::join!(r.run(&runner, &vm), async {
        started().await;
        ci_runners::set_runner_enabled(db, &runner.runner.id, Some(&r.project), false)
            .await
            .unwrap();
    });
    assert_eq!(vm.calls(), ["stopped"]);
    // Another runner gets it, once.
    assert_eq!(r.status(job).await, "queued");

    let next = r.enroll(true).await;
    tokio::join!(r.run(&next, &vm), async {
        started().await;
        reap_expired_leases(&r.f.state, now_millis() + 120_000)
            .await
            .unwrap();
    });
    assert_eq!(vm.calls(), ["stopped"]);
    // The runner's result, had it sent one, would have come too late.
    assert_eq!(r.status(job).await, "error");
    let log: String = r.column(job, "log").await;
    assert_contains(&log, "stopped answering");
}

#[tokio::test(flavor = "multi_thread")]
async fn one_effect_of_a_bookmark_runs_at_a_time_and_survives_a_restart() {
    let r = Runners::new("alice/deploy").await;
    let commit = r.commit(1, "flake", None).await;
    let shared = r.enroll(false).await;
    let runners = [r.enroll(true).await, r.enroll(true).await];
    let jobs = [
        r.queue("effect", &commit, None, Some("one")).await,
        r.queue("effect", &commit, None, Some("two")).await,
    ];
    // Only an admin can trust a runner of all projects with a project's secrets.
    assert!(r.claim(&shared).await.is_none());

    for _ in 0..20 {
        let claimed = tokio::join!(r.claim(&runners[0]), r.claim(&runners[1]));
        assert_ne!(
            claimed.0.is_some(),
            claimed.1.is_some(),
            "exactly one effect starts"
        );
        r.f.state
            .db
            .execute_unprepared(
                "UPDATE sandbox_jobs SET status = 'queued', runner_id = NULL, attempt = 0
                 WHERE status = 'running'",
            )
            .await
            .unwrap();
    }

    let reap = async || {
        let reaped = reap_expired_leases(&r.f.state, now_millis() + 120_000).await;
        assert_eq!(reaped.unwrap(), 1);
    };
    // The answer to the poll got lost, so nothing started.
    r.claim(&runners[0]).await.unwrap();
    reap().await;
    assert_eq!(r.status(jobs[0]).await, "queued");
    let claimed = r.claim(&runners[0]).await.unwrap();
    assert_eq!(claimed.job_id, jobs[0].to_string());
    let heartbeat = HeartbeatRequest::default();
    r.client(&runners[0])
        .heartbeat(&claimed.job_id, &claimed.lease_token, &heartbeat)
        .await
        .unwrap();
    ci_automation::recover(&r.f.state.db).await.unwrap();
    assert_eq!(r.status(jobs[0]).await, "running");
    // The runner is gone: the effect does not run again by itself, and the next one may start.
    reap().await;
    assert_eq!(r.status(jobs[0]).await, "error");
    let next = r.claim(&runners[1]).await.unwrap();
    assert_eq!(next.job_id, jobs[1].to_string());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_effect_whose_runner_was_disabled_still_records_what_it_used() {
    let r = Runners::new("alice/stopped").await;
    let commit = r.commit(1, "flake", None).await;
    let runner = r.enroll(true).await;
    let job = r.queue("effect", &commit, None, Some("one")).await;
    let claimed = r.claim(&runner).await.unwrap();
    r.client(&runner)
        .heartbeat(
            &claimed.job_id,
            &claimed.lease_token,
            &HeartbeatRequest::default(),
        )
        .await
        .unwrap();
    ci_runners::set_runner_enabled(&r.f.state.db, &runner.runner.id, Some(&r.project), false)
        .await
        .unwrap();
    let request = CompleteRequest {
        ssh_signs: vec![SshSignRef {
            key_id: "certificate".into(),
            secret_id: None,
            host: Some("web1".into()),
            at_ms: 1,
        }],
        ..CompleteRequest::new(RunnerJobStatus::Cancelled, String::new())
    };
    super::refuse(&r.f.state.db, "INSERT ON secret_audit_events").await;
    let client = r.client(&runner);
    let accept = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(r.status(job).await, "running", "not without its audit log");
        super::accept(&r.f.state.db).await;
    };
    let (completed, ()) = tokio::join!(client.complete(&claimed, &request), accept);
    completed.unwrap();
    assert_eq!(r.status(job).await, "error");
    let rows = "SELECT count(*) FROM secret_audit_events WHERE job_id = ?";
    let rows = r.f.state.db.query_one_raw(statement(rows, [job.into()]));
    let rows: i64 = rows.await.unwrap().unwrap().try_get_by_index(0).unwrap();
    assert_eq!(rows, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pinned_tree_arrives_as_the_runner_unpacks_it() {
    let r = Runners::new("alice/web").await;
    super::create_project(&r.f.app, "alice/dep").await;
    let mut objects = Objects::new();
    let files = [("default.nix", "{ }"), ("source", "a")];
    let dep = objects.commit_files(1, &[], "dep", &files);
    let request = super::push_request(objects.finish(), vec![update("main", None, Some(&dep))]);
    assert!(super::push(&r.f.app, "alice/dep", request).await.accepted);
    let lock = json!({ "version": 7, "root": "root", "nodes": {
        "root": { "inputs": { "dep": "dep" } },
        "dep": { "locked": {
            "type": "git", "rev": hex::encode(&dep),
            "url": format!("{}/alice/dep.git", r.f.state.auth_runtime.origin),
            "narHash": "sha256-5AIVFLRcx8YAwbFTVPTs7YhwJH7JyHfAQsvXmpovcXI=",
        }},
    }});
    let mut objects = Objects::new();
    let files = [("flake.nix", "flake"), ("flake.lock", &*lock.to_string())];
    let commit = objects.commit_files(2, &[], "web", &files);
    r.f.push_new(objects, &[("main", &commit)]).await;

    let runner = r.enroll(false).await;
    let vm = FakeVm::new(Script {
        manifests: HashMap::from([("flake".into(), manifest(&[]))]),
        ..Script::default()
    });
    r.queue("eval", &hex::encode(&commit), None, None).await;
    let job = r.run(&runner, &vm).await;
    // The files of the commit itself, where one is called like the directory that holds them.
    assert_eq!(vm.calls()[0], "tree default.nix source");

    r.queue("trunk", &hex::encode(&commit), None, None).await;
    let job = ClaimedJob {
        kind: job.kind,
        ..r.claim(&runner).await.unwrap()
    };
    let client = r.client(&runner);
    let archive = client
        .download_pinned_tree(&job, &job.pinned_trees[0])
        .await
        .unwrap();
    let target = shelter_testing::temp_dir();
    extract_source_tar_gz(&archive, target.path()).unwrap();
    let read = |path: &str| std::fs::read_to_string(target.path().join(path)).unwrap();
    assert_eq!(
        (read("default.nix"), read("source")),
        ("{ }".into(), "a".into())
    );
}

#[tokio::test]
async fn jobs_that_need_secrets_never_block_others_of_an_untrusted_runner() {
    let r = Runners::new("alice/secret").await;
    let commit = r.commit(1, "flake", None).await;
    execute(
        &r.f.state.db,
        "INSERT INTO project_secrets
             (id, project_id, name, kind, availability, allowed_hosts, ciphertext, version,
              created_by_id, created_at, updated_at)
         VALUES ('secret', ?, 'token', 'http_header', 'source_fetch', '[]', x'00', 1, ?, 0, 0)",
        [r.project.as_str().into(), r.f.alice.user.id.as_str().into()],
    )
    .await;
    for _ in 0..70 {
        r.queue("eval", &commit, None, None).await;
    }
    super::create_project(&r.f.app, "alice/open").await;
    let mut objects = Objects::new();
    let open = objects.commit_files(1, &[], "open", &[("a.txt", "a")]);
    let request = super::push_request(objects.finish(), vec![update("main", None, Some(&open))]);
    assert!(super::push(&r.f.app, "alice/open", request).await.accepted);
    execute(
        &r.f.state.db,
        "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, target_system)
         SELECT id, 'eval', 'open', ?, ? FROM projects WHERE path = 'alice/open'",
        [hex::encode(&open).into(), SYSTEM.into()],
    )
    .await;
    let shared = r.enroll(false).await;
    let claimed = r.claim(&shared).await.expect("the open project's job");
    assert_eq!(claimed.project_path, "alice/open");
    assert!(r.claim(&shared).await.is_none());
    // So nothing is queued for its system either, until a runner may take it.
    let systems = async || {
        ci_runners::eligible_systems(&r.f.state.db, &r.project, false)
            .await
            .unwrap()
    };
    assert_eq!(systems().await, Vec::<String>::new());
    r.enroll(true).await;
    assert_eq!(systems().await, [SYSTEM]);
}

/// `app` is always the same, `random` never, and the dev shell is no part of the checks.
const FLAKE: &str = r#"{
  outputs = { self }: let
    system = "x86_64-linux";
    build = name: script: derivation {
      inherit name system; builder = "/bin/sh"; args = [ "-c" script ];
    };
    lib = build "lib" "echo lib > $out";
  in {
    packages.${system} = {
      app = build "app" "read x < ${lib}; read y < ${self}/value; echo $x $y > $out";
      random = build "random" "read x < /proc/sys/kernel/random/uuid; echo $x > $out";
    };
    devShells.${system}.default = build "shell" "echo shell > $out";
    checks.${system}.unit = build "unit" "echo ok > $out";
  };
}"#;

/// What the jobs of a push, a reproducibility check and a proposal leave behind.
#[derive(Debug, PartialEq)]
struct Left {
    jobs: Vec<(String, String)>,
    built: Vec<(String, String)>,
    rebuilt: Vec<(String, String, Vec<String>)>,
    /// The closures of the proposal's tip, by package.
    compared: Vec<String>,
    /// What the cache has after a push that changed only `app`, when it had lost everything.
    restored: Vec<String>,
}

/// Has `run` do all jobs that are queued, after each step.
async fn work(f: &ProjectFixture, run: impl AsyncFn()) -> Left {
    let project = f.project().await;
    let id = rows::project_id(&project);
    let db = &f.state.db;
    let mut objects = Objects::new();
    let files = [("flake.nix", FLAKE), ("value", "one\n")];
    let base = objects.commit_files(1, &[], "base", &files);
    f.push_new(objects, &[("main", &base)]).await;
    run().await;

    let commit = hex::encode(&base);
    let sql = "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, target_system, effect_name)
         VALUES (?, 'reproducibility', 'r', ?, 'x86_64-linux', 'packages')";
    execute(db, sql, [id.as_str().into(), commit.as_str().into()]).await;
    run().await;

    let mut objects = Objects::new();
    let files = [("flake.nix", FLAKE), ("value", "two\n")];
    let tip = objects.commit_files(2, &[&base], "tip", &files);
    f.push_new(objects, &[("feature", &tip)]).await;
    let input =
        json!({ "title": "t", "body": "", "cuts": [], "source": { "bookmark": "feature" } });
    f.propose(&f.alice, input).await;
    run().await;

    let built = project
        .storage
        .read_all_builds(project.id, &commit)
        .await
        .unwrap();
    db.execute_unprepared(
        "DELETE FROM shelter_builds; DELETE FROM shelter_nars;
         DELETE FROM shelter_nar_derivers; DELETE FROM shelter_exports",
    )
    .await
    .unwrap();
    let mut objects = Objects::new();
    let files = [("flake.nix", FLAKE), ("value", "three\n")];
    let next = objects.commit_files(3, &[&base], "next", &files);
    f.push_move(objects, "main", &base, &next).await;
    run().await;
    let next = hex::encode(&next);
    let builds = project.storage.read_all_builds(project.id, &next).await;
    let mut restored = Vec::new();
    for build in builds.unwrap() {
        let nar = project.storage.read_nar(project.id, &build.nar_hash, None);
        assert!(nar.await.unwrap().is_some(), "{}", build.attr);
        restored.push(build.attr);
    }

    let jobs = db
        .query_all_raw(statement(
            "SELECT kind, status, log FROM sandbox_jobs ORDER BY id",
            [],
        ))
        .await
        .unwrap();
    let jobs = jobs.iter().map(|row| {
        let column = |index| {
            row.try_get_by_index::<Option<String>>(index)
                .unwrap()
                .unwrap_or_default()
        };
        eprintln!("--- {} {}\n{}", column(0), column(1), column(2));
        (column(0), column(1))
    });
    let view = ci_repro::get_reproducibility_inner(&f.state, &f.alice.user.id, &id, f.path);
    let rebuilt = view.await.unwrap().results.into_iter().map(|result| {
        let files = result.diff_files.into_iter().map(|file| file.path);
        (result.output_name, result.status, files.collect())
    });
    let closures = project
        .storage
        .read_closure_snapshots(project.id, &hex::encode(&tip))
        .await
        .unwrap();
    Left {
        jobs: jobs.collect(),
        built: built
            .into_iter()
            .map(|build| (build.kind, build.attr))
            .collect(),
        rebuilt: rebuilt.collect(),
        compared: closures.into_keys().map(|(_, name)| name).collect(),
        restored,
    }
}

/// A runner of its own that boots VMs. Needs the variables that [`super::ci_debug::vm::runner`] checks.
pub(super) struct RemoteVms {
    created: CreatedCiRunner,
    backend: Arc<PlaypenBackend>,
    _state: tempfile::TempDir,
}

impl RemoteVms {
    pub(super) async fn new(r: &Runners) -> Self {
        let systems = ["x86_64-linux".to_owned()];
        let server = ci_runners::SERVER;
        let created =
            ci_runners::create_runner(&r.f.state.db, None, "vm", &systems, &[], 1, server).await;
        let state = shelter_testing::temp_dir();
        let backend = PlaypenBackend::open(SandboxConfig {
            vmm: std::env::var_os("PLAYPEN_VMM").unwrap().into(),
            image: std::env::var_os("PLAYPEN_TEST_NIX_IMAGE").unwrap().into(),
            state_dir: state.path().to_owned(),
            cgroups: Cgroups::Off,
            cpus: 2,
            memory_mib: 2048,
            check_timeout_secs: 300,
            build_cache_mib: 1024,
            public_cache_mib: 1024,
        });
        Self {
            created: created.unwrap(),
            backend: Arc::new(backend.unwrap()),
            _state: state,
        }
    }

    pub(super) async fn run_jobs(&self, r: &Runners) {
        let client = r.client(&self.created);
        let request = PollRequest {
            systems: vec!["x86_64-linux".to_owned()],
            labels: Vec::new(),
            image_id: None,
            version: None,
            active_jobs: 0,
            max_jobs: 1,
            wait_secs: Some(0),
            ..PollRequest::new(Vec::new())
        };
        while let Some(PollAnswer::Job(job)) = client.poll(&request).await.unwrap() {
            execute_job(&client, &self.backend, &Arc::new(AtomicU32::new(1)), *job).await;
        }
    }
}

/// Proposes a host that `nix flake check` passes over, and checks that the required check fails.
async fn a_broken_home_fails_the_check(f: &ProjectFixture, run: impl AsyncFn()) {
    let mut objects = Objects::new();
    let flake = |more: &str| {
        let unit = r#"derivation { name = "unit"; system = "x86_64-linux"; builder = "/bin/sh"; args = [ "-c" "echo > $out" ]; }"#;
        format!("{{ outputs = _: {{ checks.x86_64-linux.unit = {unit}; {more} }}; }}\n")
    };
    let base = objects.commit_files(1, &[], "base", &[("flake.nix", &flake(""))]);
    // The effect needs to know the repository, which is no mistake.
    let broken = flake(
        r#"homeConfigurations.nea = { }.nea;
        herculesCI = { primaryRepo, branch, ... }: { onPush.default.outputs.effects.deploy = derivation {
          name = "deploy"; system = "x86_64-linux"; builder = "/bin/sh"; isEffect = true;
          target = primaryRepo.remoteHttpUrl + branch;
        }; };"#,
    );
    let tip = objects.commit_files(2, &[&base], "tip", &[("flake.nix", &broken)]);
    f.push_new(objects, &[("main", &base), ("feature", &tip)])
        .await;
    let log = failed_check_of_feature(f, run).await;
    assert_contains(&log, "The checks passed, but");
    assert_contains(&log, "homeConfigurations.nea does not evaluate");
    assert!(
        !log.contains("effects") && !log.contains("herculesCI"),
        "{log}"
    );
}

/// Proposes to break a package of a Tack project, and checks that its required check fails.
async fn a_broken_tack_package_fails_the_check(f: &ProjectFixture, run: impl AsyncFn()) {
    let mut objects = Objects::new();
    let commit = |objects: &mut Objects, seed: u8, parents: &[&bytes::Bytes], greet: &str| {
        let unit = r#"derivation { name = "unit"; system = "x86_64-linux"; builder = "/bin/sh"; args = [ "-c" "echo > $out" ]; }"#;
        let ci = format!(
            "{{ checks.x86_64-linux.unit = {unit}; packages.x86_64-linux.greet = {greet}; }}\n"
        );
        let pins = objects.tree(&[("pins.toml", b"".as_slice())]);
        let ci = objects.raw(shelter_proto::ids::ObjectKind::File, ci.as_bytes());
        let root = objects.tree_entries(&[("40000", ".tack", &pins), ("100644", "ci.nix", &ci)]);
        objects.commit(seed, parents, &root, "c")
    };
    let good = r#"derivation { name = "greet"; system = "x86_64-linux"; builder = "/bin/sh"; }"#;
    let base = commit(&mut objects, 1, &[], good);
    let tip = commit(&mut objects, 2, &[&base], "throw \"no\"");
    f.push_new(objects, &[("main", &base), ("feature", &tip)])
        .await;
    let log = failed_check_of_feature(f, run).await;
    assert_contains(&log, "packages.x86_64-linux.greet");
}

/// Proposes the bookmark `feature`, runs the jobs, and gives the log of its check, which has to fail.
async fn failed_check_of_feature(f: &ProjectFixture, run: impl AsyncFn()) -> String {
    let input =
        json!({ "title": "t", "body": "", "cuts": [], "source": { "bookmark": "feature" } });
    f.propose(&f.alice, input).await;
    run().await;
    let sql = "SELECT status, log FROM sandbox_jobs WHERE kind = 'proposal'";
    let job = f.state.db.query_one_raw(statement(sql, [])).await;
    let job = job.unwrap().unwrap();
    let (status, log): (String, String) = (
        job.try_get_by_index(0).unwrap(),
        job.try_get_by_index(1).unwrap(),
    );
    assert_eq!(status, "failed", "{log}");
    log
}

/// Needs what the tests of playpen-nix need, and skips itself without it.
#[tokio::test(flavor = "multi_thread")]
async fn an_output_that_does_not_evaluate_fails_the_check_on_every_runner() {
    let Some((tack, tack_runner)) = vm::local("alice/tack-local", vm::runner).await else {
        return;
    };
    let home = vm::local("alice/home-local", vm::runner).await;
    let (home, home_runner) = home.unwrap();
    let r_tack = Runners::new("alice/tack-remote").await;
    let r_home = Runners::new("alice/home-remote").await;
    let (vms_tack, vms_home) = (RemoteVms::new(&r_tack).await, RemoteVms::new(&r_home).await);
    tokio::join!(
        a_broken_tack_package_fails_the_check(&tack, async || {
            vm::run_jobs(&tack.state, &tack_runner).await
        }),
        a_broken_home_fails_the_check(&home, async || {
            vm::run_jobs(&home.state, &home_runner).await
        }),
        a_broken_tack_package_fails_the_check(&r_tack.f, async || {
            vms_tack.run_jobs(&r_tack).await
        }),
        a_broken_home_fails_the_check(&r_home.f, async || vms_home.run_jobs(&r_home).await),
    );
}

/// Needs what the tests of playpen-nix need, and skips itself without it.
#[tokio::test(flavor = "multi_thread")]
async fn this_server_and_a_remote_runner_leave_the_same_in_real_vms() {
    let Some((local, runner)) = vm::local("alice/demo", vm::runner).await else {
        return;
    };
    let r = Runners::new("alice/remote").await;
    let remote = RemoteVms::new(&r).await;
    let (here, there) = tokio::join!(
        work(&local, async || vm::run_jobs(&local.state, &runner).await),
        work(&r.f, async || remote.run_jobs(&r).await),
    );
    let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
    let expected = Left {
        jobs: vec![
            pair("trunk", "passed"),
            pair("reproducibility", "failed"),
            pair("proposal", "passed"),
            pair("eval", "passed"),
            pair("trunk", "passed"),
            pair("cache", "passed"),
        ],
        built: vec![
            pair("packages", "app"),
            pair("devShells", "default"),
            pair("packages", "random"),
        ],
        rebuilt: vec![
            ("app".into(), "reproducible".into(), Vec::new()),
            ("random".into(), "differs".into(), vec![".".into()]),
        ],
        // `random` is the same derivation as in trunk.
        compared: vec!["app".into()],
        restored: vec!["app".into(), "default".into(), "random".into()],
    };
    assert_eq!(here, expected);
    assert_eq!(there, expected);
}
