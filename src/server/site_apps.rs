//! Apps: server programs of projects, which take the place of a site ([`sites`](crate::server::sites)).
//!
//! A job sends an app as the closure of its package, the tar that [`Bundle`] reads. [`check`] looks at all of
//! it before [`compress`] makes what is stored. One for production runs once before it goes online
//! ([`Apps::try_out`]).
//!
//! An app runs only while someone uses it: [`Apps::open`] starts it for a visitor. One task has the virtual
//! machine and its place from the start to the end ([`Inner::run`]). All others only see the [`State`], whose
//! lock nobody holds while a machine starts or stops. The database knows nothing of this, but every
//! [`CHECK`] it says which deployments are still online, and would get the same secrets
//! ([`app_access`](crate::server::app_access)).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::Seek as _;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::{Context as _, bail, ensure};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::FutureExt as _;
use futures::future::{BoxFuture, Fuse};
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
use futures::{StreamExt as _, TryStreamExt as _};
use parking_lot::Mutex;
use sea_orm::DatabaseConnection;
use sea_orm::EntityTrait as _;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
use shelter_effects::app::AppRuntime;
use shelter_effects::app::{
    App, AppEnd, AppOutput, AppVm, DataUsage, Disk, MAX_CONNECTIONS, PLACE_MIB, Provided, Refused,
    START_LIMIT, TokenUse, healthy,
};
use shelter_effects::{Cgroups, Mask};
use shelter_proto::pack::DEFAULT_COMPRESSION_LEVEL;
use shelter_proto::runner::RunnerFileKind;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::UnixStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio::time::{Instant, timeout, timeout_at};
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
use tokio_util::io::{StreamReader, SyncIoBridge};
use tokio_util::sync::{CancellationToken, DropGuard, WaitForCancellationFutureOwned};

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
use crate::server::app_access;
use crate::server::app_access::{Access, Consumer, Stamp, Version};
use crate::server::app_change;
use crate::server::app_data::{self, DISK_MIB, Disks, Lease};
use crate::server::background::Background;
use crate::server::ci_cache::blocking;
use crate::server::entities::project_app_data;
use crate::server::enums::BackupKind;
use crate::server::nar::{NarEvent, NarNode, NarReader};
use crate::server::nix_cache::Bundle;
use crate::server::query::scalar;
use crate::server::secrets::SecretVault;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
use crate::server::storage::{self, SITES};
use crate::server::storage::{ProjectId, Storage};
use crate::server::text::tail;
use crate::server::typeid;

/// Why there is no app without [`AppArgs`].
pub const REFUSAL: &str = "This server runs no apps.";

/// The bytes of the NARs of an app's closure together: 512 MiB.
const MAX_APP_BYTES: u64 = RunnerFileKind::Site.max_bytes();

/// Whether this server runs apps.
#[derive(clap::Args, Debug)]
pub struct AppArgs {
    /// Memory for the apps of projects, in MiB. Each one that runs takes 768. Without this option, the
    /// server runs no apps.
    #[arg(
        long,
        env = "SHELTER_APPS_MEMORY_MIB",
        requires = "sites_listen",
        requires = "ci_vmm",
        value_parser = clap::value_parser!(u32).range(768..)
    )]
    apps_memory_mib: Option<u32>,

    /// Let apps reach the hosts that the settings of their project allow, from the address of this server.
    /// Without this option, they have no network. It does nothing without `--apps-memory-mib`.
    #[arg(long, env = "SHELTER_APPS_NETWORK")]
    pub apps_network: bool,

    /// Disk space for the stored data of apps, in MiB: three quarters for production, where each app gets 1024,
    /// and the rest for previews. Without this option, apps store no data. It does nothing without
    /// `--apps-memory-mib`.
    #[arg(
        long,
        env = "SHELTER_APPS_DATA_MIB",
        value_parser = clap::value_parser!(u32).range(2048..)
    )]
    pub apps_data_mib: Option<u32>,
}

impl AppArgs {
    /// How many apps run at once on a server whose virtual machines have `cgroups`. Without them, only a
    /// build for `development` runs apps.
    pub fn places(&self, cgroups: &Cgroups, development: bool) -> anyhow::Result<Option<u32>> {
        let Some(memory) = self.apps_memory_mib else {
            return Ok(None);
        };
        if *cgroups == Cgroups::Off {
            let text = "--apps-memory-mib needs --ci-cgroup, which limits the memory of each app";
            ensure!(development, "{text}");
            tracing::warn!("{text}");
        }
        Ok(Some(memory / PLACE_MIB))
    }
}

/// How often the running apps are checked: whether they are still online, and whether someone uses them.
pub(super) const CHECK: Duration = Duration::from_secs(5);

/// An app stops when no byte went to or from it for this long. An open connection alone is no use of it.
const IDLE: Duration = Duration::from_secs(15 * 60);

/// How often the audit log gets what the running apps used of their HTTP secrets.
const RECORD: Duration = Duration::from_secs(60);

/// How often the server looks which backups are due.
const BACKUPS: Duration = Duration::from_secs(5 * 60);

/// How long an app that stops may go on with its open requests.
const GRACE: Duration = Duration::from_secs(10);
/// The same once the server stops. The program and its data need up to 10 seconds more, and all of it has to fit into
/// the time that the server gives.
const CLOSING_GRACE: Duration = Duration::from_secs(3);

/// The apps that start at once.
const STARTS: usize = 2;

/// The previews of one project that run at once.
const PROJECT_PREVIEWS: usize = 2;

/// How long an app doesn't start again after it failed. Doubles with each failure up to [`MAX_PAUSE`].
const PAUSE: Duration = Duration::from_secs(2);
const MAX_PAUSE: Duration = Duration::from_secs(5 * 60);

/// Failures longer ago than this don't count.
const FORGET_FAILURES: Duration = Duration::from_secs(10 * 60);

/// How long [`Apps::try_out`] waits for a place and its turn. With the start, that makes two minutes.
const TRY_WAIT: Duration = Duration::from_secs(30);

/// The bytes that the log of an app keeps, the newest ones: 256 KiB.
const MAX_LOG_BYTES: usize = 256 << 10;

/// The logs of apps that don't run which are kept.
const MAX_LOGS: usize = 32;

/// The bytes of the log that say why a deployment failed.
const REASON_LOG_BYTES: usize = 1 << 10;

/// Why an app didn't start if that is the fault of this server.
const OWN_FAULT: &str = "Shelter could not start the app.";

/// Why [`Apps::try_out`] ended early.
const CHANGED: &str = "The secrets or hosts of the app changed while it started. Try again.";

const MAYBE_LOST: &str =
    "Its data was still in use when it was stopped. What it wrote and didn't sync may be lost.";
const STILL_WRITES: &str = "Its data is still being written to the disk of the server.";
const STOPS_LONG: &str = "The app that is online still stores its data on the disk of this server, so this version was not tried. Try again \
     once it has stopped.";
const NOT_COPIED: &str =
    "The data of the app could not be copied, so this version was not tried. Try again.";
pub(super) const NO_SPACE: &str = "The disk of this server has no room for a copy of the data, on which a version is tried before \
                        it goes online.";

/// When the log says that the data of an app that stops is still written. The program itself ends in 5 seconds.
const WRITES_LONG: Duration = Duration::from_secs(10);

/// When someone may end an app that stops without its data. The log of the server says so then, and again each time that
/// [`STUCK_AGAIN`] is over.
const STUCK: Duration = Duration::from_secs(10 * 60);
const STUCK_AGAIN: Duration = Duration::from_secs(60 * 60);

/// How long an app may start or stop before a copy of its data, and how often that is tried.
const COPY_WAIT: Duration = Duration::from_secs(120);
/// When an app that runs is copied again whose data took too long.
const SLOW_AGAIN: Duration = Duration::from_secs(6 * 60 * 60);
const COPY_RETRY: Duration = Duration::from_millis(200);

/// How long packing the files of a backup may take, and how well they are packed.
const PACK_LIMIT: Duration = Duration::from_secs(10 * 60);
const PACK_LEVEL: i32 = 3;

/// How long an app may take to say how full its disk is.
const USAGE_LIMIT: Duration = Duration::from_secs(3);

/// Whether people should know.
fn is_nearly_full(usage: DataUsage) -> bool {
    usage.used >= usage.size / 10 * 9
}

/// The app of a deployment.
#[derive(Clone, Debug)]
pub struct Deployed {
    /// The ID of the deployment.
    pub id: i64,
    pub project: ProjectId,
    pub preview: bool,
    /// The asset with the closure.
    pub nar_id: String,
    /// Its store path.
    pub package: String,
    pub app: App,
}

impl Deployed {
    fn version(&self) -> Version {
        Version::Deployment {
            id: self.id,
            preview: self.preview,
        }
    }
}

/// Where the closure of an app is.
#[derive(Clone, Debug)]
pub enum Closure {
    /// In the storage, as [`compress`] made it.
    Stored { project: ProjectId, nar_id: String },
    /// In the file that a job sent.
    Sent(PathBuf),
}

/// A run that only shows whether an app starts.
pub(super) struct Trial {
    pub project: ProjectId,
    pub version: Version,
    pub app: App,
    pub package: String,
    pub closure: Closure,
    /// For an app with data.
    pub disk: Option<TrialDisk>,
    /// It tests a backup: it takes no place that someone else wants, and ends once its deployment is offline.
    pub is_test: bool,
}

/// The disk for a [`Trial`], which goes with this.
pub(super) struct TrialDisk {
    pub path: tempfile::TempPath,
    pub size_mib: u32,
    /// It has no file system yet.
    pub is_new: bool,
}

/// How a [`Trial`] ended. The texts are for people.
#[derive(Debug)]
pub(super) enum Tried {
    Healthy,
    NoPlace,
    /// The app didn't start.
    Failed(String),
    /// It couldn't be tried to its end.
    Stopped(String),
}

/// What apps need from the rest of the server.
#[async_trait]
pub trait Host: Send + Sync {
    /// What the app gets, once the audit log has it: [`take`](crate::server::app_access::take).
    async fn access(&self, app: &App, version: &Version) -> anyhow::Result<Result<Access, String>>;

    /// Boots a virtual machine and starts the program in it. Leaves nothing if it fails or is dropped.
    async fn start(
        &self,
        app: &App,
        package: &str,
        closure: Closure,
        provided: &Provided,
    ) -> anyhow::Result<Arc<dyn AppVm>>;

    /// Puts an empty file system on `disk`, a file of zeros. All of it has reached the file then.
    async fn format(&self, disk: &Path) -> anyhow::Result<()>;

    /// Sends the files on `disk`, which nobody else uses, to `out` as the pieces of a `tar`.
    async fn archive(&self, disk: &Path, out: mpsc::Sender<Vec<u8>>) -> anyhow::Result<()>;

    /// Those of the deployments `running` that may go on: [`online`](crate::server::app_access::online).
    async fn online(&self, running: &[(i64, Option<Stamp>)]) -> anyhow::Result<HashSet<i64>>;

    /// Whether the app would get now what `stamp` says.
    async fn is_current(&self, app: &App, version: &Version, stamp: &Stamp)
    -> anyhow::Result<bool>;

    /// Adds `uses` to the audit log: [`record_uses`](crate::server::app_access::record_uses).
    async fn record(&self, consumer: &Consumer, uses: &[TokenUse]) -> anyhow::Result<()>;
}

/// Why there is no connection to an app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unavailable {
    /// It didn't run in time, and goes on starting. Or its deployment is no longer online.
    Starting,
    /// It didn't start, or ended by itself. The first visitor after this time starts it again.
    Failed { retry_after: Duration },
    /// Too many others run.
    NoPlace,
    /// It runs, but took no connection.
    NoAnswer,
}

#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppPhase {
    Running,
    Starting,
    /// Starts with its next visitor.
    Asleep,
    /// It didn't start, or ended by itself.
    Failed,
}

/// What an app does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub state: AppPhase,
    /// Why it failed.
    pub reason: Option<String>,
    /// `None` if nobody opened it since the server started.
    pub since: Option<DateTime<Utc>>,
    /// What its start waits for, for people.
    pub doing: Option<&'static str>,
}

/// A server that runs apps.
#[derive(Clone)]
pub struct Apps {
    /// The one Nix system that it runs programs of.
    pub(crate) system: &'static str,
    /// Whether they can reach the hosts that their projects allow.
    network: bool,
    inner: Arc<Inner>,
}

/// Whether this server gives its `apps`, if it runs some, a network.
pub fn has_network(apps: Option<&Apps>) -> bool {
    apps.is_some_and(|apps| apps.network)
}

/// The memory that the proxy of this process takes at most for the connections of one app, in MiB. That is what it
/// took with [`MAX_CONNECTIONS`] to the host of an HTTP secret, large headers and bodies, and nobody who read the
/// answers.
const PROXY_MIB: u32 = 170;

/// The memory that so many apps may take, in MiB: their places, and with a `network` the proxy.
pub fn memory_mib(places: u32, network: bool) -> u64 {
    let proxy = if network { PROXY_MIB } else { 0 };
    u64::from(places) * u64::from(PLACE_MIB + proxy)
}

/// The files that the connections of so many apps to their hosts have open at most: two for each.
pub fn network_files(places: u32) -> u64 {
    u64::from(places) * MAX_CONNECTIONS * 2
}

struct Inner {
    host: Arc<dyn Host>,
    /// `None` if this server stores no data of apps.
    disks: Option<Arc<Disks>>,
    /// The server's disk was full at the last look.
    was_full: AtomicBool,
    background: Background,
    places: usize,
    starts: Arc<Semaphore>,
    state: Mutex<State>,
    /// Says that a place may have become free, or an app idle.
    changed: watch::Sender<()>,
}

#[derive(Default)]
struct State {
    /// By the ID of the deployment.
    entries: HashMap<i64, Entry>,
    /// Who has the places, by the ticket of the run.
    held: HashMap<u64, Holder>,
    /// Who waits for a place that becomes free. It is theirs, not of those who come later.
    waiting: BTreeMap<u64, Holder>,
    /// Those of `held` that go once someone else wants their place.
    unneeded: HashMap<u64, CancellationToken>,
    last_ticket: u64,
    /// The deployments whose runs haven't ended, by their tickets.
    runs: HashMap<u64, i64>,
    /// The machines that are being stopped, by the ticket of the run.
    stopping: HashMap<u64, Stopping>,
}

/// An app that stops. Its data may still have to get to the disk.
struct Stopping {
    deployment: i64,
    project: ProjectId,
    preview: bool,
    began: Instant,
    vm: Arc<dyn AppVm>,
}

/// An app that has been storing its data for longer than [`STUCK`].
#[derive(Clone, Copy, Debug)]
pub struct Stuck {
    ticket: u64,
    pub deployment: i64,
    pub since: DateTime<Utc>,
}

/// Who has a place, or wants one.
#[derive(Clone, Copy)]
struct Holder {
    project: ProjectId,
    preview: bool,
    /// It gives the place back soon.
    leaving: bool,
}

/// What is known of the app of a deployment.
struct Entry {
    phase: Phase,
    /// The failures that count, and the last one.
    failures: u32,
    failed_at: Option<Instant>,
    /// Why it failed last, for people.
    reason: Option<String>,
    log: Log,
    /// When it ran last.
    seen: Instant,
    /// When its phase changed.
    since: DateTime<Utc>,
}

enum Phase {
    /// Starts with the next visitor.
    Asleep,
    /// Starts with the first visitor after this time.
    Paused(Instant),
    Live(Live),
}

/// One run of an app, from its start to its end.
#[derive(Clone)]
struct Live {
    ticket: u64,
    holder: Holder,
    /// It stores data.
    data: bool,
    /// What its start waits for, for people.
    doing: Option<&'static str>,
    /// What it got. `None` until then, and for an app that needs no secrets.
    stamp: Option<Stamp>,
    /// `None` until it is healthy.
    vm: Option<Arc<dyn AppVm>>,
    started: watch::Receiver<Start>,
    usage: Arc<Usage>,
    /// Fires when it has to stop.
    stop: CancellationToken,
    /// Fires when it has stopped.
    gone: CancellationToken,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Start {
    Pending,
    /// It runs, or it failed, as the entry says.
    Settled,
    NoPlace,
    /// Its deployment is no longer online, or the server stops.
    Withdrawn,
}

/// Who uses an app: visitors who wait for its start, and open connections.
struct Usage {
    users: AtomicUsize,
    /// When a byte last went to or from it.
    last: Mutex<Instant>,
    changed: watch::Sender<()>,
}

/// One of the users of a [`Usage`]. New ones are made only under the lock of the [`State`], so that an app
/// without users there has none until it is unlocked.
struct User(Arc<Usage>);

impl User {
    fn new(usage: &Arc<Usage>) -> Self {
        usage.users.fetch_add(1, Ordering::Relaxed);
        Self(usage.clone())
    }
}

impl Drop for User {
    fn drop(&mut self) {
        if self.0.users.fetch_sub(1, Ordering::Relaxed) == 1 {
            self.0.changed.send_replace(());
        }
    }
}

impl Usage {
    fn is_idle(&self) -> bool {
        self.users.load(Ordering::Relaxed) == 0
    }

    fn mark(&self) {
        *self.last.lock() = Instant::now();
    }
}

/// The output of an app, with a line for each start and end.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<VecDeque<u8>>>);

impl Log {
    fn push(&self, text: &[u8]) {
        let mut log = self.0.lock();
        log.extend(text);
        let over = log.len().saturating_sub(MAX_LOG_BYTES);
        log.drain(..over);
    }

    fn line(&self, text: &str) {
        let start = match self.0.lock().back() {
            Some(byte) if *byte != b'\n' => "\n",
            _ => "",
        };
        let now = Utc::now().format("%Y-%m-%d %H:%M:%S");
        self.push(format!("{start}[{now} UTC] {text}\n").as_bytes());
    }

    fn text(&self) -> String {
        let bytes: Vec<u8> = self.0.lock().iter().copied().collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

impl Entry {
    fn new() -> Self {
        Self {
            phase: Phase::Asleep,
            failures: 0,
            failed_at: None,
            reason: None,
            log: Log::default(),
            seen: Instant::now(),
            since: Utc::now(),
        }
    }

    fn turn(&mut self, phase: Phase) {
        self.phase = phase;
        self.since = Utc::now();
    }

    fn live(&self) -> Option<&Live> {
        match &self.phase {
            Phase::Live(live) => Some(live),
            _ => None,
        }
    }

    /// Whether its last failure still counts.
    fn has_failed(&self) -> bool {
        self.failed_at
            .is_some_and(|failed| failed.elapsed() < FORGET_FAILURES)
    }
}

impl State {
    /// Whether there is a place for `new`, if those of which `gone` says so were free.
    fn fits(
        &self,
        places: usize,
        (ticket, new): (u64, &Holder),
        gone: impl Fn(u64, &Holder) -> bool,
    ) -> bool {
        let held = || {
            let held = (self.held.iter()).filter(|(ticket, holder)| !gone(**ticket, holder));
            held.chain(self.waiting.range(..ticket))
        };
        let previews = || held().filter(|(_, holder)| holder.preview);
        let of_project = previews().filter(|(_, holder)| holder.project == new.project);
        held().count() < places
            && (!new.preview
                || (previews().count() < (places / 2).max(1)
                    && of_project.count() < PROJECT_PREVIEWS))
    }

    /// The deployment whose app makes room for `new`: one that nobody uses, previews first, then the one
    /// that was idle longest. A preview never takes the place of production.
    fn victim(&self, places: usize, (own, new): (u64, &Holder)) -> Option<i64> {
        let live = (self.entries.iter()).filter_map(|(id, entry)| Some((*id, entry.live()?)));
        live.filter(|(_, live)| {
            live.vm.is_some()
                && live.usage.is_idle()
                && (live.holder.preview || !new.preview)
                && self.fits(places, (own, new), |ticket, holder| {
                    holder.leaving || ticket == live.ticket
                })
        })
        .min_by_key(|(id, live)| (!live.holder.preview, *live.usage.last.lock(), *id))
        .map(|(id, _)| id)
    }

    /// Frees the places of [`Self::unneeded`].
    fn end_unneeded(&mut self) {
        for (ticket, needed) in self.unneeded.drain() {
            needed.cancel();
            if let Some(holder) = self.held.get_mut(&ticket) {
                holder.leaving = true;
            }
        }
    }

    /// Lets the app of `deployment` stop. The next visitor starts another run.
    fn retire(&mut self, deployment: i64) {
        let Some(entry) = self.entries.get_mut(&deployment) else {
            return;
        };
        if let Some(live) = entry.live() {
            live.stop.cancel();
            if let Some(holder) = self.held.get_mut(&live.ticket) {
                holder.leaving = true;
            }
            entry.turn(Phase::Asleep);
            entry.seen = Instant::now();
        }
    }

    /// [`Self::retire`] if the run is still the one with `ticket`.
    fn retire_run(&mut self, deployment: i64, ticket: u64) {
        if self.run_of(deployment, ticket).is_some() {
            self.retire(deployment);
        }
    }

    /// The entry of `deployment`, if its run is still the one with `ticket`.
    fn run_of(&mut self, deployment: i64, ticket: u64) -> Option<&mut Entry> {
        let entry = self.entries.get_mut(&deployment)?;
        let is_run = entry.live().is_some_and(|live| live.ticket == ticket);
        is_run.then_some(entry)
    }

    /// The run with `ticket`, if it is still that of `deployment`.
    fn live_of(&mut self, deployment: i64, ticket: u64) -> Option<&mut Live> {
        match &mut self.run_of(deployment, ticket)?.phase {
            Phase::Live(live) => Some(live),
            _ => None,
        }
    }

    /// Forgets what is old: logs beyond [`MAX_LOGS`], and entries without one.
    fn clean_up(&mut self) {
        // Of an app that never got a place, for example.
        self.entries.retain(|_, entry| {
            entry.live().is_some() || entry.has_failed() || !entry.log.0.lock().is_empty()
        });
        let mut rest: Vec<(Instant, i64)> = (self.entries.iter())
            .filter(|(_, entry)| entry.live().is_none() && !entry.log.0.lock().is_empty())
            .map(|(id, entry)| (entry.seen, *id))
            .collect();
        rest.sort_unstable_by(|a, b| b.cmp(a));
        for (_, id) in rest.into_iter().skip(MAX_LOGS) {
            let entry = self.entries.get_mut(&id).expect("it was there");
            entry.log = Log::default();
            if !entry.has_failed() {
                self.entries.remove(&id);
            }
        }
    }
}

/// A place, until it is dropped.
struct Place {
    inner: Arc<Inner>,
    ticket: u64,
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut state = self.inner.state.lock();
        state.held.remove(&self.ticket);
        state.unneeded.remove(&self.ticket);
        drop(state);
        self.inner.changed.send_replace(());
    }
}

/// [`State::retire_run`] once it is dropped.
struct Ended<'a>(&'a Inner, i64, u64);

impl Drop for Ended<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock();
        state.retire_run(self.1, self.2);
        state.runs.remove(&self.2);
        state.stopping.remove(&self.2);
    }
}

/// Someone among [`State::waiting`], until it is dropped.
struct Waits<'a>(&'a Inner, u64);

impl Drop for Waits<'_> {
    fn drop(&mut self) {
        if self.0.state.lock().waiting.remove(&self.1).is_some() {
            self.0.changed.send_replace(());
        }
    }
}

/// Where the output of a program goes.
struct Output {
    log: Log,
    mask: Mask,
    /// For the names of hosts, which the proxy writes in lower case.
    names: Mask,
}

impl Drop for Output {
    /// However the reading ends, the log gets the rest.
    fn drop(&mut self) {
        self.mask.cut(|text| self.log.push(text));
    }
}

/// An app whose program was started, with what reads its output.
struct Booted {
    vm: Arc<dyn AppVm>,
    /// Ends with the program.
    output: Fuse<BoxFuture<'static, AppEnd>>,
    /// `None` if it has no HTTP secrets.
    recording: Option<Recording>,
}

/// Writes what an app uses of its HTTP secrets to the audit log. Once this is dropped, it does so a last time.
struct Recording {
    ended: DropGuard,
    task: tokio::task::JoinHandle<()>,
}

impl Recording {
    fn new(host: Arc<dyn Host>, vm: Arc<dyn AppVm>, consumer: Consumer) -> Self {
        let ended = CancellationToken::new();
        let guard = ended.clone().drop_guard();
        // A task, as a transaction that was dropped halfway may be there or not.
        let task = tokio::spawn(async move {
            let mut written: Vec<TokenUse> = Vec::new();
            loop {
                let is_last = tokio::time::timeout(RECORD, ended.cancelled())
                    .await
                    .is_ok();
                let uses = vm.uses().await;
                let new = uses.iter().filter_map(|used| {
                    let before = (written.iter())
                        .find(|before| (&before.name, &before.host) == (&used.name, &used.host));
                    let count = used.count - before.map_or(0, |before| before.count);
                    (count > 0).then(|| TokenUse {
                        count,
                        ..used.clone()
                    })
                });
                let new: Vec<TokenUse> = new.collect();
                if !new.is_empty() {
                    match host.record(&consumer, &new).await {
                        Ok(()) => written = uses,
                        // They count again the next time.
                        Err(error) => {
                            tracing::error!(?consumer, uses = ?new, "could not record what an app used: {error:#}");
                        }
                    }
                }
                if is_last {
                    return;
                }
            }
        });
        Self { ended: guard, task }
    }

    async fn end(self) {
        drop(self.ended);
        if let Err(error) = self.task.await {
            tracing::error!("the count of what an app used ended: {error}");
        }
    }
}

impl Booted {
    /// The `log` gets the output without the `secrets`, but the lines of Shelter as they are, so that none
    /// comes between the parts of a secret.
    ///
    /// Each search takes memory, so only an app that `has_hosts` gets the one in the lines about hosts.
    fn new(vm: Arc<dyn AppVm>, log: Log, secrets: &[&str], has_hosts: bool) -> Self {
        let lower = secrets.iter().filter(|_| has_hosts);
        let lower: Vec<String> = lower.map(|value| value.to_lowercase()).collect();
        let names = lower.iter().map(String::as_str);
        let output = {
            let vm = vm.clone();
            let mut output = Output {
                log,
                mask: Mask::new(secrets.iter().copied()),
                names: Mask::new(names),
            };
            async move {
                loop {
                    match vm.next_output().await {
                        AppOutput::Text(text) => {
                            output.mask.push(&text, |text| output.log.push(text))
                        }
                        AppOutput::Blocked(line) => output.log.line(&output.names.whole(&line)),
                        AppOutput::Ended(end) => return end,
                    }
                }
            }
        };
        Self {
            vm,
            output: output.boxed().fuse(),
            recording: None,
        }
    }

    /// Waits until the app is healthy. The error says to people why it isn't.
    async fn healthy(&mut self, app: &App, deadline: Instant) -> Result<(), String> {
        tokio::select! {
            biased;
            end = &mut self.output => Err(match end {
                AppEnd::Exited(code) => {
                    format!("The program ended with code {code} before it answered.")
                }
                end => end_text(&end),
            }),
            healthy = healthy(&*self.vm, app, deadline) => healthy.map_err(|why| why.to_string()),
        }
    }

    /// Stops the program and its virtual machine, and reads the output until then. The log says if what it wrote last may
    /// be lost, and so does the result, which is `false` then.
    async fn stop(&mut self, log: &Log) -> bool {
        let mut stop = self.vm.stop();
        let mut stop = pin!(async {
            tokio::select! {
                is_stored = &mut stop => return is_stored,
                () = tokio::time::sleep(WRITES_LONG) => log.line(STILL_WRITES),
            }
            stop.await
        });
        let is_stored = tokio::select! {
            is_stored = &mut stop => is_stored,
            _ = &mut self.output => stop.await,
        };
        // Drops the [`Output`].
        self.output = Fuse::terminated();
        if let Some(recording) = self.recording.take() {
            recording.end().await;
        }
        if !is_stored {
            log.line(MAYBE_LOST);
        }
        is_stored
    }
}

/// How a program ended by itself.
fn end_text(end: &AppEnd) -> String {
    match end {
        AppEnd::Exited(code) => format!("The program ended with code {code}."),
        AppEnd::Killed(9) => {
            "The program was killed. It may have used more than 512 MiB.".to_owned()
        }
        AppEnd::Killed(signal) => format!("The program was ended by signal {signal}."),
        AppEnd::Lost(error) => {
            tracing::error!("the virtual machine of an app is gone: {error}");
            "The virtual machine of the app ended.".to_owned()
        }
    }
}

/// Why a run ended before it was healthy.
enum Failure {
    NoPlace,
    Withdrawn,
    /// For people.
    Failed(String),
}

/// The project of `deployment`, and its proposal if it is a preview.
async fn name_of(db: &DatabaseConnection, deployment: i64) -> Option<String> {
    let sql = "SELECT p.path || coalesce(' (preview of #' || w.scoped_id || ')', '')
               FROM site_deployments d
                   JOIN site_environments e ON e.id = d.environment_id
                   JOIN projects p ON p.id = e.project_id
                   LEFT JOIN proposals q ON q.id = e.proposal_id
                   LEFT JOIN work_items w ON w.id = q.work_item_id
               WHERE d.id = ?";
    scalar(db, sql, [deployment.into()]).await.ok().flatten()
}

impl Apps {
    /// Runs up to `places` apps at once, programs of `system`.
    pub fn new(
        system: &'static str,
        places: usize,
        host: Arc<dyn Host>,
        background: Background,
    ) -> Self {
        Self {
            system,
            network: false,
            inner: Arc::new(Inner {
                host,
                disks: None,
                was_full: AtomicBool::new(false),
                background,
                places,
                starts: Arc::new(Semaphore::new(STARTS)),
                state: Mutex::default(),
                changed: watch::Sender::new(()),
            }),
        }
    }

    /// The same, and with `network` they reach the hosts that their projects allow. The host has to know it, too.
    pub fn with_network(self, network: bool) -> Self {
        Self { network, ..self }
    }

    /// The same, and those with data have their disks from `disks`.
    pub fn with_data(mut self, disks: Disks) -> Self {
        let inner = Arc::get_mut(&mut self.inner).expect("no app runs yet");
        inner.disks = Some(Arc::new(disks));
        self
    }

    /// `None` if this server stores no data of apps.
    pub(crate) fn disks(&self) -> Option<&Disks> {
        self.inner.disks.as_deref()
    }

    /// Stops apps that are idle or may not go on, until the server stops.
    pub fn spawn_checks(&self) {
        let inner = self.inner.clone();
        self.inner.background.spawn(async move {
            // Requests go on until the port closes.
            while !inner.background.is_closing() {
                inner.check().await;
                let pause = tokio::time::sleep(CHECK);
                inner.background.until_close(pause).await;
            }
        });
    }

    /// The deployments whose apps haven't ended yet.
    pub(crate) fn running(&self) -> Vec<i64> {
        self.inner.state.lock().runs.values().copied().collect()
    }

    /// Lets the server name the apps in its log that it cuts off, as the time to stop is over.
    pub fn log_cut_off(&self, db: &DatabaseConnection) {
        let (apps, db) = (self.clone(), db.clone());
        self.inner.background.on_cut_off(move || {
            let (running, db) = (apps.running(), db.clone());
            let changing = apps.disks().map(|disks| disks.all_changing()).unwrap_or_default();
            async move {
                for deployment in running {
                    let app = name_of(&db, deployment).await;
                    tracing::warn!(
                        app,
                        deployment,
                        "an app is cut off. If it stores data, what it wrote and didn't sync may be lost"
                    );
                }
                for (project, doing) in changing {
                    let id = typeid::ProjectId::from_uuid(project.uuid());
                    let path = "SELECT path FROM projects WHERE id = ?";
                    let project: Option<String> = scalar(&db, path, [id.as_str().into()]).await.ok().flatten();
                    tracing::warn!(
                        project,
                        doing,
                        "a restore, a rollback or a deletion of the data of an app is cut off. It is done as a whole or not \
                         at all"
                    );
                }
            }
        });
    }

    /// Makes and stores the backups that are due, until the server stops.
    pub fn spawn_backups(&self) {
        let apps = self.clone();
        self.inner.background.spawn(async move {
            let Some(disks) = apps.inner.disks.clone() else {
                return;
            };
            let next = async || {
                tokio::select! {
                    () = tokio::time::sleep(BACKUPS) => {}
                    () = disks.backups.waiting.notified() => {}
                }
            };
            let background = &apps.inner.background;
            while background.until_stop(next()).await.is_some() {
                // What is cut off goes on after the next start.
                background.until_close(apps.back_up()).await;
            }
        });
    }

    /// Makes the backups that are due, and stores those that wait.
    pub(crate) async fn back_up(&self) {
        let Some(disks) = &self.inner.disks else {
            return;
        };
        match disks.is_mounted().await {
            Ok(true) => {}
            // It logged why.
            Ok(false) => return,
            Err(error) => {
                tracing::error!("could not look for the data of apps: {error:#}");
                return;
            }
        }
        match disks.backups.due().await {
            Ok(due) => {
                for data in due {
                    let project = data.project_id.clone();
                    match self.inner.back_up(disks, data, BackupKind::Time).await {
                        Ok(Ok(())) => {}
                        Ok(Err(why)) => {
                            tracing::error!(%project, "no backup of the data of an app: {why}")
                        }
                        Err(error) => {
                            tracing::error!(%project, "no backup of the data of an app: {error:#}");
                        }
                    }
                    // Before the next copy, or those of all apps would be on the disk at once. It logs what fails.
                    let _ = disks.backups.store_waiting(&project).await;
                }
            }
            Err(error) => tracing::error!("could not look which backups are due: {error:#}"),
        }
        // It logs what failed, and tries again the next time.
        if let Err(error) = disks.backups.store_all().await {
            tracing::error!("could not look which backups wait: {error:#}");
        }
        if let Err(error) = disks.backups.drop_expired().await {
            tracing::error!("could not delete the backups of deleted data: {error:#}");
        }
        self.measure().await;
        if let Err(error) = app_change::test_backups(self).await {
            tracing::error!("could not test the backups of apps: {error:#}");
        }
    }

    /// Connects a visitor, who may open it, to `deployed`, and starts that if it doesn't run. The start goes
    /// on after `deadline`, or if the visitor leaves.
    pub async fn open(
        &self,
        deployed: &Deployed,
        deadline: Instant,
    ) -> Result<AppConnection, Unavailable> {
        // Kept until the next one is there, so that the app always has a user meanwhile.
        let mut _waits;
        loop {
            let (user, mut live) = self.inner.live(deployed)?;
            if let Some(vm) = live.vm {
                let stream = match timeout_at(deadline, vm.connect()).await {
                    Ok(Ok(stream)) => stream,
                    Ok(Err(_)) | Err(_) => return Err(Unavailable::NoAnswer),
                };
                user.0.mark();
                return Ok(AppConnection {
                    stream,
                    user,
                    gone: Box::pin(live.gone.cancelled_owned()),
                });
            }
            _waits = user;
            let started = live.started.wait_for(|start| *start != Start::Pending);
            let start = match timeout_at(deadline, started).await {
                Ok(Ok(start)) => *start,
                Ok(Err(_)) => Start::Withdrawn,
                Err(_) => return Err(Unavailable::Starting),
            };
            match start {
                Start::Pending | Start::Settled => {}
                Start::NoPlace => return Err(Unavailable::NoPlace),
                Start::Withdrawn => return Err(Unavailable::Starting),
            }
        }
    }

    /// Runs `app`, which is that of `version` and whose closure is the file `sent`, until it is healthy. The
    /// error says to people why it isn't. If there is no place for it in time, it counts as healthy. One with data
    /// gets a copy.
    pub async fn try_out(
        &self,
        project: ProjectId,
        version: &Version,
        app: &App,
        package: &str,
        sent: &Path,
    ) -> Result<(), String> {
        // Before the place: on a server with one, someone may have it and the disk.
        let disk = match app.data {
            true => Some(
                self.copy_for_trial(&typeid::ProjectId::from_uuid(project.uuid()))
                    .await?,
            ),
            false => None,
        };
        let trial = Trial {
            project,
            version: version.clone(),
            app: app.clone(),
            package: package.to_owned(),
            closure: Closure::Sent(sent.to_owned()),
            disk,
            is_test: false,
        };
        match self.run_trial(trial).await {
            Tried::Healthy => Ok(()),
            Tried::NoPlace => {
                tracing::info!(
                    package,
                    "an app goes online untried, as it got no place or no turn in time"
                );
                Ok(())
            }
            Tried::Failed(why) | Tried::Stopped(why) => Err(why),
        }
    }

    /// Runs an app until it is healthy, and stops it.
    pub(super) async fn run_trial(&self, trial: Trial) -> Tried {
        let inner = &self.inner;
        let (app, package) = (&trial.app, &*trial.package);
        let holder = Holder {
            project: trial.project,
            preview: false,
            leaving: false,
        };
        let ticket = inner.ticket();
        let needed = CancellationToken::new();
        let entered = match trial.is_test {
            false => {
                let wait = Instant::now() + TRY_WAIT;
                inner.enter(ticket, holder, Some(wait)).await
            }
            true => inner.enter_unneeded(ticket, holder, &needed),
        };
        let Some((_place, turn)) = entered else {
            return Tried::NoPlace;
        };
        let log = Log::default();
        let deadline = Instant::now() + START_LIMIT;
        let version = &trial.version;
        let tried = async {
            let access = inner.access(app, version, deadline).await;
            let mut access = access.map_err(Tried::Failed)?;
            if let Some(disk) = &trial.disk {
                if disk.is_new {
                    let formatted = timeout_at(deadline, inner.host.format(&disk.path)).await;
                    if !matches!(formatted, Ok(Ok(()))) {
                        tracing::error!(
                            package,
                            "could not format a disk for a try: {formatted:?}"
                        );
                        return Err(Tried::Stopped(OWN_FAULT.to_owned()));
                    }
                }
                // What waits in the copy to be sent would go out twice.
                if !app.try_network {
                    access.provided.hosts.clear();
                }
                access.provided.trial = true;
                access.provided.disk = Some(Disk {
                    path: disk.path.to_path_buf(),
                    size_mib: disk.size_mib,
                });
            }
            let runs = async {
                let closure = trial.closure.clone();
                let booted = inner.boot(app, package, closure, &access, &log, deadline);
                let mut booted = booted.await?;
                drop(turn);
                let healthy = booted.healthy(app, deadline).await;
                booted.stop(&log).await;
                healthy
            };
            tokio::select! {
                healthy = runs => healthy.map_err(|why| match why == OWN_FAULT {
                    true => Tried::Stopped(why),
                    false => Tried::Failed(why),
                }),
                () = inner.changes(app, version, access.stamp.as_ref(), trial.is_test) => {
                    Err(Tried::Stopped(CHANGED.to_owned()))
                }
            }
        };
        let tried = tokio::select! {
            tried = tried => tried,
            () = needed.cancelled() => return Tried::NoPlace,
        };
        let log = || {
            let log = log.text();
            let log = tail(log.trim_end(), REASON_LOG_BYTES);
            let line = if log.is_empty() { "" } else { "\n" };
            format!("{line}{log}")
        };
        match tried {
            Ok(()) => Tried::Healthy,
            Err(Tried::Failed(why)) => Tried::Failed(why + &log()),
            Err(Tried::Stopped(why)) => Tried::Stopped(why + &log()),
            Err(tried) => tried,
        }
    }

    /// A copy of the data of production of `project` to try a version on, or a new disk if it has none. The error
    /// says to people why there is none.
    pub(super) async fn copy_for_trial(
        &self,
        project: &typeid::ProjectId,
    ) -> Result<TrialDisk, String> {
        let Some(disks) = &self.inner.disks else {
            return Err(app_data::REFUSAL.to_owned());
        };
        let copied = self.inner.copy_for_trial(disks, project).await;
        copied.unwrap_or_else(|error| {
            tracing::error!(%project, "could not copy the data of an app for a try: {error:#}");
            Err(NOT_COPIED.to_owned())
        })
    }

    /// Makes a backup of `data` now, which is stored in the background. The inner error is for people.
    pub(super) async fn back_up_now(
        &self,
        data: project_app_data::Model,
    ) -> anyhow::Result<Result<(), String>> {
        let disks = self.disks().context("this server stores no data")?;
        self.inner.back_up(disks, data, BackupKind::Manual).await
    }

    /// Packs the files on `disk` into a new file without a name in the directory `dir`, as `.tar.zst`. `None` if there
    /// is no place for the machine that reads them.
    pub(super) async fn archive(
        &self,
        disks: &Disks,
        project: ProjectId,
        disk: &Path,
    ) -> anyhow::Result<Option<File>> {
        let holder = Holder {
            project,
            preview: false,
            leaving: false,
        };
        let wait = Instant::now() + TRY_WAIT;
        let entered = self
            .inner
            .enter(self.inner.ticket(), holder, Some(wait))
            .await;
        let Some((_place, turn)) = entered else {
            return Ok(None);
        };
        let (out, mut pieces) = mpsc::channel::<Vec<u8>>(16);
        let dir = disk.parent().context("a disk has no directory")?.to_owned();
        let packed = async {
            let mut packed =
                blocking(move || Ok(zstd::Encoder::new(tempfile::tempfile_in(dir)?, PACK_LEVEL)?))
                    .await?;
            let mut unchecked = 0;
            while let Some(piece) = pieces.recv().await {
                unchecked += piece.len();
                if unchecked >= 64 << 20 {
                    unchecked = 0;
                    ensure!(
                        disks.free().await? >= app_data::MIN_FREE,
                        "the disk of this server is full"
                    );
                }
                packed = blocking(move || {
                    std::io::Write::write_all(&mut packed, &piece)?;
                    Ok(packed)
                })
                .await?;
            }
            blocking(move || Ok(packed.finish()?)).await
        };
        let sent = async {
            let sent = self.inner.host.archive(disk, out).await;
            drop(turn);
            sent
        };
        let both = async { tokio::try_join!(sent, packed) };
        let both = tokio::time::timeout(PACK_LIMIT, both).await;
        let ((), mut file) = both.context("packing the files takes too long")??;
        std::io::Seek::rewind(&mut file)?;
        Ok(Some(file))
    }

    /// Asks the apps of production that run how full their disks are, and says so in the log of those that are nearly
    /// full.
    async fn measure(&self) {
        let Some(disks) = self.disks() else {
            return;
        };
        let running: Vec<_> = {
            let state = self.inner.state.lock();
            let of_entry = |entry: &Entry| {
                let live = entry.live()?;
                let is_it = live.vm.is_some() && !live.holder.preview;
                is_it.then(|| (live.holder.project, live.vm.clone(), entry.log.clone()))
            };
            state.entries.values().filter_map(of_entry).collect()
        };
        for (project, vm, log) in running {
            let Some(vm) = vm else { continue };
            // Those without data have none.
            let Ok(Ok(usage)) = timeout(USAGE_LIMIT, vm.data_usage()).await else {
                continue;
            };
            let before = disks.usage.lock().insert(project, usage);
            if is_nearly_full(usage) && !before.is_some_and(is_nearly_full) {
                let (used, size) = (usage.used >> 20, usage.size >> 20);
                log.line(&format!(
                    "Its data takes {used} of {size} MiB. It gets an error when the disk is full."
                ));
            }
        }
    }

    /// How full the disk of production of `project` is, or was when it ran last.
    pub(super) fn usage(&self, project: ProjectId) -> Option<DataUsage> {
        self.disks()?.usage.lock().get(&project).copied()
    }

    /// The same, asked now if the app runs.
    pub(super) async fn usage_now(
        &self,
        project: ProjectId,
        deployment: Option<i64>,
    ) -> Option<DataUsage> {
        let vm = deployment.and_then(|id| {
            let state = self.inner.state.lock();
            state.entries.get(&id)?.live()?.vm.clone()
        });
        if let Some(vm) = vm
            && let Ok(Ok(usage)) = timeout(USAGE_LIMIT, vm.data_usage()).await
        {
            self.disks()?.usage.lock().insert(project, usage);
        }
        self.usage(project)
    }

    /// Stops the app of production of `project`. The next visitor starts it.
    pub(super) fn retire_production(&self, project: ProjectId) {
        self.inner.retire_production(project);
    }

    /// Whether a test of a backup of `project` would get a place now.
    pub(super) fn has_place_for_test(&self, project: ProjectId) -> bool {
        let inner = &self.inner;
        let state = inner.state.lock();
        let holder = Holder {
            project,
            preview: false,
            leaving: false,
        };
        let next = state.last_ticket + 1;
        state.waiting.is_empty()
            && state.fits(inner.places, (next, &holder), |_, _| false)
            && inner.starts.available_permits() > 0
    }

    /// How many may start now, and how many places are free.
    #[cfg(test)]
    pub fn free(&self) -> (usize, usize) {
        let held = self.inner.state.lock().held.len();
        (
            self.inner.starts.available_permits(),
            self.inner.places - held,
        )
    }

    /// What the app of `deployment` does. The reason of a failure is for those who may read its log.
    pub fn status(&self, deployment: i64) -> Status {
        let state = self.inner.state.lock();
        let Some(entry) = state.entries.get(&deployment) else {
            return Status {
                state: AppPhase::Asleep,
                reason: None,
                since: None,
                doing: None,
            };
        };
        let (phase, reason) = match &entry.phase {
            Phase::Asleep => (AppPhase::Asleep, None),
            // Also after its pause: only the next visitor starts it.
            Phase::Paused(_) => (AppPhase::Failed, entry.reason.clone()),
            Phase::Live(Live { vm: None, .. }) => (AppPhase::Starting, None),
            Phase::Live(_) => (AppPhase::Running, None),
        };
        Status {
            state: phase,
            reason,
            since: Some(entry.since),
            doing: entry.live().and_then(|live| live.doing),
        }
    }

    /// Stops the app of `deployment`, and ends its pause. The next visitor starts it.
    pub fn restart(&self, deployment: i64) {
        let mut state = self.inner.state.lock();
        state.retire(deployment);
        if let Some(entry) = state.entries.get_mut(&deployment) {
            if let Phase::Paused(_) = entry.phase {
                entry.turn(Phase::Asleep);
            }
            entry.failed_at = None;
        }
    }

    /// The apps of `project`, in production or in previews, that have been storing their data for longer than
    /// [`STUCK`].
    pub(super) fn stuck(&self, project: ProjectId, preview: bool) -> Vec<Stuck> {
        let state = self.inner.state.lock();
        let of_project = state.stopping.iter().filter(|(_, stopping)| {
            stopping.project == project
                && stopping.preview == preview
                && stopping.began.elapsed() >= STUCK
        });
        let stuck = of_project.map(|(ticket, stopping)| Stuck {
            ticket: *ticket,
            deployment: stopping.deployment,
            since: Utc::now() - stopping.began.elapsed(),
        });
        stuck.collect()
    }

    /// Ends the app without waiting for its data any longer. Its disk and its place are free once its machine is gone.
    pub(super) fn give_up(&self, stuck: Stuck) {
        let state = self.inner.state.lock();
        if let Some(stopping) = state.stopping.get(&stuck.ticket) {
            stopping.vm.give_up();
        }
    }

    /// The newest output of the app of `deployment`, as far as this process has it. The caller has to ask
    /// who may read it.
    pub fn log(&self, deployment: i64) -> Option<String> {
        let state = self.inner.state.lock();
        let log = state.entries.get(&deployment)?.log.clone();
        drop(state);
        Some(log.text())
    }
}

impl Inner {
    /// Stops the app of production of `project`. The next visitor starts it.
    fn retire_production(&self, project: ProjectId) {
        let mut state = self.state.lock();
        let of_project = |(id, entry): (&i64, &Entry)| {
            let holder = entry.live()?.holder;
            (holder.project == project && !holder.preview).then_some(*id)
        };
        let ids: Vec<i64> = state.entries.iter().filter_map(of_project).collect();
        for id in ids {
            state.retire(id);
        }
    }

    fn ticket(&self) -> u64 {
        let mut state = self.state.lock();
        state.last_ticket += 1;
        state.last_ticket
    }

    /// The run of `deployed`, with the caller as one of its users. Starts one if there is none.
    fn live(self: &Arc<Self>, deployed: &Deployed) -> Result<(User, Live), Unavailable> {
        let mut state = self.state.lock();
        let ticket = state.last_ticket + 1;
        let entry = (state.entries.entry(deployed.id)).or_insert_with(Entry::new);
        match &entry.phase {
            Phase::Live(live) => {
                live.usage.mark();
                return Ok((User::new(&live.usage), live.clone()));
            }
            Phase::Paused(until) => {
                let retry_after = until.saturating_duration_since(Instant::now());
                if !retry_after.is_zero() {
                    return Err(Unavailable::Failed { retry_after });
                }
            }
            Phase::Asleep => {}
        }
        if self
            .background
            .end_of_apps(deployed.app.data)
            .is_cancelled()
        {
            return Err(Unavailable::Starting);
        }
        let (start, started) = watch::channel(Start::Pending);
        let live = Live {
            ticket,
            holder: Holder {
                project: deployed.project,
                preview: deployed.preview,
                leaving: false,
            },
            data: deployed.app.data,
            doing: None,
            stamp: None,
            vm: None,
            started,
            usage: Arc::new(Usage {
                users: AtomicUsize::new(0),
                last: Mutex::new(Instant::now()),
                changed: self.changed.clone(),
            }),
            stop: CancellationToken::new(),
            gone: CancellationToken::new(),
        };
        let user = User::new(&live.usage);
        entry.turn(Phase::Live(live.clone()));
        let log = entry.log.clone();
        state.last_ticket = ticket;
        drop(state);
        let run = (self.clone()).run(deployed.clone(), live.clone(), start, log);
        self.background.spawn(run);
        Ok((user, live))
    }

    /// Runs `deployed` until it ends or has to stop.
    async fn run(
        self: Arc<Self>,
        deployed: Deployed,
        live: Live,
        start: watch::Sender<Start>,
        log: Log,
    ) {
        // Ends the connections, and the run for its visitors, however this ends.
        let _gone = live.gone.clone().drop_guard();
        let _ended = Ended(&self, deployed.id, live.ticket);
        self.state.lock().runs.insert(live.ticket, deployed.id);
        let end_of_apps = self.background.end_of_apps(deployed.app.data);
        let stopped = async {
            tokio::select! {
                () = live.stop.cancelled() => {}
                () = end_of_apps.cancelled() => {}
            }
        };
        tokio::pin!(stopped);

        let begun = tokio::select! {
            biased;
            () = &mut stopped => Err(Failure::Withdrawn),
            begun = self.begin(&deployed, &live, &log) => begun,
        };
        // Dropped last: nobody else may have the disk before the machine is gone.
        let (lease, place, turn, mut booted, deadline) = match begun {
            Ok(begun) => begun,
            Err(failure) => return self.failed(&deployed, &live, &start, &log, failure),
        };
        let _writing = lease.is_some().then(|| self.background.writing());
        // A program that never answers must not keep others from starting.
        drop(turn);
        let healthy = tokio::select! {
            biased;
            () = &mut stopped => Err(Failure::Withdrawn),
            healthy = booted.healthy(&deployed.app, deadline) => healthy.map_err(Failure::Failed),
        };
        if let Err(failure) = healthy {
            self.failed(&deployed, &live, &start, &log, failure);
            self.end(&mut booted, &deployed, live.ticket, &log).await;
            drop(place);
            return;
        }
        log.line("The app runs.");
        live.usage.mark();
        if let Some(entry) = self.state.lock().run_of(deployed.id, live.ticket)
            && let Phase::Live(live) = &mut entry.phase
        {
            live.vm = Some(booted.vm.clone());
            entry.since = Utc::now();
        }
        start.send_replace(Start::Settled);
        // Its visitors may be gone already.
        self.changed.send_replace(());

        tokio::select! {
            biased;
            end = &mut booted.output => {
                let failure = Failure::Failed(end_text(&end));
                self.failed(&deployed, &live, &start, &log, failure);
                // Its open requests end now.
                live.gone.cancel();
                self.end(&mut booted, &deployed, live.ticket, &log).await;
            }
            () = &mut stopped => {
                self.state.lock().retire_run(deployed.id, live.ticket);
                let mut changed = self.changed.subscribe();
                let finished = async {
                    while !live.usage.is_idle() {
                        // The sender lives as long as `self`.
                        let _ = changed.changed().await;
                    }
                };
                let closing = async {
                    end_of_apps.cancelled().await;
                    tokio::time::sleep(CLOSING_GRACE).await;
                };
                tokio::select! {
                    () = finished => {}
                    () = tokio::time::sleep(GRACE) => {}
                    () = closing => {}
                    _ = &mut booted.output => {}
                }
                self.end(&mut booted, &deployed, live.ticket, &log).await;
                log.line("The app was stopped.");
            }
        }
        drop(place);
    }

    /// Stops the app of `deployed`. The log of the app goes with the server, so that of the server says, too, if what
    /// the app wrote last may be lost, and if storing it takes very long.
    async fn end(&self, booted: &mut Booted, deployed: &Deployed, ticket: u64, log: &Log) {
        let began = Instant::now();
        let stopping = Stopping {
            deployment: deployed.id,
            project: deployed.project,
            preview: deployed.preview,
            began,
            vm: booted.vm.clone(),
        };
        self.state.lock().stopping.insert(ticket, stopping);
        let takes_long = async {
            tokio::time::sleep(WRITES_LONG).await;
            // Those who wait for a place look for another one.
            if let Some(holder) = self.state.lock().held.get_mut(&ticket) {
                holder.leaving = false;
            }
            self.changed.send_replace(());
            let mut next = STUCK;
            loop {
                tokio::time::sleep_until(began + next).await;
                let app = self.name_of(deployed.id).await;
                tracing::warn!(
                    app,
                    deployment = deployed.id,
                    minutes = next.as_secs() / 60,
                    "an app that stops is still storing its data. If the disk of the server isn't just slow, a \
                     maintainer can end the app with Restart or `shl site restart --force`. What isn't stored yet is \
                     lost then"
                );
                next += STUCK_AGAIN;
            }
        };
        let is_stored = tokio::select! {
            biased;
            is_stored = booted.stop(log) => is_stored,
            () = takes_long => unreachable!("it goes on for ever"),
        };
        if !is_stored && self.disks.is_some() {
            let app = self.name_of(deployed.id).await;
            tracing::warn!(
                app,
                deployment = deployed.id,
                "an app ended before its data was stored. What it wrote and didn't sync may be lost"
            );
        }
    }

    async fn name_of(&self, deployment: i64) -> Option<String> {
        name_of(self.disks.as_ref()?.db(), deployment).await
    }

    /// [`Self::enter`] for what can wait: only a place and a turn that are free now, and `needed` fires once
    /// someone else wants the place.
    fn enter_unneeded(
        self: &Arc<Self>,
        ticket: u64,
        new: Holder,
        needed: &CancellationToken,
    ) -> Option<(Place, OwnedSemaphorePermit)> {
        let mut state = self.state.lock();
        if !state.waiting.is_empty() || !state.fits(self.places, (ticket, &new), |_, _| false) {
            return None;
        }
        let turn = self.starts.clone().try_acquire_owned().ok()?;
        state.held.insert(ticket, new);
        state.unneeded.insert(ticket, needed.clone());
        drop(state);
        let inner = self.clone();
        Some((Place { inner, ticket }, turn))
    }

    /// Copies the data of `project`, from its app if that runs. The inner error is for people.
    async fn copy_for_trial(
        &self,
        disks: &Disks,
        project: &typeid::ProjectId,
    ) -> anyhow::Result<Result<TrialDisk, String>> {
        if !disks.is_mounted().await? {
            return Ok(Err(app_data::AWAY.to_owned()));
        }
        let row = || project_app_data::Entity::find_by_id(project.clone()).one(disks.db());
        let Some(mut data) = row().await? else {
            let dir = disks.dir_of(project);
            let file = blocking(move || {
                let file = app_data::new_file(&dir)?;
                file.as_file().set_len(u64::from(DISK_MIB) << 20)?;
                Ok(file)
            });
            return Ok(Ok(TrialDisk {
                path: file.await?.into_temp_path(),
                size_mib: DISK_MIB,
                is_new: true,
            }));
        };
        let mut disk = disks.dir_of(project).join(&data.disk);
        if !disk.try_exists()? {
            return Ok(Err(app_data::MISSING.to_owned()));
        }
        if !disks.backups.has_space(&disk, false).await? {
            return Ok(Err(NO_SPACE.to_owned()));
        }
        let mut to = disks.unfinished(project)?;
        let deadline = Instant::now() + COPY_WAIT;
        let mut stops = false;
        loop {
            if stops {
                self.retire_production(project.storage_id());
            }
            let vm = self.vm_of(&data);
            if let Some(vm) = vm {
                match vm.copy_data(&to).await {
                    Ok(()) => break,
                    // It may have stopped meanwhile. If its data takes too long to copy while it stands still, it has to
                    // stop: it would have to for the backup before the next version, too.
                    Err(error) => {
                        stops = true;
                        tracing::info!("could not copy the data of an app that runs: {error:#}")
                    }
                }
            } else if let Some(_lease) = disks.try_lease_production(project.storage_id()) {
                to = app_data::copy_to(app_data::lock_disk(&disk).await?, to).await?;
                break;
            }
            if Instant::now() >= deadline {
                return Ok(Err(STOPS_LONG.to_owned()));
            }
            tokio::time::sleep(COPY_RETRY).await;
            // Another version may have it by now, or a restore replaced it.
            data = row().await?.context("the data is gone")?;
            disk = disks.dir_of(project).join(&data.disk);
        }
        Ok(Ok(TrialDisk {
            path: to,
            size_mib: u32::try_from(data.size_mib)?,
            is_new: false,
        }))
    }

    /// The machine that has the disk of `data`.
    fn vm_of(&self, data: &project_app_data::Model) -> Option<Arc<dyn AppVm>> {
        let state = self.state.lock();
        state
            .entries
            .get(&data.last_deployment?)?
            .live()?
            .vm
            .clone()
    }

    /// Gets the app of a run as far as its program.
    async fn begin(
        self: &Arc<Self>,
        deployed: &Deployed,
        live: &Live,
        log: &Log,
    ) -> Result<(Option<Lease>, Place, OwnedSemaphorePermit, Booted, Instant), Failure> {
        // Before the place: on a server with one, the old app has both. And before the look at who is online, which
        // may change while this waits.
        let lease = match deployed.app.data {
            true => Some(self.lease(deployed, live).await?),
            false => None,
        };
        // The visitor may have asked for what was online a moment ago.
        match self.host.online(&[(deployed.id, None)]).await {
            Ok(online) if online.contains(&deployed.id) => {}
            Ok(_) => return Err(Failure::Withdrawn),
            Err(error) => {
                tracing::error!("could not look whether an app is online: {error:#}");
                return Err(Failure::Withdrawn);
            }
        }
        if let Some((disks, _)) = &lease {
            // Before the place and the turn, which others need.
            let say = |what| self.say(deployed, live, what);
            let prepared = disks.prepare(deployed, |what| say(Some(what))).await;
            say(None);
            let prepared = prepared.unwrap_or_else(|error| {
                tracing::error!(
                    deployment = deployed.id,
                    "could not look at the data of an app: {error:#}"
                );
                Err(OWN_FAULT.to_owned())
            });
            prepared.map_err(Failure::Failed)?;
        }
        let entered = self.enter(live.ticket, live.holder, None).await;
        let (place, turn) = entered.ok_or(Failure::NoPlace)?;
        log.line("The app starts.");
        let deadline = Instant::now() + START_LIMIT;
        let (app, package, version) = (&deployed.app, &deployed.package, deployed.version());
        let access = self.access(app, &version, deadline).await;
        let mut access = access.map_err(Failure::Failed)?;
        if let Some((disks, lease)) = &lease {
            let disk = self.disk(disks, lease, deployed, deadline).await;
            let disk = disk.map_err(Failure::Failed)?;
            // Those of previews never change.
            if !deployed.preview {
                access.stamp = Some(access.stamp.take().unwrap_or_default().with_disk(&disk));
            }
            access.provided.disk = Some(disk);
        }
        // From now on it stops once it would get something else.
        if let Some(live) = self.state.lock().live_of(deployed.id, live.ticket) {
            live.stamp = access.stamp.clone();
        }
        for note in &access.notes {
            log.line(note);
        }
        let closure = Closure::Stored {
            project: deployed.project,
            nar_id: deployed.nar_id.clone(),
        };
        let booted = self.boot(app, package, closure, &access, log, deadline);
        let booted = booted.await.map_err(Failure::Failed)?;
        if let Some((disks, _)) = &lease
            && let Err(error) = disks.has_started(deployed).await
        {
            tracing::error!(
                deployment = deployed.id,
                "could not note who has the data of an app: {error:#}"
            );
            return Err(Failure::Failed(OWN_FAULT.to_owned()));
        }
        let lease = lease.map(|(_, lease)| lease);
        Ok((lease, place, turn, booted, deadline))
    }

    /// Says what the start of `deployed` waits for.
    fn say(&self, deployed: &Deployed, live: &Live, what: Option<&'static str>) {
        if let Some(live) = self.state.lock().live_of(deployed.id, live.ticket) {
            live.doing = what;
        }
    }

    /// Waits until no other run has the data of `deployed`, and no copy of it is made. That has no limit: visitors
    /// have their own, and one that comes later finds the app further on.
    async fn lease(
        &self,
        deployed: &Deployed,
        live: &Live,
    ) -> Result<(Arc<Disks>, Lease), Failure> {
        let Some(disks) = &self.disks else {
            return Err(Failure::Failed(app_data::REFUSAL.to_owned()));
        };
        let lease = match disks.try_lease(deployed) {
            Some(lease) => lease,
            None => {
                // The version before this one may not have noticed yet that it has to stop.
                self.retire_offline().await;
                self.say(deployed, live, Some(app_data::STILL_STORES));
                let lease = disks.lease(deployed).await;
                self.say(deployed, live, None);
                lease
            }
        };
        Ok((disks.clone(), lease))
    }

    /// The disk with the data of `deployed`. The error is for people.
    async fn disk(
        &self,
        disks: &Arc<Disks>,
        lease: &Lease,
        deployed: &Deployed,
        deadline: Instant,
    ) -> Result<Disk, String> {
        let format = async |path: PathBuf| self.host.format(&path).await;
        let opened = async {
            if disks.is_host_full().await? {
                return Ok(Err(app_data::HOST_FULL.to_owned()));
            }
            disks.open(lease, deployed, format).await
        };
        let opened = timeout_at(deadline, opened).await;
        let opened = opened.unwrap_or_else(|_| Err(anyhow::anyhow!("it took too long")));
        opened.unwrap_or_else(|error| {
            tracing::error!(
                deployment = deployed.id,
                "could not open the data of an app: {error:#}"
            );
            Err(OWN_FAULT.to_owned())
        })
    }

    /// What the app gets. The error is for people.
    async fn access(
        &self,
        app: &App,
        version: &Version,
        deadline: Instant,
    ) -> Result<Access, String> {
        let access = timeout_at(deadline, self.host.access(app, version)).await;
        let access = access.unwrap_or_else(|_| Err(anyhow::anyhow!("it took too long")));
        access.unwrap_or_else(|error| {
            tracing::error!(?version, "could not give an app its secrets: {error:#}");
            Err(OWN_FAULT.to_owned())
        })
    }

    /// Ends once the app would get something else than `stamp` says.
    /// With `is_test`, also once its deployment is offline.
    async fn changes(&self, app: &App, version: &Version, stamp: Option<&Stamp>, is_test: bool) {
        loop {
            tokio::time::sleep(CHECK).await;
            if let (true, Version::Trial { id, .. }) = (is_test, version)
                && let Ok(online) = self.host.online(&[(*id, None)]).await
                && !online.contains(id)
            {
                return;
            }
            let Some(stamp) = stamp else { continue };
            match self.host.is_current(app, version, stamp).await {
                Ok(true) => {}
                Ok(false) => return,
                Err(error) => {
                    tracing::warn!("could not look what an app may have: {error:#}");
                }
            }
        }
    }

    /// Starts the program with what it gets. The error is for people.
    async fn boot(
        &self,
        app: &App,
        package: &str,
        closure: Closure,
        access: &Access,
        log: &Log,
        deadline: Instant,
    ) -> Result<Booted, String> {
        let provided = &access.provided;
        let start = self.host.start(app, package, closure, provided);
        let started = timeout_at(deadline, start).await;
        let started = started.unwrap_or_else(|_| Err(anyhow::anyhow!("it took too long")));
        match started {
            Ok(vm) => {
                // A host can send the value of an HTTP secret back.
                let tokens = provided.tokens.iter().map(|token| &token.value);
                let secrets = provided.files.values().chain(tokens);
                let secrets: Vec<&str> = secrets.map(String::as_str).collect();
                let mut booted = Booted::new(
                    vm.clone(),
                    log.clone(),
                    &secrets,
                    !provided.hosts.is_empty(),
                );
                if let Some(consumer) = &access.consumer
                    && !provided.tokens.is_empty()
                {
                    let host = self.host.clone();
                    booted.recording = Some(Recording::new(host, vm, consumer.clone()));
                }
                Ok(booted)
            }
            Err(error) => Err(match error.downcast() {
                Ok(Refused(why)) => why,
                Err(error) => {
                    tracing::error!(package, "could not start an app: {error:#}");
                    OWN_FAULT.to_owned()
                }
            }),
        }
    }

    /// Notes that a run ended by itself, or never began, and tells those who wait for it.
    fn failed(
        &self,
        deployed: &Deployed,
        live: &Live,
        start: &watch::Sender<Start>,
        log: &Log,
        failure: Failure,
    ) {
        let outcome = {
            let mut state = self.state.lock();
            if let Some(holder) = state.held.get_mut(&live.ticket) {
                holder.leaving = true;
            }
            // Without an entry, the run was to stop anyway.
            let entry = state.run_of(deployed.id, live.ticket);
            if let Some(entry) = entry {
                entry.turn(Phase::Asleep);
                entry.seen = Instant::now();
                if let Failure::Failed(why) = &failure {
                    if !entry.has_failed() {
                        entry.failures = 0;
                    }
                    let pause = PAUSE.saturating_mul(1 << entry.failures.min(16));
                    entry.failures += 1;
                    entry.failed_at = Some(Instant::now());
                    entry.reason = Some(why.clone());
                    entry.phase = Phase::Paused(Instant::now() + pause.min(MAX_PAUSE));
                }
            }
            match failure {
                Failure::NoPlace => Start::NoPlace,
                Failure::Withdrawn => Start::Withdrawn,
                Failure::Failed(why) => {
                    log.line(&why);
                    Start::Settled
                }
            }
        };
        start.send_replace(outcome);
    }

    /// Waits for a place, and then for a turn to start. `None` if there is no place, or if with `until`
    /// there was none until then.
    async fn enter(
        self: &Arc<Self>,
        ticket: u64,
        new: Holder,
        until: Option<Instant>,
    ) -> Option<(Place, OwnedSemaphorePermit)> {
        let place = self.place(ticket, new, until).await?;
        let turn = self.starts.clone().acquire_owned();
        let turn = match until {
            Some(until) => timeout_at(until, turn).await.ok()?,
            None => turn.await,
        };
        Some((place, turn.ok()?))
    }

    async fn place(
        self: &Arc<Self>,
        ticket: u64,
        new: Holder,
        until: Option<Instant>,
    ) -> Option<Place> {
        let _waits = Waits(self, ticket);
        let mut changed = self.changed.subscribe();
        let mut looked = false;
        loop {
            changed.borrow_and_update();
            let mut comes = false;
            {
                let mut state = self.state.lock();
                if state.fits(self.places, (ticket, &new), |_, _| false) {
                    state.waiting.remove(&ticket);
                    state.held.insert(ticket, new);
                    drop(state);
                    return Some(Place {
                        inner: self.clone(),
                        ticket,
                    });
                }
                if looked {
                    comes = state.fits(self.places, (ticket, &new), |_, holder| holder.leaving);
                    if !comes
                        && state.fits(self.places, (ticket, &new), |ticket, holder| {
                            holder.leaving || state.unneeded.contains_key(&ticket)
                        })
                    {
                        state.end_unneeded();
                        comes = true;
                    }
                    if !comes && let Some(victim) = state.victim(self.places, (ticket, &new)) {
                        state.retire(victim);
                        comes = true;
                    }
                    if comes {
                        state.waiting.insert(ticket, new);
                    }
                }
            }
            if !looked {
                // An app whose deployment went offline makes room first.
                self.retire_offline().await;
                looked = true;
                continue;
            }
            match until {
                Some(until) => timeout_at(until, changed.changed()).await.ok()?.ok()?,
                None if comes => changed.changed().await.ok()?,
                None => return None,
            }
        }
    }

    async fn check(&self) {
        self.retire_offline().await;
        self.retire_if_full().await;
        let mut state = self.state.lock();
        let idle: Vec<i64> = (state.entries.iter())
            .filter(|(_, entry)| {
                entry.live().is_some_and(|live| {
                    live.vm.is_some() && live.usage.last.lock().elapsed() >= IDLE
                })
            })
            .map(|(id, _)| *id)
            .collect();
        for id in idle {
            state.retire(id);
        }
        state.clean_up();
    }

    /// Copies the disk of `data` for a backup, whether its app runs or not.
    async fn back_up(
        &self,
        disks: &Disks,
        data: project_app_data::Model,
        kind: BackupKind,
    ) -> anyhow::Result<Result<(), String>> {
        let project = data.project_id.storage_id();
        let vm = self.vm_of(&data);
        if let Some(vm) = vm {
            // Its visitors wait during each try, so not every five minutes.
            let slow = disks.slow.lock().get(&project).copied();
            if kind == BackupKind::Time && slow.is_some_and(|at| at.elapsed() < SLOW_AGAIN) {
                return Ok(Ok(()));
            }
            let copy = async |to: tempfile::TempPath| {
                vm.copy_data(&to).await?;
                Ok(to)
            };
            return {
                let copied = disks.backups.copy(&data, kind, None, copy).await;
                if copied.is_err() {
                    disks.slow.lock().insert(project, Instant::now());
                }
                copied
            };
        }
        let Some(_lease) = disks.try_lease_production(data.project_id.storage_id()) else {
            return Ok(Err(
                "The app starts or stops at the moment. Try again.".to_owned()
            ));
        };
        disks.backups.copy_asleep(&data.project_id, kind).await
    }

    /// Stops the apps with data if the server's disk is full, before a write of theirs fails.
    async fn retire_if_full(&self) {
        let Some(disks) = &self.disks else { return };
        let is_full = match disks.is_host_full().await {
            Ok(is_full) => is_full,
            Err(error) => {
                tracing::warn!("could not look how full the disk is: {error:#}");
                return;
            }
        };
        if is_full && !self.was_full.swap(is_full, Ordering::Relaxed) {
            tracing::error!("the disk is full, so no app with data runs");
        }
        self.was_full.store(is_full, Ordering::Relaxed);
        if !is_full {
            return;
        }
        let mut state = self.state.lock();
        let with_data = |(id, entry): (&i64, &Entry)| {
            entry.live()?.data.then(|| {
                entry.log.line(app_data::HOST_FULL);
                *id
            })
        };
        let ids: Vec<i64> = state.entries.iter().filter_map(with_data).collect();
        for id in ids {
            state.retire(id);
        }
    }

    /// Stops the apps whose deployments are no longer online, or that would get something else now.
    async fn retire_offline(&self) {
        let live = |(id, entry): (&i64, &Entry)| {
            let live = entry.live()?;
            Some((live.ticket, (*id, live.stamp.clone())))
        };
        let (tickets, live): (Vec<u64>, Vec<(i64, Option<Stamp>)>) =
            (self.state.lock().entries.iter().filter_map(live)).unzip();
        if live.is_empty() {
            return;
        }
        let online = match self.host.online(&live).await {
            Ok(online) => online,
            Err(error) => {
                tracing::warn!("could not look which apps are online: {error:#}");
                return;
            }
        };
        let mut state = self.state.lock();
        for ((id, _), ticket) in live.iter().zip(tickets) {
            if !online.contains(id) {
                state.retire_run(*id, ticket);
            }
        }
    }
}

/// A connection to an app. It counts as an open request while it lives, its bytes as use, and it ends when
/// the app stops.
pub struct AppConnection {
    stream: UnixStream,
    user: User,
    gone: Pin<Box<WaitForCancellationFutureOwned>>,
}

impl AppConnection {
    /// The result of `io`, which gives how many bytes went, unless the app is gone.
    fn poll<T>(
        &mut self,
        cx: &mut Context<'_>,
        io: impl FnOnce(Pin<&mut UnixStream>, &mut Context<'_>) -> Poll<std::io::Result<T>>,
        bytes: impl FnOnce(&T) -> usize,
    ) -> Poll<std::io::Result<T>> {
        // First, so that the last bytes of an app that ended still arrive.
        let done = io(Pin::new(&mut self.stream), cx);
        if let Poll::Ready(Ok(done)) = &done
            && bytes(done) > 0
        {
            self.user.0.mark();
        }
        if done.is_pending() && self.gone.as_mut().poll(cx).is_ready() {
            let error = std::io::Error::new(std::io::ErrorKind::ConnectionReset, "the app stopped");
            return Poll::Ready(Err(error));
        }
        done
    }
}

impl AsyncRead for AppConnection {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let read = self.poll(
            cx,
            |stream, cx| {
                let read = stream.poll_read(cx, buf);
                read.map_ok(|()| buf.filled().len() - before)
            },
            |read| *read,
        );
        read.map_ok(drop)
    }
}

impl AsyncWrite for AppConnection {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.poll(cx, |stream, cx| stream.poll_write(cx, buf), |size| *size)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.poll(cx, |stream, cx| stream.poll_flush(cx), |()| 0)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.poll(cx, |stream, cx| stream.poll_shutdown(cx), |()| 0)
    }
}

/// Why a closure of `size` bytes, which are too many, is no app.
pub fn too_large(size: u64) -> String {
    format!(
        "The app and what it needs have {} MiB. The limit is {} MiB.",
        size.div_ceil(1 << 20),
        MAX_APP_BYTES >> 20
    )
}

/// Whether `program` is a relative path that stays in its folder.
pub(super) fn is_program(program: &str) -> bool {
    let inside = |part| matches!(part, Component::Normal(_) | Component::CurDir);
    !program.is_empty() && !program.contains('\0') && Path::new(program).components().all(inside)
}

/// The closure in `file`, which a job sent for `package`, whose output is `store_path`. The error says to
/// people why it is not that of an app with `program`.
pub(super) async fn check(
    file: &Path,
    package: &str,
    store_path: &str,
    program: &str,
) -> anyhow::Result<Bundle> {
    let (file, package) = (file.to_owned(), package.to_owned());
    let (store_path, program) = (store_path.to_owned(), program.to_owned());
    blocking(move || {
        let file = File::open(file).context("The runner sent no app.")?;
        let bundle = Bundle::open(file).context("The app can't be read")?;
        let size = bundle.nar_bytes();
        ensure!(size <= MAX_APP_BYTES, too_large(size));
        bundle.check_references().context("The app can't be read")?;
        let nar = bundle.nar(&store_path)?;
        let nar = nar.with_context(|| format!("The runner sent no `{store_path}`."))?;
        find_program(NarReader::new(nar), &package, &program)?;
        Ok(bundle)
    })
    .await
}

/// Looks for `program` in the package `package`. A link on the way may lead to another store path, so it
/// counts as if the program was there.
fn find_program(
    mut nar: NarReader<impl std::io::Read>,
    package: &str,
    program: &str,
) -> anyhow::Result<()> {
    let mut wanted = Path::new(program)
        .components()
        .filter(|part| matches!(part, Component::Normal(_)))
        .map(|part| part.as_os_str().as_encoded_bytes())
        .peekable();
    // The folders that are open, and those of them on the way to the program.
    let (mut open, mut on_way) = (0, 0);
    while let Some(event) = nar.read_event()? {
        let NarEvent::Entry { name, node } = event else {
            open -= 1;
            if open < on_way {
                break;
            }
            continue;
        };
        let is_folder = matches!(node, NarNode::Folder);
        // The first one is the package.
        let is_next = open == on_way && (open == 0 || wanted.next_if_eq(&&*name).is_some());
        open += usize::from(is_folder);
        if !is_next {
            continue;
        }
        match node {
            NarNode::Link(_) => return Ok(()),
            NarNode::Folder if wanted.peek().is_some() => on_way += 1,
            NarNode::File { executable, .. } if open > 0 && wanted.peek().is_none() => {
                ensure!(
                    executable,
                    "`{program}` of the package `{package}` is not executable."
                );
                return Ok(());
            }
            NarNode::File { .. } | NarNode::Folder => break,
        }
    }
    bail!("The package `{package}` has no `{program}`.")
}

/// The closure `bundle` as it is stored, compressed, in a file in `dir` without a name, and its size.
pub(super) async fn compress(bundle: Bundle, dir: &Path) -> anyhow::Result<(File, u64)> {
    let dir = dir.to_owned();
    blocking(move || {
        let mut closure = bundle.into_file();
        closure.rewind()?;
        let compressed = tempfile::tempfile_in(dir)?;
        let mut encoder = zstd::Encoder::new(compressed, DEFAULT_COMPRESSION_LEVEL)?;
        std::io::copy(&mut closure, &mut encoder)?;
        let mut compressed = encoder.finish()?;
        let size = compressed.stream_position()?;
        compressed.rewind()?;
        Ok((compressed, size))
    })
    .await
}

/// Runs the apps of a server with this storage, database and key of secrets in microVMs.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub struct MicroVms {
    runtime: AppRuntime,
    storage: Arc<Storage>,
    db: DatabaseConnection,
    vault: Arc<SecretVault>,
    network: bool,
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
impl MicroVms {
    /// The machines have a directory of their own in `state_dir`, that of CI.
    pub fn open(
        vmm: &Path,
        image: &Path,
        state_dir: &Path,
        cgroups: Cgroups,
        storage: Arc<Storage>,
        db: DatabaseConnection,
        vault: Arc<SecretVault>,
    ) -> anyhow::Result<Self> {
        let runtime = AppRuntime::open(vmm.to_owned(), image, &state_dir.join("apps"), cgroups);
        Ok(Self {
            runtime: runtime.context("could not start the runtime of apps")?,
            storage,
            db,
            vault,
            network: false,
        })
    }

    /// With `network`, they reach the hosts that their projects allow.
    pub fn with_network(self, network: bool) -> Self {
        Self { network, ..self }
    }
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[async_trait]
impl Host for MicroVms {
    async fn access(&self, app: &App, version: &Version) -> anyhow::Result<Result<Access, String>> {
        app_access::take(&self.db, &self.vault, app, version, self.network).await
    }

    async fn start(
        &self,
        app: &App,
        package: &str,
        closure: Closure,
        provided: &Provided,
    ) -> anyhow::Result<Arc<dyn AppVm>> {
        // Ends the reading if this future is dropped.
        let dropped = CancellationToken::new();
        let _dropped = dropped.clone().drop_guard();
        let vm = match closure {
            Closure::Sent(file) => {
                let unpack = move |dir: &Path| Bundle::open(File::open(file)?)?.write_cache(dir);
                self.runtime.start(app, package, provided, unpack).await?
            }
            Closure::Stored { project, nar_id } => {
                let read = self.storage.read_asset(project, &nar_id, SITES, None).await;
                let read = read.map_err(anyhow::Error::from)?;
                let pieces = storage::pieces(read.context("its closure is gone")?);
                let pieces = pieces.map_err(std::io::Error::other);
                let stored = StreamReader::new(pieces.take_until(dropped.cancelled_owned()));
                let unpack = move |dir: &Path| {
                    let mut closure = tempfile::tempfile_in(dir)?;
                    let stored = SyncIoBridge::new(Box::pin(stored));
                    zstd::stream::copy_decode(stored, &mut closure)?;
                    Bundle::open(closure)?.write_cache(dir)
                };
                self.runtime.start(app, package, provided, unpack).await?
            }
        };
        Ok(Arc::new(vm))
    }

    async fn format(&self, disk: &Path) -> anyhow::Result<()> {
        self.runtime.format(disk).await
    }

    async fn archive(&self, disk: &Path, out: mpsc::Sender<Vec<u8>>) -> anyhow::Result<()> {
        self.runtime.archive(disk, out).await
    }

    async fn online(&self, running: &[(i64, Option<Stamp>)]) -> anyhow::Result<HashSet<i64>> {
        Ok(app_access::online(&self.db, running).await?)
    }

    async fn is_current(
        &self,
        app: &App,
        version: &Version,
        stamp: &Stamp,
    ) -> anyhow::Result<bool> {
        Ok(app_access::is_current(&self.db, app, version, stamp).await?)
    }

    async fn record(&self, consumer: &Consumer, uses: &[TokenUse]) -> anyhow::Result<()> {
        Ok(app_access::record_uses(&self.db, consumer, uses).await?)
    }
}

/// Elsewhere there are no virtual machines, so no apps.
#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
pub enum MicroVms {}

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
impl MicroVms {
    pub fn open(
        _: &Path,
        _: &Path,
        _: &Path,
        _: Cgroups,
        _: Arc<Storage>,
        _: DatabaseConnection,
        _: Arc<SecretVault>,
    ) -> anyhow::Result<Self> {
        bail!("Apps require x86_64 or aarch64 Linux")
    }

    pub fn with_network(self, _: bool) -> Self {
        self
    }
}

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
#[async_trait]
impl Host for MicroVms {
    async fn access(&self, _: &App, _: &Version) -> anyhow::Result<Result<Access, String>> {
        match *self {}
    }

    async fn start(
        &self,
        _: &App,
        _: &str,
        _: Closure,
        _: &Provided,
    ) -> anyhow::Result<Arc<dyn AppVm>> {
        match *self {}
    }

    async fn format(&self, _: &Path) -> anyhow::Result<()> {
        match *self {}
    }

    async fn archive(&self, _: &Path, _: mpsc::Sender<Vec<u8>>) -> anyhow::Result<()> {
        match *self {}
    }

    async fn online(&self, _: &[(i64, Option<Stamp>)]) -> anyhow::Result<HashSet<i64>> {
        match *self {}
    }

    async fn is_current(&self, _: &App, _: &Version, _: &Stamp) -> anyhow::Result<bool> {
        match *self {}
    }

    async fn record(&self, _: &Consumer, _: &[TokenUse]) -> anyhow::Result<()> {
        match *self {}
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use clap::Parser as _;

    use super::*;
    use crate::tests::fake_apps::FakeApps;

    #[tokio::test(start_paused = true)]
    async fn the_log_has_no_part_of_a_secret() {
        let (host, log) = (FakeApps::new(), Log::default());
        let app = App {
            command: vec!["bin/app".into()],
            port: 8080,
            health: None,
            secrets: BTreeSet::new(),
            hosts: BTreeSet::new(),
            data: false,
            try_network: false,
        };
        let boot = async || {
            let closure = Closure::Sent(PathBuf::new());
            let provided = Provided::default();
            let started = host.start(&app, "app", closure, &provided);
            let secrets = ["hunter2-hunter2"];
            let booted = Booted::new(started.await.unwrap(), log.clone(), &secrets, false);
            (booted, host.last())
        };
        // Until it is healthy, and with what it printed before.
        let read = async |booted: &mut Booted| {
            let healthy = booted.healthy(&app, Instant::now() + START_LIMIT);
            healthy.await.unwrap();
        };

        let (mut booted, vm) = boot().await;
        vm.print("password=hunter2-");
        read(&mut booted).await;
        assert_eq!(log.text(), "password=");
        log.line("The app runs.");
        vm.print("hunter2 and hunter2-hunter2");
        vm.end(AppEnd::Exited(1));
        assert_eq!((&mut booted.output).await, AppEnd::Exited(1));
        log.line("The end.");
        let text = log.text();
        let lines: Vec<&str> = (text.lines())
            .map(|line| line.split_once(" UTC] ").map_or(line, |(_, line)| line))
            .collect();
        let expected = ["password=", "The app runs.", "*** and ***", "The end."];
        assert_eq!(lines, expected);

        // One that is stopped may have printed a part, but an end this short says nothing.
        for (printed, end) in [("a hunter2-hu", "\na ***"), ("a hun", "\na hun")] {
            let (mut booted, vm) = boot().await;
            log.line("The app starts.");
            vm.print(printed);
            read(&mut booted).await;
            booted.stop(&log).await;
            assert!(log.text().ends_with(end), "{}", log.text());
        }
    }

    #[derive(clap::Parser, Debug)]
    struct Options {
        #[command(flatten)]
        _ci: Ci,
        #[command(flatten)]
        _sites: crate::server::site_listener::SiteArgs,
        #[command(flatten)]
        apps: AppArgs,
    }

    #[derive(clap::Args, Debug)]
    struct Ci {
        #[arg(long, requires = "ci_image")]
        ci_vmm: Option<String>,
        #[arg(long, requires = "ci_vmm")]
        ci_image: Option<String>,
    }

    #[test]
    fn apps_need_hosting_ci_and_a_limit_of_their_memory() {
        let sites = [
            "--sites-listen=127.0.0.1:0",
            "--preview-domain=preview.test",
            "--site-domain=site.test",
        ];
        let ci = ["--ci-vmm=/vmm", "--ci-image=/image"];
        let parse = |options: &[&[&str]]| {
            let options = options.concat();
            Options::try_parse_from([&["server"], &options[..]].concat())
        };
        let memory = &["--apps-memory-mib=768"][..];
        for refused in [
            &[memory][..],
            &[memory, &sites],
            &[memory, &ci],
            &[&["--apps-memory-mib=767"], &sites, &ci],
        ] {
            assert!(parse(refused).is_err(), "{refused:?}");
        }
        let off = parse(&[&sites, &ci]).unwrap().apps;
        assert_eq!(off.places(&Cgroups::Off, false).unwrap(), None);
        // Whoever takes the memory away to stop all apps may forget this one.
        for rest in [
            &[&["--apps-network"][..], &sites, &ci][..],
            &[&["--apps-network"]],
        ] {
            let off = parse(rest).unwrap().apps;
            assert_eq!(off.places(&Cgroups::SelfGroup, false).unwrap(), None);
        }
        assert!(!parse(&[memory, &sites, &ci]).unwrap().apps.apps_network);
        let network = [memory, &["--apps-network"], &sites, &ci];
        assert!(parse(&network).unwrap().apps.apps_network);
        assert_eq!((memory_mib(8, false), memory_mib(8, true)), (6144, 8 * 938));
        for (memory, places) in [("768", 1), ("1535", 1), ("6144", 8)] {
            let memory = format!("--apps-memory-mib={memory}");
            let on = parse(&[&[&memory], &sites, &ci]).unwrap().apps;
            assert!(on.places(&Cgroups::Off, false).is_err());
            for (cgroups, development) in [(Cgroups::Off, true), (Cgroups::SelfGroup, false)] {
                assert_eq!(on.places(&cgroups, development).unwrap(), Some(places));
            }
        }
    }
}
