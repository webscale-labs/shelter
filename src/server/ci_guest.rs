//! The Playpen side of sandbox CI: turns what `playpen-nix`, which boots the VMs and runs Nix in
//! them, returns into Shelter's statuses, reports, and log text.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use playpen::CgroupMode;
use playpen_nix::{
    CacheLimits, CacheScope, Limits, NixRunner, NixSession, RunnerConfig, SessionSpec,
};
use tokio::io::AsyncWriteExt as _;

use super::ci::{
    CacheAccess, CheckReport, CheckRun, CheckStatus, RunUpdates, Runner, parse_report,
};
use super::ci_lock_pins::github_pins;
use super::ci_options::{CgroupChoice, CiOptions};

/// The Nix runner and the directory its files live in.
pub(crate) struct Machine {
    nix: NixRunner,
    state_dir: PathBuf,
}

impl Machine {
    pub(crate) fn open(
        vmm: &Path,
        image: &Path,
        state_dir: &Path,
        options: &CiOptions,
    ) -> anyhow::Result<Self> {
        let nix = NixRunner::open(RunnerConfig {
            vmm: vmm.to_owned(),
            image: image.to_owned(),
            state_dir: state_dir.to_owned(),
            cgroups: match &options.ci_cgroup {
                CgroupChoice::Off => CgroupMode::Off,
                CgroupChoice::SelfGroup => CgroupMode::FromSelf,
                CgroupChoice::Path(path) => CgroupMode::Path(path.clone()),
            },
            limits: Limits {
                cpus: options.ci_cpus,
                memory_mib: options.ci_memory_mib,
                check: Duration::from_secs(options.ci_check_timeout_secs),
                ..Limits::default()
            },
            caches: CacheLimits {
                build_mib: options.ci_build_cache_mib,
                public_mib: options.ci_public_cache_mib,
            },
        })
        .context("could not start the sandbox CI runner")?;
        Ok(Self {
            nix,
            state_dir: state_dir.to_owned(),
        })
    }

    /// The identity of the guest image: a manifest one image evaluated may differ in another.
    pub(super) fn image_id(&self) -> &str {
        self.nix.image_id()
    }

    /// Shrinks the dependency caches to their limits and deletes the build caches of projects not
    /// in `projects`. No job may be running.
    pub(super) fn collect_caches(&self, projects: &HashSet<String>) -> anyhow::Result<()> {
        Ok(self
            .nix
            .collect_caches(|project| projects.contains(project))?)
    }
}

/// Deletes the build cache of `project` under the runner directory `state_dir`, once the job that
/// uses it is over. A server may be running on the directory. Blocks.
pub(super) fn clear_build_cache(state_dir: &Path, project: &str) -> anyhow::Result<()> {
    Ok(playpen_nix::clear_build_cache(state_dir, project)?)
}

/// An offline VM with a checkout at `/source` and its locked sources imported.
pub(crate) struct PreparedGuest(NixSession);

impl PreparedGuest {
    pub(crate) async fn close(self) {
        self.0.close().await;
    }
}

/// Boots a VM for the checkout `source` of `project`, whose build cache it may use as `access`
/// says.
pub(crate) async fn start(
    runner: &Runner,
    source: &Path,
    project: &str,
    access: CacheAccess,
) -> anyhow::Result<PreparedGuest> {
    let checkout = source.to_owned();
    let pins = tokio::task::spawn_blocking(move || github_pins(&checkout)).await??;
    let project = project.to_owned();
    let cache = match access {
        CacheAccess::Read => CacheScope::Read { project },
        CacheAccess::ReadWrite => CacheScope::ReadWrite { project },
    };
    let session = runner
        .machine
        .nix
        .start(SessionSpec {
            source,
            pins: &pins,
            cache: &cache,
        })
        .await?;
    Ok(PreparedGuest(session))
}

impl From<playpen_nix::CheckStatus> for CheckStatus {
    fn from(status: playpen_nix::CheckStatus) -> Self {
        match status {
            playpen_nix::CheckStatus::Passed => Self::Passed,
            playpen_nix::CheckStatus::Failed => Self::Failed,
            playpen_nix::CheckStatus::TimedOut => Self::TimedOut,
            playpen_nix::CheckStatus::Error => Self::Error,
        }
    }
}

/// Builds `packages` and runs the flake checks, streaming the log to `updates` when given.
pub(crate) async fn check(
    guest: &PreparedGuest,
    packages: &[&str],
    updates: Option<&RunUpdates>,
) -> (CheckStatus, String, Option<CheckReport>) {
    let outcome = guest
        .0
        .check(packages, |log| {
            if let Some(updates) = updates {
                updates.send_replace(Arc::new(CheckRun::running(log.to_owned())));
            }
        })
        .await;
    let mut log = outcome.log;
    let report = outcome.report.and_then(|bytes| match parse_report(&bytes) {
        Ok(report) => Some(report),
        Err(error) => {
            let _ = writeln!(log, "\nShelter CI: ignoring check report: {error:#}");
            None
        }
    });
    (outcome.status.into(), log, report)
}

/// Evaluates the checkout's flake: the manifest's JSON and the evaluator's diagnostics, or the
/// failed status and its message.
pub(crate) async fn evaluate(
    guest: &PreparedGuest,
) -> Result<(Vec<u8>, String), (CheckStatus, String)> {
    match guest.0.evaluate().await {
        Ok(evaluation) => Ok((evaluation.manifest, evaluation.diagnostics)),
        Err(failure) => Err((failure.status.into(), failure.message)),
    }
}

/// The NARs of `outputs` and their runtime closures, as the tar `nix_cache::Bundle` reads, in an
/// unnamed file. It may take gigabytes, so it lies in the runner's directory rather than in a
/// temporary one that memory may back.
pub(crate) async fn export_cache(
    runner: &Runner,
    guest: &PreparedGuest,
    outputs: &[&str],
) -> anyhow::Result<std::fs::File> {
    let mut file = tokio::fs::File::from_std(tempfile::tempfile_in(&runner.machine.state_dir)?);
    guest.0.export(outputs, &mut file).await?;
    file.flush().await?;
    Ok(file.into_std().await)
}
