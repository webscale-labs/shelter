//! Wire protocol types for remote CI runners (`shelter-runner`) talking to `shelter-server`.
//!
//! All runner HTTP endpoints live under [`RUNNER_API_PREFIX`] (`/api/v1/runner`):
//! - `POST /api/v1/runner/poll` (runner bearer token `shlr_...`)
//!
//! The rest are below `/api/v1/runner/jobs/{job_id}` and take the bearer token of the lease
//! (`shlj_...`):
//! - `GET  /source` and `GET /trees/{index}`: the checkout and the pinned trees it needs
//! - `POST /plan`: what to build, once the manifest is known
//! - `POST /heartbeat` and `POST /progress`: extend the lease; either may answer `cancelled`. The first
//!   heartbeat also says that the runner has the job, and it does nothing before that has an answer: the
//!   answer to the poll may have got lost, and only a job that nobody started may start again.
//! - `POST /artifacts`: NARs of a trunk build for the project's binary cache
//! - `PUT  /files/{kind}/{name}` and `GET /files/{kind}/{name}`: see [`RunnerFileKind`]
//! - `POST /ssh-cert`: the deploy certificate of an effect
//! - `POST /complete`

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::pins::SourcePins;

/// Prefix of static enrollment bearer tokens held by a `shelter-runner` daemon.
pub const RUNNER_TOKEN_PREFIX: &str = "shlr_";

/// Prefix of ephemeral per-job lease bearer tokens minted on every claim.
pub const LEASE_TOKEN_PREFIX: &str = "shlj_";

/// Base path of the runner HTTP API on `shelter-server`.
pub const RUNNER_API_PREFIX: &str = "/api/v1/runner";

/// The version of this protocol. A server refuses the polls of a runner with another one, with
/// `426 runner_outdated` and a message that says which of the two to update. Raise it with every change
/// that one side can't ignore.
pub const RUNNER_PROTOCOL: u32 = 3;

/// Default lease lifetime in seconds before the server reaps a silent runner.
pub const DEFAULT_LEASE_TTL_SECS: u64 = 60;

/// Maximum server-side long-poll duration in seconds for `POST /api/v1/runner/poll`.
pub const DEFAULT_POLL_TIMEOUT_SECS: u64 = 25;

/// Maximum number of Nix systems a single runner may advertise.
pub const MAX_RUNNER_SYSTEMS: usize = 8;

/// Maximum number of custom capability labels a single runner may advertise.
pub const MAX_RUNNER_LABELS: usize = 32;

/// Maximum length of a runner name in characters.
pub const MAX_RUNNER_NAME_CHARS: usize = 100;

/// What kind of CI job a runner has leased.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunnerJobKind {
    Eval,
    Trunk,
    ProposalCheck,
    Effect,
    /// The checks of an unpublished commit, and maybe a dry run of its effects.
    Scratch,
    /// Rebuilds of trunk outputs, compared with the first build.
    Reproducibility,
    /// Adds the packages of [`BuildPlan::packages`] to the project's binary cache, which lacks them.
    Cache,
}

/// Terminal status reported by a runner when completing a job.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunnerJobStatus {
    Passed,
    Failed,
    TimedOut,
    Error,
    /// The runner stopped the job because the server cancelled it. Another runner may take it,
    /// except for an effect, which never runs twice by itself.
    Cancelled,
}

/// Time and size limits that belong to a kind of job. The size of the VM and the time of the flake
/// checks are the runner's own settings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobLimits {
    /// For the changed packages of a proposal, on top of the time of its checks.
    pub proposal_build_secs: u64,
    /// For output a trunk build only caches or indexes, such as a dev shell.
    pub optional_build_secs: u64,
    /// For all packages of a cache job together. One that has started may finish within
    /// [`Self::optional_build_secs`].
    pub cache_total_secs: u64,
    /// For all rebuilds of a reproducibility job together. A rebuild that has started may finish
    /// within its own limit.
    pub rebuild_total_secs: u64,
    /// For the first build and the rebuild of one package.
    pub rebuild_secs: u64,
    /// The NARs of differing outputs that one reproducibility job may keep, in bytes.
    pub rebuild_nar_bytes: u64,
}

impl Default for JobLimits {
    fn default() -> Self {
        Self {
            proposal_build_secs: 600,
            optional_build_secs: 600,
            cache_total_secs: 1800,
            rebuild_total_secs: 3600,
            rebuild_secs: 1800,
            rebuild_nar_bytes: 512 << 20,
        }
    }
}

/// What a file sent through `/files/{kind}/{name}` is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RunnerFileKind {
    /// The closure an effect needs, as the sandbox exported it. A trunk job uploads it, named by
    /// [`derivation_file_name`] of the effect, and the effect's job downloads it again.
    EffectClosure,
    /// An `index.scip` of a trunk job, named by [`ScipBuild::name`].
    Scip,
    /// A NAR of an output that did not rebuild to the same bytes, named by
    /// [`ReproOutput::nar_name`].
    ReproNar,
    /// A Hercules CI state file of the project of an effect job, which may read and write it.
    EffectState,
}

impl RunnerFileKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EffectClosure => "effect-closure",
            Self::Scip => "scip",
            Self::ReproNar => "repro-nar",
            Self::EffectState => "effect-state",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        [
            Self::EffectClosure,
            Self::Scip,
            Self::ReproNar,
            Self::EffectState,
        ]
        .into_iter()
        .find(|kind| kind.as_str() == raw)
    }

    /// The largest file of this kind.
    pub const fn max_bytes(self) -> u64 {
        match self {
            Self::EffectClosure => 4 << 30,
            Self::Scip => 256 << 20,
            Self::ReproNar => 256 << 20,
            Self::EffectState => 16 << 20,
        }
    }
}

/// Whether `name` may name a file of `/files/{kind}/{name}`: it is one plain path segment.
pub fn is_file_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// The name of the file that belongs to a derivation: the hash of its store path.
pub fn derivation_file_name(derivation: &str) -> Option<&str> {
    let (hash, name) = derivation
        .strip_prefix("/nix/store/")?
        .split_at_checked(32)?;
    let valid = hash
        .bytes()
        .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase());
    (valid && name.starts_with('-') && name.ends_with(".drv")).then_some(hash)
}

/// Build caches of a project that a runner must delete: those from before their `generation`.
///
/// The server counts how often a project's build cache was cleared, and [`Self::cache_name`] puts that
/// into [`ClaimedJob::project_cache_key`]. So a cleared cache is never used again, also on a runner that
/// was not connected. This only frees its disk.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheClear {
    pub project: String,
    pub generation: i64,
}

impl CacheClear {
    /// The name of the build cache `cache` in `generation`. In the first one it has none.
    pub fn cache_name(cache: &str, generation: i64) -> String {
        if generation == 0 {
            cache.to_owned()
        } else {
            format!("{cache}-g{generation}")
        }
    }

    /// Whether `cache`, a [`Self::cache_name`], is one to delete. A project has one for each set of
    /// private inputs, which goes on after its name with `-`.
    pub fn covers(&self, cache: &str) -> bool {
        let Some(rest) = cache.strip_prefix(&self.project) else {
            return false;
        };
        let generation = rest
            .rsplit_once("-g")
            .and_then(|(_, generation)| generation.parse().ok())
            .unwrap_or(0);
        (rest.is_empty() || rest.starts_with('-')) && generation < self.generation
    }
}

/// Request body of `POST /api/v1/runner/poll`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PollRequest {
    /// The runner's [`RUNNER_PROTOCOL`]. The first runners sent none.
    #[serde(default)]
    pub protocol: u32,
    /// Nix systems this runner can execute natively (e.g. `["x86_64-linux"]`).
    pub systems: Vec<String>,
    /// Custom capability labels advertised by this runner (e.g. `["big-ram", "nvme"]`).
    #[serde(default)]
    pub labels: Vec<String>,
    /// Guest image or sandbox toolchain digest currently active on the runner.
    #[serde(default)]
    pub image_id: Option<String>,
    /// Runner binary version string.
    #[serde(default)]
    pub version: Option<String>,
    /// Number of jobs currently executing on this runner.
    #[serde(default)]
    pub active_jobs: u32,
    /// Maximum concurrent jobs this runner is configured to execute.
    #[serde(default = "default_max_jobs")]
    pub max_jobs: u32,
    /// Optional long-poll timeout hint in seconds (clamped by server to `0..=25`).
    #[serde(default)]
    pub wait_secs: Option<u64>,
    /// What the runner has deleted since its last poll that got an answer.
    #[serde(default)]
    pub cleared: Vec<CacheClear>,
    /// What it is about to delete. The server doesn't ask for that again.
    #[serde(default)]
    pub clearing: Vec<CacheClear>,
}

impl PollRequest {
    /// The first poll of a runner for `systems` that takes one job at a time.
    pub fn new(systems: Vec<String>) -> Self {
        Self {
            protocol: RUNNER_PROTOCOL,
            systems,
            labels: Vec::new(),
            image_id: None,
            version: None,
            active_jobs: 0,
            max_jobs: default_max_jobs(),
            wait_secs: None,
            cleared: Vec::new(),
            clearing: Vec::new(),
        }
    }
}

/// Response body of `POST /api/v1/runner/poll` with HTTP 200. HTTP 204 means that nothing came up before
/// the poll window elapsed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "answer", rename_all = "snake_case")]
pub enum PollAnswer {
    Job(Box<ClaimedJob>),
    ClearCaches { clears: Vec<CacheClear> },
}

fn default_max_jobs() -> u32 {
    1
}

/// A Shelter-hosted pinned tree that a remote runner downloads on its lease token and imports
/// into its offline VM after verifying `nar_hash`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedTreeRef {
    /// Relative path on the Shelter server (e.g. `/api/v1/runner/jobs/42/trees/0`).
    pub url: String,
    /// Expected canonical SHA-256 SRI hash (`sha256-…=`).
    pub nar_hash: String,
}

/// An extra HTTPS host permitted in the job's source fetch VM.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtraFetchHostRef {
    pub host: String,
    #[serde(default)]
    pub allow_private: bool,
}

/// A host-side proxy credential rule delivered transiently to a trusted runner for fetching
/// private flake inputs (held in runner memory for this lease only).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchCredentialRuleRef {
    /// Stable secret audit identifier echoed back on completion.
    pub rule_id: String,
    /// Host pattern (e.g. `github.com:443` or `git.corp.internal:8443`).
    pub host: String,
    /// HTTP header name (e.g. `authorization` or `private-token`).
    pub header: String,
    /// Secret header value injected by Playpen's host-side proxy.
    pub value: String,
}

impl std::fmt::Debug for FetchCredentialRuleRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FetchCredentialRuleRef")
            .field("rule_id", &self.rule_id)
            .field("host", &self.host)
            .field("header", &self.header)
            .field("value", &"<redacted>")
            .finish()
    }
}

/// Private source fetch credentials and bundle cache isolation scope for a leased job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchCredentialsRef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_scope: Option<String>,
    #[serde(default)]
    pub rules: Vec<FetchCredentialRuleRef>,
    /// The only pins of the checkout to fetch with the credentials. The runner fetches the others in a
    /// VM without them, whatever their host.
    #[serde(default)]
    pub pins: SourcePins,
}

/// Allowed target host for a Hercules CI effect job (with optional admin-approved private host).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectHostEntryRef {
    pub host: String,
    #[serde(default)]
    pub allow_private: bool,
}

/// Placeholder-substituting HTTP credential rule for a remote effect execution.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectCredentialRuleRef {
    pub rule_id: String,
    pub secret_name: String,
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    pub placeholder: String,
    pub real_value: String,
    #[serde(default)]
    pub allow_plain_http: bool,
}

impl std::fmt::Debug for EffectCredentialRuleRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EffectCredentialRuleRef")
            .field("rule_id", &self.rule_id)
            .field("secret_name", &self.secret_name)
            .field("host", &self.host)
            .field("header", &self.header)
            .field("placeholder", &"<placeholder>")
            .field("real_value", &"<redacted>")
            .field("allow_plain_http", &self.allow_plain_http)
            .finish()
    }
}

/// A private key for the host-side SSH agent of an effect. It never enters the VM.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectSshKeyRef {
    pub secret_id: String,
    pub name: String,
    pub private_key: String,
    /// The only hosts for which the agent signs with it, `host[:port]`. Without any, all.
    pub allowed_hosts: Vec<String>,
}

impl std::fmt::Debug for EffectSshKeyRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EffectSshKeyRef")
            .field("secret_id", &self.secret_id)
            .field("name", &self.name)
            .field("private_key", &"<redacted>")
            .field("allowed_hosts", &self.allowed_hosts)
            .finish()
    }
}

/// What one run of an effect did, as stored in `sandbox_jobs.result_json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct EffectResultSummary {
    pub exit_code: Option<i32>,
    pub duration_ms: i64,
    pub secrets_used: Vec<String>,
    pub hosts_used: Vec<String>,
    /// Names of `file` secrets whose real values entered the VM.
    pub enters_vm_secrets: Vec<String>,
    pub ssh_sign_count: i64,
    pub ca_key_id: Option<String>,
}

/// Effect execution plan delivered transiently to a trusted remote runner for `RunnerJobKind::Effect`.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectJobConfig {
    pub effect_name: String,
    /// The effect's derivation, whose builder runs in the effects sandbox.
    pub derivation: String,
    /// Whether `GET /files/effect-closure/{name}` has the effect's closure. Without it the runner
    /// evaluates the commit and builds the closure itself.
    #[serde(default)]
    pub closure_staged: bool,
    /// Requests go to a recording sink instead of to their hosts.
    #[serde(default)]
    pub dry_run: bool,
    /// Whether an effect that names no secrets in its `secretsMap` gets none, instead of all.
    #[serde(default)]
    pub only_mapped_secrets: bool,
    /// The hosts whose requests a dry run records, because their secret has no value for dry runs.
    #[serde(default)]
    pub recorded_hosts: Vec<String>,
    /// The Hercules CI variables of the sandbox. They hold no secrets.
    #[serde(default)]
    pub environment: BTreeMap<String, String>,
    #[serde(default)]
    pub ssh_keys: Vec<EffectSshKeyRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bookmark: Option<String>,
    pub timeout_secs: u64,
    #[serde(default)]
    pub allowed_deploy_hosts: Vec<EffectHostEntryRef>,
    #[serde(default)]
    pub known_hosts: String,
    /// Rendered `HERCULES_CI_SECRETS_JSON` containing placeholders for HTTP secrets and values
    /// only for explicitly-opted `File` secrets.
    pub secrets_json: String,
    /// Names of `File`-kind secrets whose real values entered the VM (surfaced in warnings).
    #[serde(default)]
    pub enters_vm_secrets: Vec<String>,
    #[serde(default)]
    pub http_rules: Vec<EffectCredentialRuleRef>,
    /// Whether the runner should request a single-use SSH CA certificate via `/ssh-cert`.
    #[serde(default)]
    pub ssh_enabled: bool,
}

impl std::fmt::Debug for EffectJobConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EffectJobConfig")
            .field("effect_name", &self.effect_name)
            .field("derivation", &self.derivation)
            .field("closure_staged", &self.closure_staged)
            .field("dry_run", &self.dry_run)
            .field("only_mapped_secrets", &self.only_mapped_secrets)
            .field("recorded_hosts", &self.recorded_hosts)
            .field("environment", &self.environment)
            .field("ssh_keys", &self.ssh_keys)
            .field("bookmark", &self.bookmark)
            .field("timeout_secs", &self.timeout_secs)
            .field("allowed_deploy_hosts", &self.allowed_deploy_hosts)
            .field("enters_vm_secrets", &self.enters_vm_secrets)
            .field("http_rules", &self.http_rules)
            .field("ssh_enabled", &self.ssh_enabled)
            .field("secrets_json", &"<redacted>")
            .finish()
    }
}

/// A job that a poll claimed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimedJob {
    /// Opaque server job identifier (e.g. `"42"` matching `sandbox_jobs.id`).
    pub job_id: String,
    pub kind: RunnerJobKind,
    pub project_path: String,
    /// The build cache to use on the runner's disk: one for each project and set of private inputs.
    pub project_cache_key: String,
    pub commit_id: String,
    #[serde(default)]
    pub before_commit: Option<String>,
    #[serde(default)]
    pub proposal_number: Option<i32>,
    pub target_system: String,
    /// Per-lease bearer token (`shlj_...`) required for all `/jobs/{job_id}/*` endpoints.
    pub lease_token: String,
    /// Seconds until this lease expires unless renewed via `/heartbeat`.
    pub lease_ttl_secs: u64,
    /// Relative path on the Shelter server from which to download the checkout tar archive.
    pub source_url: String,
    /// The server's public origin. Locked Git inputs below it come as `pinned_trees`.
    #[serde(default)]
    pub shelter_origin: Option<String>,
    /// Optional Shelter-hosted pinned trees required by `flake.lock` / Tack locks (C2).
    #[serde(default)]
    pub pinned_trees: Vec<PinnedTreeRef>,
    /// Optional project-configured extra HTTPS fetch hosts (with admin-approved `allow_private`).
    #[serde(default)]
    pub extra_fetch_hosts: Vec<ExtraFetchHostRef>,
    /// Optional host-side proxy credentials for private source inputs (trusted runners only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetch_credentials: Option<FetchCredentialsRef>,
    /// What `herculesCI` is evaluated with: the branch, the commit and the repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<serde_json::Value>,
    /// The effect to run, or for [`RunnerJobKind::Scratch`] the template of its dry runs. Only a
    /// runner that may run effects gets one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<EffectJobConfig>,
    /// Whether this job is allowed to upload NAR exports to `/artifacts` for binary cache signing.
    pub allow_cache_publish: bool,
    /// Whether the runner may update its local persistent build cache for this project.
    pub read_write_build_cache: bool,
    pub limits: JobLimits,
}

/// Request body of `POST /api/v1/runner/jobs/{job_id}/plan`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanRequest {
    /// The manifest this job's evaluation printed.
    pub manifest_json: String,
}

/// One index of the project's code that a trunk job makes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScipBuild {
    /// Unique in the plan. Names the uploaded file.
    pub name: String,
    /// A derivation whose output is an `index.scip`, or the dev shell to run `indexer` in.
    pub derivation: String,
    /// `rust-analyzer` or `scip-typescript`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub indexer: Option<String>,
}

/// What a job builds. The server picks the derivations from the manifest, for its own jobs too.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BuildPlan {
    /// The derivations that decide the job's result, or those that a reproducibility job rebuilds or a
    /// cache job adds, in this order.
    pub packages: Vec<String>,
    /// Derivations to cache with the packages. A failure is only logged.
    pub dev_shells: Vec<String>,
    /// Indices to make and upload. A failure is reported in [`CompleteRequest::scip_errors`].
    pub scip: Vec<ScipBuild>,
    /// Effects whose closures a trunk job uploads.
    pub effects: Vec<String>,
    /// What was left out and why, for the log.
    pub note: String,
}

/// Request body of `POST /api/v1/runner/jobs/{job_id}/heartbeat`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeartbeatRequest {
    #[serde(default)]
    pub active_jobs: u32,
    #[serde(default)]
    pub image_id: Option<String>,
}

/// Response body of `POST /api/v1/runner/jobs/{job_id}/heartbeat`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeartbeatResponse {
    /// True when the job has been superseded, cancelled, or its runner was revoked/disabled.
    pub cancelled: bool,
    pub lease_ttl_secs: u64,
}

/// Request body of `POST /api/v1/runner/jobs/{job_id}/progress`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgressRequest {
    /// Incremental log text appended since the last progress update.
    #[serde(default)]
    pub log_chunk: Option<String>,
    /// Full replacement log text when the runner truncated earlier lines.
    #[serde(default)]
    pub log_reset: Option<String>,
    /// Serialized `BuildGraph` JSON snapshot.
    #[serde(default)]
    pub graph_json: Option<String>,
}

/// Response body of `POST /api/v1/runner/jobs/{job_id}/progress`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgressResponse {
    pub cancelled: bool,
    /// The runner has no room for a more urgent job that waits. A reproducibility job then ends
    /// before its next package.
    #[serde(default)]
    pub urgent_waiting: bool,
}

/// Response body of `POST /api/v1/runner/jobs/{job_id}/artifacts`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactUploadResponse {
    pub published: u64,
    pub total: u64,
    pub log: String,
}

/// A cache job's attempt to add a derivation to the binary cache.
///
/// One that fails counts only if the VM was fresh, so that a broken VM doesn't count against what comes
/// after what broke it: the job ends at a failure after the first derivation and leaves it out, and the
/// next job starts with it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheAttempt {
    pub derivation: String,
    /// Why it failed.
    #[serde(default)]
    pub error: Option<String>,
}

/// How often the egress proxy used a credential rule.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialHit {
    pub rule_id: String,
    pub hits: u64,
}

/// One signature the SSH agent of an effect made.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshSignRef {
    pub key_id: String,
    /// The secret that holds the key, or none for the deploy certificate.
    #[serde(default)]
    pub secret_id: Option<String>,
    #[serde(default)]
    pub host: Option<String>,
    pub at_ms: i64,
}

/// What a rebuild of a derivation gave.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReproStatus {
    Reproducible,
    Differs,
    /// It did not build, or ran out of time.
    Failed,
}

/// One output of a rebuilt derivation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReproOutput {
    /// The output's name, such as `out` or `dev`.
    pub name: String,
    pub store_path: String,
    /// The hash of the first build's NAR in Nix's base32.
    pub original_hash: String,
    pub rebuilt_hash: String,
    /// Whether both NARs were uploaded. Only differing outputs have any, while the job's budget lasts.
    #[serde(default)]
    pub has_nars: bool,
}

impl ReproOutput {
    /// The file name of a NAR of output number `index` of `derivation`.
    pub fn nar_name(derivation: &str, index: usize, rebuilt: bool) -> Option<String> {
        let which = if rebuilt { "rebuilt" } else { "original" };
        Some(format!(
            "{}.{index}.{which}",
            derivation_file_name(derivation)?
        ))
    }
}

/// The result of rebuilding one derivation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReproOutcome {
    pub derivation: String,
    pub status: ReproStatus,
    /// Every output, once both builds passed.
    #[serde(default)]
    pub outputs: Vec<ReproOutput>,
    #[serde(default)]
    pub log: String,
}

/// Request body of `POST /api/v1/runner/jobs/{job_id}/complete`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompleteRequest {
    pub status: RunnerJobStatus,
    /// Evaluated flake/Tack manifest JSON, if evaluation succeeded.
    #[serde(default)]
    pub manifest_json: Option<String>,
    /// Structured test report JSON (`playpen-nix-report`), if collected.
    #[serde(default)]
    pub report_json: Option<String>,
    /// Structured derivation build graph JSON, if collected.
    #[serde(default)]
    pub graph_json: Option<String>,
    /// What the effect did (for [`RunnerJobKind::Effect`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect_result: Option<EffectResultSummary>,
    /// The requests a dry run recorded, as JSON (for [`RunnerJobKind::Scratch`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_requests_json: Option<String>,
    /// Closure snapshots of the packages a proposal check built, as `playpen-nix` printed them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshots_json: Option<String>,
    /// The rebuilds of a reproducibility job.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repro: Vec<ReproOutcome>,
    /// What a cache job tried to add.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attempted: Vec<CacheAttempt>,
    /// Why an index of the plan was not made, by its name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub scip_errors: BTreeMap<String, String>,
    /// Uses of the fetch credentials and of the effect's rules, also of a job that failed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub credential_hits: Vec<CredentialHit>,
    /// Signatures of the effect's SSH agent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ssh_signs: Vec<SshSignRef>,
    /// Wall-clock time of the evaluation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eval_duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eval_peak_rss_bytes: Option<u64>,
    /// Final log tail (clamped by server to `MAX_LOG_BYTES`).
    #[serde(default)]
    pub log_tail: String,
    /// Total wall-clock job duration in milliseconds.
    #[serde(default)]
    pub elapsed_ms: Option<i64>,
    /// Guest image digest used for this execution.
    #[serde(default)]
    pub image_id: Option<String>,
}

impl CompleteRequest {
    /// A result that only has a log.
    pub fn new(status: RunnerJobStatus, log_tail: impl Into<String>) -> Self {
        Self {
            status,
            manifest_json: None,
            report_json: None,
            graph_json: None,
            effect_result: None,
            recorded_requests_json: None,
            snapshots_json: None,
            repro: Vec::new(),
            attempted: Vec::new(),
            scip_errors: BTreeMap::new(),
            credential_hits: Vec::new(),
            ssh_signs: Vec::new(),
            eval_duration_ms: None,
            eval_peak_rss_bytes: None,
            log_tail: log_tail.into(),
            elapsed_ms: None,
            image_id: None,
        }
    }
}

/// Response body of `POST /api/v1/runner/jobs/{job_id}/complete`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompleteResponse {
    pub accepted: bool,
}

/// Request body of `POST /api/v1/runner/jobs/{job_id}/ssh-cert`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshCertRequest {
    /// Ephemeral `ssh-ed25519 ...` public key generated in runner memory for this effect attempt.
    pub public_key: String,
    /// Optional remaining effect timeout in seconds (clamped by server to project deploy timeout).
    #[serde(default)]
    pub remaining_timeout_secs: Option<u64>,
}

/// Response body of `POST /api/v1/runner/jobs/{job_id}/ssh-cert`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshCertResponse {
    /// Signed OpenSSH user certificate (`ssh-ed25519-cert-v01@openssh.com ...`).
    pub certificate: String,
    pub key_id: String,
    pub ca_fingerprint: String,
    pub valid_after: u64,
    pub valid_before: u64,
}

/// Validates a runner display name.
pub fn validate_runner_name(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err("runner name cannot be empty".to_owned());
    }
    if name.chars().count() > MAX_RUNNER_NAME_CHARS {
        return Err(format!(
            "runner name must be at most {MAX_RUNNER_NAME_CHARS} characters"
        ));
    }
    if name.chars().any(char::is_control) {
        return Err("runner name cannot contain control characters".to_owned());
    }
    Ok(name.to_owned())
}

/// Validates a Nix system string such as `x86_64-linux`, `aarch64-linux`, or `aarch64-darwin`.
pub fn validate_system(raw: &str) -> Result<String, String> {
    let sys = raw.trim();
    let Some((cpu, os)) = sys.split_once('-') else {
        return Err(format!(
            "invalid Nix system {sys:?}: expected `<cpu>-<os>` (for example `x86_64-linux`)"
        ));
    };
    if cpu.is_empty() || os.is_empty() || sys.len() > 64 {
        return Err(format!("invalid Nix system {sys:?}"));
    }
    let valid_part = |part: &str| {
        part.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    };
    if !valid_part(cpu) || !valid_part(os) {
        return Err(format!(
            "invalid Nix system {sys:?}: only lowercase ASCII letters, digits, and `_` are allowed"
        ));
    }
    Ok(sys.to_owned())
}

/// Validates a runner capability label such as `big-ram`, `nvme`, or `gpu.nvidia`.
pub fn validate_label(raw: &str) -> Result<String, String> {
    let label = raw.trim();
    if label.is_empty() || label.len() > 64 {
        return Err(format!(
            "invalid runner label {label:?}: must be 1..=64 characters"
        ));
    }
    if !label
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(format!(
            "invalid runner label {label:?}: only lowercase letters, digits, `-`, `_`, and `.` are allowed"
        ));
    }
    Ok(label.to_owned())
}

/// Normalizes and deduplicates a list of Nix systems.
pub fn normalize_systems(raw: &[String]) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for item in raw {
        let sys = validate_system(item)?;
        if !out.contains(&sys) {
            out.push(sys);
        }
    }
    if out.len() > MAX_RUNNER_SYSTEMS {
        return Err(format!("at most {MAX_RUNNER_SYSTEMS} systems are allowed"));
    }
    Ok(out)
}

/// Normalizes and deduplicates a list of runner capability labels.
pub fn normalize_labels(raw: &[String]) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for item in raw {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        let label = validate_label(trimmed)?;
        if !out.contains(&label) {
            out.push(label);
        }
    }
    if out.len() > MAX_RUNNER_LABELS {
        return Err(format!("at most {MAX_RUNNER_LABELS} labels are allowed"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_systems_and_labels() {
        assert_eq!(validate_system("x86_64-linux").unwrap(), "x86_64-linux");
        assert_eq!(validate_system("aarch64-linux").unwrap(), "aarch64-linux");
        assert_eq!(validate_system("aarch64-darwin").unwrap(), "aarch64-darwin");
        assert!(validate_system("linux").is_err());
        assert!(validate_system("x86_64-Linux").is_err());
        assert!(validate_system("x86_64-linux-gnu").is_err());

        assert_eq!(validate_label("big-ram").unwrap(), "big-ram");
        assert_eq!(validate_label("gpu.nvidia_l4").unwrap(), "gpu.nvidia_l4");
        assert!(validate_label("").is_err());
        assert!(validate_label("BigRam").is_err());
        assert!(validate_label("has space").is_err());
    }

    #[test]
    fn roundtrips_runner_wire_dtos() {
        let claim = ClaimedJob {
            job_id: "42".into(),
            kind: RunnerJobKind::Trunk,
            project_path: "alice/demo".into(),
            project_cache_key: "project_01".into(),
            commit_id: "deadbeef".into(),
            before_commit: Some("cafebabe".into()),
            proposal_number: None,
            target_system: "aarch64-linux".into(),
            lease_token: format!("{LEASE_TOKEN_PREFIX}abc"),
            lease_ttl_secs: DEFAULT_LEASE_TTL_SECS,
            source_url: "/api/v1/runner/jobs/42/source".into(),
            shelter_origin: None,
            pinned_trees: vec![],
            extra_fetch_hosts: vec![],
            fetch_credentials: None,
            repository: None,
            effect: None,
            allow_cache_publish: true,
            read_write_build_cache: true,
            limits: JobLimits::default(),
        };
        let encoded = serde_json::to_string(&claim).unwrap();
        let decoded: ClaimedJob = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, claim);
    }

    #[test]
    fn a_clear_covers_older_caches_of_its_project_only() {
        let hash = "0123456789abcdef0123456789abcdef";
        let private = format!("project_01-{hash}");
        let clear = CacheClear {
            project: "project_01".into(),
            generation: 2,
        };
        for cache in ["project_01", &private] {
            assert_eq!(CacheClear::cache_name(cache, 0), cache);
            for (generation, covered) in [(0, true), (1, true), (2, false), (10, false)] {
                let name = CacheClear::cache_name(cache, generation);
                assert_eq!(clear.covers(&name), covered, "{name}");
            }
        }
        assert!(!clear.covers("project_011") && !clear.covers("project_02"));
    }

    #[test]
    fn file_names_are_one_path_segment() {
        let hash = "0123456789abcdfghijklmnpqrsvwxyz";
        let drv = format!("/nix/store/{hash}-app-1.0?x=y.drv");
        assert_eq!(derivation_file_name(&drv), Some(hash));
        let nar = ReproOutput::nar_name(&drv, 1, true).unwrap();
        assert!(is_file_name(hash) && is_file_name(&nar), "{nar}");
        for bad in ["", ".", "..", ".hidden", "a/b", "a\\b", "a%2fb", "a b"] {
            assert!(!is_file_name(bad), "{bad}");
        }
        for bad in [
            format!("/nix/store/{hash}-app"),
            format!("/nix/store/../../etc/passwd-{hash}.drv"),
            format!("/nix/store/{}.drv", &hash[..20]),
        ] {
            assert_eq!(derivation_file_name(&bad), None, "{bad}");
        }
    }
}
