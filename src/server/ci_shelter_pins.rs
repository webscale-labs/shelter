//! Resolving, authorizing, and exporting Shelter-hosted `flake.lock` / Tack Git inputs (C2 of
//! `agent-docs/combined-checks.md`).
//!
//! A locked `type = "git"` input targeting this server's origin is exported directly from Shelter's
//! storage as a pinned tree verified against its `narHash` inside the offline VM. A private target
//! project's tree is exported only when its maintainers granted explicit access to the consuming
//! project in `project_input_grants`; without the grant, checks fail without revealing the private
//! project's name.
//!
//! This is also the one place that decides which inputs of a commit a job fetches with the project's
//! credentials ([`job_inputs`]), and who may see what a job got out of them ([`OutputAudience`]).

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::LazyLock;

use anyhow::{Context as _, bail};
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPathBuf;
use parking_lot::Mutex;
use sea_orm::{
    ColumnTrait as _, ConnectionTrait, DatabaseConnection, DbErr, EntityTrait as _,
    QueryFilter as _,
};
use sha2::{Digest as _, Sha256};
use shelter_proto::host_pattern;
use shelter_proto::pins::{self as shared_pins, ExtraFetchHost, ShelterPin, SourcePins};
use tokio::sync::Semaphore;

use crate::AppState;
use crate::server::access;
use crate::server::ci::{self, Checkout};
use crate::server::entities::{project, project_input_grant, user};
use crate::server::enums::ProjectVisibility;
use crate::server::error::{ApiError, ApiResult};
use crate::server::fetch_hosts;
use crate::server::lock_update;
use crate::server::projects;
use crate::server::query::statement;
use crate::server::repo::files::{EntryKind, PathRead};
use crate::server::repo::snapshot::Snapshot;
use crate::server::secrets::{self, ProjectFetchCredentials};
use crate::server::storage::{ProjectId as StorageProjectId, now_millis};
use crate::server::typeid::{ProjectId, UserId};

/// Standard refusal when a flake pins a private Shelter project without an input grant.
pub(crate) const PRIVATE_INPUT_DENIED: &str =
    "Pins a commit of a private project that hasn't allowed this one";

/// A resolved, authorized Shelter pin ready to export from storage.
#[derive(Clone, Debug)]
pub(crate) struct ResolvedShelterPin {
    pub(crate) target_project_id: ProjectId,
    pub(crate) rev: String,
    pub(crate) nar_hash: String,
}

/// An exported Shelter pinned tree whose temporary directory stays alive as long as `checkout` does.
pub(super) struct ExportedShelterTree {
    pub(super) checkout: Checkout,
    pub(super) nar_hash: String,
}

impl ExportedShelterTree {
    pub(super) fn path(&self) -> PathBuf {
        self.checkout.source()
    }
}

/// Grants `consumer_project_id` permission to export pinned trees from private `target_project_id`.
#[cfg(test)]
pub(crate) async fn grant_input_access(
    state: &AppState,
    target_project_id: &ProjectId,
    consumer_project_id: &ProjectId,
    granted_by: &UserId,
) -> anyhow::Result<()> {
    project_input_grant::Entity::insert(project_input_grant::ActiveModel {
        target_project_id: sea_orm::Set(target_project_id.clone()),
        consumer_project_id: sea_orm::Set(consumer_project_id.clone()),
        granted_by_id: sea_orm::Set(Some(granted_by.clone())),
        created_at: sea_orm::Set(chrono::Utc::now()),
    })
    .on_conflict_do_nothing()
    .exec(&state.db)
    .await?;
    Ok(())
}

/// Revokes `consumer_project_id`'s permission to export pinned trees from `target_project_id`.
#[cfg(test)]
pub(crate) async fn revoke_input_access(
    state: &AppState,
    target_project_id: &ProjectId,
    consumer_project_id: &ProjectId,
) -> anyhow::Result<bool> {
    let res = project_input_grant::Entity::delete_many()
        .filter(project_input_grant::Column::TargetProjectId.eq(target_project_id.clone()))
        .filter(project_input_grant::Column::ConsumerProjectId.eq(consumer_project_id.clone()))
        .exec(&state.db)
        .await?;
    Ok(res.rows_affected > 0)
}

/// Effective visibility of `row` (subprojects inherit their parent's visibility).
async fn effective_visibility(
    state: &AppState,
    row: &project::Model,
) -> Result<ProjectVisibility, DbErr> {
    if let Some(parent_id) = &row.parent_id
        && let Some(parent) = project::Entity::find_by_id(parent_id.clone())
            .one(&state.db)
            .await?
    {
        return Ok(parent.visibility);
    }
    Ok(row.visibility)
}

/// Returns true if `consumer_project` is allowed to read/export commits from `target` (always
/// true for non-private targets and self-references; requires an explicit `project_input_grants`
/// row for private targets).
pub(crate) async fn consumer_allowed_private_target(
    state: &AppState,
    consumer_project: &ProjectId,
    target: &project::Model,
) -> anyhow::Result<bool> {
    if target.id == *consumer_project {
        return Ok(true);
    }
    if effective_visibility(state, target).await? != ProjectVisibility::Private {
        return Ok(true);
    }
    // Subprojects follow their parent's grants, as they follow its visibility.
    let grant_target = target
        .parent_id
        .clone()
        .unwrap_or_else(|| target.id.clone());
    let grant = project_input_grant::Entity::find_by_id((grant_target, consumer_project.clone()))
        .one(&state.db)
        .await?;
    Ok(grant.is_some())
}

/// Resolves and authorizes every `ShelterPin` for `consumer_project`.
pub(crate) async fn resolve_shelter_pins(
    state: &AppState,
    consumer_project: &ProjectId,
    pins: &[ShelterPin],
) -> anyhow::Result<Vec<ResolvedShelterPin>> {
    let mut resolved = Vec::with_capacity(pins.len());
    for pin in pins {
        let Some(target) = project::Entity::find()
            .filter(project::Column::Path.eq(&pin.project_path))
            .one(&state.db)
            .await?
        else {
            bail!("{PRIVATE_INPUT_DENIED}");
        };
        if !consumer_allowed_private_target(state, consumer_project, &target).await? {
            bail!("{PRIVATE_INPUT_DENIED}");
        }
        resolved.push(ResolvedShelterPin {
            target_project_id: target.id,
            rev: pin.rev.clone(),
            nar_hash: pin.nar_hash.clone(),
        });
    }
    Ok(resolved)
}

/// Exports every pin into a temporary directory for a local VM.
pub(super) async fn export_shelter_trees(
    state: &AppState,
    pins: &[ResolvedShelterPin],
) -> anyhow::Result<Vec<ExportedShelterTree>> {
    let mut exported = Vec::with_capacity(pins.len());
    for pin in pins {
        let checkout = ci::export_source(state, &pin.target_project_id, &pin.rev)
            .await
            .context("could not export Shelter-hosted flake input commit")?;
        exported.push(ExportedShelterTree {
            checkout,
            nar_hash: pin.nar_hash.clone(),
        });
    }
    Ok(exported)
}

/// Why the locks of a commit gave no pins.
enum LockError {
    /// No job can use them. The text is about files that every reader of the commit can read.
    Unusable(String),
    Internal(ApiError),
}

impl From<LockError> for anyhow::Error {
    fn from(error: LockError) -> Self {
        match error {
            LockError::Unusable(reason) => anyhow::anyhow!(reason),
            LockError::Internal(error) => error.into(),
        }
    }
}

/// A project, one of its commits, and the hosts that it allows, on which its pins depend.
type PinsKey = (ProjectId, CommitId, Vec<(String, bool)>);

/// What [`parse_locks`] made of the locks of commits, as pages ask for the same ones again and again.
/// A commit never changes, but one that isn't here can still be pushed, so what goes wrong before
/// its locks are read is never kept.
static COMMIT_PINS: LazyLock<Mutex<HashMap<PinsKey, Result<SourcePins, String>>>> =
    LazyLock::new(Default::default);

const MAX_COMMIT_PINS: usize = 128;

/// Longest reason that [`COMMIT_PINS`] keeps, as it can quote the file.
const MAX_KEPT_REASON: usize = 4096;

/// Lets only some locks be read at once: anyone can ask for any commit, and other work needs the
/// blocking threads, too.
static READING_LOCKS: Semaphore = Semaphore::const_new(4);

/// The pins that the lock files of `commit` lead to, which a job for it fetches. The locks list the
/// inputs of inputs too.
async fn commit_pins(
    state: &AppState,
    snapshot: &Snapshot,
    commit: &CommitId,
    extra_hosts: &[ExtraFetchHost],
) -> Result<SourcePins, LockError> {
    let hosts = extra_hosts
        .iter()
        .map(|host| (host.host.clone(), host.allow_private));
    let project = crate::server::proposals::rows::project_id(snapshot.project());
    let key = (project, commit.clone(), hosts.collect());
    let known = || COMMIT_PINS.lock().get(&key).cloned();
    if let Some(known) = known() {
        return known.map_err(LockError::Unusable);
    }
    let closed = |error| LockError::Internal(ApiError::internal(error));
    let _permit = READING_LOCKS.acquire().await.map_err(closed)?;
    // Another request may have read it meanwhile.
    if let Some(known) = known() {
        return known.map_err(LockError::Unusable);
    }
    let files = read_locks(snapshot, commit).await?;
    let parsed = parse_locks(state, files, extra_hosts).await;
    let parsed = parsed.map_err(LockError::Internal)?;
    let long = |reason: &String| reason.len() > MAX_KEPT_REASON;
    if !parsed.as_ref().is_err_and(long) {
        let mut pins = COMMIT_PINS.lock();
        if pins.len() >= MAX_COMMIT_PINS {
            pins.clear();
        }
        pins.insert(key, parsed.clone());
    }
    parsed.map_err(LockError::Unusable)
}

/// The lock files, and what Tack needs beside its own, by path; `None` for one that isn't there.
type LockFiles = [(&'static str, Option<Vec<u8>>); 3];

async fn read_locks(snapshot: &Snapshot, commit: &CommitId) -> Result<LockFiles, LockError> {
    let read = async |path: &str| -> Result<Option<Vec<u8>>, LockError> {
        let repo_path = RepoPathBuf::from_internal_string(path)
            .map_err(|error| LockError::Internal(ApiError::internal(error)))?;
        let read = snapshot
            .read_path(commit, &repo_path, Some(shared_pins::MAX_LOCK_FILE_BYTES))
            .await;
        match read {
            Ok(PathRead::Missing) => Ok(None),
            Ok(PathRead::File(file)) if file.kind == EntryKind::File && !file.truncated => {
                Ok(Some(file.bytes.to_vec()))
            }
            Ok(_) => Err(LockError::Unusable(format!(
                "{path} is not a regular file of at most {} bytes",
                shared_pins::MAX_LOCK_FILE_BYTES
            ))),
            Err(error) => {
                let error = ApiError::from(error);
                Err(if error.status.is_server_error() {
                    LockError::Internal(error)
                } else {
                    LockError::Unusable(error.message)
                })
            }
        }
    };
    Ok([
        ("flake.lock", read("flake.lock").await?),
        (".tack/pins.lock.json", read(".tack/pins.lock.json").await?),
        (".tack/pins.toml", read(".tack/pins.toml").await?),
    ])
}

/// The pins of `files`, or why no job can use them, which depends on nothing else.
async fn parse_locks(
    state: &AppState,
    files: LockFiles,
    extra_hosts: &[ExtraFetchHost],
) -> ApiResult<Result<SourcePins, String>> {
    if files[..2].iter().all(|(_, bytes)| bytes.is_none()) {
        return Ok(Ok(SourcePins::default()));
    }
    let origin = state.auth_runtime.origin.clone();
    let extra_hosts = extra_hosts.to_vec();
    let parsed = tokio::task::spawn_blocking(move || {
        let dir = tempfile::Builder::new()
            .prefix("shelter-lock-read-")
            .tempdir()?;
        std::fs::create_dir(dir.path().join(".tack"))?;
        for (path, bytes) in files {
            if let Some(bytes) = bytes {
                std::fs::write(dir.path().join(path), bytes)?;
            }
        }
        std::io::Result::Ok(shared_pins::extract_source_pins_with_options(
            dir.path(),
            None,
            Some(&origin),
            &extra_hosts,
        ))
    });
    let parsed = parsed.await.map_err(ApiError::internal)?;
    let parsed = parsed.map_err(ApiError::internal)?;
    Ok(parsed.map_err(|error| format!("{error:#}")))
}

/// The projects on this server that the locks of `commit` pin: none if no job can use the locks.
pub(crate) async fn usable_shelter_pins(
    state: &AppState,
    project: &ProjectId,
    commit: &str,
) -> ApiResult<Vec<ShelterPin>> {
    let commit = CommitId::try_from_hex(commit)
        .ok_or_else(|| ApiError::bad_request("bad_commit_id", "Invalid commit ID"))?;
    let snapshot = snapshot_of(state, project).await?;
    let hosts = fetch_hosts::list_for_project(&state.db, project).await?;
    match commit_pins(state, &snapshot, &commit, &hosts).await {
        Ok(pins) => Ok(pins.shelter),
        Err(LockError::Unusable(_)) => Ok(Vec::new()),
        Err(LockError::Internal(error)) => Err(error),
    }
}

async fn snapshot_of(state: &AppState, project: &ProjectId) -> ApiResult<Snapshot> {
    let id = StorageProjectId::new(*project.uuid().as_bytes());
    state.registry.snapshot_by_id(id).await
}

/// What a job for one commit may fetch, and how.
pub(crate) struct JobInputs {
    pub(crate) pins: SourcePins,
    /// The pins of this server, in the order of `pins.shelter`.
    pub(crate) shelter: Vec<ResolvedShelterPin>,
    pub(crate) extra_hosts: Vec<ExtraFetchHost>,
    pub(crate) credentials: Option<TrustedFetch>,
    /// Pins on the hosts of credentials that they don't serve, as trunk doesn't lock them.
    pub(crate) withheld: Vec<String>,
    /// The build cache that the commit's jobs use, see [`build_cache`].
    pub(crate) cache: String,
}

/// The build cache for jobs of `project` that get `inputs`: projects of this server, and the secrets
/// that fetch the others. A job finds any path in its cache by the hash, which a lock file tells. So
/// what a job with private inputs saves, only jobs with the same ones may read, as their output is
/// shown to the same people.
fn build_cache(project: &ProjectId, inputs: &BTreeSet<&str>) -> String {
    if inputs.is_empty() {
        return project.to_string();
    }
    let mut hash = Sha256::new();
    for input in inputs {
        hash.update(input);
        hash.update("\n");
    }
    format!("{project}-{}", &hex::encode(hash.finalize())[..32])
}

/// The project whose build cache `cache` is.
pub(super) fn project_of_cache(cache: &str) -> &str {
    cache.split_once('-').map_or(cache, |(project, _)| project)
}

/// Credentials, and the only pins that a fetch may use them for.
pub(crate) struct TrustedFetch {
    pub(crate) credentials: ProjectFetchCredentials,
    pub(crate) pins: SourcePins,
}

impl JobInputs {
    /// Says which inputs were fetched without credentials, for a fetch that failed.
    pub(crate) fn explain(&self, error: anyhow::Error) -> anyhow::Error {
        if self.withheld.is_empty() {
            return error;
        }
        anyhow::anyhow!(
            "{error:#}\n\nShelter sent no credentials for these inputs, because the lock files of the \
             default bookmark don't have exactly them: {}. A maintainer can let this commit use them with \
             \"Allow private inputs and run check\" on the Checks page of its proposal.",
            self.withheld.join(", ")
        )
    }
}

/// The inputs of a job for `commit` of `project`. It fails if the locks can't be used, or if they pin
/// a private project that hasn't allowed this one.
///
/// Whoever writes a lock file chooses what a fetch asks for, and the log can show what it got. So the
/// project's credentials serve only what trunk locks: every pin of a commit that is or was the head
/// of the default bookmark, and those of any other commit that are identical to a pin of the current
/// head, or that a maintainer allowed this one commit ([`approve_inputs`]). In a stack that the lock
/// updater wrote, also other commits of the repositories that the current head pins.
///
/// What the job gets and not everyone may see is recorded before it runs, for [`OutputAudience`].
pub(crate) async fn job_inputs(
    state: &AppState,
    project: &ProjectId,
    commit: &str,
) -> anyhow::Result<JobInputs> {
    let id = CommitId::try_from_hex(commit).context("Invalid commit ID")?;
    let snapshot = snapshot_of(state, project).await?;
    let extra_hosts = fetch_hosts::list_for_project(&state.db, project).await?;
    let pins = commit_pins(state, &snapshot, &id, &extra_hosts).await?;
    let shelter = resolve_shelter_pins(state, project, &pins.shelter).await?;
    let mut credentials = None;
    let mut withheld = Vec::new();
    if let Some(found) = secrets::fetch_credentials_for_project(state, project).await? {
        let covered = covered_pins(&pins, found.rules.iter().map(|rule| rule.host.as_str()));
        let trusted =
            trusted_pins(state, project, &snapshot, commit, &covered, &extra_hosts).await?;
        withheld = describe(&without(&covered, &trusted));
        if trusted != SourcePins::default() {
            credentials = Some(TrustedFetch {
                credentials: found,
                pins: trusted,
            });
        }
    }
    let targets = shelter.iter().map(|pin| &pin.target_project_id);
    let mut private: BTreeSet<&str> = targets
        .filter(|target| *target != project)
        .map(ProjectId::as_str)
        .collect();
    let mut sources = private.clone();
    if let Some(fetch) = &credentials {
        private.insert(SOURCE_FETCH);
        let rules = fetch.credentials.rules.iter();
        let used = rules.filter(|rule| {
            covered_pins(&fetch.pins, [rule.host.as_str()].into_iter()) != SourcePins::default()
        });
        sources.extend(used.map(|rule| rule.id.as_str()));
    }
    let cache = build_cache(project, &sources);
    for input in private {
        state
            .db
            .execute_raw(statement(
                "INSERT OR IGNORE INTO ci_restricted_inputs (project_id, commit_id, input)
                 VALUES (?, ?, ?)",
                [project.as_str().into(), commit.into(), input.into()],
            ))
            .await?;
    }
    Ok(JobInputs {
        pins,
        shelter,
        extra_hosts,
        credentials,
        withheld,
        cache,
    })
}

/// Those of `pins` that a job for `commit` may use credentials for.
async fn trusted_pins(
    state: &AppState,
    project: &ProjectId,
    snapshot: &Snapshot,
    commit: &str,
    pins: &SourcePins,
    extra_hosts: &[ExtraFetchHost],
) -> ApiResult<SourcePins> {
    if *pins == SourcePins::default() {
        return Ok(SourcePins::default());
    }
    let trunk = snapshot.resolve("trunk()").await.map_err(ApiError::from)?;
    let was_trunk = async || {
        // The indexer queues these jobs only for a push to the default bookmark.
        let sql = "SELECT 1 FROM sandbox_jobs
                   WHERE project_id = ? AND commit_id = ? AND kind = 'trunk' LIMIT 1";
        let row = statement(sql, [project.as_str().into(), commit.into()]);
        Ok::<_, DbErr>(state.db.query_one_raw(row).await?.is_some())
    };
    if trunk.hex() == commit || was_trunk().await? {
        return Ok(pins.clone());
    }
    let locked = match commit_pins(state, snapshot, &trunk, extra_hosts).await {
        Ok(locked) => locked,
        // Trunk's own jobs show why. Nothing is trusted meanwhile.
        Err(LockError::Unusable(_)) => SourcePins::default(),
        Err(LockError::Internal(error)) => return Err(error),
    };
    let updates = lock_update::only_updates(state, snapshot, project, commit).await?;
    let approved = approved_inputs(state, project, commit).await?;
    Ok(select(pins, |has| {
        has(&locked, Same::Pin)
            || approved.iter().any(|approved| has(approved, Same::Pin))
            // An update also brings what the lock of an input asks for, and whoever writes to that
            // input chooses it. So it gets other commits of what trunk uses, but nothing new.
            || (updates && has(&locked, Same::Source))
    }))
}

/// How [`select`] looks for a pin.
#[derive(Clone, Copy)]
enum Same {
    /// The same commit with the same hash.
    Pin,
    /// Any commit of the same repository. A tarball only has its URL, which often names the version.
    Source,
}

/// The pins of `pins` that `keep` keeps. It gets a function that tells whether a set has the pin.
fn select(
    pins: &SourcePins,
    keep: impl Fn(&dyn Fn(&SourcePins, Same) -> bool) -> bool,
) -> SourcePins {
    macro_rules! part {
        ($kind:ident, $($source:ident),+) => {{
            let kept = pins.$kind.iter().filter(|pin| {
                keep(&|known, same| match same {
                    Same::Pin => known.$kind.contains(pin),
                    Same::Source => known.$kind.iter().any(|known| $(known.$source == pin.$source)&&+),
                })
            });
            kept.cloned().collect()
        }};
    }
    SourcePins {
        github: part!(github, owner, repo),
        tarballs: part!(tarballs, url),
        git: part!(git, url, ref_name),
        gitlab: part!(gitlab, host, owner, repo),
        sourcehut: part!(sourcehut, host, owner, repo),
        shelter: Vec::new(),
        unsupported: Vec::new(),
    }
}

/// The pins of `pins` that `others` doesn't have.
fn without(pins: &SourcePins, others: &SourcePins) -> SourcePins {
    select(pins, |has| !has(others, Same::Pin))
}

/// The inputs of one commit that its jobs don't fetch, for want of credentials.
#[derive(Debug, Default)]
pub(crate) struct WithheldInputs {
    pins: SourcePins,
    pub(crate) names: Vec<String>,
}

/// The inputs of `commit` that [`approve_inputs`] would let its jobs fetch. None if its locks can't be
/// used, as no job runs then.
pub(crate) async fn withheld_inputs(
    state: &AppState,
    project: &ProjectId,
    commit: &str,
) -> ApiResult<WithheldInputs> {
    let hosts = secrets::source_fetch_hosts(&state.db, project).await?;
    if hosts.is_empty() {
        return Ok(WithheldInputs::default());
    }
    let id = CommitId::try_from_hex(commit)
        .ok_or_else(|| ApiError::bad_request("bad_commit_id", "Invalid commit ID"))?;
    let snapshot = snapshot_of(state, project).await?;
    let extra_hosts = fetch_hosts::list_for_project(&state.db, project).await?;
    let pins = match commit_pins(state, &snapshot, &id, &extra_hosts).await {
        Ok(pins) => pins,
        Err(LockError::Unusable(_)) => return Ok(WithheldInputs::default()),
        Err(LockError::Internal(error)) => return Err(error),
    };
    let covered = covered_pins(&pins, hosts.iter().map(String::as_str));
    let trusted = trusted_pins(state, project, &snapshot, commit, &covered, &extra_hosts).await?;
    let pins = without(&covered, &trusted);
    let names = describe(&pins);
    Ok(WithheldInputs { pins, names })
}

/// Records that `maintainer` lets jobs of exactly this commit fetch `inputs` with the project's
/// credentials. Its code can then read them. The rows are never changed, so they tell who allowed what.
pub(crate) async fn approve_inputs(
    db: &impl ConnectionTrait,
    project: &ProjectId,
    commit: &str,
    maintainer: &UserId,
    inputs: &WithheldInputs,
) -> ApiResult<()> {
    let pins = serde_json::to_string(&inputs.pins).map_err(ApiError::internal)?;
    db.execute_raw(statement(
        "INSERT INTO ci_input_approvals (project_id, commit_id, approved_by, approved_at, pins)
         VALUES (?, ?, ?, ?, ?)",
        [
            project.as_str().into(),
            commit.into(),
            maintainer.as_str().into(),
            now_millis().into(),
            pins.into(),
        ],
    ))
    .await?;
    Ok(())
}

/// The name of who last allowed `commit` private inputs.
pub(crate) async fn inputs_approved_by(
    db: &DatabaseConnection,
    project: &ProjectId,
    commit: &str,
) -> Result<Option<String>, DbErr> {
    let row = db
        .query_one_raw(statement(
            "SELECT u.username FROM ci_input_approvals a JOIN users u ON u.id = a.approved_by
             WHERE a.project_id = ? AND a.commit_id = ? ORDER BY a.id DESC LIMIT 1",
            [project.as_str().into(), commit.into()],
        ))
        .await?;
    row.map(|row| row.try_get_by_index(0)).transpose()
}

async fn approved_inputs(
    state: &AppState,
    project: &ProjectId,
    commit: &str,
) -> ApiResult<Vec<SourcePins>> {
    let rows = state
        .db
        .query_all_raw(statement(
            "SELECT pins FROM ci_input_approvals WHERE project_id = ? AND commit_id = ?",
            [project.as_str().into(), commit.into()],
        ))
        .await?;
    rows.into_iter()
        .map(|row| {
            let pins: String = row.try_get_by_index(0)?;
            serde_json::from_str(&pins).map_err(ApiError::internal)
        })
        .collect()
}

/// The pins whose fetch asks a host that one of the credential host `patterns` covers.
fn covered_pins<'a>(pins: &SourcePins, patterns: impl Iterator<Item = &'a str>) -> SourcePins {
    const GITHUB: &[&str] = &["github.com", "api.github.com", "codeload.github.com"];
    let patterns: Vec<&str> = patterns.collect();
    let covered = |authority: &str| {
        shared_pins::parse_fetch_host_port(authority).is_some_and(|(host, port)| {
            let names = if GITHUB.contains(&host.as_str()) {
                GITHUB.to_vec()
            } else {
                vec![host.as_str()]
            };
            let covers = |name| {
                let covers = |pattern: &&str| host_pattern::covers(pattern, name, port);
                patterns.iter().any(covers)
            };
            names.into_iter().any(covers)
        })
    };
    let of_url = |url: &str| {
        let rest = url.strip_prefix("https://").unwrap_or(url);
        covered(rest.split('/').next().unwrap_or(rest))
    };
    fn only<T: Clone>(pins: &[T], keep: impl Fn(&T) -> bool) -> Vec<T> {
        pins.iter().filter(|pin| keep(pin)).cloned().collect()
    }
    SourcePins {
        github: only(&pins.github, |_| covered("github.com")),
        tarballs: only(&pins.tarballs, |pin| of_url(&pin.url)),
        git: only(&pins.git, |pin| of_url(&pin.url)),
        gitlab: only(&pins.gitlab, |pin| covered(&pin.host)),
        sourcehut: only(&pins.sourcehut, |pin| covered(&pin.host)),
        shelter: Vec::new(),
        unsupported: Vec::new(),
    }
}

fn describe(pins: &SourcePins) -> Vec<String> {
    let forge = |host: &str, owner: &str, repo: &str, rev: &str| {
        format!("{host}/{owner}/{repo} at {}", rev.get(..12).unwrap_or(rev))
    };
    let github = pins.github.iter();
    let git = pins.git.iter();
    let gitlab = pins.gitlab.iter();
    let sourcehut = pins.sourcehut.iter();
    github
        .map(|pin| forge("github.com", &pin.owner, &pin.repo, &pin.rev))
        .chain(pins.tarballs.iter().map(|pin| pin.url.clone()))
        .chain(git.map(|pin| format!("{} at {}", pin.url, pin.rev.get(..12).unwrap_or(&pin.rev))))
        .chain(gitlab.map(|pin| forge(&pin.host, &pin.owner, &pin.repo, &pin.rev)))
        .chain(sourcehut.map(|pin| forge(&pin.host, &pin.owner, &pin.repo, &pin.rev)))
        .collect()
}

/// The `input` of a commit whose sources were fetched with credentials; else it is a project's ID.
const SOURCE_FETCH: &str = "source_fetch";

/// The inputs of the jobs of each commit that not every reader of the project may read. The locks say
/// the same until a project moves, or a credential or a fetch host is removed.
pub(super) async fn sync_schema(db: &DatabaseConnection) -> Result<(), DbErr> {
    db.execute_raw(statement(
        "CREATE TABLE IF NOT EXISTS ci_restricted_inputs (
             project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
             commit_id TEXT NOT NULL,
             input TEXT NOT NULL,
             PRIMARY KEY (project_id, commit_id, input)
         ) WITHOUT ROWID",
        [],
    ))
    .await?;
    // What maintainers let one commit fetch: see [`approve_inputs`].
    db.execute_raw(statement(
        "CREATE TABLE IF NOT EXISTS ci_input_approvals (
             id INTEGER PRIMARY KEY,
             project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
             commit_id TEXT NOT NULL,
             approved_by TEXT REFERENCES users (id) ON DELETE SET NULL,
             approved_at INTEGER NOT NULL,
             pins TEXT NOT NULL
         )",
        [],
    ))
    .await?;
    db.execute_raw(statement(
        "CREATE INDEX IF NOT EXISTS ci_input_approvals_commit
         ON ci_input_approvals (project_id, commit_id)",
        [],
    ))
    .await?;
    Ok(())
}

/// The code of a refusal to show or start what [`OutputAudience`] hides.
pub(crate) const OUTPUT_HIDDEN: &str = "ci_output_hidden";

/// Who may see what jobs for one commit printed, evaluated, and built. A log or a store path can show
/// the source of any input, so a viewer has to be able to read them all: every project on this server
/// that the locks pin, and, if credentials fetch any input, the project as a contributor. Everyone who
/// reads the project sees the status.
#[derive(Clone, Debug)]
pub(crate) struct OutputAudience {
    project: ProjectId,
    /// The pinned projects. One that is gone is unreadable.
    targets: Vec<ProjectId>,
    /// A pin names a project that doesn't exist, or never did.
    missing_target: bool,
    contributors_only: bool,
    /// Why the locks can't be read, so that the inputs are unknown.
    unusable: Option<String>,
}

impl OutputAudience {
    pub(crate) async fn of(state: &AppState, project: &ProjectId, commit: &str) -> ApiResult<Self> {
        let id = CommitId::try_from_hex(commit)
            .ok_or_else(|| ApiError::bad_request("bad_commit_id", "Invalid commit ID"))?;
        let extra_hosts = fetch_hosts::list_for_project(&state.db, project).await?;
        let snapshot = snapshot_of(state, project).await?;
        let mut audience = Self {
            project: project.clone(),
            targets: Vec::new(),
            missing_target: false,
            contributors_only: false,
            unusable: None,
        };
        match commit_pins(state, &snapshot, &id, &extra_hosts).await {
            Ok(pins) => {
                for pin in &pins.shelter {
                    match projects::find_by_path(&state.db, &pin.project_path).await? {
                        Some(target) => audience.targets.push(target.id),
                        None => audience.missing_target = true,
                    }
                }
                let hosts = secrets::source_fetch_hosts(&state.db, project).await?;
                audience.contributors_only =
                    covered_pins(&pins, hosts.iter().map(String::as_str)) != SourcePins::default();
            }
            Err(LockError::Unusable(reason)) => audience.unusable = Some(reason),
            Err(LockError::Internal(error)) => return Err(error),
        }
        let recorded = state
            .db
            .query_all_raw(statement(
                "SELECT input FROM ci_restricted_inputs WHERE project_id = ? AND commit_id = ?",
                [project.as_str().into(), commit.into()],
            ))
            .await?;
        for row in recorded {
            let input: String = row.try_get_by_index(0)?;
            if input == SOURCE_FETCH {
                audience.contributors_only = true;
            } else {
                audience
                    .targets
                    .push(ProjectId::parse(&input).map_err(ApiError::internal)?);
            }
        }
        audience
            .targets
            .sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
        audience.targets.dedup();
        Ok(audience)
    }

    /// `None` if `viewer`, who may read the project, may see the output; else what to say instead.
    /// That names no project, and is the same for one that is unreadable and one that is missing.
    pub(crate) async fn refusal(
        &self,
        db: &DatabaseConnection,
        viewer: Option<&UserId>,
    ) -> ApiResult<Option<String>> {
        let viewer = match viewer {
            Some(viewer) => user::Entity::find_by_id(viewer.clone()).one(db).await?,
            None => None,
        };
        if viewer.as_ref().is_some_and(|viewer| viewer.is_admin) {
            return Ok(None);
        }
        if let Some(reason) = &self.unusable {
            return Ok(Some(format!(
                "Shelter can't tell which inputs this commit has, so it hides the output: {reason}"
            )));
        }
        let hidden = |reason: &str| Ok(Some(format!("This output is hidden: {reason}")));
        let readable = access::readable_ids(
            db,
            viewer.as_ref().map(|viewer| &viewer.id),
            self.targets.iter().cloned(),
        )
        .await?;
        if self.missing_target || readable.len() < self.targets.len() {
            return hidden("it can show the source of an input that you can't read.");
        }
        if self.contributors_only {
            let role = match &viewer {
                Some(viewer) => projects::role_of(db, &self.project, viewer).await?,
                None => None,
            };
            if role.is_none() {
                return hidden(
                    "it can show sources that were fetched with the project's credentials, so only \
                     contributors see it.",
                );
            }
        }
        Ok(None)
    }

    /// Whether everyone who reads the project may see the output, so that it can go into a text that
    /// all of them read.
    pub(crate) async fn is_every_reader(&self, state: &AppState) -> ApiResult<bool> {
        if self.missing_target || self.contributors_only || self.unusable.is_some() {
            return Ok(false);
        }
        let project = project::Entity::find_by_id(self.project.clone());
        let Some(project) = project.one(&state.db).await? else {
            return Ok(false);
        };
        let readers = effective_visibility(state, &project).await?;
        for id in self.targets.iter().filter(|id| **id != self.project) {
            let Some(target) = project::Entity::find_by_id(id.clone())
                .one(&state.db)
                .await?
            else {
                return Ok(false);
            };
            let open = match effective_visibility(state, &target).await? {
                ProjectVisibility::Public => true,
                ProjectVisibility::Members => readers != ProjectVisibility::Public,
                ProjectVisibility::Private => false,
            };
            if !open {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Whether `viewer`, who may read `project`, may see what jobs for `commit` printed, evaluated, or
/// built, and start one: see [`OutputAudience`].
pub(crate) async fn may_see_ci_output(
    state: &AppState,
    viewer: Option<&UserId>,
    project: &project::Model,
    commit: &str,
) -> ApiResult<bool> {
    let audience = OutputAudience::of(state, &project.id, commit).await?;
    Ok(audience.refusal(&state.db, viewer).await?.is_none())
}

/// Refuses `viewer` with [`OUTPUT_HIDDEN`] unless [`may_see_ci_output`].
pub(crate) async fn require_ci_output(
    state: &AppState,
    viewer: Option<&UserId>,
    project: &ProjectId,
    commit: &str,
) -> ApiResult<()> {
    let audience = OutputAudience::of(state, project, commit).await?;
    match audience.refusal(&state.db, viewer).await? {
        None => Ok(()),
        Some(reason) => Err(ApiError::new(
            treat::axum::http::StatusCode::FORBIDDEN,
            OUTPUT_HIDDEN,
            reason,
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::proposals::rows;
    use crate::tests::fixture::ProjectFixture;
    use crate::tests::objects::Objects;
    use crate::tests::{create_project, update};
    use sea_orm::ActiveModelTrait as _;
    use sea_orm::IntoActiveModel as _;
    use sea_orm::Set;

    const HASH_A: &str = "sha256-5AIVFLRcx8YAwbFTVPTs7YhwJH7JyHfAQsvXmpovcXI=";

    async fn export(
        state: &AppState,
        consumer: &ProjectId,
        pins: &[ShelterPin],
    ) -> anyhow::Result<Vec<ExportedShelterTree>> {
        export_shelter_trees(state, &resolve_shelter_pins(state, consumer, pins).await?).await
    }

    /// Anyone who reads a project can ask for a commit that they know from elsewhere, before it is
    /// pushed here. That must not decide what its jobs get later.
    #[tokio::test]
    async fn a_commit_that_someone_asked_for_before_its_push_has_its_pins_after_it() {
        let f = ProjectFixture::new("alice/early").await;
        let id = rows::project_id(&*f.project().await);
        let nix = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        let lock = serde_json::json!({
            "version": 7, "root": "root",
            "nodes": {
                "root": { "inputs": { "lib": "lib" } },
                "lib": { "locked": {
                    "type": "github", "owner": "o", "repo": "r", "rev": "1".repeat(40), "narHash": nix,
                } },
            },
        });
        let mut objects = Objects::new();
        let good = objects.commit_files(1, &[], "good", &[("flake.lock", &lock.to_string())]);
        let bad = objects.commit_files(2, &[&good], "bad", &[("flake.lock", "{")]);
        let ids = [&good, &bad].map(|commit| CommitId::new(commit.to_vec()));
        let pins = async |commit: &CommitId| {
            let snapshot = snapshot_of(&f.state, &id).await.unwrap();
            match commit_pins(&f.state, &snapshot, commit, &[]).await {
                Ok(pins) => Ok(pins.github.len()),
                Err(LockError::Unusable(reason)) => Err(reason),
                Err(LockError::Internal(error)) => panic!("{error}"),
            }
        };
        let kept = |commit: &CommitId| {
            COMMIT_PINS
                .lock()
                .contains_key(&(id.clone(), commit.clone(), Vec::new()))
        };
        for commit in &ids {
            assert!(pins(commit).await.unwrap_err().contains("not found"));
            assert!(!kept(commit));
        }

        let push =
            crate::tests::push_request(objects.finish(), vec![update("main", None, Some(&bad))]);
        let uri = format!("{}/push", crate::tests::project_uri("alice/early"));
        let body = prost::Message::encode_to_vec(&push);
        let reply =
            crate::tests::send_as(&f.app, "POST", &uri, Some(&f.alice.bearer()), body).await;
        assert_eq!(reply.status, treat::axum::http::StatusCode::OK);
        // What the files themselves say is kept, and is the same the second time.
        for _ in 0..2 {
            assert_eq!(pins(&ids[0]).await, Ok(1));
            assert!(pins(&ids[1]).await.unwrap_err().contains("flake.lock"));
            assert!(ids.iter().all(kept));
        }
    }

    /// An input that checks can't fetch is named to the job, and hides its output from nobody.
    #[tokio::test]
    async fn an_input_on_another_host_stops_no_job_and_hides_no_output() {
        let f = ProjectFixture::new("alice/hosts").await;
        let id = rows::project_id(&*f.project().await);
        let lock = serde_json::json!({
            "version": 7, "root": "root",
            "nodes": {
                "root": { "inputs": { "compat": "compat" } },
                "compat": { "locked": {
                    "type": "tarball", "narHash": HASH_A,
                    "url": "https://api.flakehub.com/f/pinned/edolstra/flake-compat/1.1.0/x/source.tar.gz",
                } },
            },
        });
        let mut objects = Objects::new();
        let commit = objects.commit_files(1, &[], "c", &[("flake.lock", &lock.to_string())]);
        f.push(objects, vec![update("main", None, Some(&commit))])
            .await;
        let commit = hex::encode(&commit);
        let inputs = job_inputs(&f.state, &id, &commit).await.unwrap();
        assert!(inputs.pins.tarballs.is_empty());
        let [named] = &inputs.pins.unsupported[..] else {
            panic!("{:?}", inputs.pins)
        };
        for part in ["\"compat\"", "api.flakehub.com", "Extra source fetch hosts"] {
            assert!(named.contains(part), "{named}");
        }
        let audience = OutputAudience::of(&f.state, &id, &commit).await.unwrap();
        let refusal = audience
            .refusal(&f.state.db, Some(&f.bob.id))
            .await
            .unwrap();
        assert_eq!(refusal, None);
    }

    #[tokio::test]
    async fn private_project_tree_export_requires_explicit_grant_and_hides_name() {
        let f = ProjectFixture::new("alice/web").await;
        create_project(&f.app, "alice/secret-api").await;

        let web_id = rows::project_id(&*f.project().await);
        let api_row = project::Entity::find()
            .filter(project::Column::Path.eq("alice/secret-api"))
            .one(&f.state.db)
            .await
            .unwrap()
            .unwrap();
        let api_id = api_row.id.clone();

        // Push a commit to alice/secret-api through the protocol endpoint.
        crate::tests::set_owner(&f.state, "alice/secret-api", &f.alice).await;
        let mut objects = Objects::new();
        let api_commit = objects.commit_files(1, &[], "api init", &[("lib.nix", "{ v = 1; }")]);
        let api_rev = hex::encode(&api_commit);
        let push_req = crate::tests::push_request(
            objects.finish(),
            vec![update("main", None, Some(&api_commit))],
        );
        let reply = crate::tests::send_as(
            &f.app,
            "POST",
            &format!("{}/push", crate::tests::project_uri("alice/secret-api")),
            Some(&f.alice.bearer()),
            prost::Message::encode_to_vec(&push_req),
        )
        .await;
        assert_eq!(reply.status, treat::axum::http::StatusCode::OK);

        // Make alice/secret-api private.
        let mut active = api_row.into_active_model();
        active.visibility = Set(ProjectVisibility::Private);
        active.update(&f.state.db).await.unwrap();

        let pins = vec![ShelterPin {
            project_path: "alice/secret-api".into(),
            rev: api_rev.clone(),
            nar_hash: HASH_A.into(),
            dir: None,
        }];

        // Without grant: denied without mentioning "secret-api".
        let err = export(&f.state, &web_id, &pins)
            .await
            .err()
            .expect("private pin without grant must fail")
            .to_string();
        assert_eq!(err, PRIVATE_INPUT_DENIED);
        assert!(!err.contains("secret-api"), "{err}");

        // Grant access from alice/secret-api to alice/web.
        grant_input_access(&f.state, &api_id, &web_id, &f.alice.user.id)
            .await
            .unwrap();

        let exported = export(&f.state, &web_id, &pins).await.unwrap();
        assert_eq!(exported.len(), 1);
        assert_eq!(
            std::fs::read_to_string(exported[0].path().join("lib.nix")).unwrap(),
            "{ v = 1; }"
        );

        // Revoking removes access again.
        assert!(
            revoke_input_access(&f.state, &api_id, &web_id)
                .await
                .unwrap()
        );
        assert!(export(&f.state, &web_id, &pins).await.is_err());

        // Missing project also refuses without revealing existence.
        let missing = vec![ShelterPin {
            project_path: "alice/does-not-exist".into(),
            rev: api_rev,
            nar_hash: HASH_A.into(),
            dir: None,
        }];
        let err = resolve_shelter_pins(&f.state, &web_id, &missing)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(err, PRIVATE_INPUT_DENIED);
        let _ = update;
    }
}
