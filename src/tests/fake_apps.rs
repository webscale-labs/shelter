//! Apps without virtual machines.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use sea_orm::DatabaseConnection;
use shelter_effects::app::{App, AppEnd, AppOutput, AppVm, Provided, Refused, TokenUse};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use crate::AppState;
use crate::server::app_access::{self, Access, Consumer, Stamp, Version};
use crate::server::secrets::SecretVault;
use crate::server::site_apps::{Closure, Host};

/// What the apps that start from now on do.
#[derive(Clone, Default)]
pub(crate) struct Behaviour {
    /// How long the machine takes to boot.
    pub boot: Duration,
    /// Why there is no machine.
    pub broken: bool,
    /// The same, by what the app asks for.
    pub refused: Option<&'static str>,
    /// What the program prints first.
    pub prints: &'static str,
    /// The program ends at once.
    pub ends: Option<AppEnd>,
    /// The program ends by itself with code 1 after this time.
    pub lasts: Option<Duration>,
    /// How long the program takes until it listens at its port, and each connection.
    pub listens: Duration,
    pub connects: Duration,
    /// The start panics.
    pub panics: bool,
    /// Nothing listens at its port.
    pub deaf: bool,
    /// How long the program takes to stop.
    pub stop: Duration,
}

/// Who is online.
enum Online {
    All,
    Only(HashSet<i64>),
    Without(HashSet<i64>),
    Of(Database),
}

/// That of a server, with the key of its secrets.
#[derive(Clone)]
struct Database {
    db: DatabaseConnection,
    vault: Arc<SecretVault>,
}

type Failures = Arc<Mutex<Vec<(String, Instant)>>>;

pub(crate) struct FakeApps {
    pub behaviour: Mutex<Behaviour>,
    online: Mutex<Online>,
    /// Each one that started, in order.
    pub vms: Mutex<Vec<Arc<FakeVm>>>,
    /// The starts that wait for their machine, and the machines.
    pub machines: Arc<Machines>,
    /// The package of each start, in order, and when it was.
    pub begun: Mutex<Vec<(String, Instant)>>,
    /// The same for each start or program that failed by itself.
    pub failures: Failures,
    /// How long the look at who is online takes. `None` if it fails.
    pub look: Mutex<Option<Duration>>,
    /// Whether apps have a network, if the database says what they get.
    pub network: AtomicBool,
}

#[derive(Default)]
pub(crate) struct Machines {
    /// The package of each one, and whether it still boots.
    all: Mutex<BTreeMap<usize, (String, bool)>>,
    /// How many there were at most, and how many of them booted at once.
    most: AtomicUsize,
    most_booting: AtomicUsize,
    made: AtomicUsize,
}

impl Machines {
    pub fn now(&self) -> usize {
        self.all.lock().len()
    }

    pub fn packages(&self) -> Vec<String> {
        let all = self.all.lock();
        all.values().map(|(package, _)| package.clone()).collect()
    }

    pub fn most(&self) -> usize {
        self.most.load(Ordering::SeqCst)
    }

    pub fn most_booting(&self) -> usize {
        self.most_booting.load(Ordering::SeqCst)
    }
}

/// One of the [`Machines`], until it is dropped.
struct Machine(Arc<Machines>, usize);

impl Machine {
    fn new(machines: &Arc<Machines>, package: &str) -> Self {
        let id = machines.made.fetch_add(1, Ordering::SeqCst);
        let mut all = machines.all.lock();
        all.insert(id, (package.to_owned(), true));
        machines.most.fetch_max(all.len(), Ordering::SeqCst);
        let booting = all.values().filter(|(_, boots)| *boots).count();
        machines.most_booting.fetch_max(booting, Ordering::SeqCst);
        Self(machines.clone(), id)
    }

    fn booted(&self) {
        self.0.all.lock().get_mut(&self.1).unwrap().1 = false;
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        self.0.all.lock().remove(&self.1);
    }
}

impl FakeApps {
    fn with(online: Online) -> Arc<Self> {
        Arc::new(Self {
            behaviour: Mutex::default(),
            online: Mutex::new(online),
            vms: Mutex::default(),
            machines: Arc::default(),
            begun: Mutex::default(),
            failures: Arc::default(),
            look: Mutex::new(Some(Duration::ZERO)),
            network: AtomicBool::new(false),
        })
    }

    pub fn new() -> Arc<Self> {
        Self::with(Online::All)
    }

    /// The database says what is online, and what each app gets.
    pub fn of(state: &AppState) -> Arc<Self> {
        Self::with(Online::Of(Database {
            db: state.db.clone(),
            vault: state.secrets.clone(),
        }))
    }

    fn database(&self) -> Option<Database> {
        match &*self.online.lock() {
            Online::Of(database) => Some(database.clone()),
            _ => None,
        }
    }

    pub fn only_online(&self, deployments: &[i64]) {
        *self.online.lock() = Online::Only(deployments.iter().copied().collect());
    }

    /// All others are online.
    pub fn put_offline(&self, deployments: &HashSet<i64>) {
        *self.online.lock() = Online::Without(deployments.clone());
    }

    pub fn starts(&self) -> usize {
        self.vms.lock().len()
    }

    pub fn last(&self) -> Arc<FakeVm> {
        self.vms.lock().last().unwrap().clone()
    }

    pub fn behave(&self, behaviour: Behaviour) {
        *self.behaviour.lock() = behaviour;
    }
}

#[async_trait]
impl Host for FakeApps {
    async fn access(&self, app: &App, version: &Version) -> anyhow::Result<Result<Access, String>> {
        match self.database() {
            Some(Database { db, vault }) => {
                let network = self.network.load(Ordering::SeqCst);
                app_access::take(&db, &vault, app, version, network).await
            }
            None => Ok(Ok(Access::default())),
        }
    }

    async fn start(
        &self,
        app: &App,
        package: &str,
        closure: Closure,
        provided: &Provided,
    ) -> anyhow::Result<Arc<dyn AppVm>> {
        let behaviour = self.behaviour.lock().clone();
        let machine = Machine::new(&self.machines, package);
        (self.begun.lock()).push((package.to_owned(), Instant::now()));
        tokio::time::sleep(behaviour.boot).await;
        machine.booted();
        assert!(!behaviour.panics, "a start that panics");
        if let Some(why) = behaviour.refused {
            return Err(Refused(why.to_owned()).into());
        }
        if behaviour.broken {
            (self.failures.lock()).push((package.to_owned(), Instant::now()));
            anyhow::bail!("no machine");
        }
        let (print, output) = mpsc::unbounded_channel();
        if !behaviour.prints.is_empty() {
            let text = AppOutput::Text(behaviour.prints.into());
            print.send(text).unwrap();
        }
        let vm = Arc::new(FakeVm {
            package: package.to_owned(),
            app: app.clone(),
            provided: provided.clone(),
            tried: matches!(closure, Closure::Sent(_)),
            print,
            output: tokio::sync::Mutex::new(output),
            ended: watch::Sender::new(behaviour.ends.clone()),
            started: Instant::now(),
            is_stopping: AtomicBool::new(false),
            failures: self.failures.clone(),
            behaviour,
            machine: Mutex::new(Some(machine)),
            clients: Mutex::default(),
            uses: Mutex::default(),
        });
        self.vms.lock().push(vm.clone());
        Ok(Arc::new(Running(vm)))
    }

    async fn online(&self, running: &[(i64, Option<Stamp>)]) -> anyhow::Result<HashSet<i64>> {
        let look = *self.look.lock();
        let ids = running.iter().map(|(id, _)| *id);
        let online = match &*self.online.lock() {
            Online::All | Online::Of(_) => ids.collect(),
            Online::Only(online) => online.clone(),
            Online::Without(offline) => ids.filter(|id| !offline.contains(id)).collect(),
        };
        // The answer is as old as it can be.
        tokio::time::sleep(look.unwrap_or_default()).await;
        anyhow::ensure!(look.is_some(), "the database is locked");
        match self.database() {
            Some(Database { db, .. }) => Ok(app_access::online(&db, running).await?),
            None => Ok(online),
        }
    }

    async fn is_current(
        &self,
        app: &App,
        version: &Version,
        stamp: &Stamp,
    ) -> anyhow::Result<bool> {
        match self.database() {
            Some(Database { db, .. }) => {
                Ok(app_access::is_current(&db, app, version, stamp).await?)
            }
            None => Ok(true),
        }
    }

    async fn record(&self, consumer: &Consumer, uses: &[TokenUse]) -> anyhow::Result<()> {
        match self.database() {
            Some(Database { db, .. }) => Ok(app_access::record_uses(&db, consumer, uses).await?),
            None => Ok(()),
        }
    }
}

/// What a test sees of an app. The machine goes with [`Running`].
pub(crate) struct FakeVm {
    pub package: String,
    pub app: App,
    /// What its program got.
    pub provided: Provided,
    /// It is one that isn't stored yet.
    pub tried: bool,
    print: mpsc::UnboundedSender<AppOutput>,
    output: tokio::sync::Mutex<mpsc::UnboundedReceiver<AppOutput>>,
    ended: watch::Sender<Option<AppEnd>>,
    behaviour: Behaviour,
    started: Instant,
    is_stopping: AtomicBool,
    failures: Failures,
    machine: Mutex<Option<Machine>>,
    /// The ends of the connections that the program has.
    pub clients: Mutex<Vec<UnixStream>>,
    /// What it used of its HTTP secrets.
    pub uses: Mutex<Vec<TokenUse>>,
}

impl FakeVm {
    pub fn print(&self, text: &str) {
        self.print.send(AppOutput::Text(text.into())).unwrap();
    }

    /// It tried to reach a host that it may not.
    pub fn blocked(&self, line: &str) {
        self.print.send(AppOutput::Blocked(line.into())).unwrap();
    }

    pub fn end(&self, end: AppEnd) {
        self.ended.send_replace(Some(end));
    }

    /// Whether the program ended by itself.
    pub fn failed(&self) -> bool {
        self.ended.borrow().is_some() && *self.ended.borrow() != Some(AppEnd::Exited(0))
    }

    /// Whether it still has a machine.
    pub fn is_there(&self) -> bool {
        self.machine.lock().is_some()
    }

    fn go(&self) {
        self.machine.lock().take();
        self.clients.lock().clear();
    }
}

struct Running(Arc<FakeVm>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.go();
    }
}

#[async_trait]
impl AppVm for Running {
    async fn connect(&self) -> anyhow::Result<UnixStream> {
        let vm = &self.0;
        tokio::time::sleep(vm.behaviour.connects).await;
        let listens = !vm.behaviour.deaf && vm.started.elapsed() >= vm.behaviour.listens;
        anyhow::ensure!(listens, "connection refused");
        anyhow::ensure!(vm.is_there() && vm.ended.borrow().is_none(), "it ended");
        let (ours, theirs) = UnixStream::pair()?;
        vm.clients.lock().push(theirs);
        Ok(ours)
    }

    async fn next_output(&self) -> AppOutput {
        let vm = &self.0;
        let mut output = vm.output.lock().await;
        let mut ended = vm.ended.subscribe();
        let ends = async {
            match vm.behaviour.lasts {
                Some(lasts) => tokio::time::sleep_until(vm.started + lasts).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            Some(output) = output.recv() => output,
            end = ended.wait_for(Option::is_some) => {
                AppOutput::Ended(end.unwrap().clone().unwrap())
            }
            () = ends => {
                if !vm.is_stopping.load(Ordering::SeqCst) {
                    (vm.failures.lock()).push((vm.package.clone(), Instant::now()));
                }
                vm.end(AppEnd::Exited(1));
                AppOutput::Ended(AppEnd::Exited(1))
            }
        }
    }

    async fn stop(&self) {
        self.0.is_stopping.store(true, Ordering::SeqCst);
        if self.0.ended.borrow().is_none() {
            tokio::time::sleep(self.0.behaviour.stop).await;
            self.0.end(AppEnd::Exited(0));
        }
        self.0.go();
    }

    async fn uses(&self) -> Vec<TokenUse> {
        self.0.uses.lock().clone()
    }
}
