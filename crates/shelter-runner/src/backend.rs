//! Platform-neutral sandbox backend abstraction (`SandboxBackend` / `SandboxSession`) and the
//! Linux Playpen microVM backend (`PlaypenBackend`) for `x86_64-linux` and `aarch64-linux`.
//!
//! A future `aarch64-darwin` backend (e.g. Apple `Virtualization.framework`) implements the same
//! two traits without changing the runner worker loop, HTTP protocol, or Shelter server.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use shelter_proto::runner::RunnerJobStatus;
use tokio::io::AsyncWrite;

/// A validated GitHub source pin fetched by the sandbox's network stage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourcePin {
    pub owner: String,
    pub repo: String,
    pub rev: String,
    pub nar_hash: String,
}

/// A validated allowlisted HTTPS tarball pin fetched by the sandbox's network stage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TarballSourcePin {
    pub url: String,
    pub nar_hash: String,
}

/// A host-exported pinned tree verified against `nar_hash` inside the offline VM.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PinnedTreeInput {
    pub path: PathBuf,
    pub nar_hash: String,
}

/// Whether a sandbox session may write back to the local persistent build cache for its project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CacheMode {
    Read { project: String },
    ReadWrite { project: String },
}

/// Parameters required to start an isolated sandbox session for a single job.
pub struct BackendSessionSpec<'a> {
    pub source: &'a Path,
    pub github_pins: &'a [SourcePin],
    pub tarball_pins: &'a [TarballSourcePin],
    pub pinned_trees: &'a [PinnedTreeInput],
    pub cache: &'a CacheMode,
}

/// Successful flake/Tack manifest evaluation result.
#[derive(Clone, Debug)]
pub struct EvalOutput {
    pub manifest: Vec<u8>,
    pub diagnostics: String,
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

    /// Starts an isolated session with `spec.source` mounted read-only and locked inputs imported.
    async fn start(&self, spec: BackendSessionSpec<'_>) -> anyhow::Result<Box<dyn SandboxSession>>;
}

/// One live isolated sandbox session for a single CI job.
#[async_trait]
pub trait SandboxSession: Send + Sync {
    /// Evaluates the project's flake or Tack entrypoint and returns its JSON manifest.
    async fn evaluate(&self) -> Result<EvalOutput, EvalFailure>;

    /// Builds `packages` (derivation paths) and runs checks, streaming log + build graph JSON.
    async fn check_streaming(
        &self,
        packages: &[&str],
        on_update: ProgressCallback<'_>,
    ) -> CheckOutcome;

    /// Exports `packages` and their runtime closures as a tar archive readable by `nix_cache::Bundle`.
    async fn export_nars(
        &self,
        packages: &[&str],
        out: &mut (dyn AsyncWrite + Unpin + Send),
    ) -> anyhow::Result<u64>;

    /// Tears down the sandbox cleanly and releases its resources.
    async fn close(self: Box<Self>);
}

/// Configuration for [`PlaypenBackend`].
#[derive(Clone, Debug)]
pub struct PlaypenBackendConfig {
    pub vmm: PathBuf,
    pub image: PathBuf,
    pub state_dir: PathBuf,
    pub cgroup: CgroupSelection,
    pub cpus: u8,
    pub memory_mib: u32,
    pub check_timeout_secs: u64,
    pub build_cache_mib: u64,
    pub public_cache_mib: u64,
}

/// Cgroup configuration for Playpen VMs.
#[derive(Clone, Debug)]
pub enum CgroupSelection {
    Off,
    FromSelf,
    Path(PathBuf),
}

/// Returns the native Nix system string for the current compile target.
pub fn host_nix_system() -> &'static str {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "x86_64-linux"
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        "aarch64-linux"
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "aarch64-darwin"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "x86_64-darwin"
    }
    #[cfg(not(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
    )))]
    {
        "unknown-unknown"
    }
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod linux_playpen {
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use anyhow::Context as _;
    use async_trait::async_trait;
    use playpen::CgroupMode;
    use playpen_nix::{
        CacheLimits, CacheScope, CheckStatus, GithubPin, Limits, NixRunner, NixSession, PinnedTree,
        RunnerConfig, SessionSpec, TarballPin,
    };
    use shelter_proto::runner::RunnerJobStatus;
    use tokio::io::AsyncWrite;

    use super::{
        BackendSessionSpec, CacheMode, CgroupSelection, CheckOutcome, EvalFailure, EvalOutput,
        PlaypenBackendConfig, ProgressCallback, SandboxBackend, SandboxSession, host_nix_system,
    };

    fn map_status(status: CheckStatus) -> RunnerJobStatus {
        match status {
            CheckStatus::Passed => RunnerJobStatus::Passed,
            CheckStatus::Failed => RunnerJobStatus::Failed,
            CheckStatus::TimedOut => RunnerJobStatus::TimedOut,
            CheckStatus::Error => RunnerJobStatus::Error,
        }
    }

    /// Linux microVM sandbox backend powered by `playpen-nix` (`/dev/kvm` + `ci-guest.image`).
    pub struct PlaypenBackend {
        nix: NixRunner,
        state_dir: PathBuf,
        system: &'static str,
    }

    impl PlaypenBackend {
        pub fn open(cfg: PlaypenBackendConfig) -> anyhow::Result<Self> {
            let cgroups = match cfg.cgroup {
                CgroupSelection::Off => CgroupMode::Off,
                CgroupSelection::FromSelf => CgroupMode::FromSelf,
                CgroupSelection::Path(path) => CgroupMode::Path(path),
            };
            let nix = NixRunner::open(RunnerConfig {
                vmm: cfg.vmm,
                image: cfg.image,
                state_dir: cfg.state_dir.clone(),
                cgroups,
                limits: Limits {
                    cpus: cfg.cpus,
                    memory_mib: cfg.memory_mib,
                    check: Duration::from_secs(cfg.check_timeout_secs),
                    ..Limits::default()
                },
                caches: CacheLimits {
                    build_mib: cfg.build_cache_mib,
                    public_mib: cfg.public_cache_mib,
                },
            })
            .context("could not initialize Playpen microVM runner")?;
            Ok(Self {
                nix,
                state_dir: cfg.state_dir,
                system: host_nix_system(),
            })
        }
    }

    #[async_trait]
    impl SandboxBackend for PlaypenBackend {
        fn system(&self) -> &str {
            self.system
        }

        fn image_id(&self) -> &str {
            self.nix.image_id()
        }

        fn scratch_dir(&self) -> &Path {
            &self.state_dir
        }

        async fn start(
            &self,
            spec: BackendSessionSpec<'_>,
        ) -> anyhow::Result<Box<dyn SandboxSession>> {
            let pins: Vec<GithubPin> = spec
                .github_pins
                .iter()
                .map(|p| GithubPin {
                    owner: p.owner.clone(),
                    repo: p.repo.clone(),
                    rev: p.rev.clone(),
                    nar_hash: p.nar_hash.clone(),
                })
                .collect();
            let tarballs: Vec<TarballPin> = spec
                .tarball_pins
                .iter()
                .map(|t| TarballPin {
                    url: t.url.clone(),
                    nar_hash: t.nar_hash.clone(),
                })
                .collect();
            let pinned_trees: Vec<PinnedTree> = spec
                .pinned_trees
                .iter()
                .map(|t| PinnedTree {
                    path: t.path.clone(),
                    nar_hash: t.nar_hash.clone(),
                })
                .collect();
            let cache = match spec.cache {
                CacheMode::Read { project } => CacheScope::Read {
                    project: project.clone(),
                },
                CacheMode::ReadWrite { project } => CacheScope::ReadWrite {
                    project: project.clone(),
                },
            };
            let session = self
                .nix
                .start(SessionSpec {
                    source: spec.source,
                    pins: &pins,
                    tarballs: &tarballs,
                    pinned_trees: &pinned_trees,
                    cache: &cache,
                })
                .await?;
            Ok(Box::new(PlaypenSession(session)))
        }
    }

    struct PlaypenSession(NixSession);

    #[async_trait]
    impl SandboxSession for PlaypenSession {
        async fn evaluate(&self) -> Result<EvalOutput, EvalFailure> {
            match self.0.evaluate().await {
                Ok(eval) => Ok(EvalOutput {
                    manifest: eval.manifest,
                    diagnostics: eval.diagnostics,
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
            on_update: ProgressCallback<'_>,
        ) -> CheckOutcome {
            let outcome = self
                .0
                .check_streaming(packages, |log, graph| {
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

        async fn close(self: Box<Self>) {
            self.0.close().await;
        }
    }
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub use linux_playpen::PlaypenBackend;

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
pub struct PlaypenBackend;

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
impl PlaypenBackend {
    pub fn open(_cfg: PlaypenBackendConfig) -> anyhow::Result<Self> {
        anyhow::bail!(
            "PlaypenBackend requires x86_64-linux or aarch64-linux with /dev/kvm (native DarwinSandboxBackend for aarch64-darwin is planned behind SandboxBackend)"
        )
    }
}

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
#[async_trait]
impl SandboxBackend for PlaypenBackend {
    fn system(&self) -> &str {
        host_nix_system()
    }
    fn image_id(&self) -> &str {
        ""
    }
    fn scratch_dir(&self) -> &Path {
        Path::new("/tmp")
    }
    async fn start(&self, _spec: BackendSessionSpec<'_>) -> anyhow::Result<Box<dyn SandboxSession>> {
        anyhow::bail!("PlaypenBackend is unsupported on this host")
    }
}
