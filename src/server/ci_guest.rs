//! The Playpen side of sandbox CI: turns what `playpen-nix`, which boots the VMs and runs Nix in
//! them, returns into Shelter's statuses, reports, and log text.

#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, ensure};
use playpen::CgroupMode;
use playpen::egress::{CredentialRule, HostPattern};
use playpen_nix::{
    CacheLimits, CacheScope, CheckOptions, DebugSnapshotMeta, DebugVm, ExtraFetchHost,
    FetchCredentials, FetchPins, Limits, NixRunner, NixSession, PinnedTree, RunnerConfig,
    ScipIndexer, SessionSpec,
};
use shelter_effects::{Executor, ExecutorConfig};
use shelter_proto::runner::{ReproOutcome, ReproOutput, ReproStatus, ScipBuild};
use tokio::io::AsyncWriteExt as _;

use super::ci::{CacheAccess, CheckRun, CheckStatus, Checkout, LiveRunState, RunUpdates, Runner};
use super::ci_effects::repository_info;
use super::ci_graph::BuildGraph;
use super::ci_lock_pins::fetch_pins;
use super::ci_options::{CgroupChoice, CiOptions};
use super::ci_report::read_report;
use super::ci_shelter_pins::{self, ExportedShelterTree, JobInputs, job_inputs, project_of_cache};
use super::secrets;
use crate::AppState;

/// The Nix runner and the directory its files live in.
pub(crate) struct Machine {
    nix: NixRunner,
    effects: Executor,
    /// For the large files of running jobs. Empty when the server starts.
    scratch: PathBuf,
}

impl Machine {
    pub(crate) fn open(
        vmm: &Path,
        image: &Path,
        state_dir: &Path,
        options: &CiOptions,
    ) -> anyhow::Result<Self> {
        let cgroups = match &options.ci_cgroup {
            CgroupChoice::Off => CgroupMode::Off,
            CgroupChoice::SelfGroup => CgroupMode::FromSelf,
            CgroupChoice::Path(path) => CgroupMode::Path(path.clone()),
        };
        let nix = NixRunner::open(RunnerConfig {
            vmm: vmm.to_owned(),
            image: image.to_owned(),
            state_dir: state_dir.to_owned(),
            cgroups: cgroups.clone(),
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
        let effects = Executor::open(ExecutorConfig {
            vmm: vmm.to_owned(),
            image: image.to_owned(),
            state_dir: state_dir.join("effects"),
            cgroups,
            cpus: options.ci_cpus,
            memory_mib: options.ci_memory_mib,
        })
        .context("could not start the effects runner")?;
        // The Nix runner has locked the directory, so these are of a server that is gone.
        let scratch = state_dir.join("scratch");
        if scratch.try_exists()? {
            std::fs::remove_dir_all(&scratch)?;
        }
        std::fs::create_dir(&scratch)?;
        Ok(Self {
            nix,
            effects,
            scratch,
        })
    }

    /// The directory for the large files of running jobs.
    pub(crate) fn scratch(&self) -> &Path {
        &self.scratch
    }

    /// Runs effects, in VMs of their own that have a network.
    pub(crate) fn effects(&self) -> &Executor {
        &self.effects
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
            .collect_caches(|cache| projects.contains(project_of_cache(cache)))?)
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

/// [`JobInputs`] as `playpen-nix` takes them.
struct GuestInputs {
    pins: FetchPins,
    /// Exported from storage; deleted on drop.
    exported: Vec<ExportedShelterTree>,
    pinned_trees: Vec<PinnedTree>,
    extra_hosts: Vec<ExtraFetchHost>,
}

impl GuestInputs {
    async fn new(state: &AppState, inputs: &JobInputs) -> anyhow::Result<Self> {
        let exported = ci_shelter_pins::export_shelter_trees(state, &inputs.shelter).await?;
        let pinned_trees = exported.iter().map(|tree| PinnedTree {
            path: tree.path(),
            nar_hash: tree.nar_hash.clone(),
        });
        let extra_hosts = inputs.extra_hosts.iter().map(|host| ExtraFetchHost {
            host: host.host.clone(),
            allow_private: host.allow_private,
        });
        Ok(Self {
            pins: fetch_pins(inputs.pins.clone()),
            pinned_trees: pinned_trees.collect(),
            extra_hosts: extra_hosts.collect(),
            exported,
        })
    }

    fn spec<'a>(
        &'a self,
        source: &'a Path,
        cache: &'a CacheScope,
        fetch_credentials: Option<&'a FetchCredentials>,
    ) -> SessionSpec<'a> {
        SessionSpec {
            source,
            pins: &self.pins.github,
            tarballs: &self.pins.tarballs,
            git_pins: &self.pins.git,
            gitlab_pins: &self.pins.gitlab,
            sourcehut_pins: &self.pins.sourcehut,
            pinned_trees: &self.pinned_trees,
            extra_fetch_hosts: &self.extra_hosts,
            fetch_credentials,
            cache,
        }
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
    let repository = repository_info(state, &project, &checkout.commit, bookmark).await?;
    let inputs = job_inputs(state, &project, &checkout.commit).await?;
    let guest = GuestInputs::new(state, &inputs).await?;
    let mut credentials = None;
    if let Some(fetch) = &inputs.credentials {
        let mut rules = Vec::with_capacity(fetch.credentials.rules.len());
        for rule in &fetch.credentials.rules {
            let pattern = rule.host.parse::<HostPattern>().with_context(|| {
                format!("the secret {:?} has an invalid host", rule.secret_name)
            })?;
            rules.push(
                CredentialRule::inject(pattern, rule.header.clone(), rule.value.clone())
                    .with_id(rule.id.clone()),
            );
        }
        let trusted = fetch_pins(fetch.pins.clone());
        let credential = FetchCredentials {
            cache_scope: Some(fetch.credentials.cache_scope.clone()),
            rules,
        };
        credentials = Some((credential, trusted));
    }
    let cache = match access {
        CacheAccess::Read => CacheScope::Read {
            project: inputs.cache.clone(),
        },
        CacheAccess::ReadWrite => CacheScope::ReadWrite {
            project: inputs.cache.clone(),
        },
    };
    let source = checkout.source();
    let nix = &runner.machine.nix;
    let started = match &credentials {
        Some((credentials, trusted)) => {
            nix.start_trusting(guest.spec(&source, &cache, Some(credentials)), trusted)
                .await
        }
        None => nix.start(guest.spec(&source, &cache, None)).await,
    };
    if let Some(fetch) = &inputs.credentials {
        // A failed fetch used them too, and is what a probe for private sources looks like.
        let hits = match &started {
            Ok(session) => Some(session.fetch_credential_hits()),
            Err(error) => error.fetch_credential_hits(),
        };
        if let Some(hits) = hits {
            let uses = secrets::source_fetches(&fetch.credentials, hits);
            secrets::record_uses(&state.db, job_id, &project, &uses)
                .await
                .context("could not record the use of the project's credentials")?;
        }
        // A secret that was changed meanwhile must not leave its sources behind.
        let now = secrets::source_fetch_scope(&state.db, &project).await?;
        if now.as_ref() != Some(&fetch.credentials.cache_scope) {
            secrets::evict_source_bundles(state, &project).await?;
        }
    }
    let session = started.map_err(|error| {
        let hits = error.fetch_credential_hits();
        let used = hits.is_some_and(|hits| hits.values().any(|&hits| hits > 0));
        let error = match &inputs.credentials {
            // A host may answer with the credential that it refused.
            Some(fetch) if used => {
                let values = fetch
                    .credentials
                    .rules
                    .iter()
                    .map(|rule| rule.value.as_str());
                anyhow::Error::msg(shelter_effects::mask_fetch_error(
                    &error.to_string(),
                    values,
                ))
            }
            _ => error.into(),
        };
        inputs.explain(error)
    })?;
    if let Err(error) = session.set_repository(&repository).await {
        session.close().await;
        return Err(error.into());
    }
    Ok(PreparedGuest {
        session,
        _pinned_trees: guest.exported,
        unsupported: (inputs.pins.unsupported.iter())
            .map(|input| format!("Shelter CI: {input}\n"))
            .collect(),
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
    let options = CheckOptions {
        keep_failed,
        ..CheckOptions::default()
    };
    run_check(guest, packages, options, updates).await
}

/// Like [`check_with_options`], but the `packages` get `limit` on top of the time of the checks. Those
/// that are not built by then are left out: that does not fail the check.
pub(crate) async fn check_and_build(
    guest: &PreparedGuest,
    packages: &[&str],
    limit: Duration,
    keep_failed: bool,
    updates: &RunUpdates,
) -> (CheckStatus, String, Option<String>, Option<String>) {
    let options = CheckOptions {
        keep_failed,
        package_limit: Some(limit),
    };
    run_check(guest, packages, options, Some(updates)).await
}

async fn run_check(
    guest: &PreparedGuest,
    packages: &[&str],
    options: CheckOptions,
    updates: Option<&RunUpdates>,
) -> (CheckStatus, String, Option<String>, Option<String>) {
    let outcome = guest
        .session
        .check_streaming_with_options(packages, options, |log, graph| {
            if let Some(updates) = updates {
                let log = guest.unsupported.clone() + log;
                let graph = graph.map(BuildGraph::from);
                updates.send_replace(Arc::new(LiveRunState {
                    run: CheckRun::running(log),
                    graph,
                }));
            }
        })
        .await;
    let mut log = guest.unsupported.clone() + &outcome.log;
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
    let mut file = tokio::fs::File::create(target).await?;
    guest.session.export_effect(derivation, &mut file).await?;
    file.flush().await?;
    Ok(())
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
    max: u64,
) -> anyhow::Result<()> {
    let mut file = tokio::fs::File::create(target).await?;
    let session = &guest.session;
    match build.indexer.as_deref() {
        None => {
            session
                .build_scip(&build.derivation, &mut file, max)
                .await?;
        }
        Some(program) => {
            let indexer = [ScipIndexer::RustAnalyzer, ScipIndexer::ScipTypescript]
                .into_iter()
                .find(|indexer| indexer.program() == program)
                .with_context(|| format!("unknown indexer {program}"))?;
            let written = session.index_scip(&build.derivation, indexer, &mut file, max);
            ensure!(written.await?.is_some(), "the dev shell has no {program}");
        }
    }
    file.flush().await?;
    Ok(())
}

/// Builds `derivation` again and compares every output with its first build. Writes the NARs of
/// outputs that differ to `nars`, if they have at most `max_nar` bytes each, and gives the size of all.
pub(crate) async fn rebuild(
    guest: &PreparedGuest,
    derivation: &str,
    limit: Duration,
    max_nar: u64,
    nars: &Path,
) -> anyhow::Result<(ReproOutcome, u64)> {
    let outcome = guest.session.rebuild(derivation, limit, max_nar).await?;
    let mut bytes = 0;
    for (index, output) in outcome.outputs.iter().enumerate() {
        if !output.has_nars {
            continue;
        }
        for rebuilt in [false, true] {
            let name = ReproOutput::nar_name(derivation, index, rebuilt)
                .context("a rebuilt derivation has a bad name")?;
            let mut file = tokio::fs::File::create(nars.join(name)).await?;
            bytes += guest
                .session
                .rebuild_nar(index, rebuilt, &mut file, max_nar)
                .await?;
            file.flush().await?;
        }
    }
    let outputs = outcome.outputs.into_iter().map(|output| ReproOutput {
        name: output.name,
        store_path: output.store_path,
        original_hash: output.original_hash,
        rebuilt_hash: output.rebuilt_hash,
        has_nars: output.has_nars,
    });
    let outcome = ReproOutcome {
        derivation: derivation.to_owned(),
        status: match outcome.status {
            playpen_nix::RebuildStatus::Reproducible => ReproStatus::Reproducible,
            playpen_nix::RebuildStatus::Differs => ReproStatus::Differs,
            playpen_nix::RebuildStatus::Failed => ReproStatus::Failed,
        },
        outputs: outputs.collect(),
        log: outcome.log,
    };
    Ok((outcome, bytes))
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
