//! Parsers that a hostile file can crash or stall, each in a process of its own.
//!
//! Tree-sitter's grammars are C: some files fail their assertions, take gigabytes, or keep them busy
//! for minutes, and nothing in the same process can stop that. The Markdown parser is safe, but takes
//! quadratic time on some texts, and can't be interrupted. So the server runs both in a child, which
//! it kills when its time is over.
//!
//! The child is this program again ([`run_if_worker`]), without its environment. It answers one
//! [`Request`] after another over a socket, so the files of one page or commit share a child, which
//! goes away with its [`Worker`]. The limits:
//!
//! - each request has a time, and the child is killed after it;
//! - a child has [`MAX_MEMORY`] of data, and dies when it needs more;
//! - at most [`MAX_WORKERS`] children run, [`MAX_SHARE`] of them for one project, for one user, or for
//!   all visitors together, and a caller waits [`MAX_WAIT`] for one.

use std::borrow::Cow;
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsFd as _, OwnedFd};
use std::os::unix::net::UnixStream as StdStream;
use std::process::Stdio;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;
use treat::axum::http::StatusCode;

use crate::server::error::ApiError;
use crate::server::nix_ecosystem::{self, FollowsCleanup};
use crate::server::nix_options::{self, NixModuleOption};
use crate::server::permits::Keyed;
use crate::server::proposals::wrong_hash;
use crate::server::repo::page_text::Document;
use crate::server::storage::ProjectId;
use crate::server::symbols::{self, Language, Symbol};
use crate::server::typeid::UserId;

/// Most children at once. Each keeps one core busy at most.
const MAX_WORKERS: usize = 4;
/// Most of them for one [`Share`].
const MAX_SHARE: usize = 2;

/// Longest wait for a child to be allowed.
const MAX_WAIT: Duration = Duration::from_secs(5);

/// Most memory of a child, in bytes: its heap and other private data, without the program itself.
const MAX_MEMORY: u64 = 256 << 20;

/// Longest time that a child takes to start, and to be gone after it has closed its socket.
const START_TIME: Duration = Duration::from_secs(5);

/// Longest times for the symbols of a file, the options or a string of a `.nix` file, the text of a page, and the clean-up
/// of a `flake.nix`.
const OUTLINE_TIME: Duration = Duration::from_secs(2);
const OPTIONS_TIME: Duration = Duration::from_secs(1);
const FOLLOWS_TIME: Duration = Duration::from_secs(5);

/// A child whose server is gone ends itself this many seconds after a request came, which is later
/// than the server would have stopped it.
const ORPHAN_SECONDS: u32 = 10;

/// Longest answer, in bytes. The text of a page takes the most.
const MAX_ANSWER: usize = 32 << 20;

/// The argument that makes this program a child.
const ARGUMENT: &str = "parse-worker";

#[derive(Serialize, Deserialize)]
enum Request<'a> {
    Outline {
        language: Language,
        text: Cow<'a, str>,
        max: usize,
    },
    NixOptions {
        file: Cow<'a, str>,
        source: Cow<'a, str>,
        limit: usize,
    },
    Page {
        source: Cow<'a, str>,
        max: usize,
    },
    CleanFollows {
        nix: Cow<'a, str>,
        lock: Cow<'a, str>,
    },
    NixHash {
        text: Cow<'a, str>,
        at: usize,
        url: Cow<'a, str>,
    },
}

/// Why there is no answer.
#[derive(Debug, thiserror::Error)]
pub enum Failure {
    /// Other files hold all children.
    #[error("the server is busy with parsing other files; try again in a moment")]
    Busy,
    #[error("the file takes too long to parse")]
    Time,
    /// The parser crashed, or ran out of memory. The same text always does that.
    #[error("the parser can't read the file")]
    Crashed,
    /// The child couldn't run, which says nothing about the file.
    #[error("the process that parses files failed: {0}")]
    System(#[from] io::Error),
}

impl From<Failure> for ApiError {
    fn from(failure: Failure) -> Self {
        let message = failure.to_string();
        match failure {
            Failure::Busy => Self::new(StatusCode::SERVICE_UNAVAILABLE, "parsers_busy", message),
            Failure::Time => Self::new(StatusCode::SERVICE_UNAVAILABLE, "timeout", message),
            Failure::Crashed => Self::bad_request("unparsable_file", message),
            Failure::System(_) => Self::internal(message),
        }
    }
}

/// Parses the files of one project for one caller, one after another. Its child starts with the first request, and
/// again after a file that ended it.
pub struct Worker {
    project: ProjectId,
    caller: Option<UserId>,
    running: Option<Running>,
}

impl Worker {
    /// `caller` is `None` for a visitor without an account.
    pub fn new(project: ProjectId, caller: Option<&UserId>) -> Self {
        Self {
            project,
            caller: caller.cloned(),
            running: None,
        }
    }

    /// [`symbols::outline`].
    pub async fn outline(
        &mut self,
        language: Language,
        text: &str,
        max: usize,
    ) -> Result<(Vec<Symbol>, bool), Failure> {
        let text = text.into();
        let request = Request::Outline {
            language,
            text,
            max,
        };
        self.ask(&request, OUTLINE_TIME).await
    }

    /// [`nix_options::extract_options_from_nix`], within `time` and [`OPTIONS_TIME`].
    pub async fn nix_options(
        &mut self,
        file: &str,
        source: &str,
        limit: usize,
        time: Duration,
    ) -> Result<(Vec<NixModuleOption>, bool), Failure> {
        let request = Request::NixOptions {
            file: file.into(),
            source: source.into(),
            limit,
        };
        self.ask(&request, time.min(OPTIONS_TIME)).await
    }

    /// [`Document::parse`], within `time`.
    pub async fn page(
        &mut self,
        source: &str,
        max: usize,
        time: Duration,
    ) -> Result<Option<Document>, Failure> {
        let source = source.into();
        self.ask(&Request::Page { source, max }, time).await
    }

    /// [`nix_ecosystem::clean_follows`]. The inner error says why it can't be done.
    pub(crate) async fn clean_follows(
        &mut self,
        nix: &str,
        lock: &str,
    ) -> Result<Result<Option<FollowsCleanup>, String>, Failure> {
        let request = Request::CleanFollows {
            nix: nix.into(),
            lock: lock.into(),
        };
        self.ask(&request, FOLLOWS_TIME).await
    }

    /// [`wrong_hash::nix_hash`].
    pub(crate) async fn nix_hash(
        &mut self,
        text: &str,
        at: usize,
        url: &str,
    ) -> Result<Result<String, String>, Failure> {
        let (text, url) = (text.into(), url.into());
        let request = Request::NixHash { text, at, url };
        self.ask(&request, OPTIONS_TIME).await
    }

    async fn ask<T: DeserializeOwned>(
        &mut self,
        request: &Request<'_>,
        time: Duration,
    ) -> Result<T, Failure> {
        let request = serde_json::to_vec(request).map_err(io::Error::from)?;
        let mut running = match self.running.take() {
            Some(running) => running,
            None => Running::start(self.project, self.caller.clone()).await?,
        };
        let answered = timeout(time, async {
            send(&mut running.socket, &request).await?;
            receive(&mut running.socket).await
        });
        match answered.await {
            Ok(Ok(answer)) => {
                self.running = Some(running);
                Ok(serde_json::from_slice(&answer).map_err(io::Error::from)?)
            }
            Ok(Err(err)) => Err(running.failure(err).await),
            Err(_) => {
                tracing::warn!("stopped a parser that took longer than {time:?}");
                running.child.kill().await?;
                Err(Failure::Time)
            }
        }
    }
}

struct Running {
    socket: UnixStream,
    child: Child,
    _turn: Turn,
}

impl Running {
    async fn start(project: ProjectId, caller: Option<UserId>) -> Result<Self, Failure> {
        let turn = TURNS.wait(project, caller).await?;
        let (ours, theirs) = StdStream::pair()?;
        ours.set_nonblocking(true)?;
        let mut socket = UnixStream::from_std(ours)?;
        // On Linux this is the running program also after an upgrade has replaced its file.
        let mut command = if cfg!(target_os = "linux") {
            Command::new("/proc/self/exe")
        } else {
            Command::new(std::env::current_exe()?)
        };
        command.env_clear();
        if cfg!(test) {
            // The program is the one of the tests, whose `main` isn't Shelter's.
            let test = "server::parse_worker::tests::worker";
            command
                .args([test, "--exact", "--nocapture"])
                .env(ARGUMENT, "1");
        } else {
            command.arg0("shelter-server").arg(ARGUMENT);
        }
        let child = command
            .stdin(Stdio::from(OwnedFd::from(theirs)))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        // This end of the child's socket would keep it from closing.
        drop(command);
        timeout(START_TIME, receive(&mut socket))
            .await
            .map_err(io::Error::from)??;
        Ok(Self {
            socket,
            child,
            _turn: turn,
        })
    }

    /// Why the child gave no answer but `err`.
    async fn failure(mut self, err: io::Error) -> Failure {
        if err.kind() == io::ErrorKind::InvalidData {
            // Nothing is known to need so long an answer but a file made for it.
            return match self.child.kill().await {
                Ok(()) => Failure::Crashed,
                Err(err) => err.into(),
            };
        }
        let status = match timeout(START_TIME, self.child.wait()).await {
            Ok(Ok(status)) => status,
            Ok(Err(err)) => return err.into(),
            Err(_) => return err.into(),
        };
        use std::os::unix::process::ExitStatusExt as _;
        if matches!(status.signal(), Some(libc::SIGKILL | libc::SIGTERM)) {
            // Someone else stopped it, such as the kernel when the machine has no memory left.
            return io::Error::other(format!("it was stopped: {status}")).into();
        }
        tracing::warn!("a parser crashed: {status}");
        Failure::Crashed
    }
}

/// Keeps the number of children within the limits.
struct Turn {
    _caller: OwnedSemaphorePermit,
    _project: OwnedSemaphorePermit,
    _process: OwnedSemaphorePermit,
}

/// Who has a part of the children.
#[derive(PartialEq, Eq, Hash)]
enum Share {
    Project(ProjectId),
    /// All visitors without an account (`None`) are one caller.
    Caller(Option<UserId>),
}

/// The turns of all children.
struct Turns {
    process: Arc<Semaphore>,
    shares: Keyed<Share>,
}

static TURNS: LazyLock<Turns> = LazyLock::new(Turns::new);

impl Turns {
    fn new() -> Self {
        Self {
            process: Arc::new(Semaphore::new(MAX_WORKERS)),
            shares: Keyed::new(MAX_SHARE),
        }
    }

    async fn wait(&self, project: ProjectId, caller: Option<UserId>) -> Result<Turn, Failure> {
        let caller = self.shares.of(Share::Caller(caller));
        let project = self.shares.of(Share::Project(project));
        // In this order, a caller who waits for their own files holds nothing that others need.
        let turn = async {
            Ok::<_, tokio::sync::AcquireError>(Turn {
                _caller: caller.acquire_owned().await?,
                _project: project.acquire_owned().await?,
                _process: self.process.clone().acquire_owned().await?,
            })
        };
        match timeout(MAX_WAIT, turn).await {
            Ok(turn) => Ok(turn.map_err(io::Error::other)?),
            Err(_) => Err(Failure::Busy),
        }
    }
}

/// A message is its length and its bytes.
async fn send(socket: &mut UnixStream, message: &[u8]) -> io::Result<()> {
    let len = u32::try_from(message.len()).map_err(io::Error::other)?;
    socket.write_all(&len.to_le_bytes()).await?;
    socket.write_all(message).await
}

async fn receive(socket: &mut UnixStream) -> io::Result<Vec<u8>> {
    let mut len = [0; 4];
    socket.read_exact(&mut len).await?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_ANSWER {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut message = vec![0; len];
    socket.read_exact(&mut message).await?;
    Ok(message)
}

/// Whether this process is a child, which then has done its work.
pub fn run_if_worker() -> io::Result<bool> {
    let worker = std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == ARGUMENT);
    if worker {
        serve()?;
    }
    Ok(worker)
}

/// Answers the requests of the server until it closes the socket.
fn serve() -> io::Result<()> {
    limit_process()?;
    let mut socket = StdStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    let mut send = |message: &[u8]| {
        let len = u32::try_from(message.len()).map_err(io::Error::other)?;
        socket.write_all(&len.to_le_bytes())?;
        socket.write_all(message)
    };
    // It is ready.
    send(&[])?;
    let mut requests = StdStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    loop {
        let mut len = [0; 4];
        match requests.read_exact(&mut len) {
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            read => read?,
        }
        // SAFETY: `alarm` has no preconditions. Its signal ends the process.
        unsafe { libc::alarm(ORPHAN_SECONDS) };
        let mut request = vec![0; u32::from_le_bytes(len) as usize];
        requests.read_exact(&mut request)?;
        send(&answer(&request)?)?;
        // SAFETY: as above.
        unsafe { libc::alarm(0) };
    }
}

fn answer(request: &[u8]) -> serde_json::Result<Vec<u8>> {
    match serde_json::from_slice(request)? {
        Request::Outline {
            language,
            text,
            max,
        } => serde_json::to_vec(&symbols::outline(language, &text, max)),
        Request::NixOptions {
            file,
            source,
            limit,
        } => serde_json::to_vec(&nix_options::extract_options_from_nix(
            &file, &source, limit,
        )),
        Request::Page { source, max } => serde_json::to_vec(&Document::parse(&source, max)),
        Request::CleanFollows { nix, lock } => {
            let cleaned = nix_ecosystem::clean_follows(&nix, &lock);
            serde_json::to_vec(&cleaned.map_err(|err| format!("{err:#}")))
        }
        Request::NixHash { text, at, url } => {
            serde_json::to_vec(&wrong_hash::nix_hash(&text, at, &url))
        }
    }
}

/// Limits the memory of this process, and keeps a crash from writing it to the disk.
fn limit_process() -> io::Result<()> {
    let limit = |resource, bytes| {
        let limit = libc::rlimit {
            rlim_cur: bytes,
            rlim_max: bytes,
        };
        // SAFETY: `limit` is a valid `rlimit` for the time of the call.
        match unsafe { libc::setrlimit(resource, &limit) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    };
    limit(libc::RLIMIT_DATA, MAX_MEMORY)?;
    limit(libc::RLIMIT_CORE, 0)?;
    // A system that pipes its core dumps to a program ignores that limit, but not this.
    // SAFETY: `PR_SET_DUMPABLE` takes one integer.
    #[cfg(target_os = "linux")]
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use futures::FutureExt as _;

    use super::*;

    /// The child of the other tests, which start this one alone. In a run of all tests it does
    /// nothing.
    #[test]
    fn worker() {
        if std::env::var_os(ARGUMENT).is_some() {
            serve().unwrap();
        }
    }

    fn project(id: u8) -> ProjectId {
        ProjectId::new([id; 16])
    }

    /// Files that abort the process, fill its memory, or take minutes, when it parses them itself.
    #[tokio::test]
    async fn hostile_files_end_the_child_only() {
        let heredoc = format!("x = <<{0}\n{0}\n", "A".repeat(300));
        let mut indents: String = (0..520)
            .map(|n| format!("{}if x:\n", " ".repeat(n)))
            .collect();
        indents.push_str(&format!("{}\"y\"\n", " ".repeat(520)));
        let mut worker = Worker::new(project(201), Some(&UserId::new()));
        for (language, text) in [(Language::Ruby, heredoc), (Language::Python, indents)] {
            let failed = worker.outline(language, &text, 10).await;
            assert!(
                matches!(failed, Err(Failure::Crashed)),
                "{language:?}: {failed:?}"
            );
        }
        for text in ["a%w(%".repeat(1800), "a%w(%".repeat(100_000)] {
            let start = Instant::now();
            let failed = worker.outline(Language::Rust, &text, 10).await;
            assert!(
                matches!(failed, Err(Failure::Crashed | Failure::Time)),
                "{failed:?}"
            );
            assert!(start.elapsed() < OUTLINE_TIME + START_TIME);
        }
        // The next file has a new child.
        let (found, more) = worker
            .outline(Language::Rust, "fn a() {}", 10)
            .await
            .unwrap();
        assert_eq!((found[0].name.as_str(), more), ("a", false));
    }

    #[tokio::test]
    async fn the_files_of_a_worker_share_a_child() {
        let mut worker = Worker::new(project(202), Some(&UserId::new()));
        let mut children = Vec::new();
        for _ in 0..3 {
            worker
                .outline(Language::Rust, "fn a() {}", 10)
                .await
                .unwrap();
            children.push(worker.running.as_ref().unwrap().child.id().unwrap());
        }
        assert!(children.iter().all(|id| *id == children[0]));
    }

    /// Ordinary files of the largest size fit into the time and memory of a child.
    #[tokio::test]
    async fn large_ordinary_files_are_parsed() {
        let rust = "/// Adds.\npub fn add(a: &Foo, b: Option<u32>) -> u32 {\n    let c = a.x.max(1) + b.unwrap_or(2);\n    c * 3\n}\n";
        let ruby = "class A < B\n  def add(a, b: 1)\n    c = a.map { |x| x + 1 }\n    \"#{c} #{b}\"\n  end\nend\n";
        let cpp = "namespace n {\ntemplate <class T> int add(const T& a, int b) {\n  return a.x + b * f<T>(1);\n}\n}\n";
        let mut worker = Worker::new(project(203), Some(&UserId::new()));
        for (language, text) in [
            (Language::Rust, rust),
            (Language::Ruby, ruby),
            (Language::Cpp, cpp),
        ] {
            let text = text.repeat((512 << 10) / text.len());
            let (found, more) = worker.outline(language, &text, 1000).await.unwrap();
            assert_eq!((found.len(), more), (1000, true), "{language:?}");
        }
    }

    /// Neither a project, nor a user, nor all visitors together can hold every child.
    #[tokio::test]
    async fn each_project_and_caller_leaves_children_to_the_others() {
        // Apart from the children of other tests.
        let turns = Turns::new();
        let user = || Some(UserId::new());
        let (ann, bob) = (user(), user());
        let held = [
            turns.wait(project(1), user()).await.unwrap(),
            turns.wait(project(1), user()).await.unwrap(),
        ];
        assert!(turns.wait(project(1), user()).now_or_never().is_none());
        assert!(turns.wait(project(2), user()).await.is_ok());
        drop(held);
        for (caller, other) in [(ann, bob.clone()), (None, bob)] {
            let _held = [
                turns.wait(project(1), caller.clone()).await.unwrap(),
                turns.wait(project(2), caller.clone()).await.unwrap(),
            ];
            assert!(turns.wait(project(3), caller).now_or_never().is_none());
            assert!(turns.wait(project(3), other).await.is_ok());
        }
    }
}
