//! Platform-neutral sandbox backend abstraction (`SandboxBackend` / `SandboxSession`) and the
//! Linux Playpen microVM backend (`PlaypenBackend`) for `x86_64-linux` and `aarch64-linux`.
//!
//! A future `aarch64-darwin` backend (e.g. Apple `Virtualization.framework`) implements the same
//! two traits without changing the runner worker loop, HTTP protocol, or Shelter server.

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use shelter_effects::Executor;
use shelter_proto::pins::{ExtraFetchHost, GitPin, GitlabPin, SourcehutPin};
#[cfg(doc)]
use shelter_proto::runner::ReproOutput;
use shelter_proto::runner::{
    CacheClear, CredentialHit, FetchCredentialsRef, ReproOutcome, RunnerJobStatus, ScipBuild,
};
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
    pub git_pins: &'a [GitPin],
    pub gitlab_pins: &'a [GitlabPin],
    pub sourcehut_pins: &'a [SourcehutPin],
    pub pinned_trees: &'a [PinnedTreeInput],
    pub extra_fetch_hosts: &'a [ExtraFetchHost],
    pub fetch_credentials: Option<&'a FetchCredentialsRef>,
    pub cache: &'a CacheMode,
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
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use anyhow::{Context as _, ensure};
    use async_trait::async_trait;
    use playpen::CgroupMode;
    use playpen::egress::{CredentialRule, HostPattern};
    use playpen_nix::{
        CacheLimits, CacheScope, CheckOptions, CheckStatus, ExtraFetchHost as PlaypenExtraHost,
        FetchCredentials, FetchPins, GitPin as PlaypenGitPin, GithubPin,
        GitlabPin as PlaypenGitlabPin, Limits, NixRunner, NixSession, PinnedTree, RebuildStatus,
        RunnerConfig, ScipIndexer, SessionSpec, SourcehutPin as PlaypenSourcehutPin, TarballPin,
    };
    use shelter_effects::{Executor, ExecutorConfig};
    use shelter_proto::pins::SourcePins;
    use shelter_proto::runner::{
        CacheClear, CredentialHit, ReproOutcome, ReproOutput, ReproStatus, RunnerFileKind,
        RunnerJobStatus, ScipBuild,
    };
    use tokio::io::{AsyncWrite, AsyncWriteExt as _};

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
        effects: Executor,
        state_dir: PathBuf,
        /// For the large files of running jobs. Empty when the runner starts.
        scratch: PathBuf,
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
                vmm: cfg.vmm.clone(),
                image: cfg.image.clone(),
                state_dir: cfg.state_dir.clone(),
                cgroups: cgroups.clone(),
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
            let effects = Executor::open(ExecutorConfig {
                vmm: cfg.vmm,
                image: cfg.image,
                state_dir: cfg.state_dir.join("effects"),
                cgroups,
                cpus: cfg.cpus,
                memory_mib: cfg.memory_mib,
            })
            .context("could not initialize the effects runner")?;
            // The Nix runner has locked the directory, so these are of a runner that is gone.
            let scratch = cfg.state_dir.join("scratch");
            if scratch.try_exists()? {
                std::fs::remove_dir_all(&scratch)?;
            }
            std::fs::create_dir(&scratch)?;
            Ok(Self {
                nix,
                effects,
                state_dir: cfg.state_dir,
                scratch,
                system: host_nix_system(),
            })
        }
    }

    /// `pins` as the sandbox compares them with those of the checkout.
    fn fetch_pins(pins: &SourcePins) -> FetchPins {
        let github = pins.github.iter().map(|pin| GithubPin {
            owner: pin.owner.clone(),
            repo: pin.repo.clone(),
            rev: pin.rev.clone(),
            nar_hash: pin.nar_hash.clone(),
        });
        let tarballs = pins.tarballs.iter().map(|pin| TarballPin {
            url: pin.url.clone(),
            nar_hash: pin.nar_hash.clone(),
        });
        let git = pins.git.iter().map(|pin| PlaypenGitPin {
            url: pin.url.clone(),
            rev: pin.rev.clone(),
            nar_hash: pin.nar_hash.clone(),
            ref_name: pin.ref_name.clone(),
        });
        let gitlab = pins.gitlab.iter().map(|pin| PlaypenGitlabPin {
            host: pin.host.clone(),
            owner: pin.owner.clone(),
            repo: pin.repo.clone(),
            rev: pin.rev.clone(),
            nar_hash: pin.nar_hash.clone(),
        });
        let sourcehut = pins.sourcehut.iter().map(|pin| PlaypenSourcehutPin {
            host: pin.host.clone(),
            owner: pin.owner.clone(),
            repo: pin.repo.clone(),
            rev: pin.rev.clone(),
            nar_hash: pin.nar_hash.clone(),
        });
        FetchPins {
            github: github.collect(),
            tarballs: tarballs.collect(),
            git: git.collect(),
            gitlab: gitlab.collect(),
            sourcehut: sourcehut.collect(),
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
            &self.scratch
        }

        fn collect_caches(&self) -> anyhow::Result<()> {
            // The runner is not told which projects are gone. Their caches are the least recently used.
            Ok(self.nix.collect_caches(|_| true)?)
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
            let git_pins: Vec<PlaypenGitPin> = spec
                .git_pins
                .iter()
                .map(|g| PlaypenGitPin {
                    url: g.url.clone(),
                    rev: g.rev.clone(),
                    nar_hash: g.nar_hash.clone(),
                    ref_name: g.ref_name.clone(),
                })
                .collect();
            let gitlab_pins: Vec<PlaypenGitlabPin> = spec
                .gitlab_pins
                .iter()
                .map(|g| PlaypenGitlabPin {
                    host: g.host.clone(),
                    owner: g.owner.clone(),
                    repo: g.repo.clone(),
                    rev: g.rev.clone(),
                    nar_hash: g.nar_hash.clone(),
                })
                .collect();
            let sourcehut_pins: Vec<PlaypenSourcehutPin> = spec
                .sourcehut_pins
                .iter()
                .map(|s| PlaypenSourcehutPin {
                    host: s.host.clone(),
                    owner: s.owner.clone(),
                    repo: s.repo.clone(),
                    rev: s.rev.clone(),
                    nar_hash: s.nar_hash.clone(),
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
            let extra_fetch_hosts: Vec<PlaypenExtraHost> = spec
                .extra_fetch_hosts
                .iter()
                .map(|h| PlaypenExtraHost {
                    host: h.host.clone(),
                    allow_private: h.allow_private,
                })
                .collect();
            let credentials = match spec.fetch_credentials {
                Some(creds) => {
                    let mut rules = Vec::with_capacity(creds.rules.len());
                    for rule in &creds.rules {
                        let pattern = rule.host.parse::<HostPattern>()?;
                        rules.push(
                            CredentialRule::inject(
                                pattern,
                                rule.header.clone(),
                                rule.value.clone(),
                            )
                            .with_id(rule.rule_id.clone()),
                        );
                    }
                    let credentials = FetchCredentials {
                        cache_scope: creds.cache_scope.clone(),
                        rules,
                    };
                    Some((credentials, fetch_pins(&creds.pins)))
                }
                None => None,
            };
            let cache = match spec.cache {
                CacheMode::Read { project } => CacheScope::Read {
                    project: project.clone(),
                },
                CacheMode::ReadWrite { project } => CacheScope::ReadWrite {
                    project: project.clone(),
                },
            };
            let session = SessionSpec {
                source: spec.source,
                pins: &pins,
                tarballs: &tarballs,
                git_pins: &git_pins,
                gitlab_pins: &gitlab_pins,
                sourcehut_pins: &sourcehut_pins,
                pinned_trees: &pinned_trees,
                extra_fetch_hosts: &extra_fetch_hosts,
                fetch_credentials: credentials.as_ref().map(|(credentials, _)| credentials),
                cache: &cache,
            };
            let session = match &credentials {
                Some((_, trusted)) => self.nix.start_trusting(session, trusted).await?,
                None => self.nix.start(session).await?,
            };
            Ok(Box::new(PlaypenSession(session)))
        }

        fn executor(&self) -> Option<&Executor> {
            Some(&self.effects)
        }
    }

    fn credential_hits(hits: &BTreeMap<String, u64>) -> Vec<CredentialHit> {
        let hits = hits.iter().map(|(rule_id, &hits)| CredentialHit {
            rule_id: rule_id.clone(),
            hits,
        });
        hits.collect()
    }

    /// The uses of credentials by a fetch that failed with `error`.
    pub fn failed_fetch_hits(error: &anyhow::Error) -> Vec<CredentialHit> {
        let error = error.downcast_ref::<playpen_nix::Error>();
        error
            .and_then(playpen_nix::Error::fetch_credential_hits)
            .map_or_else(Vec::new, credential_hits)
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
            let max = RunnerFileKind::Scip.max_bytes();
            let mut file = tokio::fs::File::create(target).await?;
            match build.indexer.as_deref() {
                None => {
                    self.0.build_scip(&build.derivation, &mut file, max).await?;
                }
                Some(program) => {
                    let indexer = [ScipIndexer::RustAnalyzer, ScipIndexer::ScipTypescript]
                        .into_iter()
                        .find(|indexer| indexer.program() == program)
                        .with_context(|| format!("unknown indexer {program}"))?;
                    let written = self
                        .0
                        .index_scip(&build.derivation, indexer, &mut file, max);
                    ensure!(written.await?.is_some(), "the dev shell has no {program}");
                }
            }
            file.flush().await?;
            Ok(())
        }

        async fn rebuild(
            &self,
            derivation: &str,
            limit: Duration,
            max_nar: u64,
            nars: &Path,
        ) -> anyhow::Result<ReproOutcome> {
            let outcome = self.0.rebuild(derivation, limit, max_nar).await?;
            for (index, output) in outcome.outputs.iter().enumerate() {
                if !output.has_nars {
                    continue;
                }
                for rebuilt in [false, true] {
                    let name = ReproOutput::nar_name(derivation, index, rebuilt)
                        .context("a rebuilt derivation has a bad name")?;
                    let mut file = tokio::fs::File::create(nars.join(name)).await?;
                    self.0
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
            Ok(ReproOutcome {
                derivation: derivation.to_owned(),
                status: match outcome.status {
                    RebuildStatus::Reproducible => ReproStatus::Reproducible,
                    RebuildStatus::Differs => ReproStatus::Differs,
                    RebuildStatus::Failed => ReproStatus::Failed,
                },
                outputs: outputs.collect(),
                log: outcome.log,
            })
        }

        fn fetch_credential_hits(&self) -> Vec<CredentialHit> {
            credential_hits(self.0.fetch_credential_hits())
        }

        async fn set_repository(&self, repository: &serde_json::Value) -> anyhow::Result<()> {
            Ok(self.0.set_repository(repository).await?)
        }

        async fn export_effect(&self, derivation: &str, target: &Path) -> anyhow::Result<()> {
            let mut file = tokio::fs::File::create(target).await?;
            self.0.export_effect(derivation, &mut file).await?;
            file.flush().await?;
            Ok(())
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
pub use linux_playpen::{PlaypenBackend, failed_fetch_hits};

/// No fetch ran here.
#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
pub fn failed_fetch_hits(_: &anyhow::Error) -> Vec<CredentialHit> {
    Vec::new()
}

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
    fn collect_caches(&self) -> anyhow::Result<()> {
        Ok(())
    }
    fn clear_caches(&self, _clear: &CacheClear) -> anyhow::Result<()> {
        Ok(())
    }
    async fn start(
        &self,
        _spec: BackendSessionSpec<'_>,
    ) -> anyhow::Result<Box<dyn SandboxSession>> {
        anyhow::bail!("PlaypenBackend is unsupported on this host")
    }
}
