//! Runs an app of a project, a server program, in a microVM of its own.

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod runtime;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context as _;
use async_trait::async_trait;
use bytes::Bytes;
use http_body_util::Empty;
use hyper::{Request, StatusCode, header};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use shelter_proto::host_pattern::{covers, split_pattern};
use tokio::net::UnixStream;
use tokio::time::Instant;

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub use runtime::{AppRuntime, RunningApp};

/// The memory of an app's VM.
pub const MEMORY_MIB: u32 = 512;
/// What the VM may take on the host besides that.
const MEMORY_OVERHEAD_MIB: u32 = 256;
/// The most that an app takes of the host's memory.
pub const PLACE_MIB: u32 = MEMORY_MIB + MEMORY_OVERHEAD_MIB;
/// How long an app has from its start until it is healthy.
pub const START_LIMIT: Duration = Duration::from_secs(90);
/// How long the program has to end by itself after `SIGTERM`.
const STOP_LIMIT: Duration = Duration::from_secs(5);
const PROBE_INTERVAL: Duration = Duration::from_millis(100);
/// How long one question may take, as a program that starts can lose its first connections.
const PROBE_LIMIT: Duration = Duration::from_secs(10);
/// The largest head of an answer to one.
const MAX_HEAD_BYTES: usize = 64 << 10;
const MAX_HEADERS: usize = 100;

/// What `[app]` of `shelter.toml` says about running the program, with its defaults filled in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct App {
    /// The program, as a relative path in the package, and its arguments.
    pub command: Vec<String>,
    /// Where the program listens.
    pub port: u16,
    /// The path that answers `200` to `399` once the program is ready. Without one, an open port is
    /// enough.
    pub health: Option<String>,
    /// The names of the project's secrets that the program needs.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub secrets: BTreeSet<String>,
    /// The hosts that the program needs, each with an optional port. Without one, 80 and 443.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub hosts: BTreeSet<String>,
    /// Whether it has a disk whose data stays when it stops.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub data: bool,
    /// Whether it reaches its hosts also while it is only tried on a copy of its data.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub try_network: bool,
}

impl App {
    /// Whether the program needs something that its project has to allow.
    pub fn asks(&self) -> bool {
        !self.secrets.is_empty() || !self.hosts.is_empty()
    }
}

/// Those that a host without a port stands for.
const WEB_PORTS: [u16; 2] = [80, 443];

/// The usual ports of PostgreSQL, PgBouncer, MySQL, SQL Server, MongoDB, and Redis without and with TLS.
pub const DATABASE_PORTS: [u16; 7] = [5432, 6432, 3306, 1433, 27017, 6379, 6380];

/// The connections that an app can have to its hosts at once. Playpen has this limit.
pub const MAX_CONNECTIONS: u64 = 256;

/// Set to `1` for the app of a preview.
const PREVIEW: &str = "SHELTER_PREVIEW";
/// Set to `1` for one that only shows whether it starts, so that it sends nothing twice.
const TRIAL: &str = "SHELTER_TRY";

/// The most characters of the name of a secret.
const MAX_SECRET_NAME: usize = 64;

/// The variables that an app has anyway, or gets with a network. Also those that start with `SHELTER_` or
/// end with `_PROXY`.
const OWN_VARIABLES: [&str; 14] = [
    "PORT",
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "TERM",
    "IS_SANDBOX",
    "SSL_CERT_FILE",
    "NODE_EXTRA_CA_CERTS",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "GIT_SSL_CAINFO",
];

/// The variable with the path of the file of the secret `name`.
pub fn file_variable(name: &str) -> String {
    format!("{name}_FILE")
}

/// Whether an app can have a secret `name`: a variable can have that name, and it is none of the app's other
/// variables.
pub fn is_secret_name(name: &str) -> bool {
    let is_free = |name: &str| {
        let name = name.to_ascii_uppercase();
        !(name.starts_with("SHELTER_")
            || name.ends_with("_PROXY")
            || OWN_VARIABLES.contains(&&*name))
    };
    name.starts_with(|first: char| first.is_ascii_alphabetic() || first == '_')
        && name.len() <= MAX_SECRET_NAME
        && (name.bytes()).all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        && is_free(name)
        && is_free(&file_variable(name))
}

/// What a program gets from Shelter when it starts.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Provided {
    /// It is the app of a preview.
    pub preview: bool,
    /// Its secrets by name. Each is a file in the memory of the virtual machine.
    pub files: BTreeMap<String, String>,
    /// Its HTTP secrets. Their values stay on the host.
    pub tokens: Vec<Token>,
    /// All that it can reach. Without one, it has no network.
    pub hosts: Vec<Reachable>,
    /// The disk with its data, if it stores any. Nobody else may use it until the machine is gone.
    pub disk: Option<Disk>,
    /// It only shows whether it starts, on a copy of the data.
    pub trial: bool,
}

/// A file that is the disk of a virtual machine, with a file system.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Disk {
    pub path: PathBuf,
    pub size_mib: u32,
}

/// Why an app doesn't start, for people. Other errors are faults of this server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refused(pub String);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// How much of the disk with its data an app uses, in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DataUsage {
    pub used: u64,
    pub size: u64,
}

/// An HTTP secret. The program has the placeholder in the variable `name`. The proxy on the host puts the value
/// in its place, in the `header` of requests to its hosts, and only over TLS.
#[derive(Clone, PartialEq, Eq)]
pub struct Token {
    pub name: String,
    pub header: String,
    pub placeholder: String,
    pub value: String,
    /// The canonical patterns of the hosts that may get it.
    pub hosts: Vec<String>,
}

/// A host that an app can reach.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reachable {
    /// An exact name or address, with an optional port. Without one, it is for 80 and 443.
    pub host: String,
    /// Whether it may lead to a private address.
    pub allow_private: bool,
}

impl Reachable {
    /// The name and port to which an ordinary client can connect as if there was no proxy: any port but those of
    /// the web, where clients know what a proxy is. Not for `localhost`, which is the virtual machine itself.
    pub fn tunnel(&self) -> Option<(&str, u16)> {
        let (name, port) = split_pattern(&self.host);
        let port = port.filter(|port| !WEB_PORTS.contains(port))?;
        let is_name = name != "localhost" && name.parse::<IpAddr>().is_err();
        is_name.then_some((name, port))
    }
}

impl Token {
    /// Those of `hosts` that get the value, each with its port. It opens none itself. The ports of databases get
    /// none, as no one speaks HTTP there, and neither does 80, where it wouldn't be encrypted.
    pub fn destinations(&self, hosts: &[Reachable]) -> BTreeSet<String> {
        let destination = |reachable: &Reachable| {
            let (name, port) = split_pattern(&reachable.host);
            let port = port.unwrap_or(443);
            let is_for_it = self.hosts.iter().any(|own| covers(own, name, port));
            let bracketed = match name.contains(':') {
                true => format!("[{name}]:{port}"),
                false => format!("{name}:{port}"),
            };
            (is_for_it && port != 80 && !DATABASE_PORTS.contains(&port)).then_some(bracketed)
        };
        hosts.iter().filter_map(destination).collect()
    }
}

/// How often the value of an HTTP secret went to a host since the app started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenUse {
    pub name: String,
    /// With its port.
    pub host: String,
    pub count: u64,
}

/// Where the virtual machines of Azure ask the service that manages them. It is no private address.
const AZURE: Ipv4Addr = Ipv4Addr::new(168, 63, 129, 16);

/// The addresses that this machine has now, and that of the service that manages it. A public one that the network
/// in front of it translates is none of them, as the machine doesn't know that.
#[cfg(target_os = "linux")]
fn addresses_of_host() -> std::io::Result<Vec<IpAddr>> {
    let mut first = std::ptr::null_mut();
    // SAFETY: it sets `first` to a list that is valid until `freeifaddrs`, or fails.
    if unsafe { libc::getifaddrs(&mut first) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut addresses = vec![AZURE.into()];
    let mut next = first;
    // SAFETY: the list ends with a null pointer. An address is null, or has the type that its family says.
    while let Some(interface) = unsafe { next.as_ref() } {
        next = interface.ifa_next;
        let Some(address) = (unsafe { interface.ifa_addr.as_ref() }) else {
            continue;
        };
        let pointer = interface.ifa_addr;
        match i32::from(address.sa_family) {
            libc::AF_INET => {
                let address = unsafe { *pointer.cast::<libc::sockaddr_in>() };
                let bits = u32::from_be(address.sin_addr.s_addr);
                addresses.push(Ipv4Addr::from(bits).into());
            }
            libc::AF_INET6 => {
                let address = unsafe { *pointer.cast::<libc::sockaddr_in6>() };
                addresses.push(IpAddr::from(address.sin6_addr.s6_addr));
            }
            _ => {}
        }
    }
    // SAFETY: nothing of the list is used after this.
    unsafe { libc::freeifaddrs(first) };
    Ok(addresses)
}

/// Whether `address` leads to this machine, or to the service that manages it, although it may look public.
pub fn is_of_host(address: IpAddr) -> bool {
    let address = address.to_canonical();
    // Only its own ones can be bound.
    address == AZURE || UdpSocket::bind((address, 0)).is_ok()
}

impl fmt::Debug for Provided {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Provided")
            .field("preview", &self.preview)
            .field("files", &self.files.keys())
            .field("tokens", &self.tokens)
            .field("hosts", &self.hosts)
            .field("disk", &self.disk)
            .field("trial", &self.trial)
            .finish()
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Token")
            .field("name", &self.name)
            .field("header", &self.header)
            .field("hosts", &self.hosts)
            .finish_non_exhaustive()
    }
}

/// An app whose program was started. Dropping it kills the VM.
#[async_trait]
pub trait AppVm: Send + Sync {
    /// Opens a connection to the port of the app. Fails while the program doesn't listen there.
    async fn connect(&self) -> anyhow::Result<UnixStream>;

    /// Waits for what the program prints next. The program itself waits while nobody asks, so one reader
    /// has to ask until the end. Dropping the future loses nothing.
    async fn next_output(&self) -> AppOutput;

    /// Asks the program to end, and kills the VM when it did or after 5 seconds. Returns when nothing of
    /// the app is left on the host. Whoever reads the output goes on reading meanwhile.
    ///
    /// Then its data still has to get to the disk, which can be slow. That has no limit while the VM answers. One that
    /// says nothing for a minute is killed. After a try, nobody needs the data.
    ///
    /// `false` if the VM was gone or dead: the disk is as after a power cut, without what the program wrote and didn't
    /// sync.
    async fn stop(&self) -> bool;

    /// Lets [`Self::stop`] end the VM without waiting for the data any longer. What isn't on the disk yet is lost, and
    /// that gives `false`.
    fn give_up(&self);

    /// What it used of its HTTP secrets since it started, also after [`Self::stop`].
    async fn uses(&self) -> Vec<TokenUse>;

    /// Copies the disk with its data to the new file `to`, as a power cut would leave it now. The copy is on the
    /// host's disk then. The program stands still meanwhile. There is no file if this fails or is dropped.
    async fn copy_data(&self, to: &Path) -> anyhow::Result<()>;

    async fn data_usage(&self) -> anyhow::Result<DataUsage>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AppOutput {
    /// Standard output or errors, in no fixed pieces and with any bytes.
    Text(Vec<u8>),
    /// It tried to reach a host that it may not, as this line says to people. The program picked the name.
    Blocked(String),
    /// All output came before. Every later question gets the same answer.
    Ended(AppEnd),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AppEnd {
    /// With this code. It is 126 for a program that can't be run, whose output then says why.
    Exited(i32),
    /// By this signal. It is 9 if the VM ran out of memory.
    Killed(i32),
    /// The connection to the VM is gone, for this reason, which can have a part of the log of the VMM. What is
    /// left of the VM goes with [`AppVm::stop`].
    Lost(String),
}

/// Why an app didn't get healthy in time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unhealthy {
    NoAnswer { port: u16 },
    Status { path: String, status: u16 },
}

impl fmt::Display for Unhealthy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoAnswer { port } => write!(
                f,
                "Nothing answered on port {port} within {} seconds.",
                START_LIMIT.as_secs()
            ),
            Self::Status { path, status } => write!(f, "`{path}` answered `{status}`."),
        }
    }
}

/// Waits until the app is healthy, at most until `deadline`. It doesn't notice the end of the program,
/// which [`AppVm::next_output`] tells.
pub async fn healthy(vm: &dyn AppVm, app: &App, deadline: Instant) -> Result<(), Unhealthy> {
    let mut last = None;
    let asked = async {
        loop {
            match tokio::time::timeout(PROBE_LIMIT, probe(vm, app)).await {
                Ok(Ok(status)) if status.is_success() || status.is_redirection() => return,
                Ok(Ok(status)) => last = Some(status.as_u16()),
                Ok(Err(_)) | Err(_) => {}
            }
            tokio::time::sleep(PROBE_INTERVAL).await;
        }
    };
    if tokio::time::timeout_at(deadline, asked).await.is_ok() {
        return Ok(());
    }
    Err(match (last, &app.health) {
        (Some(status), Some(path)) => Unhealthy::Status {
            path: path.clone(),
            status,
        },
        _ => Unhealthy::NoAnswer { port: app.port },
    })
}

/// What the app answers for its `health`, or `200` for an open port without one.
async fn probe(vm: &dyn AppVm, app: &App) -> anyhow::Result<StatusCode> {
    let stream = vm.connect().await?;
    let Some(path) = &app.health else {
        return Ok(StatusCode::OK);
    };
    let request = Request::get(path)
        .header(header::HOST, "localhost")
        .header(header::CONNECTION, "close")
        .body(Empty::<Bytes>::new())?;
    let (mut sender, connection) = hyper::client::conn::http1::Builder::new()
        .max_buf_size(MAX_HEAD_BYTES)
        .max_headers(MAX_HEADERS)
        .handshake(TokioIo::new(stream))
        .await?;
    let answer = sender.send_request(request);
    tokio::pin!(answer);
    let early = tokio::select! {
        answer = &mut answer => Some(answer),
        _ = connection => None,
    };
    // The connection is over once it handed on a whole answer.
    let answer = match early {
        Some(answer) => answer,
        None => answer.await,
    };
    Ok(answer.context("no valid answer")?.status())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::*;

    /// Gives each connection the next of these answers, and the last one from then on. `None` refuses it.
    struct Fake {
        answers: Vec<Option<Vec<u8>>>,
        asked: AtomicUsize,
    }

    #[async_trait]
    impl AppVm for Fake {
        async fn connect(&self) -> anyhow::Result<UnixStream> {
            let index = self.asked.fetch_add(1, Ordering::Relaxed);
            let answer = self.answers[index.min(self.answers.len() - 1)].clone();
            let answer = answer.context("connection refused")?;
            let (ours, mut theirs) = UnixStream::pair()?;
            tokio::spawn(async move {
                let mut request = [0; 1024];
                let read = theirs.read(&mut request).await.unwrap();
                if !answer.is_empty() {
                    assert!(request[..read].starts_with(b"GET /up?now HTTP/1.1\r\n"));
                }
                let _ = theirs.write_all(&answer).await;
                if answer.is_empty() {
                    std::future::pending::<()>().await;
                }
            });
            Ok(ours)
        }
        async fn next_output(&self) -> AppOutput {
            std::future::pending().await
        }
        async fn stop(&self) -> bool {
            true
        }
        fn give_up(&self) {}
        async fn uses(&self) -> Vec<TokenUse> {
            Vec::new()
        }
        async fn copy_data(&self, _: &Path) -> anyhow::Result<()> {
            unreachable!()
        }
        async fn data_usage(&self) -> anyhow::Result<DataUsage> {
            unreachable!()
        }
    }

    async fn ask(
        health: Option<&str>,
        answers: &[Option<&[u8]>],
    ) -> (Result<(), Unhealthy>, usize) {
        let app = App {
            command: vec!["bin/app".into()],
            port: 8080,
            health: health.map(Into::into),
            secrets: BTreeSet::new(),
            hosts: BTreeSet::new(),
            data: false,
            try_network: false,
        };
        let vm = Fake {
            answers: answers.iter().map(|a| a.map(Into::into)).collect(),
            asked: AtomicUsize::new(0),
        };
        let result = healthy(&vm, &app, Instant::now() + START_LIMIT).await;
        (result, vm.asked.into_inner())
    }

    #[test]
    fn secrets_have_names_that_no_other_variable_has() {
        let long = "A".repeat(MAX_SECRET_NAME);
        for name in ["STRIPE_KEY", "_", "a1", "PORT_", "MY_PATH", "PROXY", &long] {
            assert!(is_secret_name(name), "{name}");
        }
        for name in [
            "",
            "1A",
            "A-B",
            "A.B",
            "A/../B",
            "A B",
            "É",
            "PORT",
            "Path",
            "HOME",
            "HTTPS_PROXY",
            "no_proxy",
            "SHELTER_PREVIEW",
            "SHELTER_X",
            // Its file would be in `SSL_CERT_FILE`.
            "SSL_CERT",
            "SSL_CERT_FILE",
            &format!("{long}A"),
        ] {
            assert!(!is_secret_name(name), "{name}");
        }
    }

    #[test]
    fn what_an_app_gets_is_not_printed() {
        let provided = Provided {
            preview: true,
            files: [("KEY".to_owned(), "hunter2".to_owned())].into(),
            tokens: vec![token(&["api.example.com"])],
            hosts: Vec::new(),
            disk: None,
            trial: false,
        };
        let text = format!("{provided:?}");
        assert!(text.contains("KEY") && text.contains("STRIPE"), "{text}");
        for hidden in ["hunter2", "shlsec_", "real-value"] {
            assert!(!text.contains(hidden), "{text}");
        }
    }

    fn token(hosts: &[&str]) -> Token {
        Token {
            name: "STRIPE".into(),
            header: "authorization".into(),
            placeholder: "shlsec_x".into(),
            value: "real-value".into(),
            hosts: hosts.iter().map(ToString::to_string).collect(),
        }
    }

    #[test]
    fn an_http_secret_goes_only_to_its_own_hosts_that_the_app_reaches() {
        let reached = [
            "api.example.com",
            "api.example.com:8443",
            "api.example.com:80",
            "db.example.com:5432",
            "other.example.org",
            "[2606:4700::1111]",
        ];
        let reached = reached.map(|host| Reachable {
            host: host.into(),
            allow_private: false,
        });
        let goes = |own: &[&str]| Vec::from_iter(token(own).destinations(&reached));
        assert_eq!(goes(&["api.example.com"]), ["api.example.com:443"]);
        assert_eq!(goes(&["api.example.com:443"]), ["api.example.com:443"]);
        assert_eq!(goes(&["api.example.com:8443"]), ["api.example.com:8443"]);
        assert_eq!(goes(&["*.example.com"]), ["api.example.com:443"]);
        assert_eq!(goes(&["[2606:4700::1111]"]), ["[2606:4700::1111]:443"]);
        // Never unencrypted, never to a database, and it opens no host.
        for own in [
            "api.example.com:80",
            "db.example.com:5432",
            "db.example.com",
            "new.example.com",
        ] {
            assert_eq!(goes(&[own]), [""; 0], "{own}");
        }
        assert!(token(&["api.example.com"]).destinations(&[]).is_empty());
    }

    #[test]
    fn names_with_another_port_than_the_webs_get_a_tunnel() {
        let tunnel = |host: &str| {
            let host = host.to_owned();
            let allow_private = false;
            let reachable = Reachable {
                host,
                allow_private,
            };
            reachable
                .tunnel()
                .map(|(name, port)| format!("{name} {port}"))
        };
        for (host, expected) in [
            ("db.example.com:5432", "db.example.com 5432"),
            ("mail.example.com:587", "mail.example.com 587"),
            ("db.localhost:5432", "db.localhost 5432"),
        ] {
            assert_eq!(tunnel(host).as_deref(), Some(expected));
        }
        for host in [
            "api.example.com",
            "api.example.com:443",
            "api.example.com:80",
            "localhost:5432",
            "10.0.0.5:5432",
            "[::1]:5432",
        ] {
            assert_eq!(tunnel(host), None, "{host}");
        }
    }

    #[test]
    fn some_public_addresses_are_of_this_machine() {
        for own in [
            "127.0.0.1",
            "::ffff:127.0.0.1",
            "168.63.129.16",
            "::ffff:168.63.129.16",
        ] {
            assert!(is_of_host(own.parse().unwrap()), "{own}");
        }
        for other in ["1.1.1.1", "168.63.129.17", "2606:4700::1111"] {
            assert!(!is_of_host(other.parse().unwrap()), "{other}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_app_is_healthy_once_it_answers_below_400() {
        let path = Some("/up?now");
        let answer = |status: &str| format!("HTTP/1.1 {status}\r\n\r\n").into_bytes();
        let [ok, moved, bad, broken] = ["200 OK", "399 X", "400 Bad Request", "500 Oh"].map(answer);
        assert_eq!(ask(None, &[None, None, Some(b"")]).await, (Ok(()), 3));
        assert_eq!(
            ask(path, &[None, Some(&broken), Some(&bad), Some(&ok)]).await,
            (Ok(()), 4)
        );
        assert_eq!(ask(path, &[Some(&moved)]).await, (Ok(()), 1));

        let started = Instant::now();
        let text =
            async |answers: &[Option<&[u8]>]| ask(path, answers).await.0.unwrap_err().to_string();
        assert_eq!(
            text(&[Some(&bad), Some(&broken), None]).await,
            "`/up?now` answered `500`."
        );
        assert_eq!(started.elapsed().as_secs(), START_LIMIT.as_secs());
        let nothing = "Nothing answered on port 8080 within 90 seconds.";
        // It takes the connection and says nothing, or no HTTP, or a head without an end.
        assert_eq!(text(&[Some(b"")]).await, nothing);
        assert_eq!(text(&[Some(b"hello\r\n\r\n")]).await, nothing);
        let mut endless = b"HTTP/1.1 200 OK\r\nX: ".to_vec();
        endless.resize(1 << 20, b'x');
        assert_eq!(text(&[Some(&endless)]).await, nothing);
    }
}
