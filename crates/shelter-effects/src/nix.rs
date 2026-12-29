//! The sandbox of CI jobs on `playpen-nix`: what the server's own runner and remote runners both do with
//! it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, ensure};
use playpen::CgroupMode;
use playpen::egress::{CredentialRule, HostPattern};
use playpen_nix::{
    CacheLimits, CacheScope, CheckStatus, FetchCredentials, FetchPins, GitPin, GithubPin,
    GitlabPin, Limits, NixRunner, NixSession, PinnedTree, RebuildStatus, RunnerConfig, ScipIndexer,
    SessionSpec, SourcehutPin, TarballPin,
};
use shelter_proto::pins::SourcePins;
use shelter_proto::runner::{
    CredentialHit, FetchCredentialsRef, ReproOutcome, ReproOutput, ReproStatus, RunnerFileKind,
    RunnerJobStatus, ScipBuild, SiteBuild, SiteExport,
};
use tokio::io::AsyncWriteExt as _;

use crate::{Executor, ExecutorConfig, SandboxConfig, SessionInputs};

/// Runs the VMs of CI jobs and of effects.
pub struct Sandbox {
    pub nix: NixRunner,
    /// Runs effects, in VMs of their own that have a network.
    pub effects: Executor,
    /// For the large files of running jobs. Empty when the sandbox opens.
    pub scratch: PathBuf,
}

impl Sandbox {
    pub fn open(config: SandboxConfig) -> anyhow::Result<Self> {
        let cgroups = CgroupMode::from(config.cgroups);
        let nix = NixRunner::open(RunnerConfig {
            vmm: config.vmm.clone(),
            image: config.image.clone(),
            state_dir: config.state_dir.clone(),
            cgroups: cgroups.clone(),
            limits: Limits {
                cpus: config.cpus,
                memory_mib: config.memory_mib,
                check: Duration::from_secs(config.check_timeout_secs),
                ..Limits::default()
            },
            caches: CacheLimits {
                build_mib: config.build_cache_mib,
                public_mib: config.public_cache_mib,
            },
        })
        .context("could not start the sandbox CI runner")?;
        let effects = Executor::open(ExecutorConfig {
            vmm: config.vmm,
            image: config.image,
            state_dir: config.state_dir.join("effects"),
            cgroups,
            cpus: config.cpus,
            memory_mib: config.memory_mib,
        })
        .context("could not start the effects runner")?;
        // The Nix runner has locked the directory, so these are of a process that is gone.
        let scratch = config.state_dir.join("scratch");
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

    /// Boots an offline VM with the checkout at `/source` and its locked sources imported. The credentials
    /// serve only the pins that they name.
    pub async fn start(&self, inputs: SessionInputs<'_>) -> anyhow::Result<NixSession> {
        let pins = fetch_pins(inputs.pins);
        let hosts: Vec<_> = inputs
            .extra_fetch_hosts
            .iter()
            .map(|host| playpen_nix::ExtraFetchHost {
                host: host.host.clone(),
                allow_private: host.allow_private,
            })
            .collect();
        let credentials = inputs.fetch_credentials.map(proxy_rules).transpose()?;
        let trees = inputs.pinned_trees.into_iter().map(|tree| PinnedTree {
            path: tree.path,
            nar_hash: tree.nar_hash,
        });
        let project = inputs.cache.to_owned();
        let spec = SessionSpec {
            source: inputs.source,
            pins: &pins.github,
            tarballs: &pins.tarballs,
            git_pins: &pins.git,
            gitlab_pins: &pins.gitlab,
            sourcehut_pins: &pins.sourcehut,
            pinned_trees: &trees.collect::<Vec<_>>(),
            extra_fetch_hosts: &hosts,
            fetch_credentials: credentials.as_ref(),
            cache: &if inputs.saves_builds {
                CacheScope::ReadWrite { project }
            } else {
                CacheScope::Read { project }
            },
        };
        Ok(match inputs.fetch_credentials {
            Some(fetch) => {
                let trusted = fetch_pins(&fetch.pins);
                self.nix.start_trusting(spec, &trusted).await?
            }
            None => self.nix.start(spec).await?,
        })
    }
}

fn proxy_rules(credentials: &FetchCredentialsRef) -> anyhow::Result<FetchCredentials> {
    let rules = credentials.rules.iter().map(|rule| {
        let host = rule
            .host
            .parse::<HostPattern>()
            .with_context(|| format!("the credential rule {} has an invalid host", rule.rule_id))?;
        let inject = CredentialRule::inject(host, rule.header.clone(), rule.value.clone());
        anyhow::Ok(inject.with_id(rule.rule_id.clone()))
    });
    Ok(FetchCredentials {
        cache_scope: credentials.cache_scope.clone(),
        rules: rules.collect::<Result<_, _>>()?,
    })
}

/// The pins that a fetch VM fetches: all but those of this Shelter server.
fn fetch_pins(pins: &SourcePins) -> FetchPins {
    let github = pins.github.iter().cloned().map(|pin| GithubPin {
        owner: pin.owner,
        repo: pin.repo,
        rev: pin.rev,
        nar_hash: pin.nar_hash,
    });
    let tarballs = pins.tarballs.iter().cloned().map(|pin| TarballPin {
        url: pin.url,
        nar_hash: pin.nar_hash,
    });
    let git = pins.git.iter().cloned().map(|pin| GitPin {
        url: pin.url,
        rev: pin.rev,
        nar_hash: pin.nar_hash,
        ref_name: pin.ref_name,
    });
    let gitlab = pins.gitlab.iter().cloned().map(|pin| GitlabPin {
        host: pin.host,
        owner: pin.owner,
        repo: pin.repo,
        rev: pin.rev,
        nar_hash: pin.nar_hash,
    });
    let sourcehut = pins.sourcehut.iter().cloned().map(|pin| SourcehutPin {
        host: pin.host,
        owner: pin.owner,
        repo: pin.repo,
        rev: pin.rev,
        nar_hash: pin.nar_hash,
    });
    FetchPins {
        github: github.collect(),
        tarballs: tarballs.collect(),
        git: git.collect(),
        gitlab: gitlab.collect(),
        sourcehut: sourcehut.collect(),
    }
}

/// `status` as a runner reports it.
pub fn job_status(status: CheckStatus) -> RunnerJobStatus {
    match status {
        CheckStatus::Passed => RunnerJobStatus::Passed,
        CheckStatus::Failed => RunnerJobStatus::Failed,
        CheckStatus::TimedOut => RunnerJobStatus::TimedOut,
        CheckStatus::Error => RunnerJobStatus::Error,
    }
}

/// How often a fetch that failed with `error` used each credential, by the ID of its rule.
pub fn failed_fetch_hits(error: &anyhow::Error) -> BTreeMap<String, u64> {
    let error = error.downcast_ref::<playpen_nix::Error>();
    let hits = error.and_then(playpen_nix::Error::fetch_credential_hits);
    hits.cloned().unwrap_or_default()
}

/// `hits` as a runner reports them.
pub fn credential_hits(hits: &BTreeMap<String, u64>) -> Vec<CredentialHit> {
    let hits = hits.iter().map(|(rule_id, &hits)| CredentialHit {
        rule_id: rule_id.clone(),
        hits,
    });
    hits.collect()
}

/// Builds what the effect `derivation` needs, but not the effect, and writes that closure to `target`.
/// The error has the build's log.
pub async fn export_effect(
    session: &NixSession,
    derivation: &str,
    target: &Path,
) -> anyhow::Result<()> {
    let mut file = tokio::fs::File::create(target).await?;
    session.export_effect(derivation, &mut file).await?;
    file.flush().await?;
    Ok(())
}

/// Makes the code index `build` and writes it to `target`. The error has the end of the log.
pub async fn build_scip(
    session: &NixSession,
    build: &ScipBuild,
    target: &Path,
) -> anyhow::Result<()> {
    let max = RunnerFileKind::Scip.max_bytes();
    let mut file = tokio::fs::File::create(target).await?;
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

/// Builds `site` and writes its NAR to `target`, or that of an app with its closure. What is written counts
/// only if it is [`SiteExport::Sent`].
pub async fn export_site(session: &NixSession, site: &SiteBuild, target: &Path) -> SiteExport {
    let max = site.max_bytes();
    let export = async {
        let mut file = tokio::fs::File::create(target).await?;
        let (derivation, output) = (&site.derivation, &site.output);
        // For a closure, this only builds the output and names it.
        let max_nar = if site.closure { 0 } else { max };
        let nar = session
            .export_nar(derivation, output, &mut file, max_nar)
            .await?;
        let exported = match site.closure {
            true => session.export(&[&nar.store_path], &mut file).await,
            false => Ok(nar.size),
        };
        file.flush().await?;
        let bytes = match exported {
            Ok(bytes) => bytes,
            // The session ends an export that is far too large.
            Err(error) => match file.metadata().await?.len() {
                written if written > max => written,
                _ => return Err(error.into()),
            },
        };
        Ok(match bytes > max {
            true => SiteExport::TooLarge { bytes },
            false => SiteExport::Sent {
                store_path: nar.store_path,
            },
        })
    };
    export
        .await
        .unwrap_or_else(|error: anyhow::Error| SiteExport::Failed {
            error: format!("{error:#}"),
        })
}

/// Builds `derivation` again and compares every output with its first build. Writes the NARs of
/// outputs that differ to `nars`, named by [`ReproOutput::nar_name`], if they have at most `max_nar` bytes
/// each, and gives the size of all.
pub async fn rebuild(
    session: &NixSession,
    derivation: &str,
    limit: Duration,
    max_nar: u64,
    nars: &Path,
) -> anyhow::Result<(ReproOutcome, u64)> {
    let outcome = session.rebuild(derivation, limit, max_nar).await?;
    let mut bytes = 0;
    for (index, output) in outcome.outputs.iter().enumerate() {
        if !output.has_nars {
            continue;
        }
        for rebuilt in [false, true] {
            let name = ReproOutput::nar_name(derivation, index, rebuilt)
                .context("a rebuilt derivation has a bad name")?;
            let mut file = tokio::fs::File::create(nars.join(name)).await?;
            bytes += session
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
            RebuildStatus::Reproducible => ReproStatus::Reproducible,
            RebuildStatus::Differs => ReproStatus::Differs,
            RebuildStatus::Failed => ReproStatus::Failed,
        },
        outputs: outputs.collect(),
        log: outcome.log,
    };
    Ok((outcome, bytes))
}
