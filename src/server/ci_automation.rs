//! Durable jobs for exact published refs and on-demand Flake page evaluation.

use anyhow::{Context as _, ensure};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr, FromQueryResult};
use sha2::Digest as _;
use std::time::Duration;
use treat::IntoError as _;
use treat::extract::Extract;

use super::ci::{self, CheckStatus, Runner, sql};
use crate::AppState;
use crate::server::auth::SignedIn;
use crate::server::error::ApiError;
use crate::server::nix_cache;
use crate::server::reads::project_path;
use crate::server::storage::{ProjectPath, now_millis};
use crate::server::typeid::{ProjectId, ProposalId};

pub(super) async fn sync_schema(db: &DatabaseConnection) -> Result<(), DbErr> {
    db.execute_raw(sql(
        "CREATE TABLE IF NOT EXISTS sandbox_jobs (
             id INTEGER PRIMARY KEY,
             project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
             kind TEXT NOT NULL CHECK (kind IN ('trunk', 'proposal', 'eval')),
             job_key TEXT NOT NULL,
             commit_id TEXT NOT NULL,
             before_commit TEXT,
             proposal_id TEXT REFERENCES proposals (id) ON DELETE CASCADE,
             proposal_number INTEGER,
             status TEXT NOT NULL DEFAULT 'queued' CHECK (status IN ('queued', 'running', 'passed', 'failed', 'timed_out', 'error')),
             manifest TEXT,
             changes TEXT,
             log TEXT,
             UNIQUE (project_id, kind, job_key)
         )",
        [],
    )).await?;
    for index in [
        "CREATE INDEX IF NOT EXISTS sandbox_jobs_queued ON sandbox_jobs (kind, id) WHERE status = 'queued'",
        "CREATE INDEX IF NOT EXISTS sandbox_jobs_commit ON sandbox_jobs (project_id, commit_id, kind, id)",
        "CREATE INDEX IF NOT EXISTS sandbox_jobs_proposal ON sandbox_jobs (proposal_id, commit_id, id)",
    ] {
        db.execute_raw(sql(index, [])).await?;
    }
    Ok(())
}

pub(super) async fn recover(db: &DatabaseConnection) -> Result<(), DbErr> {
    db.execute_raw(sql(
        "UPDATE sandbox_jobs SET status = 'queued' WHERE status = 'running'",
        [],
    ))
    .await?;
    Ok(())
}

pub(crate) async fn queue_trunk(
    tx: &impl ConnectionTrait,
    project: &ProjectId,
    seq: u64,
    before: Option<&str>,
    after: &str,
) -> Result<(), DbErr> {
    tx.execute_raw(sql(
        "INSERT INTO sandbox_jobs (project_id, kind, job_key, before_commit, commit_id)
         VALUES (?, 'trunk', ?, ?, ?) ON CONFLICT (project_id, kind, job_key) DO NOTHING",
        [
            project.to_string().into(),
            seq.to_string().into(),
            before.into(),
            after.into(),
        ],
    ))
    .await?;
    Ok(())
}

pub(crate) async fn queue_proposal(
    tx: &impl ConnectionTrait,
    project: &ProjectId,
    proposal: &ProposalId,
    number: i32,
    commit: &str,
    base: &str,
    version: i32,
) -> Result<(), DbErr> {
    tx.execute_raw(sql(
        "INSERT INTO sandbox_jobs (project_id, kind, job_key, proposal_id, proposal_number, commit_id, before_commit)
         VALUES (?, 'proposal', ?, ?, ?, ?, ?) ON CONFLICT (project_id, kind, job_key) DO NOTHING",
        [project.to_string().into(), format!("{proposal}:{version}").into(), proposal.to_string().into(), number.into(), commit.into(), base.into()],
    )).await?;
    Ok(())
}

#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy)]
pub enum EvaluationStatus {
    Disabled,
    Queued,
    Running,
    Passed,
    Failed,
    TimedOut,
    Error,
}

impl From<CheckStatus> for EvaluationStatus {
    fn from(value: CheckStatus) -> Self {
        match value {
            CheckStatus::Queued => Self::Queued,
            CheckStatus::Running => Self::Running,
            CheckStatus::Passed => Self::Passed,
            CheckStatus::Failed => Self::Failed,
            CheckStatus::TimedOut => Self::TimedOut,
            CheckStatus::Error => Self::Error,
        }
    }
}

#[treat::schema]
pub struct FlakeOutput {
    pub kind: String,
    pub system: Option<String>,
    pub name: String,
    pub derivation: Option<String>,
    /// Apps do not have a derivation; their evaluated program identifies the output.
    pub fingerprint: Option<String>,
}

#[treat::schema(rename_all = "snake_case")]
#[derive(Debug, PartialEq, Eq)]
pub enum Change {
    Added,
    Modified,
    Removed,
}

#[treat::schema]
pub struct FlakeChange {
    pub kind: String,
    pub system: Option<String>,
    pub name: String,
    pub change: Change,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Manifest {
    description: Option<String>,
    outputs: Vec<FlakeOutput>,
}

#[treat::schema]
pub struct FlakeEvaluation {
    pub status: EvaluationStatus,
    pub description: Option<String>,
    pub outputs: Vec<FlakeOutput>,
    /// Null for on-demand evaluation or if the old tree could not be evaluated.
    pub changes: Option<Vec<FlakeChange>>,
    pub log: Option<String>,
}

#[derive(FromQueryResult)]
struct StoredEvaluation {
    status: CheckStatus,
    manifest: Option<String>,
    changes: Option<String>,
    log: Option<String>,
}

// An offline-only evaluation failure must not keep the new fetch-enabled evaluator from
// seeing this exact revision. Successful manifests and the history of push jobs remain valid.
fn evaluation_key(commit: &str) -> String {
    format!("fetch-v1:{commit}")
}

async fn recorded(
    db: &DatabaseConnection,
    project: &str,
    commit: &str,
) -> Result<Option<StoredEvaluation>, DbErr> {
    StoredEvaluation::find_by_statement(sql(
        "SELECT status, manifest, changes, log FROM sandbox_jobs
         WHERE project_id = ? AND commit_id = ?
         AND (kind = 'trunk' OR (kind = 'eval' AND (job_key = ? OR status = 'passed')))
         ORDER BY kind DESC, id DESC LIMIT 1",
        [project.into(), commit.into(), evaluation_key(commit).into()],
    ))
    .one(db)
    .await
}

/// Report the exact revision's evaluation. First visits queue an evaluation, never a build.
#[treat::rpc(browser)]
pub async fn flake_evaluation(
    state: &AppState,
    _viewer: Extract<SignedIn>,
    path: String,
    commit: String,
    evaluate: bool,
) -> treat::Result<Option<FlakeEvaluation>> {
    let empty = |status, log| {
        Some(FlakeEvaluation {
            status,
            log,
            description: None,
            outputs: Vec::new(),
            changes: None,
        })
    };
    let path = project_path(&path).map_err(ApiError::into_error)?;
    let project = state
        .registry
        .get(&path)
        .await
        .map_err(ApiError::into_error)?;
    let project_id = crate::server::proposals::rows::project_id(&project).to_string();
    let parse_error = || treat::Error::public("Invalid flake evaluation commit");
    if commit.len() != 2 * project.id_len() || commit.bytes().any(|c| c.is_ascii_uppercase()) {
        return Err(parse_error());
    }
    let id = jj_lib::backend::CommitId::try_from_hex(&commit).ok_or_else(parse_error)?;
    if let Some(row) = recorded(&state.db, &project_id, &commit).await? {
        if state.ci.is_none() && matches!(row.status, CheckStatus::Queued | CheckStatus::Running) {
            return Ok(empty(EvaluationStatus::Disabled, None));
        }
        let invalid = |_| treat::Error::public("Could not read the saved flake evaluation");
        let manifest: Manifest = row
            .manifest
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(invalid)?
            .unwrap_or_default();
        let changes = row
            .changes
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(invalid)?;
        return Ok(Some(FlakeEvaluation {
            status: row.status.into(),
            description: manifest.description,
            outputs: manifest.outputs,
            changes,
            log: row.log,
        }));
    }
    if !evaluate {
        return Ok(None);
    }
    if state.ci.is_none() {
        return Ok(empty(EvaluationStatus::Disabled, None));
    }
    let snapshot = state
        .registry
        .snapshot(&path, None)
        .await
        .map_err(ApiError::into_error)?;
    let flake = jj_lib::repo_path::RepoPathBuf::from_internal_string("flake.nix")
        .expect("valid flake path");
    use crate::server::repo::files::{EntryKind, PathRead};
    if !matches!(snapshot.read_path(&id, &flake, Some(1)).await.map_err(ApiError::into_error)?, PathRead::File(file) if file.kind == EntryKind::File)
    {
        return Ok(empty(
            EvaluationStatus::Error,
            Some("This revision has no regular flake.nix.".into()),
        ));
    }
    // Page visits cannot occupy an unlimited fraction of the queue. Push jobs are not dropped.
    let inserted = state
        .db
        .execute_raw(sql(
            "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id)
         SELECT ?1, 'eval', ?3, ?2
         WHERE NOT EXISTS (
             SELECT 1 FROM sandbox_jobs WHERE project_id = ?1 AND commit_id = ?2
             AND (kind = 'trunk' OR (kind = 'eval' AND (job_key = ?3 OR status = 'passed')))
         )
         AND (SELECT count(*) FROM sandbox_jobs WHERE kind = 'eval' AND status = 'queued') < 32
         ON CONFLICT (project_id, kind, job_key) DO NOTHING",
            [
                project_id.as_str().into(),
                commit.as_str().into(),
                evaluation_key(&commit).into(),
            ],
        ))
        .await?;
    if inserted.rows_affected() == 0 && recorded(&state.db, &project_id, &commit).await?.is_none() {
        return Ok(empty(
            EvaluationStatus::Error,
            Some("The evaluation queue is full. Reload this page to try again.".into()),
        ));
    }
    Ok(empty(EvaluationStatus::Queued, None))
}

#[derive(FromQueryResult)]
struct Job {
    id: i64,
    kind: String,
    path: String,
    commit_id: String,
    before_commit: Option<String>,
    proposal_id: Option<String>,
    proposal_number: Option<i64>,
}

pub(crate) fn spawn(state: &AppState) {
    let Some(runner) = state.ci.clone() else {
        return;
    };
    let state = state.clone();
    tokio::spawn(async move {
        loop {
            match run_next(&state, &runner).await {
                Ok(true) => continue,
                Ok(false) => (),
                Err(error) => tracing::error!(%error, "sandbox job queue failed"),
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    });
}

async fn run_next(state: &AppState, runner: &std::sync::Arc<Runner>) -> Result<bool, DbErr> {
    let Some(job) = Job::find_by_statement(sql(
        "SELECT s.id, s.kind, p.path, s.commit_id, s.before_commit, s.proposal_id, s.proposal_number
         FROM sandbox_jobs s JOIN projects p ON p.id = s.project_id WHERE s.id = coalesce(
             (SELECT min(id) FROM sandbox_jobs WHERE kind IN ('trunk', 'proposal') AND status = 'queued'),
             (SELECT id FROM sandbox_jobs WHERE kind = 'eval' AND status = 'queued' ORDER BY id LIMIT 1)
         )",
        [],
    )).one(&state.db).await? else { return Ok(false) };
    let Ok(_permit) = runner.slot.acquire().await else {
        return Ok(false);
    };
    let claimed = state
        .db
        .execute_raw(sql(
            "UPDATE sandbox_jobs SET status = 'running' WHERE id = ? AND status = 'queued'",
            [job.id.into()],
        ))
        .await?;
    if claimed.rows_affected() == 0 {
        return Ok(true);
    }
    let mut result = execute(state, runner, &job).await.unwrap_or_else(|error| {
        tracing::warn!(job = job.id, path = %job.path, commit = %job.commit_id, error = %format!("{error:#}"), "sandbox job failed");
        Outcome::without_manifest(CheckStatus::Error, error.to_string())
    });
    const TRUNCATED: &str = "[Earlier output truncated]\n";
    if result.log.len() > ci::MAX_LOG_BYTES {
        let cut = result
            .log
            .ceil_char_boundary(result.log.len() - ci::MAX_LOG_BYTES + TRUNCATED.len());
        result.log.replace_range(..cut, TRUNCATED);
    }
    state
        .db
        .execute_raw(sql(
            "UPDATE sandbox_jobs SET status = ?, manifest = ?, changes = ?, log = ? WHERE id = ?",
            [
                sea_orm::ActiveEnum::to_value(&result.status).into(),
                result.manifest.into(),
                result.changes.into(),
                result.log.into(),
                job.id.into(),
            ],
        ))
        .await?;
    Ok(true)
}

struct Outcome {
    status: CheckStatus,
    manifest: Option<String>,
    changes: Option<String>,
    log: String,
}

impl Outcome {
    fn without_manifest(status: CheckStatus, log: String) -> Self {
        Self {
            status,
            log,
            manifest: None,
            changes: None,
        }
    }
}

async fn execute(
    state: &AppState,
    runner: &std::sync::Arc<Runner>,
    job: &Job,
) -> anyhow::Result<Outcome> {
    let path = ProjectPath::parse(&job.path).context("Invalid sandbox project path")?;
    if let Some(proposal) = &job.proposal_id {
        let number = job
            .proposal_number
            .context("Missing sandbox proposal number")?;
        let base = job
            .before_commit
            .as_deref()
            .context("Missing proposal check base")?;
        ensure!(
            ci::claim(&state.db, proposal, &job.commit_id, base).await?,
            "Sandbox check slot is busy"
        );
        let updates = ci::live_updates(runner, job.path.clone(), number, &job.commit_id);
        let status = ci::run(
            state.clone(),
            runner.clone(),
            path,
            proposal.clone(),
            job.commit_id.clone(),
            updates,
        )
        .await;
        // Proposal state and its live log are finalized in proposal_ci_runs.
        return Ok(Outcome::without_manifest(status, String::new()));
    }
    run_flake(state, runner, &path, job).await
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn run_flake(
    state: &AppState,
    runner: &Runner,
    path: &ProjectPath,
    job: &Job,
) -> anyhow::Result<Outcome> {
    let trunk = job.kind == "trunk";
    let mut log = String::new();
    let before = if let Some(commit) = job.before_commit.as_deref() {
        match evaluate_baseline(state, runner, path, commit).await {
            Ok(manifest) => Some(manifest),
            Err(error) => {
                log = format!(
                    "Could not evaluate the previous revision. Building all local packages.\n{error:#}\n"
                );
                None
            }
        }
    } else {
        None
    };
    let empty = Manifest::default();
    let baseline = if trunk && job.before_commit.is_none() {
        Some(&empty)
    } else {
        before.as_ref()
    };
    let temp = ci::export_source(state, path, &job.commit_id).await?;
    let source = temp.path().join("source");
    if !has_flake(&source)? {
        return Ok(Outcome {
            status: CheckStatus::Passed,
            manifest: Some(serde_json::to_string(&empty)?),
            changes: baseline
                .map(|old| serde_json::to_string(&compare(old, &empty)))
                .transpose()?,
            log: "No flake.nix at this revision; no packages or checks to run.".into(),
        });
    }
    let vm = ci::start_guest(runner, &source).await?;
    let result = async {
        let manifest = match evaluate(&vm.vm).await {
            Ok((manifest, diagnostic)) => {
                log.push_str(&diagnostic);
                manifest
            }
            Err((status, error)) => {
                log.push_str(&error);
                // Checks still run if manifest evaluation fails for one output. Never guess a diff.
                if trunk && status != CheckStatus::TimedOut {
                    let (_, checks, _) = ci::check_guest(runner, &vm, &[], None).await;
                    log.push_str("\n\nChecks:\n");
                    log.push_str(&checks);
                }
                return Ok(Outcome::without_manifest(status, log));
            }
        };
        let changes = baseline.map(|old| compare(old, &manifest));
        let status = if trunk {
            let packages = packages_to_build(&manifest, changes.as_deref());
            log.push_str(&format!(
                "Building {} changed local derivation(s) and running flake checks.\n",
                packages.len()
            ));
            let (status, checks, _) = ci::check_guest(runner, &vm, &packages, None).await;
            log.push_str(&checks);
            // A trunk build records the outputs it published for the exact commit, so a release
            // of this commit can pin them as package downloads.
            if status == CheckStatus::Passed && !packages.is_empty() {
                let (cache_log, published) = publish_cache(state, &vm.vm, path, &packages).await;
                log.push_str(&cache_log);
                match record_published(state, path, &job.commit_id, &manifest, &published).await {
                    Ok(()) => {}
                    Err(error) => log.push_str(&format!(
                        "\nNix binary cache: could not record the build's outputs: {error:#}"
                    )),
                }
            }
            status
        } else {
            CheckStatus::Passed
        };
        Ok(Outcome {
            status,
            manifest: Some(serde_json::to_string(&manifest)?),
            changes: changes
                .map(|changes| serde_json::to_string(&changes))
                .transpose()?,
            log,
        })
    }
    .await;
    vm.kill().await;
    result
}

/// A store path a trunk build published: enough to pin it as a release download.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
struct Published {
    store_path: String,
    nar_hash: String,
    nar_sha256: String,
    nar_size: i64,
    deriver: Option<String>,
}

/// Exports the built packages and their runtime closures from the guest and publishes them to
/// the project's Nix binary cache. Every entry is re-validated on the host (hash, size,
/// references), then signed; a failure is reported in the build log, never silently. Returns the
/// log and the entries that were published.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn publish_cache(
    state: &AppState,
    guest: &playpen::Sandbox,
    path: &ProjectPath,
    packages: &[&str],
) -> (String, Vec<Published>) {
    use std::fmt::Write as _;
    let mut log = String::new();
    let bundle = match ci::export_cache(
        guest,
        packages,
        nix_cache::MAX_BUNDLE_BYTES,
        Duration::from_secs(180),
    )
    .await
    {
        Ok(bytes) => bytes,
        Err(error) => {
            let _ = writeln!(log, "\nNix binary cache: export failed: {error:#}");
            return (log, Vec::new());
        }
    };
    let bundle = match nix_cache::parse_bundle(&bundle) {
        Ok(bundle) => bundle,
        Err(error) => {
            let _ = writeln!(log, "\nNix binary cache: export rejected: {error:#}");
            return (log, Vec::new());
        }
    };
    let count = bundle.entries.len();
    let project = match state.registry.get(path).await {
        Ok(project) => project,
        Err(error) => {
            let _ = writeln!(log, "\nNix binary cache: {error}");
            return (log, Vec::new());
        }
    };
    let mut entries = Vec::with_capacity(count);
    for (export, nar) in bundle.entries {
        match nix_cache::publish(
            &project.storage,
            &state.nix_cache,
            project.id,
            &export,
            &nar,
        )
        .await
        {
            Ok(()) => entries.push(Published {
                store_path: export.store_path,
                nar_hash: export.nar_hash,
                nar_sha256: hex::encode(sha2::Sha256::digest(&nar)),
                nar_size: export.nar_size as i64,
                deriver: export.deriver,
            }),
            Err(error) => {
                let _ = writeln!(
                    log,
                    "\nNix binary cache: could not publish {}: {error:#}",
                    export.store_path
                );
            }
        }
    }
    let _ = writeln!(
        log,
        "\nNix binary cache: published {} of {count} store path(s).",
        entries.len()
    );
    (log, entries)
}

/// Records the outputs of `manifest`'s packages in `published` as this commit's builds, keyed by
/// attribute and system. Only a top-level package output is recorded: its deriver is the
/// manifest output's derivation, so runtime-closure entries (which share no such deriver) are
/// skipped.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn record_published(
    state: &AppState,
    path: &ProjectPath,
    commit: &str,
    manifest: &Manifest,
    published: &[Published],
) -> anyhow::Result<()> {
    use anyhow::Context as _;
    let project = state.registry.get(path).await?;
    let mut builds = Vec::new();
    for output in &manifest.outputs {
        let (Some(system), Some(derivation)) =
            (output.system.as_deref(), output.derivation.as_deref())
        else {
            continue;
        };
        if output.kind != "packages" {
            continue;
        }
        let Some(entry) = published
            .iter()
            .find(|entry| entry.deriver.as_deref() == Some(derivation))
        else {
            continue;
        };
        builds.push(crate::server::storage::BuildArtifact {
            kind: output.kind.clone(),
            attr: output.name.clone(),
            system: system.to_owned(),
            store_path: entry.store_path.clone(),
            nar_hash: entry.nar_hash.clone(),
            nar_sha256: entry.nar_sha256.clone(),
            nar_size: entry.nar_size,
        });
    }
    if builds.is_empty() {
        return Ok(());
    }
    project
        .storage
        .record_builds(project.id, commit, &builds, now_millis())
        .await
        .context("record the build's outputs")
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
async fn run_flake(_: &AppState, _: &Runner, _: &ProjectPath, _: &Job) -> anyhow::Result<Outcome> {
    anyhow::bail!("Sandbox CI requires x86_64 Linux")
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn has_flake(source: &std::path::Path) -> anyhow::Result<bool> {
    match source.join("flake.nix").symlink_metadata() {
        Ok(meta) => {
            ensure!(meta.is_file(), "The root flake.nix is not a regular file");
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn evaluate_baseline(
    state: &AppState,
    runner: &Runner,
    path: &ProjectPath,
    commit: &str,
) -> anyhow::Result<Manifest> {
    let temp = ci::export_source(state, path, commit).await?;
    let source = temp.path().join("source");
    if !has_flake(&source)? {
        return Ok(Manifest::default());
    }
    // Use the same mount path as the new revision: the path participates in Nix identities.
    let vm = ci::start_guest(runner, &source).await?;
    let result = evaluate(&vm.vm)
        .await
        .map(|(manifest, _)| manifest)
        .map_err(|(_, log)| anyhow::anyhow!(log));
    vm.kill().await;
    result
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn evaluate(vm: &playpen::Sandbox) -> Result<(Manifest, String), (CheckStatus, String)> {
    const MAX_MANIFEST_BYTES: usize = 1 << 20;
    const EVAL_TIMEOUT: Duration = Duration::from_secs(60);
    let mut log = std::collections::VecDeque::new();
    let mut truncated = false;
    let eval = tokio::time::timeout(EVAL_TIMEOUT, async {
        let mut process = vm
            .exec(
                ["/bin/shelter-ci-eval", "/source"],
                playpen::ExecOptions::default(),
            )
            .await?;
        let mut output = Vec::new();
        while let Some(event) = process.next().await? {
            match event {
                playpen::Output::Stdout(bytes) => {
                    ensure!(
                        output.len() + bytes.len() <= MAX_MANIFEST_BYTES,
                        "Flake output exceeds 1 MiB"
                    );
                    output.extend_from_slice(&bytes);
                }
                playpen::Output::Stderr(bytes) => ci::append_log(&mut log, &mut truncated, &bytes),
            }
        }
        Ok::<_, anyhow::Error>((output, process.status().and_then(|status| status.code)))
    })
    .await;
    let diagnostic = ci::render_log(&mut log, truncated);
    let failure = |status, message: String| {
        (
            status,
            if diagnostic.is_empty() {
                message
            } else {
                format!("{message}\n{diagnostic}")
            },
        )
    };
    match eval {
        Ok(Ok((output, Some(0)))) => {
            let manifest = parse_manifest(&output)
                .map_err(|error| failure(CheckStatus::Error, error.to_string()))?;
            Ok((manifest, diagnostic))
        }
        Ok(Ok((_, Some(125..=127) | None))) => Err(failure(
            CheckStatus::Error,
            "Could not start the flake evaluator.".into(),
        )),
        Ok(Ok(_)) => Err(failure(
            CheckStatus::Failed,
            "Nix could not evaluate this revision.".into(),
        )),
        Ok(Err(error)) => Err(failure(CheckStatus::Error, error.to_string())),
        Err(_) => Err(failure(
            CheckStatus::TimedOut,
            "Flake evaluation timed out after 60 seconds.".into(),
        )),
    }
}

fn output_key(output: &FlakeOutput) -> (&str, Option<&str>, &str) {
    (&output.kind, output.system.as_deref(), &output.name)
}

fn parse_manifest(bytes: &[u8]) -> anyhow::Result<Manifest> {
    let mut manifest: Manifest = serde_json::from_slice(bytes)
        .map_err(|error| anyhow::anyhow!("Invalid flake output manifest: {error}"))?;
    // Bound both the DOM size and the later argv. Never pass arbitrary guest strings as options.
    ensure!(
        manifest.outputs.len() <= 1024,
        "Flake exposes more than 1024 outputs"
    );
    for output in &manifest.outputs {
        ensure!(
            output.kind.len() <= 64
                && output.name.len() <= 256
                && output.system.as_ref().is_none_or(|s| s.len() <= 64),
            "Invalid flake output name"
        );
        if let Some(drv) = output.derivation.as_deref() {
            ensure!(valid_drv(drv), "Invalid derivation path in flake output");
        } else {
            ensure!(
                output.kind != "packages",
                "Flake package has no derivation path"
            );
        }
    }
    ensure!(
        manifest
            .description
            .as_ref()
            .is_none_or(|s| s.len() <= 4096),
        "Flake description exceeds 4 KiB"
    );
    manifest
        .outputs
        .sort_unstable_by(|a, b| output_key(a).cmp(&output_key(b)));
    ensure!(
        !manifest
            .outputs
            .windows(2)
            .any(|pair| output_key(&pair[0]) == output_key(&pair[1])),
        "Duplicate flake output"
    );
    Ok(manifest)
}

fn valid_drv(value: &str) -> bool {
    let Some(base) = value
        .strip_prefix("/nix/store/")
        .and_then(|s| s.strip_suffix(".drv"))
    else {
        return false;
    };
    let Some((hash, name)) = base.split_once('-') else {
        return false;
    };
    hash.len() == 32
        && hash
            .bytes()
            .all(|c| b"0123456789abcdfghijklmnpqrsvwxyz".contains(&c))
        && !name.is_empty()
        && name.len() <= 180
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"+-._?=".contains(&c))
}

fn compare(old: &Manifest, new: &Manifest) -> Vec<FlakeChange> {
    use std::collections::BTreeMap;
    let before: BTreeMap<_, _> = old
        .outputs
        .iter()
        .map(|o| {
            (
                output_key(o),
                o.derivation.as_deref().or(o.fingerprint.as_deref()),
            )
        })
        .collect();
    let after: BTreeMap<_, _> = new
        .outputs
        .iter()
        .map(|o| {
            (
                output_key(o),
                o.derivation.as_deref().or(o.fingerprint.as_deref()),
            )
        })
        .collect();
    let entry = |(kind, system, name): (&str, Option<&str>, &str), change| FlakeChange {
        kind: kind.to_owned(),
        system: system.map(str::to_owned),
        name: name.to_owned(),
        change,
    };
    let mut result = Vec::new();
    for (&key, drv) in &after {
        match before.get(&key) {
            None => result.push(entry(key, Change::Added)),
            Some(previous) if previous != drv => result.push(entry(key, Change::Modified)),
            Some(_) => (),
        }
    }
    for &key in before.keys().filter(|key| !after.contains_key(*key)) {
        result.push(entry(key, Change::Removed));
    }
    result
        .sort_unstable_by(|a, b| (&a.kind, &a.system, &a.name).cmp(&(&b.kind, &b.system, &b.name)));
    result
}

fn packages_to_build<'a>(manifest: &'a Manifest, changes: Option<&[FlakeChange]>) -> Vec<&'a str> {
    let changed: Option<std::collections::HashSet<_>> = changes.map(|changes| {
        changes
            .iter()
            .filter(|change| {
                change.kind == "packages"
                    && change.system.as_deref() == Some("x86_64-linux")
                    && change.change != Change::Removed
            })
            .map(|change| change.name.as_str())
            .collect()
    });
    let mut packages: Vec<_> = manifest
        .outputs
        .iter()
        .filter(|output| {
            output.kind == "packages"
                && output.system.as_deref() == Some("x86_64-linux")
                && changed
                    .as_ref()
                    .is_none_or(|names| names.contains(output.name.as_str()))
        })
        .filter_map(|output| output.derivation.as_deref())
        .collect();
    packages.sort_unstable();
    packages.dedup();
    packages
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(packages: &[(&str, &str, &str)]) -> Manifest {
        Manifest {
            description: None,
            outputs: packages
                .iter()
                .map(|(system, name, derivation)| FlakeOutput {
                    kind: "packages".into(),
                    system: Some((*system).into()),
                    name: (*name).into(),
                    derivation: Some((*derivation).into()),
                    fingerprint: None,
                })
                .collect(),
        }
    }

    #[test]
    fn changes_use_derivation_identity_and_build_only_added_or_changed_local_packages() {
        let linux = "x86_64-linux";
        let old = manifest(&[
            (linux, "tool", "old"),
            (linux, "stable", "same"),
            (linux, "removed", "gone"),
        ]);
        let new = manifest(&[
            (linux, "tool", "new"),
            (linux, "stable", "same"),
            (linux, "alias", "new"),
            ("aarch64-linux", "cross", "cross"),
        ]);
        let changes = compare(&old, &new);
        assert_eq!(
            changes
                .iter()
                .map(|change| (&*change.name, &change.change))
                .collect::<Vec<_>>(),
            vec![
                ("cross", &Change::Added),
                ("alias", &Change::Added),
                ("removed", &Change::Removed),
                ("tool", &Change::Modified),
            ]
        );
        assert_eq!(packages_to_build(&new, Some(&changes)), ["new"]);
        assert_eq!(
            packages_to_build(&new, Some(&compare(&new, &new))),
            Vec::<&str>::new()
        );
        assert_eq!(packages_to_build(&new, None), ["new", "same"]);
    }

    #[test]
    fn decodes_the_guest_manifest_with_nullable_fields() {
        let data = br#"{"description":null,"outputs":[
            {"kind":"packages","system":"x86_64-linux","name":"default",
             "derivation":"/nix/store/00000000000000000000000000000000-demo.drv","fingerprint":null},
            {"kind":"apps","system":"x86_64-linux","name":"default","derivation":null,
             "fingerprint":"/nix/store/00000000000000000000000000000000-demo/bin/demo"}
        ]}"#;
        let manifest = parse_manifest(data).unwrap();
        assert_eq!(
            packages_to_build(&manifest, None),
            ["/nix/store/00000000000000000000000000000000-demo.drv"]
        );
        assert_eq!(
            manifest.outputs[0].fingerprint.as_deref(),
            Some("/nix/store/00000000000000000000000000000000-demo/bin/demo")
        );
    }

    #[test]
    fn guest_output_cannot_inject_a_build_option_or_output_selector() {
        for path in [
            "--impure",
            "/nix/store/00000000000000000000000000000000-demo.drv^*",
            "/nix/store/00000000000000000000000000000000-../demo.drv",
        ] {
            let bytes =
                serde_json::to_vec(&manifest(&[("x86_64-linux", "invalid", path)])).unwrap();
            assert!(parse_manifest(&bytes).is_err(), "accepted {path}");
        }
    }
}
