//! Boots the VM of an app, imports the closure, and starts the program.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, ensure};
use async_trait::async_trait;
use playpen::egress::{CredentialRule, EgressEvent, EgressPolicy, Secret, Verdict};
use playpen::{
    Error, ExecOptions, Image, Mount, Network, Output, Process, Runtime, RuntimeConfig, Sandbox,
    SandboxSetup, SandboxSpec, SlotKind, User,
};
use shelter_proto::host_pattern::split_pattern;
use tempfile::TempDir;
use tokio::net::UnixStream;
use tokio::sync::{Mutex, Notify, RwLock, mpsc, watch};
use tokio::time::Instant;

use super::{
    App, AppEnd, AppOutput, AppVm, DataUsage, MEMORY_MIB, MEMORY_OVERHEAD_MIB, PREVIEW, Provided,
    Reachable, Refused, STOP_LIMIT, TRIAL, TokenUse, WEB_PORTS, addresses_of_host, file_variable,
};
use crate::Cgroups;
use crate::executor::{empty_files, pattern};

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
/// The disk with the data of the app, after those of the image and the scratch files.
const DISK: &str = "/dev/vdc";
/// Where it is mounted, for root only: it has a `lost+found`, which PostgreSQL refuses.
const DISK_DIR: &str = "/run/shelter-disk";
/// The folder on it that belongs to the program.
const DATA: &str = "/data";
/// Runs as root, with [`DISK`] and [`DISK_DIR`]. The disk is one of zeros, so none have to be written.
const FORMAT: &str = r#"set -e
mkfs.ext4 -q -F -m 0 -e remount-ro -E nodiscard,assume_storage_prezeroed=1 "$1"
mkdir -m 0700 "$2"
mount "$1" "$2"
chmod 0700 "$2"
mkdir -m 0700 "$2/data"
chown agent: "$2/data"
umount "$2""#;
/// Runs as root, with [`DISK`], [`DISK_DIR`] and [`DATA`]. Repairs only what loses nothing. The disk may have
/// grown. One of a newer Shelter is not damaged.
const ATTACH: &str = r#"set -e
code=0
said=$(e2fsck -p "$1" 2>&1) || code=$?
echo "$said" >&2
case "$said" in *"unsupported feature"*) exit 1 ;; esac
[ "$code" -lt 4 ] || exit 77
mkdir -m 0700 "$2"
mount -o nosuid,nodev,noatime "$1" "$2" || exit 77
[ -d "$2/data" ] || exit 77
resize2fs "$1" >&2
mkdir -p "$3"
mount --bind "$2/data" "$3""#;
/// The code of a disk that can't be used.
const DAMAGED: i32 = 77;
/// Runs as root, with [`DISK_DIR`] and [`DATA`]. Ends all that still has files there. The first process of the
/// machine stays. What the program wrote is on the disk only once both are unmounted: a process with much memory
/// takes a while to end, and has its files until then. Meanwhile, the output says that the machine lives.
const DETACH: &str = r#"kill -9 -1
while echo; do sleep 5 >/dev/null 2>&1; done &
for dir in "$2" "$1"; do
    while mountpoint -q "$dir"; do
        umount "$dir" 2>/dev/null || sleep 0.05
    done
done
kill $!"#;
/// Runs as root, with [`DISK_DIR`], before a copy. SQLite confirms a commit while only memory has that its journal is
/// gone: a copy without that would take the commit back. The space of deleted files goes back, too.
const SETTLE: &str = r#"sync -f "$1"; fstrim "$1"; sync -f "$1""#;
/// How long a machine that unmounts its data may say nothing.
const SILENT: Duration = Duration::from_secs(60);
const SETTLE_LIMIT: Duration = Duration::from_secs(20);
/// How long the program may stand still while its data is copied.
const COPY_LIMIT: Duration = Duration::from_secs(30);
/// How often a start looks whether the disk is free.
const DISK_POLL: Duration = Duration::from_millis(200);
const DATA_DAMAGED: &str = "The data of the app is damaged. Restore a backup.";
const DATA_LOST: &str = "This server could not store what the app wrote last, so the newest data may be lost. The app can start \
                         again without it, or restore a backup.";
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
/// How long a connection to a host may be silent.
const SILENCE: Duration = Duration::from_secs(5 * 60);
/// The same for an app with a tunnel, as pools of connections to a database keep them for longer.
const TUNNEL_SILENCE: Duration = Duration::from_secs(60 * 60);
/// The hosts that a start of an app is told that it can't reach.
const MAX_BLOCKED: usize = 32;
/// What the proxy decided and nobody has read yet. More is dropped.
const MAX_EVENTS: usize = 256;

/// Starts the VMs of apps.
pub struct AppRuntime {
    runtime: Arc<Runtime>,
    spec: SandboxSpec,
    /// For the closures of running apps. Empty when the runtime opens.
    files: PathBuf,
    /// [`SILENT`], but for tests.
    silence: Duration,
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
            silence: SILENT,
        })
    }

    /// Lets a machine say nothing for so long while it unmounts its data, for tests.
    #[must_use]
    pub fn with_silence(mut self, silence: Duration) -> Self {
        self.silence = silence;
        self
    }

    /// Puts an empty file system on `disk`, a file of zeros, with a machine of its own.
    pub async fn format(&self, disk: &Path) -> anyhow::Result<()> {
        let mut spec = self.spec.clone();
        spec.disks = vec![attached(disk)];
        let created = self.runtime.create(spec, SandboxSetup::default()).await;
        let sandbox = created.context("start the VM")?;
        let format = [FORMAT, "sh", DISK, DISK_DIR];
        let formatted = run(&sandbox, "format the disk", &format).await;
        sandbox.kill().await;
        formatted.map(drop)
    }

    /// Sends the files on `disk` to `out`, as the pieces of a `tar`. The program that wrote them had any names and
    /// links that it wanted. They are read only in a machine of its own, which has no network.
    pub async fn archive(&self, disk: &Path, out: mpsc::Sender<Vec<u8>>) -> anyhow::Result<()> {
        let mut spec = self.spec.clone();
        spec.disks = vec![attached(disk)];
        let created = self.runtime.create(spec, SandboxSetup::default()).await;
        let sandbox = created.context("start the VM")?;
        let sent = async {
            let attach = [ATTACH, "sh", DISK, DISK_DIR, DATA];
            let code = run(&sandbox, "attach the data", &attach).await?;
            ensure!(code == 0, "the data is damaged");
            // A file may have holes that are larger than any disk.
            let argv = [
                "tar",
                "-C",
                DATA,
                "--numeric-owner",
                "--sparse",
                "-cf",
                "-",
                ".",
            ];
            let mut tar = sandbox.exec(argv, ExecOptions::default()).await?;
            let mut said = Vec::new();
            while let Some(output) = tar.next().await? {
                match output {
                    Output::Stdout(piece) => out.send(piece).await.context("nobody reads on")?,
                    Output::Stderr(piece) if said.len() < MAX_COMMAND_LOG => said.extend(piece),
                    Output::Stderr(_) => {}
                }
            }
            let status = tar.status().context("tar ended without a status")?;
            ensure!(
                status.success(),
                "read the files: {}",
                String::from_utf8_lossy(&said)
            );
            Ok(())
        };
        let sent = sent.await;
        sandbox.kill().await;
        sent
    }

    /// The machine of an app. One that had its disk before may be only just ending.
    async fn create(
        &self,
        files: &Files,
        provided: &Provided,
        events: &mpsc::Sender<EgressEvent>,
    ) -> anyhow::Result<Sandbox> {
        let mut spec = self.spec.clone();
        spec.disks = (provided.disk.iter().map(|disk| attached(&disk.path))).collect();
        loop {
            let mut setup = SandboxSetup::default().mount(Mount::ro(files.path(), CLOSURE));
            setup.network = network(provided, events.clone())?;
            setup.tunnels = tunnels(&provided.hosts);
            match self.runtime.create(spec.clone(), setup).await {
                Err(Error::DiskInUse(disk)) => {
                    tracing::info!(disk, "waiting for the disk of an app");
                    tokio::time::sleep(DISK_POLL).await;
                }
                // The host says so only once or twice. A later start works, without what was lost.
                Err(Error::DiskNotStored(error)) => {
                    tracing::error!("the disk of the server lost data of an app: {error}");
                    return Err(Refused(DATA_LOST.to_owned()).into());
                }
                // An address comes from the name alone, so two names can have the same one, if hardly ever.
                Err(Error::SameTunnelAddress(one, other)) => {
                    let why = format!(
                        "The app can't have both hosts {one} and {other}: their names happen to get the same address \
                         in its virtual machine. Use another name for one of them."
                    );
                    return Err(Refused(why).into());
                }
                created => return created.context("start the VM"),
            }
        }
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

        let (events, decided) = mpsc::channel(MAX_EVENTS);
        let sandbox = self.create(&files, provided, &events).await?;
        drop(events);
        let has_data = provided.disk.is_some();
        let machine = Machine {
            sandbox,
            files,
            has_data,
        };
        let booted = Instant::now();
        if has_data {
            let attach = [ATTACH, "sh", DISK, DISK_DIR, DATA];
            let code = run(&machine.sandbox, "attach the data", &attach).await?;
            if code == DAMAGED {
                return Err(Refused(DATA_DAMAGED.to_owned()).into());
            }
            let took_ms = booted.elapsed().as_millis();
            tracing::info!(package, took_ms, "attached the data of an app");
        }
        let attached = Instant::now();

        let import = [IMPORT, "sh", CLOSURE, package, HOME];
        machine.run("import the closure", &import).await?;
        tracing::info!(
            package,
            unpack_ms = (unpacked - started).as_millis(),
            boot_ms = (booted - unpacked).as_millis(),
            import_ms = attached.elapsed().as_millis(),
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
        if provided.trial {
            env.push((TRIAL.into(), "1".into()));
        }
        let tokens = provided.tokens.iter();
        env.extend(tokens.map(|token| (token.name.clone(), token.placeholder.clone())));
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
                Run::new(process, decided)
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
            last_uses: Mutex::default(),
            run: Mutex::new(run),
            stage: watch::Sender::new(stage),
            is_trial: provided.trial,
            silence: self.silence,
            given_up: Notify::new(),
        })
    }
}

/// The tunnels to `hosts`, each once. A name with one leads to an address in the VM, and some clients, such as
/// Ruby's, take no proxy for such an address. So a name that has one also gets those for its ports of the web. What
/// may pass is for the proxy to say, as without them.
fn tunnels(hosts: &[Reachable]) -> Vec<(String, u16)> {
    let own: BTreeSet<(&str, u16)> = hosts.iter().filter_map(Reachable::tunnel).collect();
    let mut all = own.clone();
    for host in hosts {
        let (name, port) = split_pattern(&host.host);
        if own.iter().any(|(own, _)| *own == name) {
            let ports = port.map_or_else(|| WEB_PORTS.to_vec(), |port| vec![port]);
            all.extend(ports.into_iter().map(|port| (name, port)));
        }
    }
    all.into_iter()
        .map(|(name, port)| (name.to_owned(), port))
        .collect()
}

/// The network of an app: the hosts of `provided` through Playpen's proxy, and nothing else. The proxy looks each
/// name up when the app connects, and refuses private addresses then, and those of this machine, unless the host
/// may lead to one.
fn network(provided: &Provided, events: mpsc::Sender<EgressEvent>) -> anyhow::Result<Network> {
    if provided.hosts.is_empty() {
        return Ok(Network::None);
    }
    let has_tunnel = (provided.hosts.iter()).any(|host| host.tunnel().is_some());
    let mut policy = EgressPolicy {
        idle_timeout: Some(if has_tunnel { TUNNEL_SILENCE } else { SILENCE }),
        events: Some(events),
        deny_addresses: addresses_of_host()?.into_iter().map(Into::into).collect(),
        ..EgressPolicy::default()
    };
    for reachable in &provided.hosts {
        let hosts = match reachable.allow_private {
            true => &mut policy.allow_private_hosts,
            false => &mut policy.allow,
        };
        hosts.push(pattern(&reachable.host)?);
    }
    for token in &provided.tokens {
        for host in token.destinations(&provided.hosts) {
            let value = Secret::new(&token.value);
            let rule = CredentialRule::replace(pattern(&host)?, &token.placeholder, value);
            let rule = rule.with_header(&token.header);
            policy
                .credentials
                .push(rule.with_id(format!("{} {host}", token.name)));
        }
    }
    Ok(Network::Proxy(policy))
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
    /// It has [`DISK`].
    has_data: bool,
}

/// Runs a script as root in `sandbox`, with its `$0` and arguments. Gives its code, which is 0 or [`DAMAGED`]. With
/// any other, the error says that this was to `purpose`.
async fn run(sandbox: &Sandbox, purpose: &str, script: &[&str]) -> anyhow::Result<i32> {
    let argv = ["/bin/sh", "-c"].iter().chain(script).copied();
    let run = sandbox.exec(argv, ExecOptions::default()).await?;
    let run = run.collect(MAX_COMMAND_LOG).await?;
    let error = String::from_utf8_lossy(&run.stderr);
    if run.status.code == Some(DAMAGED) {
        tracing::error!("{purpose}: {error}");
        return Ok(DAMAGED);
    }
    ensure!(run.status.success(), "{purpose}: {error}");
    Ok(0)
}

fn attached(disk: &Path) -> playpen::Disk {
    playpen::Disk {
        path: disk.to_owned(),
    }
}

/// A file that goes with this, unless it is taken out.
struct Unfinished<'a>(Option<&'a Path>);

impl Drop for Unfinished<'_> {
    fn drop(&mut self) {
        if let Some(path) = self.0
            && let Err(error) = std::fs::remove_file(path)
        {
            tracing::warn!(%error, "could not remove an unfinished copy of the data of an app");
        }
    }
}

impl Machine {
    /// Runs a script as root, with its `$0` and arguments. If it fails, the error says that this was to
    /// `purpose`.
    async fn run(&self, purpose: &str, script: &[&str]) -> anyhow::Result<()> {
        run(&self.sandbox, purpose, script).await.map(drop)
    }

    /// Unmounts the data, however long the disk of the server takes. Fails once the machine says nothing for `silence`.
    async fn detach(&self, silence: Duration) -> anyhow::Result<()> {
        let argv = ["/bin/sh", "-c", DETACH, "sh", DISK_DIR, DATA];
        let run = self.sandbox.exec(argv, ExecOptions::default());
        let dead = "the machine doesn't answer";
        let mut run = tokio::time::timeout(silence, run).await.context(dead)??;
        while let Some(_alive) =
            (tokio::time::timeout(silence, run.next()).await).context(dead)??
        {}
        let status = run.status().context("it ended without a status")?;
        ensure!(status.success(), "it ended with {status:?}");
        Ok(())
    }

    fn uses(&self) -> Vec<TokenUse> {
        let hits = self.sandbox.egress_credential_hits().unwrap_or_default();
        let used = hits.into_iter().filter(|(_, count)| *count > 0);
        used.filter_map(|(id, count)| {
            let (name, host) = id.split_once(' ')?;
            Some(TokenUse {
                name: name.to_owned(),
                host: host.to_owned(),
                count,
            })
        })
        .collect()
    }
}

/// The hosts that the app tried to reach and may not, each once.
struct Blocked {
    /// `None` once there are enough.
    events: Option<mpsc::Receiver<EgressEvent>>,
    seen: HashSet<String>,
}

impl Blocked {
    fn line(&mut self, event: EgressEvent) -> Option<String> {
        let why = match event.verdict {
            Verdict::Allowed | Verdict::Routed => return None,
            Verdict::DeniedByPolicy => "is not allowed",
            Verdict::DeniedPrivateAddress => "leads to an address that only an admin can allow",
        };
        let line = format!("Blocked: {}:{} {why}.", event.host, event.port);
        if !self.seen.insert(line.clone()) {
            return None;
        }
        if self.seen.len() == MAX_BLOCKED {
            self.events = None;
        }
        Some(line)
    }

    async fn next(&mut self) -> String {
        while let Some(events) = &mut self.events {
            match events.recv().await {
                Some(event) => {
                    if let Some(line) = self.line(event) {
                        return line;
                    }
                }
                None => self.events = None,
            }
        }
        std::future::pending().await
    }

    /// One that is there already.
    fn left(&mut self) -> Option<String> {
        while let Ok(event) = self.events.as_mut()?.try_recv() {
            if let Some(line) = self.line(event) {
                return Some(line);
            }
        }
        None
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
    blocked: Blocked,
    signalled: bool,
    /// When [`OUTPUT_RATE`] allows more output.
    next_at: Instant,
}

impl Run {
    fn new(process: Process, events: mpsc::Receiver<EgressEvent>) -> Self {
        Self {
            process: Some(process),
            first: None,
            ended: None,
            blocked: Blocked {
                events: Some(events),
                seen: HashSet::new(),
            },
            signalled: false,
            next_at: Instant::now(),
        }
    }

    fn refused(message: &str) -> Self {
        Self {
            process: None,
            first: Some(format!("{message}\n").into_bytes()),
            ended: Some(AppEnd::Exited(CANNOT_RUN)),
            blocked: Blocked {
                events: None,
                seen: HashSet::new(),
            },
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
        let next = tokio::select! {
            biased;
            next = process.next() => next,
            line = self.blocked.next() => return AppOutput::Blocked(line),
        };
        let end = match next {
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
        // Often why it ended. The end comes again with the next call.
        if let Some(line) = self.blocked.left() {
            return AppOutput::Blocked(line);
        }
        AppOutput::Ended(self.ended.insert(end).clone())
    }
}

/// An app in its VM. Dropping it kills the VM at once and removes its files in the background.
pub struct RunningApp {
    /// `None` once it is stopped.
    machine: RwLock<Option<Machine>>,
    port: u16,
    /// Those of its HTTP secrets, once it is stopped.
    last_uses: Mutex<Vec<TokenUse>>,
    run: Mutex<Run>,
    stage: watch::Sender<Stage>,
    /// Nobody needs its data then.
    is_trial: bool,
    silence: Duration,
    given_up: Notify,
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

    async fn stop(&self) -> bool {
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
        if let Some(machine) = &*machine {
            *self.last_uses.lock().await = machine.uses();
        }
        let mut is_stored = true;
        if let Some(machine) = &*machine
            && machine.has_data
            && !self.is_trial
        {
            // Without this, the next start has to read the journal, as after a power cut.
            let detached = tokio::select! {
                detached = machine.detach(self.silence) => detached,
                () = self.given_up.notified() => Err(anyhow::anyhow!("someone ended the machine")),
            };
            if let Err(error) = detached {
                tracing::warn!("the data of an app was not unmounted: {error:#}");
                is_stored = false;
            }
        }
        if let Some(Machine {
            sandbox, mut files, ..
        }) = machine.take()
        {
            sandbox.kill().await;
            if let Some(removed) = files.remove() {
                let _ = removed.await;
            }
        }
        is_stored
    }

    fn give_up(&self) {
        self.given_up.notify_one();
    }

    async fn uses(&self) -> Vec<TokenUse> {
        match &*self.machine.read().await {
            Some(machine) => machine.uses(),
            None => self.last_uses.lock().await.clone(),
        }
    }

    async fn copy_data(&self, to: &Path) -> anyhow::Result<()> {
        let machine = self.machine.read().await;
        let machine = machine.as_ref().context("the app is stopped")?;
        ensure!(machine.has_data, "the app has no data");
        let copied = async {
            // Without it, the copy has less of the last seconds, as after a power cut.
            let settle = machine.run("sync the data", &[SETTLE, "sh", DISK_DIR]);
            match tokio::time::timeout(SETTLE_LIMIT, settle).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::warn!("{error:#}"),
                Err(_) => tracing::warn!("syncing the data of an app takes too long"),
            }
            let copy = machine.sandbox.copy_disk(0, to);
            let copied = tokio::time::timeout(COPY_LIMIT, copy).await;
            copied.context("copying the data took too long")??;
            let mut unfinished = Unfinished(Some(to));
            // Else the machine that starts with it would wait for that.
            let file = tokio::fs::File::open(to).await?;
            file.sync_all().await.context("store the copy")?;
            unfinished.0 = None;
            Ok(())
        };
        tokio::select! {
            copied = copied => copied,
            // The program can't end while it stands still.
            () = self.reached(Stage::Stopping) => anyhow::bail!("the app is stopped"),
        }
    }

    async fn data_usage(&self) -> anyhow::Result<DataUsage> {
        let machine = self.machine.read().await;
        let machine = machine.as_ref().context("the app is stopped")?;
        ensure!(machine.has_data, "the app has no data");
        let argv = ["df", "-B1", "--output=used,size", DISK_DIR];
        let asked = async {
            let run = machine.sandbox.exec(argv, ExecOptions::default()).await?;
            let run = run.collect(MAX_COMMAND_LOG).await?;
            let text = String::from_utf8_lossy(&run.stdout);
            let mut numbers = text.split_whitespace().filter_map(|word| word.parse().ok());
            let (used, size) = (numbers.next(), numbers.next());
            let (Some(used), Some(size)) = (used, size) else {
                anyhow::bail!("no answer: {text}");
            };
            Ok(DataUsage { used, size })
        };
        tokio::select! {
            usage = asked => usage,
            () = self.reached(Stage::Gone) => anyhow::bail!("the app is stopped"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Reachable, Token};
    use super::*;

    fn policy(hosts: &[(&str, bool)], tokens: Vec<Token>) -> EgressPolicy {
        let hosts = hosts.iter().map(|(host, allow_private)| Reachable {
            host: (*host).to_owned(),
            allow_private: *allow_private,
        });
        let provided = Provided {
            hosts: hosts.collect(),
            tokens,
            ..Provided::default()
        };
        match network(&provided, mpsc::channel(1).0).unwrap() {
            Network::Proxy(policy) => policy,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn an_app_reaches_the_hosts_that_it_has_and_no_other() {
        let none = network(&Provided::default(), mpsc::channel(1).0).unwrap();
        assert!(matches!(none, Network::None));
        let policy = policy(
            &[
                ("api.example.com", false),
                ("db.example.com:5432", false),
                ("db.internal:5432", true),
                ("10.0.0.5", true),
            ],
            Vec::new(),
        );
        let reaches = |host: &str, port: u16| {
            let public = policy.allow.iter().any(|own| own.matches(host, port));
            let private = (policy.allow_private_hosts.iter()).any(|own| own.matches(host, port));
            (public, private)
        };
        assert_eq!(reaches("api.example.com", 443), (true, false));
        assert_eq!(reaches("api.example.com", 80), (true, false));
        assert_eq!(reaches("db.example.com", 5432), (true, false));
        assert_eq!(reaches("db.internal", 5432), (false, true));
        assert_eq!(reaches("10.0.0.5", 443), (false, true));
        for (host, port) in [
            ("api.example.com", 8443),
            ("www.api.example.com", 443),
            ("db.example.com", 443),
            ("db.internal", 443),
        ] {
            assert_eq!(reaches(host, port), (false, false), "{host}:{port}");
        }
        // For each host by itself.
        assert!(!policy.allow_private && policy.routes.is_empty());
        for own in ["127.0.0.1", "168.63.129.16"] {
            let own = own.parse().unwrap();
            assert!((policy.deny_addresses.iter()).any(|range| range.contains(own)));
        }
    }

    #[test]
    fn a_name_with_a_tunnel_gets_one_for_each_of_its_web_ports() {
        let tunnels = |hosts: &[&str]| {
            let hosts = hosts.iter().map(|host| Reachable {
                host: (*host).to_owned(),
                allow_private: false,
            });
            let tunnels = tunnels(&hosts.collect::<Vec<_>>());
            let text = tunnels.iter().map(|(name, port)| format!("{name}:{port}"));
            text.collect::<Vec<_>>().join(" ")
        };
        // Clients of these ask the proxy.
        assert_eq!(tunnels(&["a.example", "b.example:443", "10.0.0.5"]), "");
        assert_eq!(tunnels(&["a.example:5432", "b.example"]), "a.example:5432");
        let all = "a.example:80 a.example:443 a.example:5432";
        assert_eq!(tunnels(&["a.example", "a.example:5432"]), all);
        let twice = [
            "a.example",
            "a.example:443",
            "a.example:5432",
            "a.example:80",
        ];
        assert_eq!(tunnels(&twice), all);
        // Only what it may have.
        assert_eq!(
            tunnels(&["a.example:443", "a.example:5432"]),
            "a.example:443 a.example:5432"
        );
        assert_eq!(tunnels(&["localhost", "localhost:5432", "[::1]:5432"]), "");
    }

    #[test]
    fn a_value_goes_over_tls_to_its_hosts_only() {
        let token = Token {
            name: "STRIPE".into(),
            header: "authorization".into(),
            placeholder: "shlsec_x".into(),
            value: "real-value".into(),
            hosts: vec!["api.example.com".into(), "closed.example.com".into()],
        };
        let hosts = [("api.example.com", false), ("other.example.com", false)];
        let policy = policy(&hosts, vec![token]);
        assert!(!(policy.allow.iter()).any(|own| own.matches("closed.example.com", 443)));
        let [rule] = &policy.credentials[..] else {
            panic!("{:?}", policy.credentials);
        };
        assert!(!rule.plain_http);
        assert_eq!(rule.header, "authorization");
        assert_eq!(rule.id.as_deref(), Some("STRIPE api.example.com:443"));
        assert!(rule.host.matches("api.example.com", 443));
        for (host, port) in [("api.example.com", 80), ("other.example.com", 443)] {
            assert!(!rule.host.matches(host, port), "{host}:{port}");
        }
        assert!(!format!("{policy:?}").contains("real-value"));
    }

    #[test]
    fn a_silent_connection_lasts_longer_with_a_database() {
        let silence = |host: &str| policy(&[(host, false)], Vec::new()).idle_timeout;
        assert_eq!(silence("api.example.com"), Some(SILENCE));
        assert_eq!(silence("db.example.com:5432"), Some(TUNNEL_SILENCE));
        assert_eq!(silence("db.example.com:25060"), Some(TUNNEL_SILENCE));
    }

    #[tokio::test]
    async fn each_blocked_host_is_said_once_and_only_so_many() {
        let (events, decided) = mpsc::channel(MAX_EVENTS);
        let mut blocked = Blocked {
            events: Some(decided),
            seen: HashSet::new(),
        };
        let decide = |host: &str, verdict: Verdict| {
            let host = host.to_owned();
            events.try_send(EgressEvent {
                host,
                port: 443,
                verdict,
            })
        };
        decide("fine.example", Verdict::Allowed).unwrap();
        for _ in 0..3 {
            decide("a.example", Verdict::DeniedByPolicy).unwrap();
        }
        decide("b.example", Verdict::DeniedPrivateAddress).unwrap();
        assert_eq!(
            blocked.next().await,
            "Blocked: a.example:443 is not allowed."
        );
        let private = "Blocked: b.example:443 leads to an address that only an admin can allow.";
        assert_eq!(blocked.left().as_deref(), Some(private));
        assert_eq!(blocked.left(), None);
        for index in 0..MAX_BLOCKED {
            decide(&format!("{index}.example"), Verdict::DeniedByPolicy).unwrap();
        }
        let more = std::iter::from_fn(|| blocked.left()).count();
        assert_eq!(more, MAX_BLOCKED - 2);
        assert!(decide("late.example", Verdict::DeniedByPolicy).is_err());
    }
}
