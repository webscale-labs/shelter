//! Replays the traces of `models/ci_jobs.qnt` against the job queue, and compares the rows after every step.
//! `scripts/ci-traces.mjs` writes the traces. A step has its action with its choices, as in the model, and
//! what it changed: the rows of the model's jobs 1 to 5, `current`, `audit`, and the `answer` to a
//! heartbeat or to output.
//!
//! The model's runners 1 and 2 are remote ones, whose requests go to the handlers of the runner API. The
//! server's own runner needs KVM to be there, so another one that never asks for work stands in for it, and
//! the test claims its jobs. A step of the clock moves the ends of the leases instead.
#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use sea_orm::{ActiveModelTrait as _, ConnectionTrait as _, FromQueryResult, Set, Unchanged};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use shelter_effects::EffectReport;
use shelter_proto::runner::{
    ClaimedJob, CompleteRequest, CompleteResponse, CredentialHit, EffectResultSummary,
    HeartbeatRequest, HeartbeatResponse, PollAnswer, PollRequest, ProgressRequest,
    ProgressResponse, RunnerJobStatus,
};
use tokio::task::JoinHandle;
use treat::axum::body::Body;
use treat::axum::http::{HeaderMap, StatusCode, header};

use super::ci::CheckStatus;
use super::ci_automation::{self, Holder, Job, JobKind, Outcome, local_system};
use super::ci_runner_api::{self, Answer, CiRunnerHub};
use super::{ci_effects, ci_manifest, ci_runners, secrets};
use crate::server::entities::user;
use crate::server::enums::ProjectSecretKind;
use crate::server::query::{column, scalar, statement};
use crate::server::storage::now_millis;
use crate::server::typeid::{ProjectId, UserId};
use crate::tests::fixture::ProjectFixture;
use crate::tests::objects::Objects;
use crate::tests::{body_bytes, execute, update};

const MODEL: &str = include_str!("../../models/ci_jobs.qnt");
const TRACES: &str = include_str!("../../models/ci_jobs.traces.json");
/// The part of a lease that a step of the model's clock is.
const STEP_MS: i64 = 30_000;
const EFFECT: &str = "/nix/store/00000000000000000000000000000000-deploy.drv";
/// The model's job 1, a scratch run.
const CHECK: usize = 1;
/// The model's number of the server's own runner.
const SERVER: usize = 0;
/// The most that a step may wait for the server.
const LIMIT: Duration = Duration::from_secs(20);

/// What a step shows, by name.
type Shown = BTreeMap<String, String>;

#[derive(Deserialize)]
struct Traces {
    /// The SHA-256 of the model.
    model: String,
    traces: Vec<Trace>,
}

#[derive(Deserialize)]
struct Trace {
    /// Whether the server runs jobs itself.
    local: bool,
    /// Whether both pushes are of the same commit.
    same: bool,
    /// Whether the effects have `noSupersede`.
    keeps: bool,
    steps: Vec<(String, Shown)>,
}

#[test]
fn the_traces_are_of_this_model() {
    let traces: Traces = serde_json::from_str(TRACES).unwrap();
    assert_eq!(
        traces.model,
        hex::encode(Sha256::digest(MODEL)),
        "the model changed: run node scripts/ci-traces.mjs"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_server_does_what_the_model_does() {
    let traces: Traces = serde_json::from_str(TRACES).unwrap();
    let traces: &_ = Box::leak(Box::new(Mutex::new(traces.traces.into_iter().enumerate())));
    let mut servers = tokio::task::JoinSet::new();
    for _ in 0..8 {
        servers.spawn(async move {
            let mut f = ProjectFixture::new("alice/model").await;
            loop {
                let next = traces.lock().unwrap().next();
                let Some((number, trace)) = next else { break };
                replay(&mut f, number, trace).await;
            }
        });
    }
    while let Some(ended) = servers.join_next().await {
        ended.unwrap();
    }
}

async fn replay(f: &mut ProjectFixture, number: usize, trace: Trace) {
    let mut replay = Replay::new(f, number, &trace).await;
    let mut expected: Shown = (1..=5)
        .map(|job| (job.to_string(), "none".into()))
        .collect();
    expected.insert(CHECK.to_string(), "queued 0 0".into());
    expected.insert("current".into(), "0".into());
    expected.insert("audit".into(), String::new());
    for (index, (step, mut changes)) in trace.steps.into_iter().enumerate() {
        let answer = changes.remove("answer");
        expected.append(&mut changes);
        let at = format!("step {index} of trace {number}, {step}");
        let words: Vec<&str> = step.split(' ').collect();
        let step = async {
            let answered = replay.act(&words, &expected, &at).await;
            if let Some(answer) = answer {
                assert_eq!(answered, answer, "the answer to {at}");
            }
            replay.end_held(&expected, &at).await;
        };
        let done = tokio::time::timeout(LIMIT, step).await;
        done.unwrap_or_else(|_| panic!("the server hangs at {at}"));
        let shown = replay.shown().await;
        let wanted: Shown = expected
            .iter()
            .filter(|(name, _)| shown.contains_key(*name))
            .map(|(name, value)| {
                (
                    name.clone(),
                    if value.starts_with("gone") {
                        "none".into()
                    } else {
                        value.clone()
                    },
                )
            })
            .collect();
        assert_eq!(shown, wanted, "the server (left) and the model after {at}");
    }
    replay.end().await;
}

/// What a runner has of a job, by the model's number of its lease.
struct Work {
    /// Its row.
    job: Job,
    /// Of a remote runner.
    token: Option<String>,
    /// Whether the server's own runner still prepares the effect.
    prepares: bool,
    used: bool,
    /// `None` until its job has ended. It says `cancelled` if it had to stop.
    out: Option<String>,
}

struct Remote {
    id: String,
    token: String,
    owner: user::Model,
}

struct Replay<'a> {
    f: &'a mut ProjectFixture,
    path: String,
    project: ProjectId,
    /// The rule of the project's only secret.
    rule: String,
    /// The commits of the two pushes.
    commits: [String; 2],
    keeps: bool,
    pushes: usize,
    remote: Vec<Remote>,
    works: Vec<Work>,
    deleted: bool,
    /// Whether the database refuses to change the status of any job.
    refusing: bool,
    /// The results that the server tries to store, by job. Each task gives whether the server took it.
    held: BTreeMap<usize, (i64, JoinHandle<bool>)>,
    /// How many triggers refused something so far.
    triggers: usize,
}

#[derive(FromQueryResult)]
struct Row {
    id: i64,
    kind: JobKind,
    job_key: String,
    trunk_seq: Option<i64>,
    status: String,
    runner_id: Option<String>,
    lease_token_hash: Option<String>,
    lease_expires_at: Option<i64>,
    lease_confirmed: bool,
    unconfirmed: i64,
    tries: i64,
    log: Option<String>,
}

impl Row {
    /// The model's number of the job.
    fn job(&self) -> usize {
        let seq = |key: &str| key.split(':').next().unwrap().parse::<usize>().unwrap();
        match self.kind {
            JobKind::Scratch => CHECK,
            JobKind::Trunk => 1 + seq(&self.job_key),
            JobKind::Effect => 3 + seq(&self.job_key),
            _ => panic!("the model has no such job: {}", self.job_key),
        }
    }
}

fn headers(token: &str) -> HeaderMap {
    let token = format!("Bearer {token}").parse().unwrap();
    HeaderMap::from_iter([(header::AUTHORIZATION, token)])
}

fn json(value: &impl serde::Serialize) -> Body {
    Body::from(serde_json::to_vec(value).unwrap())
}

async fn answer<T: serde::de::DeserializeOwned>(answer: Answer) -> Result<T, StatusCode> {
    match answer {
        Ok(response) if response.status() == StatusCode::OK => {
            Ok(serde_json::from_slice(&body_bytes(response).await).unwrap())
        }
        Ok(response) | Err(response) => Err(response.status()),
    }
}

/// What the server says about a job, from whether it `cancelled` it.
fn kept(cancelled: Result<bool, StatusCode>) -> &'static str {
    match cancelled {
        Ok(true) => "cancelled",
        Ok(false) => "kept",
        Err(StatusCode::UNAUTHORIZED | StatusCode::CONFLICT) => "refused",
        Err(status) => panic!("a runner's request gives {status}"),
    }
}

/// What a flake evaluates to, with an effect or without, which `keeps` its place when a newer push passes.
fn manifest(effects: bool, keeps: bool) -> String {
    let effect = serde_json::json!({
        "kind": "effects", "system": local_system(), "name": "deploy", "derivation": EFFECT,
        "fingerprint": serde_json::json!({ "trigger": "push", "no_supersede": keeps }).to_string(),
    });
    let outputs: Vec<_> = effects.then_some(effect).into_iter().collect();
    let stats = serde_json::json!({ "allocated_bytes": 1, "thunks": 2, "function_calls": 3 });
    serde_json::json!({ "outputs": outputs, "stats": stats }).to_string()
}

impl<'a> Replay<'a> {
    async fn new(f: &'a mut ProjectFixture, number: usize, trace: &Trace) -> Self {
        let path = format!("alice/trace-{number}");
        crate::tests::create_project(&f.app, &path).await;
        crate::tests::set_owner(&f.state, &path, &f.alice).await;
        let (state, db) = (&f.state, &f.state.db);
        let project = "SELECT id FROM projects WHERE path = ?";
        let project: Option<ProjectId> = scalar(db, project, [path.as_str().into()]).await.unwrap();
        let project = project.unwrap();
        let secret = secrets::UpsertProjectSecret {
            name: "API".into(),
            kind: ProjectSecretKind::HttpHeader,
            header_name: None,
            allowed_hosts: vec!["api.example".into()],
            availability: None,
            value: "a real value".into(),
            dry_run_value: None,
        };
        let secret = secrets::upsert(state, &f.alice.user, &path, secret);
        let rule = format!("{}:0", secret.await.unwrap().id);

        let mut objects = Objects::new();
        let first = objects.commit_files(1, &[], "first", &[("flake.nix", "1")]);
        let second = objects.commit_files(2, &[&first], "second", &[("flake.nix", "2")]);
        let main = update("main", None, Some(&second));
        let request = crate::tests::push_request(objects.finish(), vec![main]);
        assert!(crate::tests::push(&f.app, &path, request).await.accepted);
        let commits = [&first, if trace.same { &first } else { &second }].map(hex::encode);
        for commit in &commits {
            let closure =
                ci_effects::effect_closure_file(&state.data_dir, &project, commit, EFFECT).unwrap();
            std::fs::create_dir_all(closure.parent().unwrap()).unwrap();
            std::fs::write(closure, "").unwrap();
        }

        let systems = [local_system().to_owned()];
        let mut remote = Vec::new();
        for owner in [&f.bob, &f.carol] {
            make_admin(f, owner.user.id.clone(), true).await;
            let owner = owner.user.clone();
            let id = owner.id.as_str();
            let runner = ci_runners::create_runner(db, None, "r", &systems, &[], 64, id);
            let runner = runner.await.unwrap();
            remote.push(Remote {
                id: runner.runner.id,
                token: runner.token,
                owner,
            });
        }
        let mut trusted = vec![remote[0].id.clone()];
        if trace.local {
            let owner = ci_runners::SERVER;
            let runner = ci_runners::create_runner(db, None, "own", &systems, &[], 1, owner);
            trusted.push(runner.await.unwrap().runner.id);
        }
        for id in trusted {
            assert!(
                ci_runners::set_runner_effects_trust(db, &id, true)
                    .await
                    .unwrap()
            );
        }
        execute(
            db,
            "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, target_system)
             VALUES (?, 'scratch', 'check', ?, ?)",
            [
                project.as_str().into(),
                commits[0].as_str().into(),
                local_system().into(),
            ],
        )
        .await;
        Self {
            f,
            path,
            project,
            rule,
            commits,
            keeps: trace.keeps,
            pushes: 0,
            remote,
            works: Vec::new(),
            deleted: false,
            refusing: false,
            held: BTreeMap::new(),
            triggers: 0,
        }
    }

    /// Leaves nothing to the next trace.
    async fn end(self) {
        for (_, task) in self.held.into_values() {
            task.abort();
        }
        let db = &self.f.state.db;
        let last = format!("DROP TRIGGER IF EXISTS refuse_{}", self.triggers);
        db.execute_unprepared(&last).await.unwrap();
        let clear = "DELETE FROM sandbox_jobs; DELETE FROM ci_runners; DELETE FROM ci_projects";
        db.execute_unprepared(clear).await.unwrap();
    }

    async fn rows(&self) -> BTreeMap<usize, Row> {
        let sql = "SELECT id, kind, job_key, trunk_seq, status, runner_id, lease_token_hash, lease_expires_at,
                          lease_confirmed, unconfirmed, attempt - earlier_attempts AS tries, log
                   FROM sandbox_jobs WHERE project_id = ?";
        let rows = Row::find_by_statement(statement(sql, [self.project.as_str().into()]));
        let rows = rows.all(&self.f.state.db).await.unwrap();
        rows.into_iter().map(|row| (row.job(), row)).collect()
    }

    /// Does the `step`, after which the model shows `expected`. Gives the answer to a heartbeat or to output.
    async fn act(&mut self, step: &[&str], expected: &Shown, at: &str) -> &'static str {
        let number = |index: usize| step[index].parse::<usize>().unwrap();
        let work = |index: usize| number(index) - 1;
        match step[0] {
            "tick" => {
                let sql = "UPDATE sandbox_jobs SET lease_expires_at = lease_expires_at - ?
                           WHERE lease_expires_at > 0";
                execute(&self.f.state.db, sql, [STEP_MS.into()]).await;
            }
            "push" => {
                self.pushes += 1;
                let (db, seq) = (&self.f.state.db, u64::try_from(self.pushes).unwrap());
                let commit = &self.commits[self.pushes - 1];
                ci_automation::queue_trunk(db, &self.project, seq, "main", None, commit, false)
                    .await
                    .unwrap();
            }
            "claim" => self.claim(number(1), number(2), at).await,
            "idle" => assert!(self.poll(number(1)).await.is_none(), "{at} gets a job"),
            "heartbeat" => return self.heartbeat(work(1)).await,
            "progress" => {
                let work = &self.works[work(1)];
                let request = ProgressRequest {
                    log_reset: Some(format!("lease {}", step[1])),
                    ..ProgressRequest::default()
                };
                let headers = headers(work.token.as_ref().unwrap());
                let id = work.job.id.to_string();
                let state = &self.f.state;
                let shown =
                    ci_runner_api::handle_progress(state, headers, &id, json(&request)).await;
                let shown = answer::<ProgressResponse>(shown).await;
                return kept(shown.map(|shown| shown.cancelled));
            }
            "enter" => self.works[work(1)].prepares = false,
            "useSecret" => self.works[work(1)].used = true,
            "finish" => self.works[work(1)].out = Some(step[2].to_owned()),
            "report" => self.report(work(1), at).await,
            "store" => {
                let (_, task) = self.held.remove(&number(1)).unwrap();
                self.refuse(self.refusing).await;
                assert!(task.await.unwrap(), "the server refuses the result of {at}");
            }
            "refuse" => self.refuse(step[1] == "true").await,
            "reap" => {
                let state = &self.f.state;
                ci_runner_api::reap_expired_leases(state, now_millis())
                    .await
                    .unwrap();
                ci_runner_api::end_abandoned_jobs(state).await.unwrap();
            }
            "restart" | "stop" => {
                for work in &mut self.works {
                    if std::mem::take(&mut work.prepares) && step[0] == "stop" {
                        ci_effects::put_back(&self.f.state, &work.job)
                            .await
                            .unwrap();
                    }
                }
                ci_automation::recover(&self.f.state.db).await.unwrap();
                self.f.state.runner_hub = CiRunnerHub::new();
            }
            "setRights" => self.set_rights(number(1) - 1, step[2]).await,
            "takeOver" => {
                let runner = &mut self.remote[number(1) - 1];
                let (state, owner) = (&self.f.state, runner.owner.id.as_str());
                let taken = ci_runners::take_over_runner(state, &runner.id, None, owner);
                runner.token = taken.await.unwrap().token;
                let owner = runner.owner.id.clone();
                make_admin(self.f, owner, true).await;
            }
            // Only the runner knows.
            "die" => {}
            "cancel" => {
                let id = self.rows().await[&CHECK].id;
                let sql = "DELETE FROM sandbox_jobs WHERE id = ?";
                execute(&self.f.state.db, sql, [id.into()]).await;
            }
            "deleteProject" => {
                crate::tests::delete_project(&self.f.state, &self.path).await;
                self.deleted = true;
            }
            action => panic!("unknown action {action} after which {expected:?}"),
        }
        ""
    }

    async fn poll(&self, runner: usize) -> Option<ClaimedJob> {
        let request = PollRequest {
            wait_secs: Some(0),
            max_jobs: 64,
            ..PollRequest::new(vec![local_system().to_owned()])
        };
        let headers = headers(&self.remote[runner - 1].token);
        let polled = ci_runner_api::handle_poll(&self.f.state, headers, json(&request)).await;
        match answer(polled).await {
            Ok(PollAnswer::Job(job)) => Some(*job),
            Err(StatusCode::NO_CONTENT | StatusCode::FORBIDDEN) => None,
            other => panic!("a poll gives {other:?}"),
        }
    }

    async fn claim(&mut self, runner: usize, job: usize, at: &str) {
        let (state, db) = (&self.f.state, &self.f.state.db);
        let (row, token) = if runner == SERVER {
            let row = if job > 3 {
                ci_effects::claim(db).await.unwrap()
            } else {
                ci_automation::claim_next(db).await.unwrap()
            };
            let row = row.unwrap_or_else(|| panic!("{at} gets no job"));
            if row.kind == JobKind::Effect {
                ci_effects::effect_config(state, &row).await.unwrap();
            }
            (row, None)
        } else {
            let claimed = self.poll(runner).await;
            let claimed = claimed.unwrap_or_else(|| panic!("{at} gets no job"));
            let row = Job::find(db, claimed.job_id.parse().unwrap());
            (row.await.unwrap(), Some(claimed.lease_token))
        };
        assert_eq!(self.rows().await[&job].id, row.id, "{at} gets another job");
        self.works.push(Work {
            prepares: runner == SERVER && row.kind == JobKind::Effect,
            job: row,
            token,
            used: false,
            out: None,
        });
    }

    async fn heartbeat(&mut self, work: usize) -> &'static str {
        let work = &self.works[work];
        let (headers, id) = (
            headers(work.token.as_ref().unwrap()),
            work.job.id.to_string(),
        );
        let body = json(&HeartbeatRequest::default());
        let beat = ci_runner_api::handle_heartbeat(&self.f.state, headers, &id, body).await;
        let beat = answer::<HeartbeatResponse>(beat).await;
        kept(beat.map(|beat| beat.cancelled))
    }

    /// The result of `work` arrives. While the database refuses it, the server keeps it.
    async fn report(&mut self, work: usize, at: &str) {
        let work = &self.works[work];
        let rows = self.rows().await;
        let row = rows.iter().find(|(_, row)| row.id == work.job.id);
        // Also once its job is over, but not if another runner has it.
        let hash = work.token.as_deref().map(ci_runners::hash_token);
        let taken = hash.is_none() || row.is_some_and(|(_, row)| row.lease_token_hash == hash);
        let effect = work.job.kind == JobKind::Effect;
        // A runner that had to stop its job never got to an end.
        let out = work.out.as_deref().unwrap_or("cancelled");
        let status = match out {
            "passed" | "bare" => RunnerJobStatus::Passed,
            "failed" => RunnerJobStatus::Failed,
            _ => RunnerJobStatus::Cancelled,
        };
        let hits = work.used.then(|| CredentialHit {
            rule_id: self.rule.clone(),
            hits: 1,
        });
        let hits: Vec<_> = hits.into_iter().collect();
        let (state, job) = (self.f.state.clone(), work.job.clone());
        let id = job.id;
        let task = if let Some(token) = &work.token {
            let request = CompleteRequest {
                manifest_json: work
                    .job
                    .builds_bookmark()
                    .then(|| manifest(out == "passed", self.keeps)),
                credential_hits: hits,
                effect_result: effect.then(EffectResultSummary::default),
                ..CompleteRequest::new(status, String::new())
            };
            let headers = headers(token);
            tokio::spawn(async move {
                let (id, body) = (id.to_string(), json(&request));
                let completed = ci_runner_api::handle_complete(&state, headers, &id, body).await;
                match answer::<CompleteResponse>(completed).await {
                    Ok(completed) => completed.accepted,
                    Err(StatusCode::UNAUTHORIZED) => false,
                    Err(status) => panic!("a result gives {status}"),
                }
            })
        } else if effect {
            let report = EffectReport {
                status,
                credential_hits: hits,
                ..EffectReport::error(String::new())
            };
            tokio::spawn(async move {
                ci_effects::finish(&state, &job, report).await;
                true
            })
        } else {
            let mut outcome = Outcome::without_manifest(CheckStatus::from(status), String::new());
            if job.builds_bookmark() {
                let manifest = manifest(out == "passed", self.keeps);
                let manifest = ci_manifest::parse_manifest(manifest.as_bytes()).unwrap();
                outcome = outcome.with_manifest(&manifest, None).unwrap();
            }
            tokio::spawn(async move {
                if ci_automation::store_outcome(&state, &job, Holder::Server, outcome, None).await {
                    ci_automation::finished(&state, &job).await;
                }
                true
            })
        };
        if !self.refusing {
            assert_eq!(task.await.unwrap(), taken, "whether the server takes {at}");
            return;
        }
        let remote = work.token.is_some();
        while remote && !self.f.state.runner_hub.is_completing(id) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        self.held.insert(*row.unwrap().0, (id, task));
    }

    /// Makes the database refuse the end of every job, or of those whose results are held.
    async fn refuse(&mut self, all: bool) {
        self.refusing = all;
        let ids: Vec<String> = self.held.values().map(|(id, _)| id.to_string()).collect();
        // Only a takeover ends a job whose result is held.
        let of = format!(
            "OLD.id IN ({}) AND ifnull(OLD.lease_token_hash, '') NOT LIKE '{}%'",
            ids.join(", "),
            ci_runners::VOID_LEASE
        );
        let when = if all { "TRUE" } else { &of };
        // At once, or a held result would slip through. A connection may still know the last trigger, so each
        // has a name of its own.
        let last = self.triggers;
        self.triggers += 1;
        let change = format!(
            "BEGIN IMMEDIATE;
             DROP TRIGGER IF EXISTS refuse_{last};
             CREATE TRIGGER refuse_{} BEFORE UPDATE OF status ON sandbox_jobs WHEN {when}
                 BEGIN SELECT RAISE(ABORT, 'refused by the test'); END;
             COMMIT",
            self.triggers
        );
        let db = &self.f.state.db;
        db.execute_unprepared(&change).await.unwrap();
    }

    /// Waits until the server drops the results of jobs that the runner has lost meanwhile.
    async fn end_held(&mut self, expected: &Shown, at: &str) {
        let lost = |job: &usize| {
            let row = &expected[&job.to_string()];
            !row.starts_with("running") || row.starts_with("running 0 ")
        };
        let lost: Vec<usize> = self.held.keys().copied().filter(lost).collect();
        if lost.is_empty() {
            return;
        }
        for job in lost {
            let taken = self.held.remove(&job).unwrap().1.await.unwrap();
            assert!(
                taken,
                "the server refuses the result that it had before {at}"
            );
        }
        // The job may run again, and end.
        self.refuse(self.refusing).await;
    }

    async fn set_rights(&self, runner: usize, right: &str) {
        let (db, runner) = (&self.f.state.db, &self.remote[runner]);
        if right == "gone" {
            assert!(
                ci_runners::delete_runner(db, &runner.id, None)
                    .await
                    .unwrap()
            );
            return;
        }
        assert!(
            ci_runners::set_runner_enabled(db, &runner.id, None, right != "paused")
                .await
                .unwrap()
        );
        make_admin(self.f, runner.owner.id.clone(), right != "stopped").await;
    }

    /// What the server shows. The project's deletion takes the audit log along.
    async fn shown(&self) -> Shown {
        let rows = self.rows().await;
        let mut shown: Shown = (1..=5)
            .map(|job| (job.to_string(), "none".into()))
            .collect();
        for (job, row) in &rows {
            let mut text = self.row(*job, row);
            if row.kind == JobKind::Effect {
                text += &format!(" of {}", row.trunk_seq.unwrap());
            }
            shown.insert(job.to_string(), text);
        }
        if self.deleted {
            return shown;
        }
        let builds = rows.values().filter(|row| row.kind == JobKind::Trunk);
        let current = builds.filter_map(|row| row.trunk_seq).max().unwrap_or(0);
        shown.insert("current".into(), current.to_string());
        let sql = "SELECT (3 + CAST(j.job_key AS INTEGER)) || iif(e.action = 'use_unknown', ' unknown', ' used') AS entry
                   FROM secret_audit_events e JOIN sandbox_jobs j ON j.id = e.job_id
                   WHERE e.project_id = ? ORDER BY entry";
        let audit = column(&self.f.state.db, sql, [self.project.as_str().into()]);
        let audit: Vec<String> = audit.await.unwrap();
        shown.insert("audit".into(), audit.join(","));
        shown
    }

    fn row(&self, job: usize, row: &Row) -> String {
        match row.status.as_str() {
            "queued" => format!("queued {} {}", row.tries, row.unconfirmed),
            "running" => {
                let own = row.runner_id.is_none();
                let has = |work: &Work| match (&work.token, &row.lease_token_hash) {
                    (Some(token), Some(hash)) => ci_runners::hash_token(token) == *hash,
                    (None, None) => work.job.id == row.id,
                    _ => false,
                };
                let lease = self
                    .works
                    .iter()
                    .rposition(has)
                    .map_or(0, |index| index + 1);
                let confirmed = own || row.lease_confirmed;
                let lives = own || row.lease_expires_at.unwrap() > now_millis();
                let starts = row.tries - i64::from(!confirmed);
                // The output of a scratch run is not in its row.
                let live = (job == CHECK).then(|| self.f.state.runner_hub.live(row.id));
                let log = match &live {
                    Some(live) => live.as_ref().map(|live| live.run.log.as_str()),
                    None => row.log.as_deref(),
                };
                let log = log.and_then(|log| log.strip_prefix("lease "));
                let log = log.unwrap_or("0");
                format!(
                    "running {lease} {confirmed} {lives} {starts} {} {log}",
                    row.unconfirmed
                )
            }
            over => over.to_owned(),
        }
    }
}

/// Runners of all projects stop with the admin who registered them.
async fn make_admin(f: &ProjectFixture, id: UserId, is_admin: bool) {
    let user = user::ActiveModel {
        id: Unchanged(id),
        is_admin: Set(is_admin),
        ..Default::default()
    };
    user.update(&f.state.db).await.unwrap();
}
