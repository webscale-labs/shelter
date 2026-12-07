//! The Playpen side of sandbox CI: the runtime that boots each disposable VM, the offline check
//! guest, and guest commands with bounded output.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail, ensure};
use playpen::{ExecOptions, Output, Sandbox, SandboxSetup};
use tokio::io::{AsyncWrite, AsyncWriteExt as _};

use super::ci::{
    CheckReport, CheckRun, CheckStatus, MAX_LOG_BYTES, MAX_REPORT_BYTES, RunUpdates, Runner,
    TRUNCATED, parse_report, prefix_tail, with_detail,
};
use super::ci_dependencies::{self, Dependencies};
use super::nix_cache;

const RUN_TIMEOUT: Duration = Duration::from_secs(300);
const EVAL_TIMEOUT: Duration = Duration::from_secs(60);
const EXPORT_TIMEOUT: Duration = Duration::from_secs(180);
const MAX_MANIFEST_BYTES: u64 = 1 << 20;

/// Where `shelter-ci-check` leaves its aggregated `report.json` inside the guest.
const REPORT_PATH: &str = "/tmp/shelter-ci-report.json";

/// The Playpen runtime and image every CI VM boots from.
pub(crate) struct Machine {
    runtime: Arc<playpen::Runtime>,
    image: playpen::Image,
    pub(super) dependency_cache: PathBuf,
}

impl Machine {
    pub(crate) fn open(vmm: &Path, image: &Path, state_dir: &Path) -> anyhow::Result<Self> {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .context("sandbox CI needs access to /dev/kvm")?;
        let vmm = vmm.canonicalize().context("resolve playpen-vmm")?;
        let meta = vmm.metadata()?;
        ensure!(
            meta.is_file() && meta.permissions().mode() & 0o111 != 0,
            "playpen-vmm must be executable"
        );
        let image = playpen::Image::open(
            image
                .canonicalize()
                .context("resolve the Playpen CI image")?,
        )?;
        std::fs::create_dir_all(state_dir)?;
        let mut config = playpen::RuntimeConfig::new(state_dir.canonicalize()?);
        config.vmm_binary = vmm;
        config.fs_slots = vec![playpen::SlotKind::ReadOnly; 2];
        config.no_jail = false;
        let runtime = playpen::Runtime::new(config).context("initialize Playpen CI runtime")?;
        let dependency_cache = ci_dependencies::open_cache(state_dir)?;
        Ok(Self {
            runtime,
            image,
            dependency_cache,
        })
    }

    pub(super) async fn boot(&self, setup: SandboxSetup) -> anyhow::Result<Sandbox> {
        let mut spec = playpen::SandboxSpec::new(self.image.clone());
        spec.memory_mib = 4096;
        spec.scratch_mib = 16 * 1024;
        self.runtime
            .create(spec, setup)
            .await
            .context("start Playpen VM")
    }
}

/// An offline VM with a checkout at `/source` and its locked sources imported.
pub(crate) struct PreparedGuest {
    vm: Sandbox,
    dependencies: Dependencies,
}

impl PreparedGuest {
    pub(crate) async fn kill(self) {
        self.vm.kill().await;
    }
}

pub(crate) async fn start(runner: &Runner, source: &Path) -> anyhow::Result<PreparedGuest> {
    let dependencies = Dependencies::for_source(runner, source).await?;
    // Unlike the fetch VMs, this guest has no network backend, including during evaluation.
    let setup = SandboxSetup::default()
        .mount(playpen::Mount::ro(source, "/source"))
        .mount(playpen::Mount::ro(dependencies.path(), "/dependencies"));
    let vm = runner.machine.boot(setup).await?;
    if let Err(error) = dependencies.import_sources(&vm).await {
        vm.kill().await;
        return Err(error);
    }
    Ok(PreparedGuest { vm, dependencies })
}

fn notify(updates: Option<&RunUpdates>, log: impl FnOnce() -> String) {
    if let Some(updates) = updates {
        updates.send_replace(Arc::new(CheckRun::running(log())));
    }
}

/// Builds `packages` and runs the flake checks, streaming the log to `updates` when given.
pub(crate) async fn check(
    runner: &Runner,
    guest: &PreparedGuest,
    packages: &[&str],
    updates: Option<&RunUpdates>,
) -> (CheckStatus, String, Option<CheckReport>) {
    notify(updates, || "Preparing the build dependency closure…".into());
    let preparation = match guest
        .dependencies
        .import_build_inputs(runner, &guest.vm, packages)
        .await
    {
        Ok(message) => message,
        Err(error) => {
            let diagnostic: String = format!("{error:#}").chars().take(1_000).collect();
            format!(
                "Build dependency preparation failed; trying the build offline.\n{diagnostic}\n"
            )
        }
    };
    if !preparation.is_empty() {
        notify(updates, || preparation.clone());
    }
    let mut tail = LogTail::default();
    let result = tokio::time::timeout(RUN_TIMEOUT, async {
        let argv = std::iter::once("/bin/shelter-ci-check").chain(packages.iter().copied());
        let mut process = guest.vm.exec(argv, ExecOptions::default()).await?;
        let mut dirty = false;
        let mut interval = tokio::time::interval(Duration::from_millis(500));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let record = tokio::select! {
                _ = interval.tick(), if dirty => {
                    notify(updates, || tail.render());
                    dirty = false;
                    continue;
                }
                record = process.next() => record?,
            };
            let Some(Output::Stdout(bytes) | Output::Stderr(bytes)) = record else {
                return Ok::<_, playpen::Error>(process.status().and_then(|status| status.code));
            };
            tail.push(&bytes);
            dirty = updates.is_some();
        }
    })
    .await;
    let mut log = tail.render();
    let status = match result {
        Ok(Ok(Some(0))) => CheckStatus::Passed,
        Ok(Ok(Some(125..=127) | None)) => CheckStatus::Error,
        Ok(Ok(Some(_))) => CheckStatus::Failed,
        Ok(Err(error)) => {
            let _ = writeln!(log, "\nPlaypen: {error}");
            CheckStatus::Error
        }
        Err(_) => {
            let _ = writeln!(
                log,
                "\nSandbox check timed out after {} minutes.",
                RUN_TIMEOUT.as_secs() / 60
            );
            CheckStatus::TimedOut
        }
    };
    if !preparation.is_empty() {
        prefix_tail(&mut log, &preparation);
    }
    let report = match guest
        .vm
        .guest()
        .read_file_limited(REPORT_PATH, MAX_REPORT_BYTES)
        .await
    {
        Ok(bytes) => match parse_report(&bytes) {
            Ok(report) => Some(report),
            Err(error) => {
                let _ = writeln!(log, "\nShelter CI: ignoring check report: {error:#}");
                None
            }
        },
        Err(error) => {
            // A passing run that opted out is fine; log that no report was collected.
            if status == CheckStatus::Passed {
                let _ = writeln!(
                    log,
                    "\nShelter CI: no structured report at {REPORT_PATH}: {error}"
                );
            }
            None
        }
    };
    (status, log, report)
}

/// Evaluates the flake at `/source` with `shelter-ci-eval`: the manifest's JSON and the
/// evaluator's diagnostics, or the failed status and its message.
pub(crate) async fn evaluate(
    guest: &PreparedGuest,
) -> Result<(Vec<u8>, String), (CheckStatus, String)> {
    let mut manifest = Vec::new();
    let mut tail = LogTail::default();
    let result = tokio::time::timeout(
        EVAL_TIMEOUT,
        capture(
            &guest.vm,
            "/bin/shelter-ci-eval",
            &["/source"],
            None,
            &mut manifest,
            MAX_MANIFEST_BYTES,
            &mut tail,
        ),
    )
    .await;
    let diagnostic = tail.render();
    let (status, message) = match result {
        Ok(Ok((Some(0), _))) => return Ok((manifest, diagnostic)),
        Ok(Ok((Some(125..=127) | None, _))) => (
            CheckStatus::Error,
            "Could not start the flake evaluator.".to_owned(),
        ),
        Ok(Ok(_)) => (
            CheckStatus::Failed,
            "Nix could not evaluate this revision.".to_owned(),
        ),
        Ok(Err(error)) => (CheckStatus::Error, format!("{error:#}")),
        Err(_) => (
            CheckStatus::TimedOut,
            format!(
                "Flake evaluation timed out after {} seconds.",
                EVAL_TIMEOUT.as_secs()
            ),
        ),
    };
    Err((status, with_detail(message, &diagnostic)))
}

/// The NARs of `outputs` and their runtime closures, as the tar `nix_cache::parse_bundle` reads.
pub(crate) async fn export_cache(
    guest: &PreparedGuest,
    outputs: &[&str],
) -> anyhow::Result<Vec<u8>> {
    let mut bundle = Vec::new();
    run_checked(
        &guest.vm,
        "/bin/shelter-ci-export-cache",
        outputs,
        None,
        &mut bundle,
        nix_cache::MAX_BUNDLE_BYTES,
        EXPORT_TIMEOUT,
    )
    .await?;
    Ok(bundle)
}

/// The last [`MAX_LOG_BYTES`] of a command's output.
#[derive(Default)]
pub(super) struct LogTail {
    bytes: VecDeque<u8>,
    truncated: bool,
}

impl LogTail {
    pub(super) fn push(&mut self, bytes: &[u8]) {
        let kept = &bytes[bytes.len().saturating_sub(MAX_LOG_BYTES)..];
        let overflow = (self.bytes.len() + kept.len()).saturating_sub(MAX_LOG_BYTES);
        self.truncated |= overflow != 0 || bytes.len() != kept.len();
        self.bytes.drain(..overflow);
        self.bytes.extend(kept);
    }

    pub(super) fn render(&mut self) -> String {
        let mut log = String::from_utf8_lossy(self.bytes.make_contiguous()).into_owned();
        if self.truncated {
            log.insert_str(0, TRUNCATED);
        }
        log
    }
}

/// Runs `program` with `args` in `guest`, writing `input` to its stdin. At most `max` bytes of
/// stdout go to `out`, and the tail of stderr to `log`. Gives the exit code (none when a signal
/// ended the command) and the size of its stdout.
pub(super) async fn capture(
    guest: &Sandbox,
    program: &str,
    args: &[&str],
    input: Option<&[u8]>,
    out: &mut (impl AsyncWrite + Unpin),
    max: u64,
    log: &mut LogTail,
) -> anyhow::Result<(Option<i32>, u64)> {
    let argv = std::iter::once(program).chain(args.iter().copied());
    let mut process = guest.exec(argv, ExecOptions::default()).await?;
    if let Some(input) = input {
        process.write_stdin(input).await?;
        process.close_stdin().await?;
    }
    let mut size = 0;
    while let Some(event) = process.next().await? {
        match event {
            Output::Stdout(bytes) => {
                size += bytes.len() as u64;
                ensure!(size <= max, "the output exceeds {max} bytes");
                out.write_all(&bytes).await?;
            }
            Output::Stderr(bytes) => log.push(&bytes),
        }
    }
    Ok((process.status().and_then(|status| status.code), size))
}

/// [`capture`] that must exit with 0 within `timeout`. Gives the size of stdout and the tail of
/// stderr; a failure names `program` and carries the tail.
pub(super) async fn run_checked(
    guest: &Sandbox,
    program: &str,
    args: &[&str],
    input: Option<&[u8]>,
    out: &mut (impl AsyncWrite + Unpin),
    max: u64,
    timeout: Duration,
) -> anyhow::Result<(u64, String)> {
    let mut tail = LogTail::default();
    let result = tokio::time::timeout(
        timeout,
        capture(guest, program, args, input, out, max, &mut tail),
    )
    .await;
    let detail = tail.render();
    let error = match result {
        Ok(Ok((Some(0), size))) => {
            if !detail.is_empty() {
                tracing::debug!(command = program, %detail, "sandbox command completed");
            }
            return Ok((size, detail));
        }
        Ok(Ok((Some(code), _))) => anyhow!("exited with status {code}"),
        Ok(Ok((None, _))) => anyhow!("was killed by a signal"),
        Ok(Err(error)) => error,
        Err(_) => anyhow!("timed out after {} seconds", timeout.as_secs()),
    };
    bail!(with_detail(format!("{program}: {error:#}"), &detail))
}
