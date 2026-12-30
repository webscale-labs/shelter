//! Boots the VM of an app, imports the closure, and starts the program.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, ensure};
use async_trait::async_trait;
use playpen::{
    Error, ExecOptions, Image, Mount, Network, Output, Process, Runtime, RuntimeConfig, Sandbox,
    SandboxSetup, SandboxSpec, SlotKind, User,
};
use tempfile::TempDir;
use tokio::net::UnixStream;
use tokio::sync::{Mutex, RwLock, watch};
use tokio::time::Instant;

use super::{
    App, AppEnd, AppOutput, AppVm, MEMORY_MIB, MEMORY_OVERHEAD_MIB, PREVIEW, Provided, STOP_LIMIT,
    file_variable,
};
use crate::Cgroups;
use crate::executor::empty_files;

/// Where the VM sees the closure.
const CLOSURE: &str = "/run/shelter-app";
/// Runs as root, with [`CLOSURE`], the package and [`HOME`]. The image has the home, but as root's.
const IMPORT: &str =
    r#"nix --offline copy --quiet --no-check-sigs --from "file://$1" "$2" && chown agent: "$3""#;
const HOME: &str = "/home/agent";
/// Where the program finds the files of its secrets. `/run` is in the memory of the VM.
const SECRETS: &str = "/run/secrets";
/// Runs as root, with [`SECRETS`]: only the user of the program can read them.
const OWN: &str = r#"chown -R agent: "$1" && chmod 0500 "$1""#;
/// How much of what a command of Shelter in the VM says is kept.
const MAX_COMMAND_LOG: usize = 16 << 10;
/// For the unpacked closure, and for what the app writes.
const SCRATCH_MIB: u64 = 2048;
/// How many bytes of a program's output are read in a second.
const OUTPUT_RATE: u64 = 1 << 20;
/// Pieces that are there already are given as one up to this size.
const MAX_OUTPUT: usize = 64 << 10;
/// What that counts at least, or single bytes would keep a processor busy.
const MIN_OUTPUT_COST: u64 = 1 << 10;
/// The code of a shell for a program that it can't run.
const CANNOT_RUN: i32 = 126;
const SIGTERM: i32 = 15;

/// Starts the VMs of apps.
pub struct AppRuntime {
    runtime: Arc<Runtime>,
    spec: SandboxSpec,
    /// For the closures of running apps. Empty when the runtime opens.
    files: PathBuf,
}

impl AppRuntime {
    /// `state_dir` is owned by this runtime alone. What an earlier process left in it goes.
    pub fn open(
        vmm: PathBuf,
        image: &Path,
        state_dir: &Path,
        cgroups: Cgroups,
    ) -> anyhow::Result<Self> {
        std::fs::create_dir_all(state_dir)?;
        let mut runtime = RuntimeConfig::new(state_dir);
        runtime.vmm_binary = vmm;
        runtime.cgroups = cgroups.into();
        runtime.fs_slots = vec![SlotKind::ReadOnly];
        runtime.no_jail = false;
        let mut spec = SandboxSpec::new(Image::open(image).context("open the image of apps")?);
        spec.cpus = 1;
        spec.memory_mib = MEMORY_MIB;
        spec.memory_overhead_mib = MEMORY_OVERHEAD_MIB.into();
        spec.scratch_mib = SCRATCH_MIB;
        Ok(Self {
            runtime: Runtime::new(runtime).context("start the runtime of apps")?,
            spec,
            files: empty_files(state_dir)?,
        })
    }

    /// Starts the program of `app` in the store path `package`, with what is `provided` for it. `unpack` writes
    /// a binary cache with the closure of it into an empty directory, on a thread where it may block.
    ///
    /// It has no time limit. If it fails or its future is dropped, nothing stays on the host. A program
    /// that can't be run is no failure here, but one that ended.
    pub async fn start(
        &self,
        app: &App,
        package: &str,
        provided: &Provided,
        unpack: impl FnOnce(&Path) -> anyhow::Result<()> + Send + 'static,
    ) -> anyhow::Result<RunningApp> {
        let program = app.command.first().context("the app has no program")?;
        let started = Instant::now();
        let parent = self.files.clone();
        // Made there, so that it goes even if nobody waits for the thread any more.
        let files = tokio::task::spawn_blocking(move || {
            let files = Files(Some(tempfile::tempdir_in(parent)?));
            unpack(files.path())?;
            anyhow::Ok(files)
        })
        .await?
        .context("unpack the closure")?;
        let unpacked = Instant::now();

        let mut setup = SandboxSetup::default().mount(Mount::ro(files.path(), CLOSURE));
        setup.network = Network::None;
        let sandbox = self
            .runtime
            .create(self.spec.clone(), setup)
            .await
            .context("start the VM")?;
        let machine = Machine { sandbox, files };
        let booted = Instant::now();

        let import = [IMPORT, "sh", CLOSURE, package, HOME];
        machine.run("import the closure", &import).await?;
        tracing::info!(
            package,
            unpack_ms = (unpacked - started).as_millis(),
            boot_ms = (booted - unpacked).as_millis(),
            import_ms = booted.elapsed().as_millis(),
            "imported an app"
        );

        for (name, value) in &provided.files {
            let path = format!("{SECRETS}/{name}");
            let written = machine.sandbox.guest();
            let written = written.write_file(&path, value.as_bytes(), Some(0o400));
            written.await.context("write a secret")?;
        }
        if !provided.files.is_empty() {
            let own = [OWN, "sh", SECRETS];
            machine.run("hand over the secrets", &own).await?;
        }

        let mut env = vec![
            ("PORT".into(), app.port.to_string()),
            ("PATH".into(), format!("{package}/bin")),
        ];
        if provided.preview {
            env.push((PREVIEW.into(), "1".into()));
        }
        let files = provided.files.keys();
        env.extend(files.map(|name| (file_variable(name), format!("{SECRETS}/{name}"))));
        let options = ExecOptions {
            env,
            cwd: Some(HOME.into()),
            user: Some(User::Agent),
            ..ExecOptions::default()
        };
        let argv = std::iter::once(format!("{package}/{program}"))
            .chain(app.command.iter().skip(1).cloned());
        let run = match machine.sandbox.exec(argv, options).await {
            Ok(process) => {
                process.close_stdin().await?;
                Run::new(process)
            }
            Err(Error::Guest { message, .. }) => Run::refused(&message),
            Err(error) => return Err(error).context("start the program"),
        };
        let stage = if run.ended.is_some() {
            Stage::Ended
        } else {
            Stage::Running
        };
        Ok(RunningApp {
            machine: RwLock::new(Some(machine)),
            port: app.port,
            run: Mutex::new(run),
            stage: watch::Sender::new(stage),
        })
    }
}

/// A directory that goes with this, off the async threads.
struct Files(Option<TempDir>);

impl Files {
    fn path(&self) -> &Path {
        self.0.as_ref().expect("only the end takes it").path()
    }

    fn remove(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        let dir = self.0.take()?;
        let remove = move || {
            if let Err(error) = dir.close() {
                tracing::warn!(%error, "could not remove the closure of an app");
            }
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            return Some(runtime.spawn_blocking(remove));
        }
        remove();
        None
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        self.remove();
    }
}

/// All that an app has on the host. The VM goes before the files that it reads.
struct Machine {
    sandbox: Sandbox,
    files: Files,
}

impl Machine {
    /// Runs a script as root, with its `$0` and arguments. If it fails, the error says that this was to
    /// `purpose`.
    async fn run(&self, purpose: &str, script: &[&str]) -> anyhow::Result<()> {
        let argv = ["/bin/sh", "-c"].iter().chain(script).copied();
        let run = self.sandbox.exec(argv, ExecOptions::default()).await?;
        let run = run.collect(MAX_COMMAND_LOG).await?;
        let error = String::from_utf8_lossy(&run.stderr);
        ensure!(run.status.success(), "{purpose}: {error}");
        Ok(())
    }
}

/// How far the end of an app is.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Stage {
    Running,
    /// The program is to get `SIGTERM`.
    Stopping,
    /// The program ended.
    Ended,
    /// The VM goes, so nothing may wait for it any more.
    Gone,
}

/// The program and its output.
struct Run {
    /// `None` if it could not be run.
    process: Option<Process>,
    /// To be given before any other output.
    first: Option<Vec<u8>>,
    ended: Option<AppEnd>,
    signalled: bool,
    /// When [`OUTPUT_RATE`] allows more output.
    next_at: Instant,
}

impl Run {
    fn new(process: Process) -> Self {
        Self {
            process: Some(process),
            first: None,
            ended: None,
            signalled: false,
            next_at: Instant::now(),
        }
    }

    fn refused(message: &str) -> Self {
        Self {
            process: None,
            first: Some(format!("{message}\n").into_bytes()),
            ended: Some(AppEnd::Exited(CANNOT_RUN)),
            signalled: false,
            next_at: Instant::now(),
        }
    }

    /// Sends `SIGTERM` once.
    async fn terminate(&mut self) {
        if let Some(process) = &self.process
            && !self.signalled
        {
            // If the VM is gone, the output says so.
            let _ = process.signal(SIGTERM).await;
        }
        self.signalled = true;
    }

    async fn next(&mut self) -> AppOutput {
        if let Some(text) = self.first.take() {
            return AppOutput::Text(text);
        }
        let (None, Some(process)) = (&self.ended, &mut self.process) else {
            let end = self.ended.clone();
            return AppOutput::Ended(end.expect("without a process it has ended"));
        };
        tokio::time::sleep_until(self.next_at).await;
        let end = match process.next().await {
            Ok(Some(Output::Stdout(mut text) | Output::Stderr(mut text))) => {
                // Each write of the program is a piece. With short lines, their number would be the
                // limit, not their bytes. An end or an error comes again with the next call.
                while text.len() < MAX_OUTPUT {
                    let more = tokio::select! {
                        biased;
                        more = process.next() => more,
                        () = std::future::ready(()) => break,
                    };
                    let Ok(Some(Output::Stdout(more) | Output::Stderr(more))) = more else {
                        break;
                    };
                    text.extend(more);
                }
                let cost = (text.len() as u64).max(MIN_OUTPUT_COST);
                self.next_at =
                    Instant::now() + Duration::from_micros(cost * 1_000_000 / OUTPUT_RATE);
                return AppOutput::Text(text);
            }
            Ok(None) => match process.status() {
                Some(status) => match (status.code, status.signal) {
                    (Some(code), _) => AppEnd::Exited(code),
                    (None, signal) => AppEnd::Killed(signal.unwrap_or_default()),
                },
                None => AppEnd::Lost("the program ended without a status".into()),
            },
            Err(error) => AppEnd::Lost(error.to_string()),
        };
        AppOutput::Ended(self.ended.insert(end).clone())
    }
}

/// An app in its VM. Dropping it kills the VM at once and removes its files in the background.
pub struct RunningApp {
    /// `None` once it is stopped.
    machine: RwLock<Option<Machine>>,
    port: u16,
    run: Mutex<Run>,
    stage: watch::Sender<Stage>,
}

impl RunningApp {
    fn advance(&self, to: Stage) {
        self.stage.send_if_modified(|stage| {
            let further = to > *stage;
            *stage = to.max(*stage);
            further
        });
    }

    async fn reached(&self, stage: Stage) {
        // The sender lives as long as `self`.
        let _ = self.stage.subscribe().wait_for(|now| *now >= stage).await;
    }
}

#[async_trait]
impl AppVm for RunningApp {
    async fn connect(&self) -> anyhow::Result<UnixStream> {
        let machine = self.machine.read().await;
        let machine = machine.as_ref().context("the app is stopped")?;
        tokio::select! {
            stream = machine.sandbox.connect_port(self.port) => Ok(stream?),
            () = self.reached(Stage::Gone) => anyhow::bail!("the app is stopped"),
        }
    }

    async fn next_output(&self) -> AppOutput {
        let mut run = self.run.lock().await;
        loop {
            let signalled = run.signalled;
            let output = tokio::select! {
                biased;
                () = self.reached(Stage::Stopping), if !signalled => None,
                output = run.next() => Some(output),
            };
            let Some(output) = output else {
                run.terminate().await;
                continue;
            };
            if matches!(output, AppOutput::Ended(_)) {
                self.advance(Stage::Ended);
            }
            return output;
        }
    }

    async fn stop(&self) {
        self.advance(Stage::Stopping);
        // Whoever reads the output has the lock and sends the signal then.
        let signal = async {
            self.run.lock().await.terminate().await;
            std::future::pending::<()>().await;
        };
        tokio::select! {
            () = self.reached(Stage::Ended) => {}
            () = signal => {}
            () = tokio::time::sleep(STOP_LIMIT) => {}
        }
        self.advance(Stage::Gone);
        // Locked until all is gone, for others who stop it too.
        let mut machine = self.machine.write().await;
        if let Some(Machine { sandbox, mut files }) = machine.take() {
            sandbox.kill().await;
            if let Some(removed) = files.remove() {
                let _ = removed.await;
            }
        }
    }
}
