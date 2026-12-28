//! The sandbox that a runner's jobs run in ([`SandboxBackend`], [`SandboxSession`]), and the one with
//! Playpen's microVMs ([`PlaypenBackend`]). Tests have another one.

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use shelter_effects::Executor;
use shelter_proto::pins::{ExtraFetchHost, SourcePins};
#[cfg(doc)]
use shelter_proto::runner::ReproOutput;
use shelter_proto::runner::{
    CacheClear, CredentialHit, FetchCredentialsRef, ReproOutcome, RunnerJobStatus, ScipBuild,
};
use tokio::io::AsyncWrite;

/// A host-exported pinned tree verified against `nar_hash` inside the offline VM.
pub struct PinnedTreeInput {
    pub path: PathBuf,
    pub nar_hash: String,
}

/// Parameters required to start an isolated sandbox session for a single job.
pub struct BackendSessionSpec<'a> {
    pub source: &'a Path,
    pub pins: &'a SourcePins,
    pub pinned_trees: &'a [PinnedTreeInput],
    pub extra_fetch_hosts: &'a [ExtraFetchHost],
    pub fetch_credentials: Option<&'a FetchCredentialsRef>,
    /// The project's build cache.
    pub cache: &'a str,
    /// Whether the session also saves its builds there.
    pub saves_builds: bool,
}

/// Successful flake/Tack manifest evaluation result.
#[derive(Clone, Debug)]
pub struct EvalOutput {
    pub manifest: Vec<u8>,
    pub diagnostics: String,
    pub duration_ms: Option<u64>,
    pub peak_rss_bytes: Option<u64>,
}

/// Failed flake/Tack manifest evaluation result.
#[derive(Clone, Debug)]
pub struct EvalFailure {
    pub status: RunnerJobStatus,
    pub message: String,
}

/// Final outcome of building derivations and running checks inside the sandbox.
#[derive(Clone, Debug)]
pub struct CheckOutcome {
    pub status: RunnerJobStatus,
    pub log: String,
    pub report_json: Option<String>,
    pub graph_json: Option<String>,
}

/// Callback invoked with live log text and optional serialized `BuildGraph` JSON while checks run.
pub type ProgressCallback<'a> = &'a mut (dyn FnMut(&str, Option<&str>) + Send);

/// A sandbox runtime capable of spawning isolated per-job sessions for a native Nix `system`.
#[async_trait]
pub trait SandboxBackend: Send + Sync {
    /// Nix system string this backend executes natively (e.g. `x86_64-linux`, `aarch64-linux`).
    fn system(&self) -> &str;

    /// Digest of the guest image or sandbox toolchain (reported to Shelter for cache invalidation).
    fn image_id(&self) -> &str;

    /// Directory on the runner host suitable for large temporary NAR export bundles.
    fn scratch_dir(&self) -> &Path;

    /// Brings the caches on disk below their limits. Blocks.
    fn collect_caches(&self) -> anyhow::Result<()>;

    /// Deletes the build caches that `clear` covers, once the jobs that use them are over. Blocks.
    fn clear_caches(&self, clear: &CacheClear) -> anyhow::Result<()>;

    /// Starts an isolated session with `spec.source` mounted read-only and locked inputs imported.
    async fn start(&self, spec: BackendSessionSpec<'_>) -> anyhow::Result<Box<dyn SandboxSession>>;

    /// Runs effects, in VMs of their own that have a network. `None` if this sandbox cannot.
    fn executor(&self) -> Option<&Executor> {
        None
    }
}

/// One live isolated sandbox session for a single CI job.
#[async_trait]
pub trait SandboxSession: Send + Sync {
    /// Evaluates the project's flake or Tack entrypoint and returns its JSON manifest.
    async fn evaluate(&self) -> Result<EvalOutput, EvalFailure>;

    /// Builds `packages` (derivation paths) and runs checks, streaming log + build graph JSON.
    /// With a `package_limit`, the packages get that on top of the time of the checks, and those that
    /// are not built by then are left out without failing the check.
    async fn check_streaming(
        &self,
        packages: &[&str],
        package_limit: Option<Duration>,
        on_update: ProgressCallback<'_>,
    ) -> CheckOutcome;

    /// Builds `derivation`, apart from any check. The error has the build's log.
    async fn build(&self, derivation: &str, limit: Duration) -> anyhow::Result<()>;

    /// The JSON of the runtime closures of those of `packages` that are built.
    async fn snapshots(&self, packages: &[&str]) -> anyhow::Result<String>;

    /// Makes the code index `build` and writes it to `target`. The error has the end of the log.
    async fn build_scip(&self, build: &ScipBuild, target: &Path) -> anyhow::Result<()>;

    /// Builds `derivation` again and compares every output with its first build. Writes the NARs of
    /// outputs that differ to `nars`, named by [`ReproOutput::nar_name`], if they have at most
    /// `max_nar` bytes each.
    async fn rebuild(
        &self,
        derivation: &str,
        limit: Duration,
        max_nar: u64,
        nars: &Path,
    ) -> anyhow::Result<ReproOutcome>;

    /// How often the fetch of the locked inputs used each credential.
    fn fetch_credential_hits(&self) -> Vec<CredentialHit>;

    /// Exports `packages` and their runtime closures as a tar archive readable by `nix_cache::Bundle`.
    async fn export_nars(
        &self,
        packages: &[&str],
        out: &mut (dyn AsyncWrite + Unpin + Send),
    ) -> anyhow::Result<u64>;

    /// Sets what the flake's `herculesCI` gets as arguments in later evaluations.
    async fn set_repository(&self, repository: &serde_json::Value) -> anyhow::Result<()>;

    /// Builds what the effect `derivation` needs, but not the effect, and writes that closure to
    /// `target`. The error has the build's log.
    async fn export_effect(&self, derivation: &str, target: &Path) -> anyhow::Result<()>;

    /// Tears down the sandbox cleanly and releases its resources.
    async fn close(self: Box<Self>);
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod playpen_backend {
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use anyhow::Context as _;
    use async_trait::async_trait;
    use playpen_nix::{CacheScope, CheckOptions, CheckStatus, NixSession, PinnedTree};
    use shelter_effects::nix::{self, Sandbox, SessionInputs, credential_hits};
    use shelter_effects::{Executor, SandboxConfig};
    use shelter_proto::runner::{
        CacheClear, CredentialHit, ReproOutcome, RunnerJobStatus, ScipBuild,
    };
    use tokio::io::AsyncWrite;

    use super::{
        BackendSessionSpec, CheckOutcome, EvalFailure, EvalOutput, ProgressCallback,
        SandboxBackend, SandboxSession,
    };

    fn map_status(status: CheckStatus) -> RunnerJobStatus {
        match status {
            CheckStatus::Passed => RunnerJobStatus::Passed,
            CheckStatus::Failed => RunnerJobStatus::Failed,
            CheckStatus::TimedOut => RunnerJobStatus::TimedOut,
            CheckStatus::Error => RunnerJobStatus::Error,
        }
    }

    pub struct PlaypenBackend {
        sandbox: Sandbox,
        state_dir: PathBuf,
    }

    impl PlaypenBackend {
        pub fn open(config: SandboxConfig) -> anyhow::Result<Self> {
            let state_dir = config.state_dir.clone();
            Ok(Self {
                sandbox: Sandbox::open(config)?,
                state_dir,
            })
        }
    }

    #[async_trait]
    impl SandboxBackend for PlaypenBackend {
        fn system(&self) -> &str {
            if cfg!(target_arch = "aarch64") {
                "aarch64-linux"
            } else {
                "x86_64-linux"
            }
        }

        fn image_id(&self) -> &str {
            self.sandbox.nix.image_id()
        }

        fn scratch_dir(&self) -> &Path {
            &self.sandbox.scratch
        }

        fn collect_caches(&self) -> anyhow::Result<()> {
            // The runner is not told which projects are gone. Their caches are the least recently used.
            Ok(self.sandbox.nix.collect_caches(|_| true)?)
        }

        fn clear_caches(&self, clear: &CacheClear) -> anyhow::Result<()> {
            for cache in playpen_nix::build_caches(&self.state_dir)? {
                if clear.covers(&cache) {
                    playpen_nix::clear_build_cache(&self.state_dir, &cache)?;
                }
            }
            Ok(())
        }

        async fn start(
            &self,
            spec: BackendSessionSpec<'_>,
        ) -> anyhow::Result<Box<dyn SandboxSession>> {
            let trees = spec.pinned_trees.iter().map(|tree| PinnedTree {
                path: tree.path.clone(),
                nar_hash: tree.nar_hash.clone(),
            });
            let trees: Vec<_> = trees.collect();
            let project = spec.cache.to_owned();
            let cache = if spec.saves_builds {
                CacheScope::ReadWrite { project }
            } else {
                CacheScope::Read { project }
            };
            let session = self.sandbox.start(SessionInputs {
                source: spec.source,
                pins: spec.pins,
                pinned_trees: &trees,
                extra_fetch_hosts: spec.extra_fetch_hosts,
                fetch_credentials: spec.fetch_credentials,
                cache: &cache,
            });
            Ok(Box::new(PlaypenSession(session.await?)))
        }

        fn executor(&self) -> Option<&Executor> {
            Some(&self.sandbox.effects)
        }
    }

    /// The uses of credentials by a fetch that failed with `error`.
    pub fn failed_fetch_hits(error: &anyhow::Error) -> Vec<CredentialHit> {
        credential_hits(&nix::failed_fetch_hits(error))
    }

    struct PlaypenSession(NixSession);

    #[async_trait]
    impl SandboxSession for PlaypenSession {
        async fn evaluate(&self) -> Result<EvalOutput, EvalFailure> {
            match self.0.evaluate().await {
                Ok(eval) => Ok(EvalOutput {
                    manifest: eval.manifest,
                    diagnostics: eval.diagnostics,
                    duration_ms: Some(eval.eval_duration_ms),
                    peak_rss_bytes: eval.eval_peak_rss_bytes,
                }),
                Err(fail) => Err(EvalFailure {
                    status: map_status(fail.status),
                    message: fail.message,
                }),
            }
        }

        async fn check_streaming(
            &self,
            packages: &[&str],
            package_limit: Option<Duration>,
            on_update: ProgressCallback<'_>,
        ) -> CheckOutcome {
            let options = CheckOptions {
                package_limit,
                ..CheckOptions::default()
            };
            let outcome = self
                .0
                .check_streaming_with_options(packages, options, |log, graph| {
                    let graph_json = graph.and_then(|g| serde_json::to_string(g).ok());
                    on_update(log, graph_json.as_deref());
                })
                .await;
            let report_json = outcome
                .report
                .and_then(|bytes| String::from_utf8(bytes).ok());
            let graph_json = outcome
                .graph
                .as_ref()
                .and_then(|g| serde_json::to_string(g).ok());
            CheckOutcome {
                status: map_status(outcome.status),
                log: outcome.log,
                report_json,
                graph_json,
            }
        }

        async fn export_nars(
            &self,
            packages: &[&str],
            out: &mut (dyn AsyncWrite + Unpin + Send),
        ) -> anyhow::Result<u64> {
            Ok(self.0.export(packages, out).await?)
        }

        async fn build(&self, derivation: &str, limit: Duration) -> anyhow::Result<()> {
            Ok(self.0.build(derivation, limit).await?)
        }

        async fn snapshots(&self, packages: &[&str]) -> anyhow::Result<String> {
            let json = self.0.snapshots(packages).await?;
            String::from_utf8(json).context("the closures are not valid UTF-8")
        }

        async fn build_scip(&self, build: &ScipBuild, target: &Path) -> anyhow::Result<()> {
            nix::build_scip(&self.0, build, target).await
        }

        async fn rebuild(
            &self,
            derivation: &str,
            limit: Duration,
            max_nar: u64,
            nars: &Path,
        ) -> anyhow::Result<ReproOutcome> {
            let (outcome, _) = nix::rebuild(&self.0, derivation, limit, max_nar, nars).await?;
            Ok(outcome)
        }

        fn fetch_credential_hits(&self) -> Vec<CredentialHit> {
            credential_hits(self.0.fetch_credential_hits())
        }

        async fn set_repository(&self, repository: &serde_json::Value) -> anyhow::Result<()> {
            Ok(self.0.set_repository(repository).await?)
        }

        async fn export_effect(&self, derivation: &str, target: &Path) -> anyhow::Result<()> {
            nix::export_effect(&self.0, derivation, target).await
        }

        async fn close(self: Box<Self>) {
            self.0.close().await;
        }
    }
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub use playpen_backend::{PlaypenBackend, failed_fetch_hits};

/// Playpen runs only on x86_64 and aarch64 Linux, so elsewhere none opens.
#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
mod no_backend {
    use std::path::Path;

    use async_trait::async_trait;
    use shelter_effects::SandboxConfig;
    use shelter_proto::runner::{CacheClear, CredentialHit};

    use super::{BackendSessionSpec, SandboxBackend, SandboxSession};

    pub enum PlaypenBackend {}

    impl PlaypenBackend {
        pub fn open(_: SandboxConfig) -> anyhow::Result<Self> {
            anyhow::bail!("shelter-runner requires x86_64 or aarch64 Linux")
        }
    }

    #[async_trait]
    impl SandboxBackend for PlaypenBackend {
        fn system(&self) -> &str {
            match *self {}
        }

        fn image_id(&self) -> &str {
            match *self {}
        }

        fn scratch_dir(&self) -> &Path {
            match *self {}
        }

        fn collect_caches(&self) -> anyhow::Result<()> {
            match *self {}
        }

        fn clear_caches(&self, _: &CacheClear) -> anyhow::Result<()> {
            match *self {}
        }

        async fn start(
            &self,
            _: BackendSessionSpec<'_>,
        ) -> anyhow::Result<Box<dyn SandboxSession>> {
            match *self {}
        }
    }

    pub fn failed_fetch_hits(_: &anyhow::Error) -> Vec<CredentialHit> {
        Vec::new()
    }
}

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
pub use no_backend::{PlaypenBackend, failed_fetch_hits};
