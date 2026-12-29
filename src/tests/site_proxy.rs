//! The proxy to the apps of projects ([`crate::server::site_proxy`]): a raw TCP client on one side and a raw
//! program on the other, so that every byte counts.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use shelter_effects::app::AppEnd;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;
use tower::ServiceExt as _;
use treat::axum::Router;
use treat::axum::body::{Body, to_bytes};
use treat::axum::extract::ConnectInfo;
use treat::axum::http::{Request, StatusCode, header};

use super::fake_apps::{Behaviour, FakeApps};
use super::sites::{PREVIEW, domains, make_preview, put_site};
use super::{TestStore, execute, hurried, pass, send, server, session_cookie, user_with_token};
use crate::AppState;
use crate::server::background::Signals;
use crate::server::client_address::TrustedProxies;
use crate::server::enums::ProjectVisibility::{Members, Public};
use crate::server::nar::testing::file;
use crate::server::query::scalar;
use crate::server::site_apps::Apps;
use crate::server::site_listener;
use crate::server::typeid::UserId;

const HOST: &str = "web.sites.test";
const PASS: &str = "__Host-shelter-site";
const OK: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
const PAGE: &str =
    "Sec-Fetch-Site: none\r\nSec-Fetch-Mode: navigate\r\nSec-Fetch-Dest: document\r\n";
const MIB: usize = 1 << 20;

/// An app at [`HOST`].
struct Served {
    _store: TestStore,
    state: AppState,
    main: Router,
    sites: Router,
    address: SocketAddr,
    listener: JoinHandle<()>,
    apps: Arc<FakeApps>,
    environment: i64,
}

impl Drop for Served {
    fn drop(&mut self) {
        self.listener.abort();
    }
}

impl Served {
    /// One that everyone may open, if it is `open`, or that alice may.
    async fn new(open: bool) -> Self {
        Self::with(open, 1).await
    }

    /// The same, on a server that runs up to `places` apps.
    async fn with(open: bool, places: usize) -> Self {
        let (store, mut state, _) = server().await;
        let visibility = if open { Public } else { Members };
        let files = [("index.html", file(b"a file"))];
        let environment = put_site(&state, "alice/web", visibility, "web", &files).await;
        let app = r#"UPDATE site_deployments SET store_path = '/nix/store/754mnxiiif3q5jm5qvczm0a0d50bp9zf-app',
                     app = '{"command":["bin/app"],"port":8080,"health":null}'"#;
        execute(&state.db, app, []).await;
        let alice = user_with_token(&state, "alice", false).await;
        let owner = "UPDATE projects SET owner_id = ? WHERE path = 'alice/web'";
        execute(&state.db, owner, [alice.id.as_str().into()]).await;

        let apps = FakeApps::new();
        let background = state.background.clone();
        state.apps = Some(Apps::new("x86_64-linux", places, apps.clone(), background));
        state.hosting = Some(domains());
        let proxies = TrustedProxies::parse(&["127.0.0.1".to_owned()]).unwrap();
        let sites = site_listener::router(state.clone(), domains(), proxies);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let service = sites
            .clone()
            .into_make_service_with_connect_info::<SocketAddr>();
        let listener = tokio::spawn(async move {
            treat::axum::serve(listener, service).await.unwrap();
        });
        Self {
            main: super::router(state.clone()),
            sites,
            _store: store,
            state,
            address,
            listener,
            apps,
            environment,
        }
    }

    /// Sends the bytes of `request`.
    async fn ask(&self, request: impl AsRef<[u8]>) -> TcpStream {
        let mut client = TcpStream::connect(self.address).await.unwrap();
        client.write_all(request.as_ref()).await.unwrap();
        client
    }

    /// The next connection to a program. The first one of each only asked whether it runs.
    fn next_program(&self) -> Option<UnixStream> {
        self.apps.vms.lock().iter().find_map(|vm| {
            let mut clients = vm.clients.lock();
            (clients.len() > 1).then(|| clients.remove(1))
        })
    }

    async fn program(&self) -> UnixStream {
        let started = std::time::Instant::now();
        loop {
            if let Some(program) = self.next_program() {
                return program;
            }
            assert!(
                started.elapsed().as_secs() < 20,
                "no request came to the app"
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// Ends the program by itself.
    fn end(&self) {
        self.apps.last().end(AppEnd::Exited(0));
    }

    /// The answer to `request`, which the app must not get.
    async fn refused(&self, request: impl AsRef<[u8]>) -> String {
        let mut client = self.ask(request).await;
        let answer = read_all(&mut client).await;
        assert!(self.next_program().is_none(), "it got to the app");
        answer
    }

    /// The same for one whose body is missing, so that the connection stays.
    async fn refused_upload(&self, request: impl AsRef<[u8]>) -> (TcpStream, String) {
        let mut client = self.ask(request).await;
        let answer = read_page(&mut client).await;
        assert!(self.next_program().is_none(), "it got to the app");
        (client, answer)
    }

    /// What the app gets for `request`, which has no body, and what the client gets for its `answer`. The app
    /// closes the connection then.
    async fn exchange(&self, request: &str, answer: &str) -> (String, String) {
        let mut client = self.ask(request).await;
        let mut program = self.program().await;
        let got = read_head(&mut program).await;
        program.write_all(answer.as_bytes()).await.unwrap();
        drop(program);
        (got, read_all(&mut client).await)
    }

    /// The headers that the app gets for a `GET` with `headers`, but those that all requests have.
    async fn forwarded(&self, headers: &str) -> Vec<String> {
        let request = get("/", headers);
        let (got, _) = self.exchange(&request, OK).await;
        let common = [
            "host: web.sites.test",
            "x-forwarded-host: web.sites.test",
            "x-forwarded-proto: https",
        ];
        let mut lines: Vec<String> = got.trim_end().split("\r\n").skip(1).map(lower).collect();
        for common in common {
            let at = lines.iter().position(|line| line == common);
            lines.remove(at.unwrap_or_else(|| panic!("{common} is missing in {got}")));
        }
        lines.sort();
        lines
    }

    /// The headers that the client gets if the app sends `headers`, but `Date` and those about the body.
    async fn answered(&self, request: &str, headers: &str) -> Vec<String> {
        let answer = format!("HTTP/1.1 200 OK\r\n{headers}Content-Length: 2\r\n\r\nok");
        let (_, answer) = self.exchange(request, &answer).await;
        assert!(answer.ends_with("\r\n\r\nok"), "{answer}");
        let head = answer.strip_suffix("\r\n\r\nok").unwrap();
        let mut lines: Vec<String> = head.split("\r\n").skip(1).map(lower).collect();
        lines.retain(|line| {
            !["date: ", "content-length: 2", "connection: close"]
                .iter()
                .any(|common| line.starts_with(common))
        });
        lines.sort();
        lines
    }

    /// The cookie of alice, who signs in to the app.
    async fn sign_in(&self) -> String {
        let page = [
            ("sec-fetch-site", "none"),
            ("sec-fetch-mode", "navigate"),
            ("sec-fetch-dest", "document"),
        ];
        let step = async |app: &Router, host: &str, path: &str, cookie: &str| {
            let headers = [&page[..], &[("host", host), ("cookie", cookie)]].concat();
            let reply = send(app, "GET", path, &headers, Body::empty()).await;
            assert_eq!(reply.status, StatusCode::SEE_OTHER, "{path}");
            let location = reply.headers[header::LOCATION].to_str().unwrap();
            let cookies: Vec<String> = (reply.headers.get_all(header::SET_COOKIE).iter())
                .map(|cookie| cookie.to_str().unwrap().split(';').next().unwrap().into())
                .collect();
            (location.to_owned(), cookies)
        };
        let path = |url: &str| format!("/{}", url.splitn(4, '/').nth(3).unwrap());
        let (to_shelter, state) = step(&self.sites, HOST, "/", "").await;
        let alice = "SELECT id FROM users WHERE id = (SELECT owner_id FROM projects WHERE path = 'alice/web')";
        let alice: Option<UserId> = scalar(&self.state.db, alice, []).await.unwrap();
        let end = chrono::Utc::now().timestamp() + 3600;
        let session = session_cookie(&self.state, &alice.unwrap(), end).await;
        let (to_site, _) = step(&self.main, "shelter.example", &path(&to_shelter), &session).await;
        let (_, cookies) = step(&self.sites, HOST, &path(&to_site), &state[0]).await;
        let pass = cookies.into_iter().find(|cookie| cookie.starts_with(PASS));
        pass.expect("alice may open it")
    }

    async fn sql(&self, sql: &str) {
        execute(&self.state.db, sql, []).await;
    }
}

/// The name of a header in lower case, with its value.
fn lower(line: &str) -> String {
    match line.split_once(':') {
        Some((name, value)) => format!("{}:{value}", name.to_ascii_lowercase()),
        None => line.to_owned(),
    }
}

/// A request to [`HOST`] after whose answer the connection ends.
fn request(method: &str, target: &str, headers: &str) -> String {
    format!("{method} {target} HTTP/1.1\r\nHost: {HOST}\r\n{headers}\r\n")
}

fn get(target: &str, headers: &str) -> String {
    // Unless the test has a header of its own.
    let ends = headers
        .split("\r\n")
        .any(|line| line.starts_with("Connection:"));
    let close = if ends { "" } else { "Connection: close\r\n" };
    request("GET", target, &format!("{close}{headers}"))
}

async fn read_until(from: &mut (impl AsyncRead + Unpin), end: &[u8]) -> String {
    let mut text = Vec::new();
    let read = async {
        while !text.ends_with(end) {
            match from.read_u8().await {
                Ok(byte) => text.push(byte),
                Err(err) => panic!("{err} after {}", String::from_utf8_lossy(&text)),
            }
        }
    };
    let read = tokio::time::timeout(Duration::from_secs(20), read).await;
    let text = String::from_utf8_lossy(&text).into_owned();
    assert!(read.is_ok(), "{text}");
    text
}

async fn read_head(from: &mut (impl AsyncRead + Unpin)) -> String {
    read_until(from, b"\r\n\r\n").await
}

/// An answer with a length, after which the connection may go on.
async fn read_page(from: &mut (impl AsyncRead + Unpin)) -> String {
    let head = read_head(from).await;
    let length = head
        .lines()
        .find_map(|line| lower(line).strip_prefix("content-length: ")?.parse().ok());
    let mut body = vec![0; length.unwrap_or_else(|| panic!("no length in {head}"))];
    from.read_exact(&mut body).await.unwrap();
    head + &String::from_utf8(body).unwrap()
}

/// All until the end of the connection, however that comes.
async fn read_all(from: &mut (impl AsyncRead + Unpin)) -> String {
    let mut text = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(20), from.read_to_end(&mut text));
    let ended = read.await.is_ok();
    let text = String::from_utf8_lossy(&text).into_owned();
    assert!(ended, "no end after {text}");
    text
}

fn status(answer: &str) -> &str {
    answer
        .get(9..12)
        .unwrap_or_else(|| panic!("no answer: {answer:?}"))
}

/// The status and the text of a page of Shelter.
fn page_of(answer: &str) -> (&str, &str) {
    (status(answer), answer.split_once("\r\n\r\n").unwrap().1)
}

fn has(answer: &str, header: &str) -> bool {
    let head = answer.split("\r\n\r\n").next().unwrap();
    head.split("\r\n").any(|line| lower(line) == header)
}

#[tokio::test]
async fn the_app_gets_the_request_and_not_what_was_for_shelter() {
    let s = Served::new(true).await;
    let from = "x-forwarded-for: 127.0.0.1";
    assert_eq!(s.forwarded("").await, [from]);
    for (headers, kept) in [
        // Repeated ones stay as they are.
        (
            "Accept: a\r\nAccept: b\r\n",
            &["accept: a", "accept: b"][..],
        ),
        // Hop by hop.
        ("Connection: close\r\nKeep-Alive: 5\r\n", &[]),
        (
            "Connection: X-Mine, close\r\nX-Mine: 1\r\nX-Other: 2\r\n",
            &["x-other: 2"],
        ),
        (
            "Connection: cookie, x-forwarded-for, host, close\r\nCookie: a=b\r\nX-Forwarded-For: 192.0.2.1\r\n",
            &[],
        ),
        (
            "Proxy-Authorization: a\r\nProxy-Authenticate: b\r\nProxy-Connection: c\r\nProxy-Any: d\r\n",
            &[],
        ),
        ("TE: trailers\r\nTrailer: x\r\n", &[]),
        (
            "Upgrade: h2c\r\nHTTP2-Settings: AAMAAABkAAQAAP__\r\nConnection: Upgrade, HTTP2-Settings, close\r\n",
            &[],
        ),
        // Who asks.
        (
            "Forwarded: for=192.0.2.1\r\nX-Real-IP: 192.0.2.1\r\nProxy: http://evil\r\n",
            &[],
        ),
        (
            "X-Forwarded-Host: evil\r\nX-Forwarded-Proto: gopher\r\nX-Forwarded-Port: 1\r\nX-Forwarded-User: root\r\n",
            &[],
        ),
        // As programs read them that get them from CGI.
        (
            "X_Forwarded_For: 192.0.2.1\r\nX_Real_IP: 192.0.2.1\r\n",
            &[],
        ),
        // Cookies.
        (
            "Cookie: a=1; __Host-shelter-site=x; b=\"2 ;c\r\n",
            &["cookie: a=1; b=\"2 ;c"],
        ),
        ("Cookie: __Host-shelter-state=x; a=1\r\n", &["cookie: a=1"]),
        ("Cookie:  __Host-shelter-site =x\r\n", &[]),
        (
            "Cookie: a=1\r\nCookie: __Host-shelter-site=x\r\nCookie: b=2\r\n",
            &["cookie: a=1; b=2"],
        ),
        // Not Shelter's here.
        (
            "Cookie: shelter-site=1; __host-shelter-site=2; x=__Host-shelter-site=3\r\n",
            &["cookie: shelter-site=1; __host-shelter-site=2; x=__Host-shelter-site=3"],
        ),
        (
            "Authorization: Bearer mine\r\n",
            &["authorization: Bearer mine"],
        ),
        (
            "Origin: https://evil.example\r\nReferer: r\r\n",
            &["origin: https://evil.example", "referer: r"],
        ),
    ] {
        // Of the client that the limits count for.
        let named = headers.contains("X-Forwarded-For: ");
        let from = if named {
            "x-forwarded-for: 192.0.2.1"
        } else {
            from
        };
        let mut kept = [kept, &[from]].concat();
        kept.sort_unstable();
        assert_eq!(s.forwarded(headers).await, kept, "{headers}");
    }
    // An IPv6 client is its network.
    let client = "X-Forwarded-For: 192.0.2.1, 2001:db8:1:2:3::4\r\n";
    assert_eq!(
        s.forwarded(client).await,
        ["x-forwarded-for: 2001:db8:1:2::"]
    );
}

#[tokio::test]
async fn the_target_and_the_method_stay_as_they_came() {
    let s = Served::new(true).await;
    for (method, target) in [
        ("GET", "/a%2Fb/../c%00?d=%zz&e=//|&&f"),
        ("GET", "//evil.example/x"),
        ("GET", "/?"),
        ("OPTIONS", "*"),
        ("OPTIONS", "/"),
        ("DELETE", "/x"),
        ("PROPFIND", "/x"),
        ("POST", "/_shelterx"),
    ] {
        let asked = request(method, target, "Connection: close\r\n");
        let (got, answer) = s.exchange(&asked, OK).await;
        assert!(
            got.starts_with(&format!("{method} {target} HTTP/1.1\r\n")),
            "{got}"
        );
        assert_eq!(status(&answer), "200", "{method} {target}");
    }
    // The other form of a target, whose host counts.
    let (got, _) = s
        .exchange(&get(&format!("http://{HOST}/a?b"), ""), OK)
        .await;
    assert!(got.starts_with("GET /a?b HTTP/1.1\r\n"), "{got}");

    for path in ["/_shelter", "/_shelter/x", "/%5fshelter/x", "//_shelter/x"] {
        let answer = s.refused(get(path, "")).await;
        assert_eq!(page_of(&answer), ("404", "Not found"), "{path}");
    }
    let answer = s
        .refused(request("TRACE", "/", "Connection: close\r\n"))
        .await;
    assert_eq!(status(&answer), "405");
    assert!(has(
        &answer,
        "allow: GET, HEAD, POST, PUT, PATCH, DELETE, OPTIONS"
    ));
    let connect = format!("CONNECT {HOST} HTTP/1.1\r\nHost: {HOST}\r\nConnection: close\r\n\r\n");
    assert_eq!(status(&s.refused(connect).await), "405");
}

#[tokio::test]
async fn the_body_alone_says_how_long_it_is() {
    let s = Served::new(true).await;
    let close = "Connection: close\r\n";
    let chunks = "3\r\nabc\r\n2;x=y\r\nde\r\n0\r\nX-Trailer: 1\r\n\r\n";
    let plain = "3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n";
    let chunked = "transfer-encoding: chunked";
    for (method, headers, body, says, gets) in [
        (
            "POST",
            "Content-Length: 5\r\n",
            "abcde",
            "content-length: 5",
            "abcde",
        ),
        (
            "GET",
            "Content-Length: 5\r\n",
            "abcde",
            "content-length: 5",
            "abcde",
        ),
        ("POST", "Content-Length: 0\r\n", "", "content-length: 0", ""),
        ("POST", "", "", "content-length: 0", ""),
        (
            "POST",
            "Transfer-Encoding: chunked\r\nTrailer: X-Trailer\r\n",
            chunks,
            chunked,
            plain,
        ),
        (
            "GET",
            "Transfer-Encoding: chunked\r\n",
            chunks,
            chunked,
            plain,
        ),
        // The one that hyper goes by, and no trace of the other.
        (
            "POST",
            "Content-Length: 3\r\nTransfer-Encoding: chunked\r\n",
            chunks,
            chunked,
            plain,
        ),
        (
            "POST",
            "Transfer-Encoding: chunked\r\nContent-Length: 3\r\n",
            chunks,
            chunked,
            plain,
        ),
    ] {
        let mut client = s
            .ask(request(method, "/", &format!("{close}{headers}")) + body)
            .await;
        let mut program = s.program().await;
        let head = read_head(&mut program).await;
        let lengths: Vec<String> = (head.split("\r\n").map(lower))
            .filter(|line| line.starts_with("content-length:") || line.starts_with("transfer-"))
            .collect();
        assert_eq!(lengths, [says], "{method} {headers}");
        assert!(!head.to_lowercase().contains("trailer"), "{head}");
        if says == chunked {
            // In whatever pieces.
            let mut got = read_until(&mut program, b"0\r\n\r\n").await;
            got = got.replace("5\r\nabcde\r\n", "3\r\nabc\r\n2\r\nde\r\n");
            assert_eq!(got, gets);
        } else if !gets.is_empty() {
            assert_eq!(read_until(&mut program, gets.as_bytes()).await, gets);
        }
        program.write_all(OK.as_bytes()).await.unwrap();
        assert_eq!(status(&read_all(&mut client).await), "200");
    }
    // Nobody can tell what these mean.
    for headers in [
        "Content-Length: 5\r\nContent-Length: 6\r\n",
        "Content-Length: 5, 6\r\n",
        "Content-Length: -1\r\n",
        "Transfer-Encoding: gzip\r\n",
        "Transfer-Encoding: chunked, x\r\n",
    ] {
        let answer = s
            .refused(request("POST", "/", &format!("{close}{headers}")) + "abcdef")
            .await;
        assert_eq!(status(&answer), "400", "{headers}");
    }
    // The app would take compressed bytes for the body.
    for headers in [
        "Transfer-Encoding: gzip, chunked\r\n",
        "Transfer-Encoding: gzip\r\nTransfer-Encoding: chunked\r\n",
    ] {
        let asked = request("POST", "/", &format!("{close}{headers}")) + chunks;
        assert_eq!(status(&s.refused(asked).await), "501", "{headers}");
    }
    // It breaks only once the app has the head.
    let asked = request("POST", "/", "Transfer-Encoding: chunked\r\n");
    let mut client = s.ask(asked).await;
    let mut program = s.program().await;
    read_head(&mut program).await;
    client.write_all(b"zz\r\n").await.unwrap();
    let text = "The body of the request is not valid.";
    assert_eq!(page_of(&read_page(&mut client).await), ("400", text));
}

#[tokio::test]
async fn a_client_that_expects_a_100_gets_it_only_if_the_app_does() {
    let s = Served::new(false).await;
    let pass = s.sign_in().await;
    let upload = |headers: &str| {
        let headers = format!("Connection: close\r\nExpect: 100-continue\r\n{headers}");
        request("POST", "/", &headers)
    };
    for (headers, refusal) in [
        ("Content-Length: 5\r\n".to_owned(), "401"),
        (
            format!("Content-Length: 5\r\nCookie: {pass}\r\nOrigin: https://evil.example\r\n"),
            "403",
        ),
        (
            format!("Content-Length: {}\r\nCookie: {pass}\r\n", 64 * MIB + 1),
            "413",
        ),
    ] {
        let (_, answer) = s.refused_upload(upload(&headers)).await;
        assert_eq!(status(&answer), refusal);
    }
    assert_eq!(s.apps.starts(), 0);
    // The body never comes, which nobody waits for all day.
    let (mut client, _) = s.refused_upload(upload("Content-Length: 5\r\n")).await;
    assert_eq!(hurried(read_all_slowly(&mut client)).await, "");

    let mut client = s
        .ask(upload(&format!("Content-Length: 5\r\nCookie: {pass}\r\n")))
        .await;
    let mut program = s.program().await;
    let head = read_head(&mut program).await;
    assert!(!head.to_lowercase().contains("expect"), "{head}");
    assert_eq!(
        read_head(&mut client).await,
        "HTTP/1.1 100 Continue\r\n\r\n"
    );
    client.write_all(b"abcde").await.unwrap();
    assert_eq!(read_until(&mut program, b"abcde").await, "abcde");
    program.write_all(OK.as_bytes()).await.unwrap();
    assert_eq!(status(&read_all(&mut client).await), "200");
}

const HOPS: &str = "Connection: X-Mine\r\nX-Mine: 1\r\nKeep-Alive: 5\r\nProxy-Authenticate: a\r\n\
                    Trailer: x\r\nUpgrade: h2c\r\nTE: x\r\n";
const ORDERS: &str = "X-Accel-Redirect: /internal\r\nX-Accel-Buffering: yes\r\nX-Sendfile: /etc/passwd\r\n\
                      X-Reproxy-URL: http://x\r\nClear-Site-Data: \"cookies\"\r\n";
const FRAMES: &str = "Cache-Control: public, max-age=9\r\nX-Frame-Options: ALLOWALL\r\nReferrer-Policy: unsafe-url\r\n\
                      Cross-Origin-Resource-Policy: cross-origin\r\nX-Robots-Tag: all\r\n";

#[tokio::test]
async fn the_client_gets_the_answer_and_no_orders_to_shelter() {
    let s = Served::new(true).await;
    let ask = get("/", "");
    let (nosniff, private) = (
        "x-content-type-options: nosniff",
        "cache-control: private, no-cache",
    );
    for (headers, kept) in [
        ("", &[private, nosniff][..]),
        (HOPS, &[private, nosniff]),
        (ORDERS, &[private, nosniff]),
        (
            "Set-Cookie: a=1; Path=/\r\nSet-Cookie: __Host-shelter-site=x; Path=/\r\n\
             Set-Cookie:  __Host-shelter-state =x\r\nSet-Cookie: =__Host-shelter-site=x\r\n\
             Set-Cookie: \t= __Host-shelter-site=x\r\nSet-Cookie: shelter-site=1\r\nSet-Cookie: b=2\r\n",
            &[
                private,
                "set-cookie: a=1; Path=/",
                "set-cookie: b=2",
                "set-cookie: shelter-site=1",
                nosniff,
            ],
        ),
        (
            "X-Content-Type-Options: other\r\nETag: \"1\"\r\nServer: mine\r\n",
            &[
                private,
                "etag: \"1\"",
                "server: mine",
                "x-content-type-options: other",
            ],
        ),
        (
            FRAMES,
            &[
                "cache-control: public, max-age=9",
                "cross-origin-resource-policy: cross-origin",
                "referrer-policy: unsafe-url",
                nosniff,
                "x-frame-options: ALLOWALL",
                "x-robots-tag: all",
            ],
        ),
        // Shelter's own answers have a meaning for this one.
        (
            "Cache-Control: private, max-age=31536000, immutable\r\n",
            &[
                "cache-control: private, max-age=31536000, immutable",
                nosniff,
            ],
        ),
    ] {
        assert_eq!(s.answered(&ask, headers).await, kept, "{headers}");
    }

    // A preview never gets into a search engine.
    make_preview(&s.state, s.environment).await;
    let ask = ask.replace(HOST, PREVIEW);
    let got = s.answered(&ask, FRAMES).await;
    assert!(got.contains(&"x-robots-tag: noindex".to_owned()), "{got:?}");
    assert!(got.contains(&"cache-control: public, max-age=9".to_owned()));
}

#[tokio::test]
async fn an_app_for_some_cannot_open_itself_to_others() {
    let s = Served::new(false).await;
    let ask = get("/", &format!("Cookie: {}; a=1\r\n", s.sign_in().await));
    let (got, _) = s.exchange(&ask, OK).await;
    assert!(
        has(&got, "cookie: a=1") && !got.contains("shelter-site"),
        "{got}"
    );
    let headers = |caching: &'static str| {
        [
            caching,
            "cross-origin-resource-policy: same-origin",
            "referrer-policy: same-origin",
            "x-content-type-options: nosniff",
            "x-frame-options: SAMEORIGIN",
            "x-robots-tag: noindex",
        ]
    };
    let no_cache = headers("cache-control: private, no-cache");
    assert_eq!(s.answered(&ask, "").await, no_cache);
    assert_eq!(s.answered(&ask, FRAMES).await, no_cache);
    let stores = "Cache-Control: public\r\nCache-Control: max-age=1, No-Store\r\n";
    let no_store = headers("cache-control: private, no-store");
    assert_eq!(s.answered(&ask, stores).await, no_store);
}

/// Sends all of an upload of `size` bytes first, as many clients do, and then reads.
async fn upload(client: &mut TcpStream, size: usize) -> std::io::Result<()> {
    let piece = vec![b'x'; MIB];
    for _ in 0..size / MIB {
        client.write_all(&piece).await?;
    }
    Ok(())
}

#[tokio::test]
async fn an_early_answer_to_an_upload_is_not_lost() {
    let s = Served::new(false).await;
    let head = |size: usize| request("POST", "/", &format!("Content-Length: {size}\r\n"));
    // Shelter's own.
    let mut client = s.ask(head(64 * MIB)).await;
    upload(&mut client, 64 * MIB).await.unwrap();
    assert_eq!(status(&read_page(&mut client).await), "401");
    client.write_all(get("/", "").as_bytes()).await.unwrap();
    assert_eq!(status(&read_all(&mut client).await), "401");
    // It doesn't read for ever.
    let (mut client, _) = s.refused_upload(head(80 * MIB)).await;
    let sent = async {
        upload(&mut client, 80 * MIB).await?;
        client.write_all(get("/", "").as_bytes()).await
    };
    let _ = sent.await;
    assert_eq!(read_all(&mut client).await, "");

    // The one of an app that reads no more, and closes its connection.
    let s = Served::new(true).await;
    for end in [true, false] {
        let mut client = s.ask(head(10 * MIB)).await;
        let mut program = s.program().await;
        read_head(&mut program).await;
        let answer = b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 2\r\n\r\nno";
        program.write_all(answer).await.unwrap();
        let program = Some(program).filter(|_| !end);
        upload(&mut client, 10 * MIB).await.unwrap();
        assert_eq!(page_of(&read_page(&mut client).await), ("401", "no"));
        client.write_all(get("/", "").as_bytes()).await.unwrap();
        let mut next = s.program().await;
        read_head(&mut next).await;
        next.write_all(OK.as_bytes()).await.unwrap();
        assert_eq!(status(&read_all(&mut client).await), "200");
        drop(program);
    }
}

#[tokio::test]
async fn an_app_may_answer_after_it_stopped_reading() {
    let s = Served::new(true).await;
    let ask = request("POST", "/", "Content-Length: 10485760\r\n");
    let mut client = s.ask(ask).await;
    let mut program = s.program().await;
    read_head(&mut program).await;
    let program = program.into_std().unwrap();
    program.shutdown(std::net::Shutdown::Read).unwrap();
    let mut program = UnixStream::from_std(program).unwrap();
    upload(&mut client, 10 * MIB).await.unwrap();
    program.write_all(OK.as_bytes()).await.unwrap();
    assert_eq!(page_of(&read_page(&mut client).await), ("200", "ok"));
}

#[tokio::test]
async fn answers_have_the_body_that_the_app_gave() {
    let s = Served::new(true).await;
    let chunked = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nTrailer: X-T\r\n\r\n2\r\nok\r\n0\r\nX-T: 1\r\n\r\n";
    for (method, answer, wanted, length, body) in [
        ("GET", OK, "200", Some("2"), "ok"),
        ("GET", chunked, "200", None, "2\r\nok\r\n0\r\n\r\n"),
        (
            "GET",
            "HTTP/1.1 200 OK\r\n\r\nok",
            "200",
            None,
            "2\r\nok\r\n0\r\n\r\n",
        ),
        // A length next to another framing says nothing.
        (
            "GET",
            "HTTP/1.1 200 OK\r\nContent-Length: 9\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n",
            "200",
            None,
            "2\r\nok\r\n0\r\n\r\n",
        ),
        (
            "HEAD",
            "HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\n",
            "200",
            Some("7"),
            "",
        ),
        (
            "GET",
            "HTTP/1.1 304 Not Modified\r\nContent-Length: 7\r\n\r\n",
            "304",
            None,
            "",
        ),
        // Nobody knows how long the answer to a `GET` is.
        ("HEAD", "HTTP/1.1 200 OK\r\n\r\n", "200", None, ""),
        (
            "HEAD",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n",
            "200",
            None,
            "",
        ),
        ("HEAD", "HTTP/1.1 304 Not Modified\r\n\r\n", "304", None, ""),
        ("GET", "HTTP/1.1 204 No Content\r\n\r\n", "204", None, ""),
        (
            "GET",
            "HTTP/1.1 418 Mine\r\nContent-Length: 0\r\n\r\n",
            "418",
            Some("0"),
            "",
        ),
        // Early hints and the like are for one connection.
        (
            "GET",
            "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 103 Early Hints\r\nLink: x\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok",
            "200",
            Some("2"),
            "ok",
        ),
    ] {
        let (_, given) = s
            .exchange(&request(method, "/", "Connection: close\r\n"), answer)
            .await;
        assert_eq!(page_of(&given), (wanted, body), "{answer}");
        let lengths = given.to_lowercase();
        let lengths = lengths
            .split("\r\n")
            .filter_map(|line| line.strip_prefix("content-length: "));
        assert_eq!(lengths.collect::<Vec<_>>(), length.as_slice(), "{answer}");
        assert!(!given.contains("X-T") && !given.contains("Link"), "{given}");
    }
}

#[tokio::test]
async fn what_is_no_answer_is_a_page_of_shelter() {
    let s = Served::new(true).await;
    let (invalid, stopped) = ("The app gave no valid answer.", "The app stopped.");
    let many = |count: usize| {
        let headers = "X-Many: 1\r\n".repeat(count - 1);
        format!("HTTP/1.1 200 OK\r\n{headers}Content-Length: 2\r\n\r\nok")
    };
    let long = |bytes: usize| {
        let rest = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nX-Long: \r\n\r\n".len();
        let value = "x".repeat(bytes - rest);
        format!("HTTP/1.1 200 OK\r\nContent-Length: 2\r\nX-Long: {value}\r\n\r\nok")
    };
    for (answer, page) in [
        ("", Some(stopped)),
        ("HTTP/1.1 200 OK\r\nX-", Some(stopped)),
        ("hello\r\n\r\n", Some(invalid)),
        ("SSH-2.0-OpenSSH_9\r\n", Some(invalid)),
        ("HTTP/1.1 200 OK\r\nBad Name: x\r\n\r\n", Some(invalid)),
        (
            "HTTP/1.1 200 OK\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\nok",
            Some(invalid),
        ),
        (
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n",
            Some(invalid),
        ),
        // Nobody asked for that.
        (
            "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n",
            Some(invalid),
        ),
        (&many(100), None),
        (&many(101), Some(invalid)),
        (&long(64 << 10), None),
        (&long((64 << 10) + 1), Some(invalid)),
    ] {
        let (_, given) = s.exchange(&get("/", ""), answer).await;
        let start = &answer[..answer.len().min(60)];
        match page {
            Some(text) => {
                assert_eq!(page_of(&given), ("502", text), "{start}");
                assert!(has(&given, "cache-control: no-store"), "{given}");
            }
            None => assert_eq!(status(&given), "200", "{start}"),
        }
    }
    // A head without end.
    let mut client = s.ask(get("/", "")).await;
    let mut program = s.program().await;
    program.write_all(b"HTTP/1.1 200 OK\r\n").await.unwrap();
    while program.write_all(b"X-More: 1\r\n").await.is_ok() {}
    assert_eq!(page_of(&read_all(&mut client).await), ("502", invalid));
}

#[tokio::test]
async fn an_answer_that_breaks_off_does_not_look_complete() {
    let s = Served::new(true).await;
    for (head, whole) in [
        ("Content-Length: 5\r\n", false),
        ("Transfer-Encoding: chunked\r\n", false),
        // Only the end of the connection ends this one.
        ("", true),
    ] {
        let mut client = s.ask(get("/", "")).await;
        let mut program = s.program().await;
        read_head(&mut program).await;
        let body = if head.starts_with('T') {
            "2\r\nab\r\n"
        } else {
            "ab"
        };
        let answer = format!("HTTP/1.1 200 OK\r\n{head}\r\n{body}");
        program.write_all(answer.as_bytes()).await.unwrap();
        let mut given = read_until(&mut client, b"ab").await;
        drop(program);
        given += &read_all(&mut client).await;
        assert_eq!(given.ends_with("0\r\n\r\n"), whole, "{given}");
    }
    // The program ends while its answer goes on. It must not look like the end of that.
    let mut client = s.ask(get("/", "")).await;
    let mut program = s.program().await;
    program
        .write_all(b"HTTP/1.1 200 OK\r\n\r\nab")
        .await
        .unwrap();
    let mut given = read_until(&mut client, b"ab\r\n").await;
    s.end();
    given += &read_all(&mut client).await;
    assert!(!given.ends_with("0\r\n\r\n"), "{given}");
    drop(program);

    // Before there is one.
    let s = Served::new(true).await;
    let mut client = s.ask(get("/", "")).await;
    let _program = s.program().await;
    s.end();
    assert_eq!(
        page_of(&read_all(&mut client).await),
        ("502", "The app stopped.")
    );
}

#[tokio::test]
async fn pieces_go_both_ways_at_once() {
    let s = Served::new(true).await;
    let chunked = "Connection: close\r\nTransfer-Encoding: chunked\r\n";
    let mut client = s.ask(request("POST", "/", chunked)).await;
    let mut program = s.program().await;
    read_head(&mut program).await;
    client.write_all(b"3\r\none\r\n").await.unwrap();
    assert_eq!(read_until(&mut program, b"one\r\n").await, "3\r\none\r\n");
    let head = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: 1\n\n";
    program.write_all(head).await.unwrap();
    read_until(&mut client, b"data: 1\n\n\r\n").await;
    client.write_all(b"3\r\ntwo\r\n").await.unwrap();
    assert_eq!(read_until(&mut program, b"two\r\n").await, "3\r\ntwo\r\n");
    program.write_all(b"data: 2\n\n").await.unwrap();
    read_until(&mut client, b"data: 2\n\n\r\n").await;
    client.write_all(b"0\r\n\r\n").await.unwrap();
    read_until(&mut program, b"0\r\n\r\n").await;
    drop(program);
    assert_eq!(read_all(&mut client).await, "0\r\n\r\n");
}

const UPGRADE: &str = "Connection: keep-alive, Upgrade\r\nUpgrade: WebSocket\r\nSec-WebSocket-Key: k\r\n\
                       Sec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: chat\r\n";
const SWITCHED: &str = "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
                        Sec-WebSocket-Accept: a\r\nX-Accel-Redirect: x\r\nSet-Cookie: __Host-shelter-site=x\r\n\r\n";

impl Served {
    /// Both ends of a WebSocket, for a request with `headers`.
    async fn websocket(&self, headers: &str) -> (TcpStream, UnixStream) {
        let ask = request("GET", "/socket", &format!("{UPGRADE}{headers}"));
        // Clients may send at once.
        let mut client = self.ask(ask + "early").await;
        let mut program = self.program().await;
        let head = read_head(&mut program).await;
        for line in [
            "connection: Upgrade",
            "upgrade: websocket",
            "sec-websocket-key: k",
            "sec-websocket-version: 13",
            "sec-websocket-protocol: chat",
        ] {
            assert!(has(&head, line), "{line} is missing in {head}");
        }
        program
            .write_all(format!("{SWITCHED}hello").as_bytes())
            .await
            .unwrap();
        let head = read_head(&mut client).await;
        assert_eq!(status(&head), "101");
        assert!(has(&head, "sec-websocket-accept: a") && has(&head, "upgrade: websocket"));
        assert!(
            !head.contains("shelter-site") && !head.contains("accel"),
            "{head}"
        );
        assert_eq!(read_until(&mut client, b"hello").await, "hello");
        assert_eq!(read_until(&mut program, b"early").await, "early");
        for _ in 0..2 {
            client.write_all(b"\x00ping\xff").await.unwrap();
            read_until(&mut program, b"\x00ping\xff").await;
            program.write_all(b"\x00pong\xff").await.unwrap();
            read_until(&mut client, b"\x00pong\xff").await;
        }
        (client, program)
    }
}

#[tokio::test]
async fn a_websocket_carries_the_bytes_until_someone_ends_it() {
    let s = Served::new(true).await;
    let (mut client, program) = s.websocket("").await;
    drop(program);
    assert_eq!(read_all(&mut client).await, "");
    let (client, mut program) = s.websocket("Origin: https://evil.example\r\n").await;
    drop(client);
    assert_eq!(read_all(&mut program).await, "");
    // The app may refuse, or answer something else.
    let ask = request("GET", "/", UPGRADE);
    let refusal = "HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 2\r\n\r\nno";
    let mut client = s.ask(&ask).await;
    let mut program = s.program().await;
    read_head(&mut program).await;
    program.write_all(refusal.as_bytes()).await.unwrap();
    let answer = read_until(&mut client, b"\r\n\r\nno").await;
    assert_eq!(page_of(&answer), ("403", "no"));
    let mut client = s.ask(&ask).await;
    let mut program = s.program().await;
    read_head(&mut program).await;
    let other = SWITCHED.replace("websocket", "h2c");
    program.write_all(other.as_bytes()).await.unwrap();
    let answer = read_until(&mut client, b"answer.").await;
    assert_eq!(status(&answer), "502");

    // It ends with the app.
    let (mut client, program) = s.websocket("").await;
    s.end();
    assert_eq!(read_all(&mut client).await, "");
    drop(program);
    // And with the server.
    let s = Served::new(true).await;
    let (mut client, _program) = s.websocket("").await;
    let stream = get("/", "");
    let mut reader = s.ask(stream).await;
    let mut streams = s.program().await;
    streams
        .write_all(b"HTTP/1.1 200 OK\r\n\r\nab")
        .await
        .unwrap();
    let mut given = read_until(&mut reader, b"ab\r\n").await;
    close(&s.state).await;
    assert_eq!(read_all(&mut client).await, "");
    given += &read_all(&mut reader).await;
    assert!(!given.ends_with("0\r\n\r\n"), "{given}");
}

/// Closes the port of a server, as far as its requests notice that.
async fn close(state: &AppState) {
    let background = state.background.clone();
    background.stop();
    let server = async {
        background.closed().await;
        anyhow::Ok(())
    };
    let signals = Signals::new().unwrap();
    let served = background.serve(server, signals, Duration::from_secs(10));
    served.await.unwrap();
}

#[tokio::test]
async fn whoever_loses_the_right_loses_the_connection() {
    let s = Served::new(false).await;
    let cookie = format!("Cookie: {}\r\n", s.sign_in().await);
    let (mut client, _program) = s.websocket(&cookie).await;
    let mut reader = s.ask(get("/", &cookie)).await;
    let mut stream = s.program().await;
    stream
        .write_all(b"HTTP/1.1 200 OK\r\n\r\nab")
        .await
        .unwrap();
    let mut given = read_until(&mut reader, b"ab\r\n").await;
    pass(Duration::from_secs(31)).await;
    // Still there after checks that passed.
    tokio::time::sleep(Duration::from_millis(100)).await;
    client.write_all(b"more").await.unwrap();
    // One that the app has not answered yet.
    let mut waits = s.ask(get("/", &cookie)).await;
    let _silent = s.program().await;
    s.sql("UPDATE projects SET owner_id = (SELECT id FROM users WHERE id <> owner_id LIMIT 1), visibility = 'private'")
        .await;
    s.sql("DELETE FROM project_collaborators").await;
    // Nothing flows meanwhile.
    hurried(async {
        assert_eq!(read_all_slowly(&mut client).await, "");
        given += &read_all_slowly(&mut reader).await;
        assert!(!given.ends_with("0\r\n\r\n"), "{given}");
        assert_eq!(status(&read_all_slowly(&mut waits).await), "502");
    })
    .await;
}

/// [`read_all`] without a limit, for work in [`hurried`].
async fn read_all_slowly(from: &mut TcpStream) -> String {
    let mut text = Vec::new();
    let _ = from.read_to_end(&mut text).await;
    String::from_utf8_lossy(&text).into_owned()
}

#[tokio::test]
async fn neighbours_and_outsiders_start_nothing() {
    let s = Served::new(false).await;
    let pass = s.sign_in().await;
    // Without the right to open it, only a page load leads to the sign-in.
    for method in ["GET", "HEAD", "POST", "PUT", "OPTIONS", "TRACE", "BREW"] {
        for host in [HOST, "none.sites.test", "www.other.test"] {
            let ask = request(method, "/", "Connection: close\r\n").replace(HOST, host);
            let answer = s.refused(ask).await;
            assert_eq!(status(&answer), "401", "{method} {host}");
        }
    }
    assert_eq!(status(&s.refused(get("/", PAGE)).await), "303");
    assert_eq!(
        status(
            &s.refused(request("GET", "/", &UPGRADE.replace("keep-alive", "close")))
                .await
        ),
        "401"
    );

    let own = "Origin: https://web.sites.test\r\n";
    let same = "Sec-Fetch-Site: same-origin\r\nSec-Fetch-Mode: cors\r\nSec-Fetch-Dest: empty\r\n";
    let neighbour = same.replace("same-origin", "same-site");
    let post = "POST";
    for (method, headers, reaches) in [
        ("GET", String::new(), true),
        ("GET", PAGE.to_owned(), true),
        ("GET", PAGE.replace("none", "cross-site"), true),
        ("GET", neighbour.clone(), false),
        (post, neighbour, false),
        (post, PAGE.replace("none", "same-site"), false),
        (post, own.to_owned(), true),
        (post, format!("{own}{same}"), true),
        // Browsers without `Sec-Fetch` headers, and WebSockets.
        (
            post,
            "Origin: https://other.sites.test\r\n".to_owned(),
            false,
        ),
        (post, "Origin: http://web.sites.test\r\n".to_owned(), false),
        (
            post,
            "Origin: https://web.sites.test:8443\r\n".to_owned(),
            false,
        ),
        (
            post,
            "Origin: https://web.sites.test.evil.example\r\n".to_owned(),
            false,
        ),
        (
            post,
            format!("{own}Origin: https://other.sites.test\r\n"),
            false,
        ),
        (post, "Origin: null\r\n".to_owned(), false),
        (post, format!("Origin: null\r\n{same}"), true),
        (
            "GET",
            format!("{UPGRADE}Origin: https://other.sites.test\r\n"),
            false,
        ),
        ("GET", format!("{UPGRADE}{own}"), true),
    ] {
        let mut more = format!("Cookie: {pass}\r\n{headers}");
        if !headers.contains("Connection:") {
            more += "Connection: close\r\n";
        }
        let mut client = s.ask(request(method, "/", &more)).await;
        if reaches {
            let mut program = s.program().await;
            read_head(&mut program).await;
            let answer = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
            program.write_all(answer.as_bytes()).await.unwrap();
            assert_eq!(
                status(&read_until(&mut client, b"ok").await),
                "200",
                "{headers}"
            );
        } else {
            assert_eq!(status(&read_head(&mut client).await), "403", "{headers}");
            assert!(s.next_program().is_none());
        }
    }
    assert_eq!(s.apps.starts(), 1);
    // A worker could show pages after the reader lost the right.
    let worker = format!("Cookie: {pass}\r\nService-Worker: script\r\n");
    let answer = s.refused(get("/worker.js", &worker)).await;
    assert!(
        answer.contains("self.registration.unregister()"),
        "{answer}"
    );

    // One that everyone may open looks after itself, also with a worker.
    let s = Served::new(true).await;
    let foreign =
        "Origin: https://evil.example\r\nSec-Fetch-Site: cross-site\r\nService-Worker: script\r\n";
    let (got, _) = s
        .exchange(
            &request(post, "/", &format!("Connection: close\r\n{foreign}")),
            OK,
        )
        .await;
    assert!(has(&got, "origin: https://evil.example"), "{got}");
    make_preview(&s.state, s.environment).await;
    let ask = get("/worker.js", "Service-Worker: script\r\n").replace(HOST, PREVIEW);
    assert!(s.refused(ask).await.contains("unregister()"));
}

#[tokio::test]
async fn a_visitor_learns_that_the_app_is_not_there() {
    // It starts, and a page asks again soon.
    let s = Served::new(true).await;
    s.apps.behave(Behaviour {
        boot: Duration::from_secs(70),
        ..Behaviour::default()
    });
    let starting = hurried(s.refused(get("/", PAGE))).await;
    assert_eq!(page_of(&starting), ("503", "Starting…"));
    assert!(has(&starting, "refresh: 2"), "{starting}");
    // Anything else waits.
    let mut client = s.ask(request("POST", "/", "Connection: close\r\n")).await;
    let mut program = hurried(s.program()).await;
    read_head(&mut program).await;
    program.write_all(OK.as_bytes()).await.unwrap();
    assert_eq!(status(&read_all(&mut client).await), "200");
    assert_eq!(s.apps.starts(), 1);

    let s = Served::new(true).await;
    s.apps.behave(Behaviour {
        broken: true,
        ..Behaviour::default()
    });
    for headers in [PAGE, ""] {
        let answer = s.refused(get("/", headers)).await;
        let text = "The app doesn't start. Try again later.";
        assert_eq!(page_of(&answer), ("503", text));
        assert!(has(&answer, "retry-after: 2"), "{answer}");
    }

    // The option was taken away.
    let mut state = s.state.clone();
    state.apps = None;
    let sites = site_listener::router(state, domains(), TrustedProxies::default());
    for method in ["GET", "POST"] {
        let reply = send(&sites, method, "/", &[("host", HOST)], Body::empty()).await;
        assert_eq!(
            &reply.expect(StatusCode::NOT_FOUND)[..],
            b"This server runs no apps."
        );
    }
}

#[tokio::test]
async fn a_full_server_says_so() {
    let s = Served::new(true).await;
    // Another app has the only place, and a visitor.
    let files = [("index.html", file(b"a file"))];
    put_site(&s.state, "alice/other", Public, "other", &files).await;
    s.sql("UPDATE site_deployments SET app = '{\"command\":[\"bin/app\"],\"port\":8080,\"health\":null}'")
        .await;
    let _client = s.ask(get("/", "").replace(HOST, "other.sites.test")).await;
    let _program = s.program().await;
    let answer = s.refused(get("/", "")).await;
    let text = "All places for apps are taken. Try again soon.";
    assert_eq!(page_of(&answer), ("503", text));
}

#[tokio::test]
async fn a_request_has_64_mib_at_most() {
    let s = Served::new(true).await;
    let mut most = vec![b'x'; 64 * MIB];
    let known = |size: usize| {
        let headers = format!("Connection: close\r\nContent-Length: {size}\r\n");
        request("POST", "/", &headers)
    };
    let too_large = "The request is too large. The limit is 64 MiB.";
    let (_, answer) = s.refused_upload(known(64 * MIB + 1)).await;
    assert_eq!(page_of(&answer), ("413", too_large));
    for (over, wanted) in [(false, "200"), (true, "413")] {
        if over {
            most.push(b'x');
        }
        let chunked = "Connection: close\r\nTransfer-Encoding: chunked\r\n";
        let mut client = s.ask(request("POST", "/", chunked)).await;
        let mut program = s.program().await;
        let (mut reads, mut writes) = client.split();
        let send = async {
            let size = format!("{:x}\r\n", most.len());
            let _ = writes.write_all(size.as_bytes()).await;
            let _ = writes.write_all(&most).await;
            let _ = writes.write_all(b"\r\n0\r\n\r\n").await;
        };
        let serve = async {
            read_head(&mut program).await;
            let mut buffer = vec![0; MIB];
            let mut last = Vec::new();
            loop {
                let size = program.read(&mut buffer).await.unwrap();
                last.extend_from_slice(&buffer[size.saturating_sub(7)..size]);
                last.drain(..last.len().saturating_sub(7));
                if size == 0 || last.ends_with(b"\r\n0\r\n\r\n") {
                    break;
                }
            }
            let _ = program.write_all(OK.as_bytes()).await;
        };
        let answer = async { read_until(&mut reads, b"\r\n\r\n").await };
        let ((), (), answer) = tokio::join!(send, serve, answer);
        assert_eq!(status(&answer), wanted);
    }
}

#[tokio::test]
async fn nobody_waits_for_ever() {
    let s = Served::new(true).await;
    // For the app.
    let mut client = s.ask(get("/", "")).await;
    let _program = s.program().await;
    pass(Duration::from_secs(59)).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    let mut byte = [0];
    let early = tokio::time::timeout(Duration::from_millis(20), client.read(&mut byte)).await;
    assert!(early.is_err());
    pass(Duration::from_secs(2)).await;
    let answer = read_all(&mut client).await;
    assert_eq!(page_of(&answer), ("504", "The app took too long."));

    // For the client, whose slow upload is not the fault of the app.
    let upload = "Connection: close\r\nContent-Length: 5\r\n";
    let mut client = s.ask(request("POST", "/", upload)).await;
    let mut program = s.program().await;
    read_head(&mut program).await;
    for _ in 0..3 {
        client.write_all(b"a").await.unwrap();
        read_until(&mut program, b"a").await;
        pass(Duration::from_secs(55)).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    pass(Duration::from_secs(6)).await;
    let answer = read_all(&mut client).await;
    assert_eq!(page_of(&answer), ("408", "The request took too long."));

    // A client that takes nothing of a long answer.
    let client = s.ask(get("/", "")).await;
    let mut program = s.program().await;
    read_head(&mut program).await;
    program.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
    // The same through a WebSocket.
    let socket = s.websocket("").await;
    let piece = vec![b'x'; 64 << 10];
    let fill = async |mut program: UnixStream| while program.write_all(&piece).await.is_ok() {};
    hurried(async { tokio::join!(fill(program), fill(socket.1)) }).await;
    drop((client, socket.0));
}

#[tokio::test]
async fn one_client_has_32_requests_at_once() {
    let s = Served::new(true).await;
    let mut open = Vec::new();
    for at in 0..32 {
        let client = if at % 2 == 0 {
            s.websocket("").await
        } else {
            let client = s.ask(get("/", "")).await;
            (client, s.program().await)
        };
        open.push(client);
    }
    let answer = hurried(s.refused(get("/", ""))).await;
    assert_eq!(page_of(&answer), ("503", "Too many requests at once"));
    // Others still have room, and so has this one after an end.
    let other = get("/", "X-Forwarded-For: 192.0.2.9\r\n");
    let (_, answer) = s.exchange(&other, OK).await;
    assert_eq!(status(&answer), "200");
    open.truncate(31);
    let (_, answer) = s.exchange(&get("/", ""), OK).await;
    assert_eq!(status(&answer), "200");
    // The program of a WebSocket may not notice that the client left.
    open.push((s.ask(get("/", "")).await, s.program().await));
    let (client, _program) = open.swap_remove(0);
    drop(client);
    tokio::time::sleep(Duration::from_millis(50)).await;
    pass(Duration::from_secs(11)).await;
    let (_, answer) = s.exchange(&get("/", ""), OK).await;
    assert_eq!(status(&answer), "200");
}

#[tokio::test]
async fn an_app_has_100_requests_at_once_and_all_have_512() {
    let s = Served::with(true, 6).await;
    let files = [("index.html", file(b"a file"))];
    for label in ["b", "c", "d", "e", "f"] {
        let path = format!("alice/{label}");
        put_site(&s.state, &path, Public, label, &files).await;
    }
    s.sql(
        "UPDATE site_deployments SET app = '{\"command\":[\"bin/app\"],\"port\":8080,\"health\":null}',
            store_path = '/nix/store/754mnxiiif3q5jm5qvczm0a0d50bp9zf-app'",
    )
    .await;
    s.apps.behave(Behaviour {
        boot: Duration::from_secs(3600),
        ..Behaviour::default()
    });
    let mut asked = JoinSet::new();
    let ask = |set: &mut JoinSet<(String, bool)>, label: &str| {
        let client = format!("192.0.2.{}", set.len() / 30);
        let request = Request::get("/")
            .header("host", format!("{label}.sites.test"))
            .header("x-forwarded-for", client)
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 1))));
        let answer = s
            .sites
            .clone()
            .oneshot(request.body(Body::empty()).unwrap());
        set.spawn(async {
            let answer = answer.await.unwrap();
            assert_eq!(answer.status(), StatusCode::SERVICE_UNAVAILABLE);
            let refresh = answer.headers().contains_key(header::REFRESH);
            let text = to_bytes(answer.into_body(), 1000).await.unwrap();
            (String::from_utf8(text.to_vec()).unwrap(), refresh)
        });
    };
    let full = ("Too many requests at once".to_owned(), false);
    let start = Instant::now();
    for _ in 0..101 {
        ask(&mut asked, "web");
    }
    assert_eq!(hurried(asked.join_next()).await.unwrap().unwrap(), full);
    for at in 0..413 {
        ask(&mut asked, ["b", "c", "d", "e", "f"][at / 90]);
    }
    assert_eq!(hurried(asked.join_next()).await.unwrap().unwrap(), full);
    assert_eq!(asked.len(), 512);
    // All others wait for their app, for 90 seconds.
    assert!(start.elapsed() < Duration::from_secs(80));
    let starting = ("Starting…".to_owned(), false);
    assert_eq!(hurried(asked.join_next()).await.unwrap().unwrap(), starting);
    assert!(start.elapsed() >= Duration::from_secs(90));
}
