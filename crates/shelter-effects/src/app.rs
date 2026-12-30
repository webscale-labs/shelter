//! Runs an app of a project, a server program, in a microVM of its own.

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod runtime;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::Duration;

use anyhow::Context as _;
use async_trait::async_trait;
use bytes::Bytes;
use http_body_util::Empty;
use hyper::{Request, StatusCode, header};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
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
}

impl App {
    /// Whether the program needs something that its project has to allow.
    pub fn asks(&self) -> bool {
        !self.secrets.is_empty() || !self.hosts.is_empty()
    }
}

/// Set to `1` for the app of a preview.
const PREVIEW: &str = "SHELTER_PREVIEW";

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
fn file_variable(name: &str) -> String {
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
}

impl fmt::Debug for Provided {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Provided")
            .field("preview", &self.preview)
            .field("files", &self.files.keys())
            .finish()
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
    async fn stop(&self);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AppOutput {
    /// Standard output or errors, in no fixed pieces and with any bytes.
    Text(Vec<u8>),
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
        async fn stop(&self) {}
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
        };
        let text = format!("{provided:?}");
        assert!(text.contains("KEY") && !text.contains("hunter2"), "{text}");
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
