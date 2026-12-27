//! The harness the end-to-end tests share: `shl` and `git` runners with an
//! isolated configuration, and a minimal HTTP/1.1 mock server.

#![allow(dead_code)]

pub mod shelter;

use std::io::Read as _;
use std::io::Write as _;
use std::net::TcpListener;
use std::net::TcpStream;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Output;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;
use std::time::Duration;

use bytes::Bytes;
use prost::Message as _;
use shelter_proto::git;
use shelter_proto::pb;

/// The API token the mocks accept; every request must carry it, like on a
/// real server.
pub const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

const JJ_CONFIG: &str = "[ui]\npaginate = \"never\"\n";

/// Runs `shl` with an isolated configuration in `dir`.
#[derive(Clone)]
pub struct Shl {
    dir: PathBuf,
    pub config: PathBuf,
    pub credentials: PathBuf,
    /// `$SHELTER_TOKEN`.
    token: Option<String>,
    /// Answers prompts from its input, as in a terminal.
    interactive: bool,
    env: Vec<(String, std::ffi::OsString)>,
}

impl Shl {
    pub fn new(dir: &Path, token: Option<&str>) -> Self {
        let config = dir.join("jj-config.toml");
        std::fs::write(&config, JJ_CONFIG).unwrap();
        Self {
            dir: dir.to_owned(),
            config,
            credentials: dir.join("credentials.toml"),
            token: token.map(str::to_owned),
            interactive: false,
            env: Vec::new(),
        }
    }

    /// This runner with the environment variable `name` set to `value`.
    pub fn with_env(&self, name: &str, value: impl Into<std::ffi::OsString>) -> Self {
        let mut shl = self.clone();
        shl.env.push((name.to_owned(), value.into()));
        shl
    }

    /// This runner with prompts, which its input answers.
    pub fn interactive(&self) -> Self {
        Self {
            interactive: true,
            ..self.clone()
        }
    }

    /// A runner sharing this one's credentials whose jj configuration, in
    /// file `name`, adds `toml`.
    pub fn with_config(&self, name: &str, toml: &str) -> Self {
        let config = self.dir.join(name);
        std::fs::write(&config, format!("{JJ_CONFIG}{toml}")).unwrap();
        Self {
            config,
            ..self.clone()
        }
    }

    /// `shl` with `args`, not started, with its output piped.
    pub fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_shl"));
        command
            .current_dir(cwd)
            .env("JJ_CONFIG", &self.config)
            // Where jj keeps the config of each repository.
            .env("XDG_CONFIG_HOME", self.dir.join("config"))
            .env("JJ_USER", "Alice")
            .env("JJ_EMAIL", "alice@example.com")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("SHELTER_CREDENTIALS", &self.credentials)
            .env("SHELTER_SERVERS", self.dir.join("servers.toml"))
            .env_remove("SHELTER_TOKEN")
            .env("JJ_INTERACTIVE", if self.interactive { "1" } else { "0" })
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(token) = &self.token {
            command.env("SHELTER_TOKEN", token);
        }
        command.envs(self.env.iter().cloned());
        command
    }

    pub fn run_with_stdin(&self, cwd: &Path, args: &[&str], stdin: &str) -> Output {
        let mut child = self
            .command(cwd, args)
            .spawn()
            .expect("failed to execute shl");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    pub fn run(&self, cwd: &Path, args: &[&str]) -> Output {
        self.run_with_stdin(cwd, args, "")
    }

    /// Returns stdout and stderr; panics on failure.
    pub fn ok_with_stdin(&self, cwd: &Path, args: &[&str], stdin: &str) -> (String, String) {
        let out = self.run_with_stdin(cwd, args, stdin);
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(
            out.status.success(),
            "shl {args:?} failed:\nstdout: {stdout}\nstderr: {stderr}"
        );
        (stdout, stderr)
    }

    pub fn ok(&self, cwd: &Path, args: &[&str]) -> (String, String) {
        self.ok_with_stdin(cwd, args, "")
    }

    /// Returns stderr; panics on success.
    pub fn fails(&self, cwd: &Path, args: &[&str]) -> String {
        let out = self.run(cwd, args);
        assert!(
            !out.status.success(),
            "shl {args:?} succeeded:\nstdout: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        String::from_utf8_lossy(&out.stderr).into_owned()
    }
}

pub fn git(cwd: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .current_dir(cwd)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(args)
        .output()
        .expect("failed to execute git")
}

/// Returns stdout; panics on failure.
pub fn git_ok(cwd: &Path, args: &[&str]) -> String {
    let out = git(cwd, args);
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

pub fn git_format() -> pb::ObjectFormat {
    pb::ObjectFormat {
        name: git::FORMAT_NAME.into(),
        object_id_length: 20,
        change_id_length: 16,
        root_commit_id: Bytes::from(vec![0; 20]),
        root_change_id: Bytes::from(vec![0; 16]),
        empty_tree_id: Bytes::from(
            hex::decode("4b825dc642cb6eb9a060e54bf8d69288fbee4904").unwrap(),
        ),
    }
}

pub fn server_info(capabilities: &[&str]) -> pb::ServerInfo {
    pb::ServerInfo {
        server_version: "mock/0.1".into(),
        api_versions: vec![1],
        capabilities: capabilities.iter().map(|&c| c.to_owned()).collect(),
        max_pack_size: 1 << 30,
        max_inline_pack_size: 8 << 20,
        object_formats: vec![git::FORMAT_NAME.into()],
        ..Default::default()
    }
}

pub struct Request {
    pub method: String,
    /// The request target, query included.
    pub target: String,
    /// Whether it carries `Authorization: Bearer <TOKEN>`.
    pub authorized: bool,
    pub body: Vec<u8>,
}

/// Status line, content type and body.
pub type Response = (&'static str, &'static str, Vec<u8>);

/// What the server sends.
pub struct Answer {
    pub response: Response,
    /// Closes the connection after this many bytes of the body.
    pub cut: Option<usize>,
}

impl From<Response> for Answer {
    fn from(response: Response) -> Self {
        Self {
            response,
            cut: None,
        }
    }
}

/// How slowly the server reads request bodies: a pause after every so many bytes.
#[derive(Clone, Copy)]
pub struct Pace {
    pub bytes: usize,
    pub pause: Duration,
}

/// The answer to a protocol request without the API token.
pub fn unauthorized() -> Response {
    (
        "401 Unauthorized",
        "application/x-protobuf",
        pb::Error {
            code: "unauthorized".into(),
            message: "authentication required".into(),
        }
        .encode_to_vec(),
    )
}

/// Serves one request per connection until dropped, each on a thread of its own.
pub struct MockServer {
    pub url: String,
    pub pace: Arc<Mutex<Option<Pace>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockServer {
    /// Answers each request with `handler(url, request)`; `None` closes the
    /// connection without an answer.
    pub fn start<A: Into<Answer>>(
        handler: impl Fn(&str, &Request) -> Option<A> + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let pace = Arc::new(Mutex::new(None));
        let handle = {
            let (stop, url, pace) = (stop.clone(), url.clone(), pace.clone());
            let handler = Arc::new(handler);
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let Ok(stream) = stream else { break };
                    let (url, pace, handler) =
                        (url.clone(), *pace.lock().unwrap(), handler.clone());
                    std::thread::spawn(move || {
                        serve(stream, pace, |request| handler(&url, request))
                    });
                }
            })
        };
        Self {
            url,
            pace,
            stop,
            handle: Some(handle),
        }
    }
}

fn serve<A: Into<Answer>>(
    mut stream: TcpStream,
    pace: Option<Pace>,
    handler: impl Fn(&Request) -> Option<A>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let Some(request) = read_request(&mut stream, pace) else {
        return;
    };
    let Some(answer) = handler(&request) else {
        return;
    };
    let Answer { response, cut } = answer.into();
    let (status, content_type, body) = response;
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: \
         close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(&body[..cut.unwrap_or(body.len())]);
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Wakes the thread blocked in `accept` so that it sees `stop`.
        let _ = TcpStream::connect(self.url.trim_start_matches("http://"));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn read_request(stream: &mut TcpStream, pace: Option<Pace>) -> Option<Request> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 64 * 1024];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.lines();
    let mut request_line = lines.next()?.split_whitespace();
    let method = request_line.next()?.to_owned();
    let target = request_line.next()?.to_owned();
    let mut length = 0;
    let mut authorized = false;
    for (name, value) in lines.filter_map(|line| line.split_once(':')) {
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            length = value.parse().ok()?;
        } else if name.eq_ignore_ascii_case("authorization") {
            authorized = value == format!("Bearer {TOKEN}");
        }
    }
    let mut body = buf[header_end..].to_vec();
    let mut paced = 0;
    while body.len() < length {
        if let Some(pace) = pace
            && body.len() / pace.bytes > paced
        {
            paced = body.len() / pace.bytes;
            std::thread::sleep(pace.pause);
        }
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    Some(Request {
        method,
        target,
        authorized,
        body,
    })
}
