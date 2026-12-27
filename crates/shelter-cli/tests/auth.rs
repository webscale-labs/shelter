//! End-to-end tests of `shl auth` (token and device sign-in, status) and
//! `shl key` against an in-process mock server that, like Shelter, requires
//! an API token on every request.

mod common;

use std::sync::Arc;
use std::sync::Mutex;

use common::MockServer;
use common::Request;
use common::Response;
use common::Shl;
use common::TOKEN;
use prost::Message as _;

const USER_CODE: &str = "WXYZ-1234";
const KEY: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOmc5Bl0Wy2Ty0hiqI1n5MaUgP2ZZbS0cAquJ0F1k4Vd alice@laptop";
const OTHER_KEY: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBq0Jm6Qkq9VZ5xQ3Zb1dYlS8m0gUu0d3Q1oV7bWm2Xn alice@desk";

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

struct Mock {
    server: MockServer,
    state: Arc<Mutex<State>>,
}

impl Mock {
    fn start() -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let server = MockServer::start({
            let state = state.clone();
            move |url, request| Some(handle(&state, url, request))
        });
        Self { server, state }
    }

    fn keys(&self) -> Vec<MockKey> {
        self.state.lock().unwrap().keys.clone()
    }

    fn refused(&self) -> Vec<String> {
        self.state.lock().unwrap().refused.clone()
    }
}

fn json(status: &'static str, value: serde_json::Value) -> Response {
    (
        status,
        "application/json",
        serde_json::to_vec(&value).unwrap(),
    )
}

fn rest_error(status: &'static str, code: &str) -> Response {
    json(
        status,
        serde_json::json!({ "code": code, "message": code.replace('_', " ") }),
    )
}

fn handle(state: &Mutex<State>, url: &str, request: &Request) -> Response {
    let mut state = state.lock().unwrap();
    // The device grant needs no token (RFC 8628).
    match (request.method.as_str(), request.target.as_str()) {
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
            .push(format!("{} {}", request.method, request.target));
        return if request.target.starts_with("/api/shelter/") {
            common::unauthorized()
        } else {
            rest_error("401 Unauthorized", "unauthorized")
        };
    }
    const KEYS: &str = "/api/v1/user/signing-keys";
    match (request.method.as_str(), request.target.as_str()) {
        ("GET", "/api/shelter/v1/info") => (
            "200 OK",
            "application/x-protobuf",
            common::server_info(&["abort-record"]).encode_to_vec(),
        ),
        ("GET", KEYS) => json("200 OK", state.keys.iter().map(MockKey::json).collect()),
        ("POST", KEYS) => {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            let public_key = body["public_key"].as_str().unwrap().to_owned();
            if !public_key.starts_with("ssh-") {
                return rest_error("400 Bad Request", "bad_key");
            }
            let data = public_key.split_whitespace().nth(1);
            if state
                .keys
                .iter()
                .any(|key| key.public_key.split_whitespace().nth(1) == data)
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
    let mock = Mock::start();
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let shl = Shl::new(dir, None);
    let url = mock.server.url.as_str();

    let stderr = shl.fails(dir, &["auth", "status", url]);
    assert!(stderr.contains("Not signed in"), "{stderr}");
    let stderr = shl.fails(dir, &["key", "list", "--server", url]);
    assert!(
        stderr.contains(&format!("shl auth login {url}")),
        "{stderr}"
    );
    assert_eq!(mock.refused(), ["GET /api/v1/user/signing-keys"]);

    shl.ok_with_stdin(
        dir,
        &["auth", "login", url, "--with-token"],
        "not-the-token\n",
    );
    let stderr = shl.fails(dir, &["auth", "status", url]);
    assert!(stderr.contains("401"), "{stderr}");
    assert!(
        stderr.contains(&format!("shl auth login {url}")),
        "{stderr}"
    );

    shl.ok_with_stdin(
        dir,
        &["auth", "login", url, "--with-token"],
        &format!("{TOKEN}\n"),
    );
    let (stdout, _) = shl.ok(dir, &["auth", "status", url]);
    assert!(stdout.contains("signed in"), "{stdout}");
    let (stdout, _) = shl.ok(dir, &["auth", "list"]);
    assert_eq!(stdout.trim(), url);
}

/// The default login is the device grant; it stores the issued token.
#[test]
fn device_login_stores_the_token() {
    let mock = Mock::start();
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let shl = Shl::new(dir, None);
    let url = mock.server.url.as_str();

    let (_, stderr) = shl.ok(dir, &["auth", "login", url, "--no-browser"]);
    assert!(stderr.contains(USER_CODE), "{stderr}");
    assert!(stderr.contains(&format!("{url}/device")), "{stderr}");
    let credentials = std::fs::read_to_string(&shl.credentials).unwrap();
    assert!(credentials.contains(TOKEN), "{credentials}");
    shl.ok(dir, &["auth", "status", url]);
    let requests = mock.state.lock().unwrap().device_requests.clone();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].contains("client_id=shl"), "{requests:?}");
    assert!(requests[0].contains("scope=api"), "{requests:?}");
}

/// `shl key add` takes a file or jj's `signing.key`; `list` and `remove`
/// (by fingerprint) manage the keys.
#[test]
fn key_add_list_remove() {
    let mock = Mock::start();
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let shl = Shl::new(dir, Some(TOKEN));
    let url = mock.server.url.as_str();

    let public = dir.join("laptop.pub");
    std::fs::write(&public, format!("{KEY}\n")).unwrap();
    let (_, stderr) = shl.ok(
        dir,
        &["key", "add", public.to_str().unwrap(), "--server", url],
    );
    assert!(stderr.contains("Added signing key SHA256:"), "{stderr}");
    assert_eq!(mock.keys()[0].title, "alice@laptop");
    assert_eq!(mock.keys()[0].public_key, KEY);

    let stderr = shl.fails(
        dir,
        &["key", "add", public.to_str().unwrap(), "--server", url],
    );
    assert!(stderr.contains("key_exists"), "{stderr}");

    // jj's signing key: a private key path, whose `.pub` file is read.
    let private = dir.join("id_desk");
    std::fs::write(&private, "-----BEGIN OPENSSH PRIVATE KEY-----\n").unwrap();
    std::fs::write(dir.join("id_desk.pub"), format!("{OTHER_KEY}\n")).unwrap();
    let stderr = shl.fails(dir, &["key", "add", "--server", url]);
    assert!(stderr.contains("signing.backend"), "{stderr}");
    std::fs::write(
        &shl.config,
        format!(
            "[ui]\npaginate = \"never\"\n[signing]\nbackend = \"ssh\"\nkey = {:?}\n",
            private.to_str().unwrap()
        ),
    )
    .unwrap();
    shl.ok(dir, &["key", "add", "--server", url, "--title", "desk"]);
    assert_eq!(mock.keys()[1].title, "desk");
    assert_eq!(mock.keys()[1].public_key, OTHER_KEY);

    let (stdout, _) = shl.ok(dir, &["key", "list", "--server", url]);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 3, "{stdout}");
    assert!(lines[0].starts_with("FINGERPRINT"), "{stdout}");
    assert!(
        lines[1].contains("ssh-ed25519") && lines[1].contains("2026-12-01"),
        "{stdout}"
    );
    assert!(lines[2].contains("desk"), "{stdout}");

    let fingerprint = mock.keys()[0].fingerprint();
    shl.ok(dir, &["key", "remove", &fingerprint, "--server", url]);
    assert_eq!(mock.keys().len(), 1);
    shl.ok(dir, &["key", "remove", "sigkey_2", "--server", url]);
    assert!(mock.keys().is_empty());
    let stderr = shl.fails(dir, &["key", "remove", "sigkey_2", "--server", url]);
    assert!(stderr.contains("No signing key"), "{stderr}");
    assert!(mock.refused().is_empty());
}
