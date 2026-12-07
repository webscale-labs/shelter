//! Network access belongs only to disposable dependency fetch VMs. They receive validated
//! pins or a minimized output graph, never a project checkout, a derivation, or credentials.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, bail, ensure};
use playpen::egress::EgressPolicy;
use playpen::{ExecOptions, Network, Output, Sandbox, SandboxSetup};
use tokio::io::AsyncWriteExt as _;

use super::ci::Runner;
use super::ci_build_plan;
use super::ci_lock_pins::{GithubPin, github_pins};

const GITHUB: &[&str] = &[
    "api.github.com:443",
    "codeload.github.com:443",
    "github.com:443",
];
const SOURCE_BUNDLE_LIMIT: u64 = 2 << 30;
const CACHE_BUNDLE_LIMIT: u64 = 4 << 30;
const TOTAL_SOURCE_CACHE: u64 = 8 << 30;
const MAX_SOURCE_BUNDLES: usize = 64;
const COMMAND_LIMIT: u64 = 1 << 20;
const PLAN_LIMIT: u64 = 16 << 20;
const FETCH_TIMEOUT: Duration = Duration::from_secs(240);
const PREPARE_TIMEOUT: Duration = Duration::from_secs(90);
const SOURCE_PREFIX: &str = "github-v1-";

pub(super) fn open_cache(state_dir: &Path) -> anyhow::Result<PathBuf> {
    let root = state_dir.join("dependency-bundles");
    std::fs::create_dir_all(&root)?;
    // The Playpen runtime holds this state directory's lock. Jobs from a crash cannot resume
    // using these temporary mounts, so discard them before accepting new jobs.
    for entry in std::fs::read_dir(&root)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() && entry.file_name().as_encoded_bytes().starts_with(b"job-")
        {
            std::fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(root)
}

pub(super) struct Dependencies {
    directory: tempfile::TempDir,
}

impl Dependencies {
    pub(super) fn path(&self) -> &Path {
        self.directory.path()
    }

    pub(super) async fn for_source(runner: &Runner, source: &Path) -> anyhow::Result<Self> {
        let checkout = source.to_owned();
        let pins = tokio::task::spawn_blocking(move || github_pins(&checkout)).await??;
        let deps = Self {
            directory: tempfile::Builder::new()
                .prefix("job-")
                .tempdir_in(&runner.dependency_cache)?,
        };
        if pins.is_empty() {
            return Ok(deps);
        }
        let bundle = source_bundle(&runner.dependency_cache, &pins);
        if !bundle.try_exists()? {
            let mut argv = Vec::with_capacity(1 + pins.len() * 4);
            argv.push("/bin/shelter-ci-fetch-sources");
            for pin in &pins {
                argv.extend([
                    pin.owner.as_str(),
                    pin.repo.as_str(),
                    pin.rev.as_str(),
                    pin.nar_hash.as_str(),
                ]);
            }
            let stage = deps.path().join("incoming.tar");
            let (size, _) =
                fetch_bundle(runner, GITHUB, &argv, None, &stage, SOURCE_BUNDLE_LIMIT).await?;
            ensure!(
                size > 0,
                "No archive of the locked GitHub inputs was returned"
            );
            evict_sources(&runner.dependency_cache, size)?;
            std::fs::rename(stage, &bundle)?;
        }
        // Keep the archive available to the VM even if an old cache entry is later evicted.
        std::fs::hard_link(&bundle, deps.path().join("sources.tar"))?;
        std::fs::File::open(&bundle)?.set_modified(std::time::SystemTime::now())?;
        Ok(deps)
    }

    pub(super) async fn import_sources(&self, guest: &Sandbox) -> anyhow::Result<()> {
        if self.path().join("sources.tar").try_exists()? {
            run_small(guest, &["/bin/shelter-ci-import-sources"]).await?;
        }
        Ok(())
    }

    /// Ask the offline VM for its build graph. Send a reduced, validated output plan to a
    /// separate fetch VM, which copies signed substitutes or fetches eligible fixed outputs.
    pub(super) async fn import_build_inputs(
        &self,
        runner: &Runner,
        guest: &Sandbox,
        packages: &[&str],
    ) -> anyhow::Result<String> {
        let mut argv = Vec::with_capacity(1 + packages.len());
        argv.push("/bin/shelter-ci-closure-plan");
        argv.extend_from_slice(packages);
        let mut graph = Vec::new();
        capture(guest, &argv, None, &mut graph, PLAN_LIMIT, PREPARE_TIMEOUT).await?;
        let plan = tokio::task::spawn_blocking(move || ci_build_plan::plan(&graph)).await??;
        if plan.is_empty() {
            return Ok(String::new());
        }
        let stage = self.path().join("incoming-cache.tar");
        let (size, detail) = fetch_bundle(
            runner,
            ci_build_plan::FETCH_HOSTS,
            &["/bin/shelter-ci-fetch-closure"],
            Some(&plan),
            &stage,
            CACHE_BUNDLE_LIMIT,
        )
        .await?;
        let mut message = String::new();
        if size != 0 {
            std::fs::rename(stage, self.path().join("cache.tar"))?;
            run_small(guest, &["/bin/shelter-ci-import-cache"]).await?;
            message = format!(
                "Imported staged build inputs ({} KiB archive).\n",
                size / 1024
            );
        }
        // Keep the fetcher's summary visible even if the offline check's output is truncated.
        let mut summary: Vec<_> = detail.lines().rev().take(4).collect();
        for line in summary.drain(..).rev() {
            message.extend(line.chars().take(500));
            message.push('\n');
        }
        Ok(message)
    }
}

fn source_bundle(directory: &Path, pins: &[GithubPin]) -> PathBuf {
    let mut hash = blake3::Hasher::new();
    for pin in pins {
        for part in [&pin.owner, &pin.repo, &pin.rev, &pin.nar_hash] {
            hash.update(part.as_bytes());
            hash.update(b"\0");
        }
    }
    directory.join(format!("{SOURCE_PREFIX}{}.tar", hash.finalize().to_hex()))
}

fn evict_sources(directory: &Path, incoming: u64) -> anyhow::Result<()> {
    let mut total = incoming;
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        if !entry
            .file_name()
            .as_encoded_bytes()
            .starts_with(SOURCE_PREFIX.as_bytes())
            || !entry.file_type()?.is_file()
        {
            continue;
        }
        let meta = entry.metadata()?;
        total = total.saturating_add(meta.len());
        entries.push((meta.modified()?, meta.len(), entry.path()));
    }
    entries.sort_unstable_by_key(|(modified, _, _)| *modified);
    let mut count = entries.len() + 1;
    for (_, size, path) in entries {
        if total <= TOTAL_SOURCE_CACHE && count <= MAX_SOURCE_BUNDLES {
            break;
        }
        std::fs::remove_file(path)?;
        total -= size;
        count -= 1;
    }
    Ok(())
}

async fn fetch_bundle(
    runner: &Runner,
    hosts: &[&str],
    argv: &[&str],
    input: Option<&[u8]>,
    target: &Path,
    max: u64,
) -> anyhow::Result<(u64, String)> {
    let setup = SandboxSetup {
        network: Network::Proxy(EgressPolicy {
            allow: hosts
                .iter()
                .map(|host| host.parse().expect("literal fetch host"))
                .collect(),
            ..EgressPolicy::default()
        }),
        ..SandboxSetup::default()
    };
    let guest = runner.boot_guest(setup).await?;
    let result = async {
        let mut out = tokio::fs::File::create_new(target).await?;
        let result = capture(&guest, argv, input, &mut out, max, FETCH_TIMEOUT).await?;
        out.flush().await?;
        Ok(result)
    }
    .await;
    guest.kill().await;
    result
}

async fn run_small(guest: &Sandbox, argv: &[&str]) -> anyhow::Result<Vec<u8>> {
    let mut output = Vec::new();
    capture(
        guest,
        argv,
        None,
        &mut output,
        COMMAND_LIMIT,
        PREPARE_TIMEOUT,
    )
    .await?;
    Ok(output)
}

async fn capture(
    guest: &Sandbox,
    argv: &[&str],
    input: Option<&[u8]>,
    out: &mut (impl tokio::io::AsyncWrite + Unpin),
    max: u64,
    timeout: Duration,
) -> anyhow::Result<(u64, String)> {
    let mut log = std::collections::VecDeque::new();
    let mut truncated = false;
    let result = tokio::time::timeout(timeout, async {
        let mut process = guest
            .exec(argv.iter().copied(), ExecOptions::default())
            .await?;
        let mut size = 0;
        if let Some(input) = input {
            process.write_stdin(input).await?;
            process.close_stdin().await?;
        }
        while let Some(event) = process.next().await? {
            match event {
                Output::Stdout(bytes) => {
                    size += bytes.len() as u64;
                    ensure!(size <= max, "Dependency output exceeds the byte limit");
                    out.write_all(&bytes).await?;
                }
                Output::Stderr(bytes) => super::ci::append_log(&mut log, &mut truncated, &bytes),
            }
        }
        ensure!(
            process.status().is_some_and(|status| status.success()),
            "Dependency command did not succeed"
        );
        Ok::<_, anyhow::Error>(size)
    })
    .await
    .context("Sandbox dependency preparation timed out");
    match result.and_then(|result| result) {
        Ok(size) => {
            let detail = super::ci::render_log(&mut log, truncated);
            if !detail.is_empty() {
                tracing::debug!(command = argv[0], %detail, "sandbox dependency command completed");
            }
            Ok((size, detail))
        }
        Err(error) => {
            let detail = super::ci::render_log(&mut log, truncated);
            if detail.is_empty() {
                bail!("{}: {error:#}", argv[0]);
            }
            bail!("{}: {error:#}\n{detail}", argv[0]);
        }
    }
}
