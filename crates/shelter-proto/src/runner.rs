//! Wire protocol types for remote CI runners (`shelter-runner`) talking to `shelter-server`.
//!
//! All runner HTTP endpoints live under [`RUNNER_API_PREFIX`] (`/api/v1/runner`):
//! - `POST /api/v1/runner/poll` (runner bearer token `shlr_...`)
//! - `GET  /api/v1/runner/jobs/{job_id}/source` (per-lease bearer token `shlj_...`)
//! - `POST /api/v1/runner/jobs/{job_id}/heartbeat` (per-lease bearer token `shlj_...`)
//! - `POST /api/v1/runner/jobs/{job_id}/progress` (per-lease bearer token `shlj_...`)
//! - `POST /api/v1/runner/jobs/{job_id}/artifacts` (per-lease bearer token `shlj_...`)
//! - `POST /api/v1/runner/jobs/{job_id}/complete` (per-lease bearer token `shlj_...`)

use serde::{Deserialize, Serialize};

/// Prefix of static enrollment bearer tokens held by a `shelter-runner` daemon.
pub const RUNNER_TOKEN_PREFIX: &str = "shlr_";

/// Prefix of ephemeral per-job lease bearer tokens minted on every claim.
pub const LEASE_TOKEN_PREFIX: &str = "shlj_";

/// Base path of the runner HTTP API on `shelter-server`.
pub const RUNNER_API_PREFIX: &str = "/api/v1/runner";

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
}

/// Terminal status reported by a runner when completing a job.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunnerJobStatus {
    Passed,
    Failed,
    TimedOut,
    Error,
}

/// Resource limits the server instructs a runner to apply to a sandboxed job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobLimits {
    pub cpus: u8,
    pub memory_mib: u32,
    pub check_timeout_secs: u64,
}

impl Default for JobLimits {
    fn default() -> Self {
        Self {
            cpus: 2,
            memory_mib: 4096,
            check_timeout_secs: 300,
        }
    }
}

/// Request body of `POST /api/v1/runner/poll`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PollRequest {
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

/// Effect execution plan delivered transiently to a trusted remote runner for `RunnerJobKind::Effect`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectJobConfig {
    pub effect_name: String,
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

/// Response body of `POST /api/v1/runner/poll` when a job is claimed (HTTP 200).
/// HTTP 204 No Content means no matching job became available before the poll window elapsed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimedJob {
    /// Opaque server job identifier (e.g. `"42"` matching `sandbox_jobs.id`).
    pub job_id: String,
    pub kind: RunnerJobKind,
    pub project_path: String,
    /// Stable per-project cache namespace key used on the runner's local disk cache.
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
    /// Optional Shelter-hosted pinned trees required by `flake.lock` / Tack locks (C2).
    #[serde(default)]
    pub pinned_trees: Vec<PinnedTreeRef>,
    /// Optional project-configured extra HTTPS fetch hosts (with admin-approved `allow_private`).
    #[serde(default)]
    pub extra_fetch_hosts: Vec<ExtraFetchHostRef>,
    /// Optional host-side proxy credentials for private source inputs (trusted runners only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetch_credentials: Option<FetchCredentialsRef>,
    /// Effect execution configuration (present only for `RunnerJobKind::Effect` on trusted runners).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<EffectJobConfig>,
    /// Optional pre-computed package derivation paths to build (empty means runner derives from manifest).
    #[serde(default)]
    pub packages_to_build: Vec<String>,
    /// Whether this job is allowed to upload NAR exports to `/artifacts` for binary cache signing.
    pub allow_cache_publish: bool,
    /// Whether the runner may update its local persistent build cache for this project.
    pub read_write_build_cache: bool,
    pub limits: JobLimits,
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
}

/// Response body of `POST /api/v1/runner/jobs/{job_id}/artifacts`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactUploadResponse {
    pub published: u64,
    pub total: u64,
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
    /// Structured effect result summary JSON (for `RunnerJobKind::Effect`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_json: Option<String>,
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
            pinned_trees: vec![],
            extra_fetch_hosts: vec![],
            fetch_credentials: None,
            effect: None,
            packages_to_build: vec![],
            allow_cache_publish: true,
            read_write_build_cache: true,
            limits: JobLimits::default(),
        };
        let encoded = serde_json::to_string(&claim).unwrap();
        let decoded: ClaimedJob = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, claim);
    }
}
