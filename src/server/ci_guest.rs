//! The Playpen side of sandbox CI: turns what `playpen-nix`, which boots the VMs and runs Nix in
//! them, returns into Shelter's statuses, reports, and log text.

#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use playpen_nix::{CheckOptions, DebugSnapshotMeta, DebugVm, NixRunner, NixSession};
use shelter_effects::nix::{self, Sandbox};
use shelter_effects::{Executor, PinnedTree, SandboxConfig, SessionInputs};
use shelter_proto::runner::{ReproOutcome, ScipBuild, SiteBuild, SiteExport};
use tokio::io::AsyncWriteExt as _;

use super::ci::{
    CacheAccess, CheckRun, CheckStatus, Checked, Checkout, LiveRunState, RunUpdates, Runner,
};
use super::ci_automation::persist;
use super::ci_effects::repository_info;
use super::ci_graph::BuildGraph;
use super::ci_options::CiOptions;
use super::ci_report::read_report;
use super::ci_shelter_pins::{
    ExportedShelterTree, export_shelter_trees, job_inputs, project_of_cache,
};
use super::db::write_txn;
use super::secrets;
use crate::AppState;

/// The sandbox of this server's own jobs.
pub(crate) struct Machine(Sandbox);

impl Machine {
    pub(crate) fn open(
        vmm: &Path,
        image: &Path,
        state_dir: &Path,
        options: &CiOptions,
    ) -> anyhow::Result<Self> {
        Ok(Self(Sandbox::open(SandboxConfig {
            vmm: vmm.to_owned(),
            image: image.to_owned(),
            state_dir: state_dir.to_owned(),
            cgroups: options.ci_cgroup.clone(),
            cpus: options.ci_cpus,
            memory_mib: options.ci_memory_mib,
            check_timeout_secs: options.ci_check_timeout_secs,
            build_cache_mib: options.ci_build_cache_mib,
            public_cache_mib: options.ci_public_cache_mib,
        })?))
    }

    /// The directory for the large files of running jobs.
    pub(crate) fn scratch(&self) -> &Path {
        &self.0.scratch
    }

    /// Runs effects, in VMs of their own that have a network.
    pub(crate) fn effects(&self) -> &Executor {
        &self.0.effects
    }

    pub(crate) fn nix(&self) -> &NixRunner {
        &self.0.nix
    }

    /// The identity of the guest image: a manifest one image evaluated may differ in another.
    pub(super) fn image_id(&self) -> &str {
        self.nix().image_id()
    }

    /// Shrinks the dependency caches to their limits and deletes the build caches of projects not
    /// in `projects`. No job may be running.
    pub(super) fn collect_caches(&self, projects: &HashSet<String>) -> anyhow::Result<()> {
        let keep = |cache: &str| projects.contains(project_of_cache(cache));
        Ok(self.nix().collect_caches(keep)?)
    }
}

/// Deletes the build caches of `project` under the runner directory `state_dir`, once the jobs that
/// use them are over, and gives whether there were any. A server may be running on the directory.
/// Blocks.
pub(super) fn clear_build_cache(state_dir: &Path, project: &str) -> anyhow::Result<bool> {
    let mut caches = playpen_nix::build_caches(state_dir)?;
    caches.retain(|cache| project_of_cache(cache) == project);
    for cache in &caches {
        playpen_nix::clear_build_cache(state_dir, cache)?;
    }
    Ok(!caches.is_empty())
}

/// Checks an attribute path before [`eval_attr`] gives it to Nix.
pub(super) fn validate_attr_path(attr_path: &str) -> Result<&str, &'static str> {
    playpen_nix::validate_attr_path(attr_path)
}

/// Deletes the sources that the runner in `state_dir` fetched with credentials of `project`. A server
/// may be running on the directory. Blocks.
pub(super) fn evict_source_bundles(state_dir: &Path, project: &str) -> anyhow::Result<()> {
    playpen_nix::evict_private_source_bundles(state_dir, project)?;
    Ok(())
}

/// An offline VM with a checkout at `/source` and its locked sources imported.
pub(crate) struct PreparedGuest {
    session: NixSession,
    /// Temporary exported Shelter input trees, kept alive for the session and deleted on drop.
    _pinned_trees: Vec<ExportedShelterTree>,
    /// The locked inputs that couldn't be fetched, for the logs: Nix doesn't say why one is missing.
    unsupported: String,
}

impl PreparedGuest {
    pub(crate) async fn close(self) {
        self.session.close().await;
    }

    /// Turns this VM, in which nothing was built, into a debug VM of `source`, its checkout, with the
    /// build inputs of the checks and of the derivations `wanted`. Gives what it needs to live, too.
    pub(super) async fn into_debug_vm(
        self,
        source: &Path,
        wanted: &[&str],
    ) -> anyhow::Result<(DebugVm, Vec<ExportedShelterTree>)> {
        let vm = self.session.into_debug_vm(source, wanted).await?;
        Ok((vm, self._pinned_trees))
    }
}

/// Boots a VM for `checkout`, whose project's build cache it may use as `access` says. The job
/// `job_id` is who used the project's credentials, if the locks need any ([`job_inputs`]).
///
/// What the VM evaluates gets the repository that the commit is in as the head of `bookmark`, or without
/// one of the default bookmark ([`repository_info`]): an effect may need it to evaluate at all.
pub(super) async fn start(
    state: &AppState,
    runner: &Runner,
    checkout: &Checkout,
    job_id: Option<i64>,
    bookmark: Option<&str>,
    access: CacheAccess,
) -> anyhow::Result<PreparedGuest> {
    let project = checkout.project_id();
    let prepare = async || {
        let repository = repository_info(state, &project, &checkout.commit, bookmark).await?;
        let inputs = job_inputs(state, &project, &checkout.commit).await?;
        let exported = export_shelter_trees(state, &inputs.shelter).await?;
        anyhow::Ok((repository, inputs, exported))
    };
    let (repository, inputs, exported) = persist(prepare).await?;
    let trees = exported.iter().map(|tree| PinnedTree {
        path: tree.path(),
        nar_hash: tree.nar_hash.clone(),
    });
    let credentials = inputs.credentials.as_ref().map(|fetch| {
        let scope = fetch.credentials.cache_scope.clone();
        fetch.for_runner(Some(scope))
    });
    let session = SessionInputs {
        source: &checkout.source(),
        pins: &inputs.pins,
        pinned_trees: trees.collect(),
        extra_fetch_hosts: &inputs.extra_hosts,
        fetch_credentials: credentials.as_ref(),
        cache: &inputs.cache,
        saves_builds: matches!(access, CacheAccess::ReadWrite),
    };
    let started = runner.machine.0.start(session).await;
    let hits = match &started {
        Ok(session) => session.fetch_credential_hits().clone(),
        Err(error) => nix::failed_fetch_hits(error),
    };
    if let Some(fetch) = &inputs.credentials {
        let uses = secrets::source_fetches(&fetch.credentials, &hits);
        persist(async || {
            let txn = write_txn(&state.db).await?;
            secrets::record_uses(&txn, job_id, &project, &uses).await?;
            Ok(txn.commit().await?)
        })
        .await
        .context("could not record the use of the project's credentials")?;
        // A secret that was changed meanwhile must not leave its sources behind.
        persist(async || {
            let now = secrets::source_fetch_scope(&state.db, &project).await?;
            if now.as_ref() != Some(&fetch.credentials.cache_scope) {
                secrets::evict_source_bundles(state, &project).await?;
            }
            Ok(())
        })
        .await?;
    }
    let session = started.map_err(|error| {
        let used = hits.values().any(|&hits| hits > 0);
        inputs.explain(match &inputs.credentials {
            // A host may answer with the credential that it refused.
            Some(fetch) if used => {
                let rules = fetch.credentials.rules.iter();
                let values = rules.map(|rule| rule.value.as_str());
                let message = shelter_effects::mask_fetch_error(&error.to_string(), values);
                anyhow::Error::msg(message)
            }
            _ => error,
        })
    })?;
    if let Err(error) = session.set_repository(&repository).await {
        session.close().await;
        return Err(error.into());
    }
    Ok(PreparedGuest {
        session,
        _pinned_trees: exported,
        unsupported: (inputs.pins.unsupported.iter())
            .map(|input| format!("Shelter CI: {input}\n"))
            .collect(),
    })
}

impl From<playpen_nix::CheckStatus> for CheckStatus {
    fn from(status: playpen_nix::CheckStatus) -> Self {
        nix::job_status(status).into()
    }
}

/// Builds `packages` and runs the flake checks, streaming the log and the build graph to `updates`. With
/// `keep_failed`, the build directories of failed derivations stay for [`capture_debug_snapshot`]. With a
/// `package_limit`, the packages get that on top of the time of the checks, and those that are not built
/// by then are left out without failing the check.
pub(crate) async fn check(
    guest: &PreparedGuest,
    packages: &[&str],
    keep_failed: bool,
    package_limit: Option<Duration>,
    updates: Option<&RunUpdates>,
) -> Checked {
    let options = CheckOptions {
        keep_failed,
        package_limit,
    };
    let outcome = guest
        .session
        .check_streaming_with_options(packages, options, |log, graph| {
            if let Some(updates) = updates {
                updates.send_replace(Arc::new(LiveRunState {
                    run: CheckRun::running(guest.unsupported.clone() + log),
                    graph: graph.map(BuildGraph::from),
                }));
            }
        })
        .await;
    let mut log = guest.unsupported.clone() + &outcome.log;
    let report = outcome
        .report
        .and_then(|bytes| read_report(bytes, &mut log));
    let graph = outcome.graph.as_ref().map(BuildGraph::from);
    Checked {
        status: outcome.status.into(),
        log,
        report,
        graph: graph.and_then(|graph| graph.to_json()),
    }
}

/// Captures a VM snapshot into `dest` before closing `guest` (x86_64 only; returns `Ok(None)` on
/// architectures that do not support snapshots). One of more than `max_bytes` is an error, and leaves nothing.
pub(crate) async fn capture_debug_snapshot(
    guest: &PreparedGuest,
    dest: &Path,
    max_bytes: u64,
) -> anyhow::Result<Option<DebugSnapshotMeta>> {
    let captured = guest.session.capture_debug_snapshot(dest, max_bytes);
    match captured.await {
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
) -> playpen_nix::Result<DebugVm> {
    let nix = runner.machine.nix();
    nix.open_debug_vm_from_snapshot(snapshot_dir, source).await
}

/// Whether [`open_debug_vm_from_snapshot`] refused the snapshot itself, which it then always does: it is
/// of another version of Playpen, of another image or CPU, or damaged. Other errors may pass.
pub(crate) fn is_snapshot_refused(error: &playpen_nix::Error) -> bool {
    use playpen_nix::Error;
    match error {
        Error::Context { error, .. } => is_snapshot_refused(error),
        Error::Sandbox(playpen::Error::SnapshotRefused(_)) => true,
        _ => false,
    }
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
        Err(failure) => Err((
            failure.status.into(),
            guest.unsupported.clone() + &failure.message,
        )),
    }
}

/// Builds what the effect `derivation` needs, but not the effect, and writes that closure to `target`.
/// The error has the build's log.
pub(crate) async fn export_effect(
    guest: &PreparedGuest,
    derivation: &str,
    target: &Path,
) -> anyhow::Result<()> {
    nix::export_effect(&guest.session, derivation, target).await
}

/// Evaluates a single flake attribute path (`path:/source#<attr_path>`) strictly offline with
/// IFD disabled, bounded output bytes, and a strict timeout.
pub(crate) async fn eval_attr(
    guest: &PreparedGuest,
    attr_path: &str,
    timeout: Duration,
    max_bytes: u64,
) -> Result<playpen_nix::AttrEvaluation, (CheckStatus, String)> {
    guest
        .session
        .eval_attr(attr_path, timeout, max_bytes)
        .await
        .map_err(|failure| (failure.status.into(), failure.message))
}

/// Where the value of the NixOS option `names` of `configuration` comes from, within `timeout`.
pub(crate) async fn option_origins(
    guest: &PreparedGuest,
    configuration: &str,
    names: &[String],
    timeout: Duration,
) -> Result<playpen_nix::OptionOrigins, (CheckStatus, String)> {
    let origins = guest.session.option_origins(configuration, names, timeout);
    origins
        .await
        .map_err(|failure| (failure.status.into(), failure.message))
}

/// The JSON of the runtime closures of those of `outputs` that are built. Publishes nothing.
pub(crate) async fn snapshots(guest: &PreparedGuest, outputs: &[&str]) -> anyhow::Result<Vec<u8>> {
    Ok(guest.session.snapshots(outputs).await?)
}

/// Builds `derivation`, apart from any check. The error has the build's log.
pub(crate) async fn build(
    guest: &PreparedGuest,
    derivation: &str,
    limit: Duration,
) -> anyhow::Result<()> {
    Ok(guest.session.build(derivation, limit).await?)
}

/// Makes the code index `build` and writes it to `target`. The error has the end of the log.
pub(crate) async fn build_scip(
    guest: &PreparedGuest,
    build: &ScipBuild,
    target: &Path,
) -> anyhow::Result<()> {
    nix::build_scip(&guest.session, build, target).await
}

/// Builds `site`, see [`nix::export_site`].
pub(crate) async fn export_site(
    guest: &PreparedGuest,
    site: &SiteBuild,
    target: &Path,
) -> SiteExport {
    nix::export_site(&guest.session, site, target).await
}

/// Rebuilds `derivation`, see [`nix::rebuild`].
pub(crate) async fn rebuild(
    guest: &PreparedGuest,
    derivation: &str,
    limit: Duration,
    max_nar: u64,
    nars: &Path,
) -> anyhow::Result<(ReproOutcome, u64)> {
    nix::rebuild(&guest.session, derivation, limit, max_nar, nars).await
}

/// The NARs of `outputs` and their runtime closures, as the tar `nix_cache::Bundle` reads, in an
/// unnamed file. It may take gigabytes, so it lies in the runner's directory rather than in a
/// temporary one that memory may back.
pub(crate) async fn export_cache(
    runner: &Runner,
    guest: &PreparedGuest,
    outputs: &[&str],
) -> anyhow::Result<std::fs::File> {
    let mut file = tokio::fs::File::from_std(tempfile::tempfile_in(runner.machine.scratch())?);
    guest.session.export(outputs, &mut file).await?;
    file.flush().await?;
    Ok(file.into_std().await)
}
