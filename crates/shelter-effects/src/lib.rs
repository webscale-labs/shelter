//! What the Shelter server's own CI runner and remote runners share: the sandbox of jobs ([`nix`]), their
//! [`checkout`]s, and running Hercules CI effects. And the microVMs of [`app`]s, which only the server runs.
//!
//! [`Executor`] boots a microVM for one effect. What the VM can reach is on the host's side: an egress
//! proxy that puts secrets in place of placeholders, an SSH agent ([`agent`]), and the state API and the
//! dry run's recorder ([`services`]). Whoever runs the effect supplies the rest with [`EffectHost`].

pub mod agent;
pub mod app;
pub mod checkout;
mod dry_run;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod executor;
mod mask;
pub mod meta;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub mod nix;
mod services;

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use bytes::Bytes;
use shelter_proto::pins::{ExtraFetchHost, SourcePins};
use shelter_proto::runner::{
    CompleteRequest, CredentialHit, EffectResultSummary, FetchCredentialsRef, RunnerJobStatus,
    SshSignRef,
};

pub use dry_run::{DRY_RUN_LIMIT, DryRunReport, EffectSource, dry_run, export};
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub use executor::{ENVIRONMENT, Executor, ExecutorConfig, FILES, debug_files};
pub use mask::{Mask, mask_fetch_error};
pub use services::{MAX_STATE_BYTES, RecordedRequest, STATE_HOST, valid_state_name};

/// The most log text an effect keeps, like every other job: the newest output wins.
pub const MAX_LOG_BYTES: usize = 64 << 10;

/// How long an effect's closure may take to get into its VM, on top of the effect's own time.
pub const IMPORT_LIMIT_SECS: u64 = 300;

/// The rule that puts the state API's token in place of its placeholder.
pub const STATE_RULE: &str = "internal:hercules-ci";

/// Where the cgroups of the virtual machines go.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cgroups {
    Off,
    /// In the cgroup of this process, which moves into a child of it.
    SelfGroup,
    /// In this directory of the cgroup file system.
    Path(PathBuf),
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
impl From<Cgroups> for playpen::CgroupMode {
    fn from(cgroups: Cgroups) -> Self {
        match cgroups {
            Cgroups::Off => Self::Off,
            Cgroups::SelfGroup => Self::FromSelf,
            Cgroups::Path(path) => Self::Path(path),
        }
    }
}

/// Lets this process have as many files open as the system allows at all, and returns how many. Most systems
/// start programs with 1,024.
pub fn raise_file_limit() -> u64 {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid `rlimit` for the time of the call.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return 0;
    }
    let raised = libc::rlimit {
        rlim_cur: limit.rlim_max,
        ..limit
    };
    // SAFETY: as above.
    match unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raised) } {
        0 => raised.rlim_cur,
        _ => limit.rlim_cur,
    }
}

/// The virtual machines of CI jobs and their caches.
#[derive(Clone, Debug)]
pub struct SandboxConfig {
    /// The `playpen-vmm` executable.
    pub vmm: PathBuf,
    /// The Playpen Nix image.
    pub image: PathBuf,
    /// Owned by one process alone.
    pub state_dir: PathBuf,
    pub cgroups: Cgroups,
    pub cpus: u8,
    pub memory_mib: u32,
    pub check_timeout_secs: u64,
    pub build_cache_mib: u64,
    pub public_cache_mib: u64,
}

/// A tree on the host that a locked input names, checked against `nar_hash` inside the offline VM.
pub struct PinnedTree {
    pub path: PathBuf,
    pub nar_hash: String,
}

/// What one job's VM gets.
pub struct SessionInputs<'a> {
    /// The checkout, mounted read-only.
    pub source: &'a Path,
    pub pins: &'a SourcePins,
    pub pinned_trees: Vec<PinnedTree>,
    pub extra_fetch_hosts: &'a [ExtraFetchHost],
    pub fetch_credentials: Option<&'a FetchCredentialsRef>,
    /// The project's build cache.
    pub cache: &'a str,
    /// Whether the job also saves its builds there.
    pub saves_builds: bool,
}

/// Effects need a microVM, so on other systems no executor exists.
#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
pub enum Executor {}

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
impl Executor {
    pub async fn run(
        &self,
        _: &shelter_proto::runner::EffectJobConfig,
        _: &std::path::Path,
        _: std::sync::Arc<dyn EffectHost>,
    ) -> EffectReport {
        match *self {}
    }

    pub async fn run_until(
        &self,
        _: &shelter_proto::runner::EffectJobConfig,
        _: &std::path::Path,
        _: std::sync::Arc<dyn EffectHost>,
        _: impl Future<Output = ()> + Send,
    ) -> EffectReport {
        match *self {}
    }
}

/// What an effect needs from whoever runs it.
#[async_trait]
pub trait EffectHost: Send + Sync {
    /// Signs a user certificate for `public_key` with the project's SSH CA. Called at most once.
    async fn certificate(&self, public_key: &str) -> anyhow::Result<Certificate>;
    async fn read_state(&self, name: &str) -> anyhow::Result<Option<Bytes>>;
    async fn write_state(&self, name: &str, data: Bytes) -> anyhow::Result<()>;
    /// Gets the whole current log about once a second while it changes.
    async fn log(&self, log: String);
}

pub struct Certificate {
    pub openssh: String,
    pub key_id: String,
}

/// How an effect ended.
#[derive(Clone, Debug)]
pub struct EffectReport {
    pub status: RunnerJobStatus,
    /// Without secret values, at most [`MAX_LOG_BYTES`] and one line.
    pub log: String,
    pub summary: EffectResultSummary,
    pub credential_hits: Vec<CredentialHit>,
    pub ssh_signs: Vec<SshSignRef>,
    /// What a dry run would have sent.
    pub recorded: Vec<RecordedRequest>,
}

impl EffectReport {
    /// An effect that never started.
    pub fn error(message: String) -> Self {
        Self {
            status: RunnerJobStatus::Error,
            log: message,
            summary: EffectResultSummary::default(),
            credential_hits: Vec::new(),
            ssh_signs: Vec::new(),
            recorded: Vec::new(),
        }
    }
}

impl From<EffectReport> for CompleteRequest {
    fn from(report: EffectReport) -> Self {
        CompleteRequest {
            elapsed_ms: Some(report.summary.duration_ms),
            effect_result: Some(report.summary),
            credential_hits: report.credential_hits,
            ssh_signs: report.ssh_signs,
            ..CompleteRequest::new(report.status, report.log)
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn as_many_files_may_be_open_as_the_system_allows() {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        let raised = super::raise_file_limit();
        // SAFETY: `limit` is a valid `rlimit` for the time of the call.
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
            0
        );
        assert_eq!((raised, limit.rlim_cur), (limit.rlim_max, limit.rlim_max));
    }
}
