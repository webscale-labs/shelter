//! The Playpen side of sandbox CI: turns what `playpen-nix`, which boots the VMs and runs Nix in
//! them, returns into Shelter's statuses, reports, and log text.

#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use playpen::CgroupMode;
use playpen::egress::{CredentialRule, HostPattern};
use playpen_nix::{
    CacheLimits, CacheScope, CheckOptions, DebugSnapshotMeta, DebugVm, ExtraFetchHost,
    FetchCredentials, Limits, NixRunner, NixSession, PinnedTree, RunnerConfig, SessionSpec,
};
use tokio::io::AsyncWriteExt as _;

use super::ci::{CacheAccess, CheckRun, CheckStatus, LiveRunState, RunUpdates, Runner};
use super::ci_graph::BuildGraph;
use super::ci_lock_pins::source_pins_for_origin;
use super::ci_options::{CgroupChoice, CiOptions};
use super::ci_report::CheckReport;
use super::ci_shelter_pins::{self, ExportedShelterTree};
use super::fetch_hosts;
use super::secrets;
use crate::AppState;
use crate::server::typeid::ProjectId;

/// The Nix runner and the directory its files live in.
pub(crate) struct Machine {
    nix: NixRunner,
    vmm: PathBuf,
    image_dir: PathBuf,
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
            vmm: vmm.to_owned(),
            image_dir: image.to_owned(),
            state_dir: state_dir.to_owned(),
        })
    }

    pub(crate) fn effects_paths(&self) -> (&Path, &Path) {
        (&self.vmm, &self.image_dir)
    }

    pub(crate) fn nix(&self) -> &NixRunner {
        &self.nix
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
pub(crate) struct PreparedGuest {
    session: NixSession,
    /// Temporary exported Shelter input trees, kept alive for the session and deleted on drop.
    _pinned_trees: Vec<ExportedShelterTree>,
}

impl PreparedGuest {
    pub(crate) async fn close(self) {
        self.session.close().await;
    }
}

/// Boots a VM for the checkout `source` of `project`, whose build cache it may use as `access`
/// says.
pub(crate) async fn start(
    state: &AppState,
    runner: &Runner,
    consumer_project: &ProjectId,
    source: &Path,
    project: &str,
    access: CacheAccess,
) -> anyhow::Result<PreparedGuest> {
    let checkout = source.to_owned();
    let origin = state.auth_runtime.origin.clone();
    let extra_hosts = fetch_hosts::list_for_project(&state.db, consumer_project).await?;
    let extra_hosts_for_pins = extra_hosts.clone();
    let pins = tokio::task::spawn_blocking(move || {
        source_pins_for_origin(&checkout, Some(&origin), &extra_hosts_for_pins)
    })
    .await??;
    let exported_trees =
        ci_shelter_pins::export_shelter_trees(state, consumer_project, &pins.shelter).await?;
    let pinned_trees: Vec<PinnedTree> = exported_trees
        .iter()
        .map(|tree| PinnedTree {
            path: tree.path(),
            nar_hash: tree.nar_hash.clone(),
        })
        .collect();
    let playpen_extra_hosts: Vec<ExtraFetchHost> = extra_hosts
        .iter()
        .map(|h| ExtraFetchHost {
            host: h.host.clone(),
            allow_private: h.allow_private,
        })
        .collect();
    let project_creds = secrets::fetch_credentials_for_project(state, consumer_project).await?;
    let mut rule_audit_meta = std::collections::HashMap::new();
    let playpen_creds: Option<FetchCredentials> = project_creds.as_ref().map(|creds| {
        let mut rules = Vec::with_capacity(creds.rules.len());
        for (idx, rule) in creds.rules.iter().enumerate() {
            let Ok(pattern) = rule.host.parse::<HostPattern>() else {
                continue;
            };
            let rule_id = format!("{}:{idx}", rule.secret_id.as_str());
            rule_audit_meta.insert(
                rule_id.clone(),
                (
                    rule.secret_id.clone(),
                    rule.secret_name.clone(),
                    rule.host.clone(),
                ),
            );
            rules.push(
                CredentialRule::inject(pattern, rule.header.clone(), rule.value.clone())
                    .with_id(rule_id),
            );
        }
        FetchCredentials {
            cache_scope: Some(creds.cache_scope.clone()),
            rules,
        }
    });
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
            pins: &pins.github,
            tarballs: &pins.tarballs,
            git_pins: &pins.git,
            gitlab_pins: &pins.gitlab,
            sourcehut_pins: &pins.sourcehut,
            pinned_trees: &pinned_trees,
            extra_fetch_hosts: &playpen_extra_hosts,
            fetch_credentials: playpen_creds.as_ref(),
            cache: &cache,
        })
        .await?;
    for (rule_id, hits) in session.fetch_credential_hits() {
        if *hits == 0 {
            continue;
        }
        if let Some((secret_id, secret_name, host)) = rule_audit_meta.get(rule_id) {
            let _ = secrets::record_audit_event(
                state,
                consumer_project,
                Some(secret_id),
                secret_name,
                None,
                host,
                443,
                "source_fetch",
                *hits,
            )
            .await;
        }
    }
    Ok(PreparedGuest {
        session,
        _pinned_trees: exported_trees,
    })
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

/// How much of the reason why a report was refused goes to the log. It can quote the report.
const MAX_REFUSAL_CHARS: usize = 300;

/// The JSON of a report as Shelter stores it, or `None` for one without a test: most checks write
/// no results. What is wrong with a refused one goes to `log`.
fn read_report(bytes: Vec<u8>, log: &mut String) -> Option<String> {
    let read = || {
        let json = String::from_utf8(bytes).context("invalid check report")?;
        let summary = CheckReport::parse(&json)?.summary;
        let counts = [
            summary.passed,
            summary.failed,
            summary.skipped,
            summary.error,
        ];
        anyhow::Ok((counts != [0; 4]).then_some(json))
    };
    read().unwrap_or_else(|error| {
        let error = format!("{error:#}");
        let end = error
            .char_indices()
            .nth(MAX_REFUSAL_CHARS)
            .map_or(error.len(), |(index, _)| index);
        let _ = writeln!(
            log,
            "\nShelter CI: ignoring check report: {}",
            &error[..end]
        );
        None
    })
}

/// Builds `packages` and runs the flake checks, streaming the log and structured build graph to
/// `updates` when given: the status, the log, the JSON of a [`CheckReport`], and the JSON of a
/// [`BuildGraph`].
pub(crate) async fn check(
    guest: &PreparedGuest,
    packages: &[&str],
    updates: Option<&RunUpdates>,
) -> (CheckStatus, String, Option<String>, Option<String>) {
    check_with_options(guest, packages, false, updates).await
}

/// Like [`check`], optionally passing `--keep-failed` so failed derivation build directories stay
/// in `/tmp/nix-build-*` for [`capture_debug_snapshot`].
pub(crate) async fn check_with_options(
    guest: &PreparedGuest,
    packages: &[&str],
    keep_failed: bool,
    updates: Option<&RunUpdates>,
) -> (CheckStatus, String, Option<String>, Option<String>) {
    let outcome = guest
        .session
        .check_streaming_with_options(packages, CheckOptions { keep_failed }, |log, graph| {
            if let Some(updates) = updates {
                let graph = graph.map(BuildGraph::from);
                updates.send_replace(Arc::new(LiveRunState {
                    run: CheckRun::running(log.to_owned()),
                    graph,
                }));
            }
        })
        .await;
    let mut log = outcome.log;
    let report = outcome
        .report
        .and_then(|bytes| read_report(bytes, &mut log));
    let graph = outcome
        .graph
        .as_ref()
        .map(BuildGraph::from)
        .and_then(|graph| graph.to_json());
    (outcome.status.into(), log, report, graph)
}

/// Captures a VM snapshot into `dest` before closing `guest` (x86_64 only; returns `Ok(None)` on
/// architectures that do not support snapshots).
pub(crate) async fn capture_debug_snapshot(
    guest: &PreparedGuest,
    dest: &Path,
) -> anyhow::Result<Option<DebugSnapshotMeta>> {
    match guest.session.capture_debug_snapshot(dest).await {
        Ok(meta) => Ok(Some(meta)),
        Err(playpen_nix::Error::UnsupportedArch(_)) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// Opens a [`DebugVm`] from a previously captured failure snapshot.
pub(crate) async fn open_debug_vm_from_snapshot(
    runner: &Runner,
    snapshot_dir: &Path,
    source: &Path,
) -> anyhow::Result<DebugVm> {
    Ok(runner
        .machine
        .nix()
        .open_debug_vm_from_snapshot(snapshot_dir, source)
        .await?)
}

/// Opens a cold-booted [`DebugVm`] with locked inputs imported and no network access.
pub(super) async fn open_debug_vm_cold(
    state: &AppState,
    runner: &Runner,
    consumer_project: &ProjectId,
    source: &Path,
    cache_project: &str,
) -> anyhow::Result<(DebugVm, Vec<ExportedShelterTree>)> {
    let checkout = source.to_owned();
    let origin = state.auth_runtime.origin.clone();
    let extra_hosts = fetch_hosts::list_for_project(&state.db, consumer_project).await?;
    let extra_hosts_for_pins = extra_hosts.clone();
    let pins = tokio::task::spawn_blocking(move || {
        source_pins_for_origin(&checkout, Some(&origin), &extra_hosts_for_pins)
    })
    .await??;
    let exported_trees =
        ci_shelter_pins::export_shelter_trees(state, consumer_project, &pins.shelter).await?;
    let pinned_trees: Vec<PinnedTree> = exported_trees
        .iter()
        .map(|tree| PinnedTree {
            path: tree.path(),
            nar_hash: tree.nar_hash.clone(),
        })
        .collect();
    let playpen_extra_hosts: Vec<ExtraFetchHost> = extra_hosts
        .iter()
        .map(|h| ExtraFetchHost {
            host: h.host.clone(),
            allow_private: h.allow_private,
        })
        .collect();
    let cache = CacheScope::Read {
        project: cache_project.to_owned(),
    };
    // Debug VMs never inherit host fetch credentials (`fetch_credentials: None`).
    let vm = runner
        .machine
        .nix()
        .open_debug_vm_cold(SessionSpec {
            source,
            pins: &pins.github,
            tarballs: &pins.tarballs,
            git_pins: &pins.git,
            gitlab_pins: &pins.gitlab,
            sourcehut_pins: &pins.sourcehut,
            pinned_trees: &pinned_trees,
            extra_fetch_hosts: &playpen_extra_hosts,
            fetch_credentials: None,
            cache: &cache,
        })
        .await?;
    Ok((vm, exported_trees))
}

/// Evaluates the checkout's flake: the manifest's JSON, diagnostics, wall-clock duration in ms,
/// and optional guest cgroup peak RSS in bytes.
pub(crate) async fn evaluate(
    guest: &PreparedGuest,
) -> Result<(Vec<u8>, String, u64, Option<u64>), (CheckStatus, String)> {
    match guest.session.evaluate().await {
        Ok(evaluation) => Ok((
            evaluation.manifest,
            evaluation.diagnostics,
            evaluation.eval_duration_ms,
            evaluation.eval_peak_rss_bytes,
        )),
        Err(failure) => Err((failure.status.into(), failure.message)),
    }
}

/// Evaluates a single flake attribute path (`path:/source#<attr_path>`) strictly offline with
/// IFD disabled, bounded output bytes, and a strict timeout.
pub(crate) async fn eval_attr(
    guest: &PreparedGuest,
    attr_path: &str,
    timeout: std::time::Duration,
    max_bytes: u64,
) -> Result<playpen_nix::AttrEvaluation, (CheckStatus, String)> {
    guest
        .session
        .eval_attr(attr_path, timeout, max_bytes)
        .await
        .map_err(|failure| (failure.status.into(), failure.message))
}

/// Captures dix v1-compatible JSON closure snapshots for each built derivation or store path
/// inside the offline VM (without publishing to the binary cache).
pub(crate) async fn snapshots(guest: &PreparedGuest, outputs: &[&str]) -> anyhow::Result<Vec<u8>> {
    Ok(guest.session.snapshots(outputs).await?)
}

/// Rebuilds each derivation in `drvs` offline with `nix build --rebuild --keep-failed` and
/// returns per-derivation reproducibility results (including original and `.check` NARs on diff).
pub(crate) async fn rebuild(
    guest: &PreparedGuest,
    drvs: &[&str],
) -> anyhow::Result<Vec<RebuildResult>> {
    let outcome = guest.session.rebuild(drvs).await?;
    Ok(outcome
        .entries
        .into_iter()
        .map(|e| RebuildResult {
            drv_path: e.drv_path,
            store_path: e.store_path,
            status: match e.status {
                playpen_nix::RebuildStatus::Reproducible => "reproducible",
                playpen_nix::RebuildStatus::Differs => "differs",
                playpen_nix::RebuildStatus::Failed => "failed",
            },
            original_nar: e.original_nar,
            check_nar: e.check_nar,
            log: e.log,
        })
        .collect())
}

pub(crate) struct RebuildResult {
    pub drv_path: String,
    pub store_path: Option<String>,
    pub status: &'static str,
    pub original_nar: Option<Vec<u8>>,
    pub check_nar: Option<Vec<u8>>,
    pub log: String,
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
    guest.session.export(outputs, &mut file).await?;
    file.flush().await?;
    Ok(file.into_std().await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_a_report_as_printed_and_logs_little_of_a_refused_one() {
        let read = |json: &str| {
            let mut log = String::new();
            (read_report(json.as_bytes().to_vec(), &mut log), log)
        };
        let report = |passed: u32, status: &str| {
            format!(
                r#"{{"failed":[],"summary":{{"passed":{passed},"failed":0,"skipped":0,"error":0,"flaky":0}},"results":[{{"check":"unit","name":"a","status":"{status}"}}]}}"#
            )
        };
        let good = report(1, "passed");
        assert_eq!(read(&good), (Some(good.clone()), String::new()));
        let empty = good.replace("\"passed\":1", "\"passed\":0");
        assert_eq!(read(&empty), (None, String::new()));

        let prefix = "\nShelter CI: ignoring check report: ";
        let (stored, log) = read(&report(1, &"é".repeat(100_000)));
        assert_eq!(stored, None);
        let reason = log.strip_prefix(prefix).unwrap().trim_end();
        assert_eq!(reason.chars().count(), MAX_REFUSAL_CHARS);
        assert!(reason.starts_with("invalid check report: "), "{reason}");
    }
}
