//! End-to-end tests of `shl auth` (token and device sign-in, status) and
//! `shl key` against an in-process mock server that, like Shelter, requires
//! an API token on every request.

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
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use prost::Message as _;
use shelter_proto::pb;

/// The API token the mock accepts, which its device grant also issues.
const TOKEN: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
const USER_CODE: &str = "WXYZ-1234";
const KEY: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOmc5Bl0Wy2Ty0hiqI1n5MaUgP2ZZbS0cAquJ0F1k4Vd alice@laptop";
const OTHER_KEY: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBq0Jm6Qkq9VZ5xQ3Zb1dYlS8m0gUu0d3Q1oV7bWm2Xn alice@desk";

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "shl-auth-test-{}-{label}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Runs `shl` with an isolated configuration.
struct Shl {
    dir: PathBuf,
    config: PathBuf,
    credentials: PathBuf,
    /// `$SHELTER_TOKEN`, if set.
    token: Option<String>,
}

impl Shl {
    fn new(tmp: &TempDir, token: Option<&str>) -> Self {
        let config = tmp.path().join("jj-config.toml");
        std::fs::write(&config, "[ui]\npaginate = \"never\"\n").unwrap();
        Self {
            dir: tmp.path().to_owned(),
            config,
            credentials: tmp.path().join("credentials.toml"),
            token: token.map(str::to_owned),
        }
    }

    fn run(&self, args: &[&str], stdin: &str) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_shl"));
        command
            .current_dir(&self.dir)
            .env("JJ_CONFIG", &self.config)
            .env("JJ_USER", "Alice")
            .env("JJ_EMAIL", "alice@example.com")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("SHELTER_CREDENTIALS", &self.credentials)
            .env("SHELTER_SERVERS", self.dir.join("servers.toml"))
            .env_remove("SHELTER_TOKEN")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(token) = &self.token {
            command.env("SHELTER_TOKEN", token);
        }
        let mut child = command.spawn().expect("failed to execute shl");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    fn ok(&self, args: &[&str], stdin: &str) -> (String, String) {
        let out = self.run(args, stdin);
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(
            out.status.success(),
            "shl {args:?} failed:\nstdout: {stdout}\nstderr: {stderr}"
        );
        (stdout, stderr)
    }

    fn fails(&self, args: &[&str]) -> String {
        let out = self.run(args, "");
        assert!(
            !out.status.success(),
            "shl {args:?} succeeded:\nstdout: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        String::from_utf8_lossy(&out.stderr).into_owned()
    }
}

#[derive(Clone)]
struct MockKey {
    id: String,
    title: String,
    public_key: String,
}

impl MockKey {
    fn fingerprint(&self) -> String {
        let data = self.public_key.split_whitespace().nth(1).unwrap();
        format!("SHA256:{}", &data[data.len() - 20..])
    }

    fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "title": self.title,
            "key_type": self.public_key.split_whitespace().next().unwrap(),
            "fingerprint": self.fingerprint(),
            "created_at": "2026-12-01T10:00:00Z",
        })
    }
}

#[derive(Default)]
struct State {
    keys: Vec<MockKey>,
    next_id: u64,
    /// Requests without the token.
    refused: Vec<String>,
    /// Bodies of the device code requests.
    device_requests: Vec<String>,
}

struct MockServer {
    url: String,
    state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.url.trim_start_matches("http://"));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl MockServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(State::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let handle = {
            let state = state.clone();
            let stop = stop.clone();
            let url = url.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let Ok(mut stream) = stream else { break };
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                    let Some(request) = read_request(&mut stream) else {
                        continue;
                    };
                    let (status, content_type, body) = handle(&state, &url, &request);
                    let header = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: \
                         {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(&body);
                }
            })
        };
        Self {
            url,
            state,
            stop,
            handle: Some(handle),
        }
    }

    fn keys(&self) -> Vec<MockKey> {
        self.state.lock().unwrap().keys.clone()
    }

    fn refused(&self) -> Vec<String> {
        self.state.lock().unwrap().refused.clone()
    }
}

struct Request {
    method: String,
    path: String,
    authorized: bool,
    body: Vec<u8>,
}

fn read_request(stream: &mut TcpStream) -> Option<Request> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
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
    let path = request_line.next()?.to_owned();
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
    while body.len() < length {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    Some(Request {
        method,
        path,
        authorized,
        body,
    })
}

fn json(status: &'static str, value: serde_json::Value) -> (&'static str, &'static str, Vec<u8>) {
    (status, "application/json", serde_json::to_vec(&value).unwrap())
}

fn rest_error(status: &'static str, code: &str) -> (&'static str, &'static str, Vec<u8>) {
    json(status, serde_json::json!({ "code": code, "message": code.replace('_', " ") }))
}

fn handle(
    state: &Mutex<State>,
    url: &str,
    request: &Request,
) -> (&'static str, &'static str, Vec<u8>) {
    let mut state = state.lock().unwrap();
    // The device grant needs no token (RFC 8628).
    match (request.method.as_str(), request.path.as_str()) {
        ("POST", "/api/device/code") => {
            let body = String::from_utf8_lossy(&request.body).into_owned();
            state.device_requests.push(body);
            return json(
                "200 OK",
                serde_json::json!({
                    "device_code": "device-code",
                    "user_code": USER_CODE,
                    "verification_uri": format!("{url}/device"),
                    "verification_uri_complete": format!("{url}/device?user_code={USER_CODE}"),
                    "expires_in": 60,
                    "interval": 1,
                }),
            );
        }
        ("POST", "/api/device/token") => {
            return json(
                "200 OK",
                serde_json::json!({ "access_token": TOKEN, "token_type": "bearer", "scope": "api" }),
            );
        }
        _ => {}
    }
    if !request.authorized {
        state
            .refused
            .push(format!("{} {}", request.method, request.path));
        return if request.path.starts_with("/api/shelter/") {
            (
                "401 Unauthorized",
                "application/x-protobuf",
                pb::Error {
                    code: "unauthorized".into(),
                    message: "authentication required".into(),
                }
                .encode_to_vec(),
            )
        } else {
            rest_error("401 Unauthorized", "unauthorized")
        };
    }
    const KEYS: &str = "/api/v1/user/signing-keys";
    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/api/shelter/v1/info") => (
            "200 OK",
            "application/x-protobuf",
            pb::ServerInfo {
                server_version: "mock/0.1".into(),
                api_versions: vec![1],
                capabilities: vec!["abort-record".into()],
                max_pack_size: 1 << 30,
                max_inline_pack_size: 8 << 20,
                object_formats: vec!["git".into()],
            }
            .encode_to_vec(),
        ),
        ("GET", KEYS) => json(
            "200 OK",
            state.keys.iter().map(MockKey::json).collect(),
        ),
        ("POST", KEYS) => {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            let public_key = body["public_key"].as_str().unwrap().to_owned();
            if !public_key.starts_with("ssh-") {
                return rest_error("400 Bad Request", "bad_key");
            }
            let data = public_key.split_whitespace().nth(1).map(str::to_owned);
            if state
                .keys
                .iter()
                .any(|key| key.public_key.split_whitespace().nth(1).map(str::to_owned) == data)
            {
                return rest_error("409 Conflict", "key_exists");
            }
            state.next_id += 1;
            let key = MockKey {
                id: format!("sigkey_{}", state.next_id),
                title: body["title"].as_str().unwrap().to_owned(),
                public_key,
            };
            state.keys.push(key.clone());
            json("201 Created", key.json())
        }
        ("DELETE", path) if path.starts_with(&format!("{KEYS}/")) => {
            let id = &path[KEYS.len() + 1..];
            let before = state.keys.len();
            state.keys.retain(|key| key.id != id);
            if state.keys.len() == before {
                rest_error("404 Not Found", "not_found")
            } else {
                ("204 No Content", "text/plain", Vec::new())
            }
        }
        _ => rest_error("404 Not Found", "not_found"),
    }
}

/// `--with-token` stores the token; `status` reports whether it works, and
/// a request without a working token hints at `shl auth login`.
#[test]
fn token_login_and_status() {
    let server = MockServer::start();
    let tmp = TempDir::new("token");
    let shl = Shl::new(&tmp, None);
    let url = server.url.as_str();

    let stderr = shl.fails(&["auth", "status", url]);
    assert!(stderr.contains("Not signed in"), "{stderr}");
    let stderr = shl.fails(&["key", "list", "--server", url]);
    assert!(stderr.contains(&format!("shl auth login {url}")), "{stderr}");
    assert_eq!(server.refused(), ["GET /api/v1/user/signing-keys"]);

    shl.ok(&["auth", "login", url, "--with-token"], "not-the-token\n");
    let stderr = shl.fails(&["auth", "status", url]);
    assert!(stderr.contains("401"), "{stderr}");
    assert!(stderr.contains(&format!("shl auth login {url}")), "{stderr}");

    shl.ok(&["auth", "login", url, "--with-token"], &format!("{TOKEN}\n"));
    let (stdout, _) = shl.ok(&["auth", "status", url], "");
    assert!(stdout.contains("signed in"), "{stdout}");
    let (stdout, _) = shl.ok(&["auth", "list"], "");
    assert_eq!(stdout.trim(), url);
}

/// The default login is the device grant; it stores the issued token.
#[test]
fn device_login_stores_the_token() {
    let server = MockServer::start();
    let tmp = TempDir::new("device");
    let shl = Shl::new(&tmp, None);
    let url = server.url.as_str();

    let (_, stderr) = shl.ok(&["auth", "login", url, "--no-browser"], "");
    assert!(stderr.contains(USER_CODE), "{stderr}");
    assert!(stderr.contains(&format!("{url}/device")), "{stderr}");
    let credentials = std::fs::read_to_string(&shl.credentials).unwrap();
    assert!(credentials.contains(TOKEN), "{credentials}");
    shl.ok(&["auth", "status", url], "");
    let requests = server.state.lock().unwrap().device_requests.clone();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].contains("client_id=shl"), "{requests:?}");
    assert!(requests[0].contains("scope=api"), "{requests:?}");
}

/// `shl key add` takes a file or jj's `signing.key`; `list` and `remove`
/// (by fingerprint) manage the keys.
#[test]
fn key_add_list_remove() {
    let server = MockServer::start();
    let tmp = TempDir::new("keys");
    let shl = Shl::new(&tmp, Some(TOKEN));
    let url = server.url.as_str();

    let public = tmp.path().join("laptop.pub");
    std::fs::write(&public, format!("{KEY}\n")).unwrap();
    let (_, stderr) = shl.ok(
        &["key", "add", public.to_str().unwrap(), "--server", url],
        "",
    );
    assert!(stderr.contains("Added signing key SHA256:"), "{stderr}");
    assert_eq!(server.keys()[0].title, "alice@laptop");
    assert_eq!(server.keys()[0].public_key, KEY);

    let stderr = shl.fails(&["key", "add", public.to_str().unwrap(), "--server", url]);
    assert!(stderr.contains("key_exists"), "{stderr}");

    // jj's signing key: a private key path, whose `.pub` file is read.
    let private = tmp.path().join("id_desk");
    std::fs::write(&private, "-----BEGIN OPENSSH PRIVATE KEY-----\n").unwrap();
    std::fs::write(tmp.path().join("id_desk.pub"), format!("{OTHER_KEY}\n")).unwrap();
    let stderr = shl.fails(&["key", "add", "--server", url]);
    assert!(stderr.contains("signing.backend"), "{stderr}");
    std::fs::write(
        &shl.config,
        format!(
            "[ui]\npaginate = \"never\"\n[signing]\nbackend = \"ssh\"\nkey = {:?}\n",
            private.to_str().unwrap()
        ),
    )
    .unwrap();
    shl.ok(&["key", "add", "--server", url, "--title", "desk"], "");
    assert_eq!(server.keys()[1].title, "desk");
    assert_eq!(server.keys()[1].public_key, OTHER_KEY);

    let (stdout, _) = shl.ok(&["key", "list", "--server", url], "");
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 3, "{stdout}");
    assert!(lines[0].starts_with("FINGERPRINT"), "{stdout}");
    assert!(lines[1].contains("ssh-ed25519") && lines[1].contains("2026-12-01"), "{stdout}");
    assert!(lines[2].contains("desk"), "{stdout}");

    let fingerprint = server.keys()[0].json()["fingerprint"]
        .as_str()
        .unwrap()
        .to_owned();
    shl.ok(&["key", "remove", &fingerprint, "--server", url], "");
    assert_eq!(server.keys().len(), 1);
    shl.ok(&["key", "remove", "sigkey_2", "--server", url], "");
    assert!(server.keys().is_empty());
    let stderr = shl.fails(&["key", "remove", "sigkey_2", "--server", url]);
    assert!(stderr.contains("No signing key"), "{stderr}");
    assert!(server.refused().is_empty());
}
