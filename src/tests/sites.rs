//! The hosted sites ([`crate::server::site_listener`]): which host gets which site, and each answer.

use std::net::SocketAddr;
use std::time::Duration;

use sea_orm::DatabaseConnection;
use treat::assets::sqlx;
use treat::axum::Router;
use treat::axum::body::Body;
use treat::axum::extract::{ConnectInfo, Request};
use treat::axum::http::{StatusCode, header};
use treat::axum::response::Response;

use super::visibility::set_visibility;
use super::{TestStore, create_project, execute, hurried, noise, pass, row, send, server};
use crate::AppState;
use crate::server::client_address::TrustedProxies;
use crate::server::enums::ProjectVisibility::{self, Members, Private, Public};
use crate::server::nar::testing::{directory, file, link, nar};
use crate::server::project::Limits;
use crate::server::query::scalar;
use crate::server::site_files::Index;
use crate::server::site_listener::{self, Domains};
use crate::server::visitors::PIECE;

const STORE_PATH: &str = "/nix/store/754mnxiiif3q5jm5qvczm0a0d50bp9zf-site";
const PRODUCTION: &str = "web-k3f9x2ab7q.sites.test";
pub(super) const PREVIEW: &str = "web-7-k3f9x2ab7q.previews.test";
const UNKNOWN: &str = "No site at this address.";

pub(crate) fn domains() -> Domains {
    Domains::new(
        "previews.test".to_owned(),
        "sites.test".to_owned(),
        "https://shelter.example",
    )
    .unwrap()
}

/// The proxy at 10.0.0.1.
pub(super) fn proxies() -> TrustedProxies {
    TrustedProxies::parse(&["10.0.0.1".to_owned()]).unwrap()
}

/// Stores a site with `files`, whose names are sorted, in the project at `path`, which it creates with
/// `visibility`, and puts it online in production with `label`. Gives the ID of the environment.
pub(crate) async fn put_site(
    state: &AppState,
    path: &str,
    visibility: ProjectVisibility,
    label: &str,
    files: &[(&str, Vec<u8>)],
) -> i64 {
    create_project(&super::router(state.clone()), path).await;
    set_visibility(state, path, visibility).await;
    host(state, path, label, files).await
}

/// [`put_site`] of a project that exists.
pub(super) async fn host(
    state: &AppState,
    path: &str,
    label: &str,
    files: &[(&str, Vec<u8>)],
) -> i64 {
    let project = row(state, path).await.id;
    let nar = nar(directory(files));
    let size = nar.len() as u64;
    let index = Index::read(&nar[..], size, STORE_PATH, "site").unwrap();
    let storage = state.registry.storage();
    let (tx, nar_id) = storage
        .put_site(project.storage_id(), &nar[..], size, &index)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let id = |sql: &'static str, values: Vec<sea_orm::Value>| async move {
        scalar::<i64>(&state.db, sql, values)
            .await
            .unwrap()
            .unwrap()
    };
    let environment = id(
        "INSERT INTO site_environments (project_id, label, system, created_at)
         VALUES (?, ?, 'x86_64-linux', 0) RETURNING id",
        vec![project.as_str().into(), label.into()],
    )
    .await;
    let deployment = id(
        "INSERT INTO site_deployments (environment_id, job_id, commit_id, store_path, nar_id, spa,
             private_inputs, state, created_at)
         VALUES (?, 1, 'c', 's', ?, 0, '[]', 'ready', 0) RETURNING id",
        vec![environment.into(), nar_id.into()],
    )
    .await;
    let online = "UPDATE site_environments SET active_id = ? WHERE id = ?";
    execute(&state.db, online, [deployment.into(), environment.into()]).await;
    environment
}

/// Makes the environment the preview of a new proposal of its project, with the host [`PREVIEW`].
pub(super) async fn make_preview(state: &AppState, environment: i64) {
    let alice = super::user_with_token(state, "alice", false).await;
    let author = alice.id.as_str();
    for (sql, values) in [
        (
            "INSERT INTO work_items (id, project_id, scoped_id, kind, created_at)
             SELECT 'w', project_id, 7, 'proposal', '2026-01-01T00:00:00Z'
             FROM site_environments WHERE id = ?",
            vec![environment.into()],
        ),
        (
            "INSERT INTO proposals (id, work_item_id, author_id, name, body, state, source_kind,
                 source_ref, to_bookmark, created_at, updated_at)
             VALUES ('q', 'w', ?, 'A', '', 'open', 'bookmark', 'x', 'main',
                 '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            vec![author.into()],
        ),
        (
            "UPDATE site_environments SET proposal_id = 'q', label = 'web-7-k3f9x2ab7q' WHERE id = ?",
            vec![environment.into()],
        ),
        ("UPDATE projects SET site_previews = 1", vec![]),
    ] {
        execute(&state.db, sql, values).await;
    }
}

struct Hosted {
    _store: TestStore,
    state: AppState,
    /// Shelter's own listener.
    main: Router,
    sites: Router,
    environment: i64,
}

impl Hosted {
    /// A production site at [`PRODUCTION`].
    async fn new(visibility: ProjectVisibility, files: &[(&str, Vec<u8>)]) -> Self {
        let (store, state, main) = server().await;
        let path = "alice/web";
        let environment = put_site(&state, path, visibility, "web-k3f9x2ab7q", files).await;
        Self {
            main: site_listener::refuse_sites(main, domains()),
            sites: site_listener::router(state.clone(), domains(), proxies()),
            _store: store,
            state,
            environment,
        }
    }

    fn db(&self) -> &DatabaseConnection {
        &self.state.db
    }

    async fn sql(&self, sql: &str) {
        execute(self.db(), sql, []).await;
    }

    /// The status and the text of a `GET` of `path` on `host`.
    async fn get(&self, host: &str, path: &str) -> (u16, String) {
        let reply = send(&self.sites, "GET", path, &[("host", host)], Body::empty()).await;
        let text = String::from_utf8(reply.body.to_vec()).unwrap();
        (reply.status.as_u16(), text)
    }

    /// Whether `host` answers as one without a site.
    async fn is_unknown(&self, host: &str) -> bool {
        self.get(host, "/").await == (401, "Unauthorized".to_owned())
    }
}

fn hello() -> Vec<(&'static str, Vec<u8>)> {
    vec![("index.html", file(b"hello"))]
}

#[tokio::test]
async fn each_host_gets_its_site_on_the_right_listener_only() {
    let h = Hosted::new(Public, &hello()).await;
    h.sql("UPDATE site_environments SET domain = 'www.custom.test'")
        .await;
    let healthz = "/healthz";
    let on = async |app: &Router, uri: &str, hosts: &[&str]| {
        let hosts: Vec<_> = hosts.iter().map(|host| ("host", *host)).collect();
        send(app, "GET", uri, &hosts, Body::empty())
            .await
            .status
            .as_u16()
    };
    let upper = PRODUCTION.to_uppercase();
    let (port, dot) = (format!("{PRODUCTION}:7071"), format!("{PRODUCTION}."));
    let both = format!("{PRODUCTION}.:7071");
    // The hosts, and the status of the sites' listener and of Shelter's.
    let shelter = on(&h.main, healthz, &["shelter.example"]).await;
    assert_eq!(shelter, 200);
    for (hosts, site, main) in [
        (&[PRODUCTION][..], 200, 421),
        (&[&port], 200, 421),
        (&[&dot], 200, 421),
        (&[&both], 200, 421),
        (&[&upper], 200, 421),
        (&["www.custom.test"], 200, 200),
        (&["shelter.example"], 401, 200),
        (&["127.0.0.1:7071"], 401, 200),
        (&["[::1]:7071"], 401, 200),
        (&["other.sites.test"], 401, 421),
        (&["sites.test"], 401, 421),
        (&["x.web-k3f9x2ab7q.sites.test"], 401, 421),
        // The label of a production site is none of a preview.
        (&["web-k3f9x2ab7q.previews.test"], 401, 421),
        // Only looks like it.
        (&["web-k3f9x2ab7qsites.test"], 401, 200),
        (&["web-k3f9x2ab7q.sites.test.evil.example"], 401, 200),
        (&["web-k3f9x2ab7q.sites.test.."], 401, 200),
        (&["%"], 400, 200),
        (&["user@web-k3f9x2ab7q.sites.test"], 400, 200),
        (&["web-k3f9x2ab7q.sites.test:80a"], 400, 200),
        (&[""], 400, 200),
        (&[], 400, 200),
        (&[PRODUCTION, PRODUCTION], 400, 421),
        (&["shelter.example", PRODUCTION], 400, 421),
    ] {
        assert_eq!(on(&h.sites, "/", hosts).await, site, "{hosts:?}");
        assert_eq!(on(&h.main, healthz, hosts).await, main, "{hosts:?}");
    }
    // The target of HTTP/2 has an authority.
    let target = |host: &str, path: &str| format!("http://{host}{path}");
    for (authority, hosts, site, main) in [
        (PRODUCTION, &[][..], 200, 421),
        (PRODUCTION, &[&*port], 200, 421),
        (PRODUCTION, &["shelter.example"], 400, 421),
        ("shelter.example", &[PRODUCTION], 400, 421),
        ("shelter.example", &[], 401, 200),
    ] {
        let given = on(&h.sites, &target(authority, "/"), hosts).await;
        assert_eq!(given, site, "{authority} {hosts:?}");
        let given = on(&h.main, &target(authority, healthz), hosts).await;
        assert_eq!(given, main, "{authority} {hosts:?}");
    }
    // The proxy's own headers pick nothing, and no route of Shelter is there.
    let forwarded = [
        ("host", "shelter.example"),
        ("x-forwarded-host", PRODUCTION),
    ];
    let reply = send(&h.sites, "GET", "/", &forwarded, Body::empty()).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert!(!h.is_unknown(PRODUCTION).await);
    assert_eq!(h.get(PRODUCTION, healthz).await.0, 404);
    assert_eq!(h.get("shelter.example", healthz).await.0, 401);
}

#[tokio::test]
async fn a_path_gets_the_answer_of_the_index() {
    let files = [
        ("_shelter", directory(&[("mine", file(b"hidden"))])),
        ("app.js", file(b"js")),
        ("docs", directory(&[("index.html", file(b"docs"))])),
        ("empty.txt", file(b"")),
        ("evil", directory(&[("a?b\\", directory(&hello()))])),
        ("index.html", file(b"hello")),
        ("latest", link(b"docs")),
        ("none", directory::<&str>(&[])),
    ];
    let h = Hosted::new(Public, &files).await;
    let get = async |path: &str| h.get(PRODUCTION, path).await;
    let not_found = (404, "Not found".to_owned());
    for (path, text) in [
        ("/", "hello"),
        ("/?query", "hello"),
        ("/app.js", "js"),
        ("/%61pp.js", "js"),
        ("/docs/", "docs"),
        ("/latest/", "docs"),
        ("/empty.txt", ""),
    ] {
        assert_eq!(get(path).await, (200, text.to_owned()), "{path}");
    }
    for path in [
        "/missing",
        "/none/",
        "/app.js/",
        "/../index.html",
        "/docs/../index.html",
        "/%2e%2e/index.html",
        "/docs%2findex.html",
        "/index.html%00",
        "//index.html",
        "//evil.example",
        "/%ff",
        "/_shelter",
        "/_shelter/mine",
        "/%5fshelter/mine",
        "//_shelter/mine",
    ] {
        assert_eq!(get(path).await, not_found, "{path}");
    }
    for (path, location) in [
        ("/docs", "/docs/"),
        ("/docs?to=//evil.example", "/docs/"),
        ("/evil/a%3Fb%5C", "/evil/a%3Fb%5C/"),
    ] {
        let host = [("host", PRODUCTION)];
        let reply = send(&h.sites, "GET", path, &host, Body::empty()).await;
        assert_eq!(reply.status, StatusCode::PERMANENT_REDIRECT, "{path}");
        assert_eq!(reply.headers[header::LOCATION], location);
    }
    for method in ["POST", "PUT", "DELETE", "OPTIONS", "TRACE"] {
        let host = [("host", PRODUCTION)];
        let reply = send(&h.sites, method, "/", &host, Body::empty()).await;
        assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED, "{method}");
        assert_eq!(reply.headers[header::ALLOW], "GET, HEAD");
    }

    h.sql("UPDATE site_deployments SET spa = 1").await;
    assert_eq!(get("/missing/page").await, (200, "hello".to_owned()));
    assert_eq!(get("/missing.js").await, not_found);
    assert_eq!(get("/_shelter/page").await, not_found);

    h.sql("UPDATE site_environments SET active_id = NULL").await;
    let nothing = "Nothing is deployed here yet.".to_owned();
    assert_eq!(get("/").await, (404, nothing));
}

#[tokio::test]
async fn a_site_has_its_own_page_for_what_is_missing() {
    let files = [("404.html", file(b"gone")), ("a.txt", file(b"a"))];
    let h = Hosted::new(Public, &files).await;
    let ask = [
        ("host", PRODUCTION),
        ("range", "bytes=0-1"),
        ("if-none-match", "*"),
    ];
    let reply = send(&h.sites, "GET", "/missing", &ask, Body::empty()).await;
    assert_eq!(
        reply.headers[header::CONTENT_TYPE],
        "text/html; charset=utf-8"
    );
    assert!(!reply.headers.contains_key(header::ETAG));
    assert_eq!(&reply.expect(StatusCode::NOT_FOUND)[..], b"gone");
}

#[tokio::test]
async fn conditions_and_ranges_give_parts_of_the_file() {
    // Larger than what is sent at once, and not at the start of the NAR.
    let large = noise(3 * PIECE + 5, 7);
    let files = [
        ("a.txt", file(b"0123456789")),
        ("empty", file(b"")),
        ("large.bin", file(&large)),
        ("z", file(b"after")),
    ];
    let h = Hosted::new(Public, &files).await;
    let ask = async |method: &str, path: &str, headers: &[(&str, &str)]| {
        let headers = [&[("host", PRODUCTION)], headers].concat();
        send(&h.sites, method, path, &headers, Body::empty()).await
    };
    let whole = ask("GET", "/a.txt", &[]).await;
    let etag = whole.headers[header::ETAG].to_str().unwrap().to_owned();
    let sha256 = "84d89877f0d4041efb6bf91a16f0248f2fd573e6af05c19f96bedb9f882f7882";
    assert_eq!(etag, format!("\"{sha256}\""));
    assert_eq!(whole.headers[header::CONTENT_LENGTH], "10");
    assert_eq!(whole.headers[header::ACCEPT_RANGES], "bytes");
    assert_eq!(&whole.expect(StatusCode::OK)[..], b"0123456789");

    let weak = format!("\"x\", W/{etag}");
    for tag in [&*etag, "*", &weak] {
        for method in ["GET", "HEAD"] {
            let headers = [("if-none-match", tag), ("range", "bytes=0-1")];
            let reply = ask(method, "/a.txt", &headers).await;
            assert_eq!(reply.headers[header::ETAG], *etag);
            assert!(reply.headers.contains_key(header::CACHE_CONTROL));
            assert!(reply.expect(StatusCode::NOT_MODIFIED).is_empty());
        }
    }
    let reply = ask("GET", "/a.txt", &[("if-none-match", "\"x\"")]).await;
    reply.expect(StatusCode::OK);

    for (range, status, content_range, body) in [
        ("bytes=0-0", 206, "bytes 0-0/10", "0"),
        ("bytes=2-4", 206, "bytes 2-4/10", "234"),
        ("bytes=9-", 206, "bytes 9-9/10", "9"),
        ("bytes=0-", 206, "bytes 0-9/10", "0123456789"),
        ("bytes=-3", 206, "bytes 7-9/10", "789"),
        ("bytes=-99", 206, "bytes 0-9/10", "0123456789"),
        (
            "Bytes= 8-99999999999999999999999",
            206,
            "bytes 8-9/10",
            "89",
        ),
        // The bytes of another file in the NAR are never in reach.
        ("bytes=10-", 416, "bytes */10", ""),
        ("bytes=10-20", 416, "bytes */10", ""),
        ("bytes=18446744073709551615-", 416, "bytes */10", ""),
        (
            "bytes=18446744073709551615-18446744073709551615",
            416,
            "bytes */10",
            "",
        ),
        ("bytes=99999999999999999999999-", 416, "bytes */10", ""),
        ("bytes=-0", 416, "bytes */10", ""),
        // No range, or more than one.
        ("bytes=4-2", 200, "", "0123456789"),
        ("bytes=0-1,3-4", 200, "", "0123456789"),
        ("bytes=-", 200, "", "0123456789"),
        ("bytes=", 200, "", "0123456789"),
        ("bytes=+1-2", 200, "", "0123456789"),
        ("bytes=--1", 200, "", "0123456789"),
        ("bytes=0x1-2", 200, "", "0123456789"),
        ("lines=0-1", 200, "", "0123456789"),
        ("0-1", 200, "", "0123456789"),
    ] {
        let reply = ask("GET", "/a.txt", &[("range", range)]).await;
        let given = reply.headers.get(header::CONTENT_RANGE);
        assert_eq!(given.map_or("", |it| it.to_str().unwrap()), content_range);
        if status != 416 {
            let length = reply.headers[header::CONTENT_LENGTH].to_str().unwrap();
            assert_eq!(length, body.len().to_string(), "{range}");
        }
        let given = (reply.status.as_u16(), &reply.body[..]);
        assert_eq!(given, (status, body.as_bytes()), "{range}");
    }
    let twice = [("range", "bytes=0-1"), ("range", "bytes=0-1")];
    ask("GET", "/a.txt", &twice).await.expect(StatusCode::OK);

    let weak = format!("W/{etag}");
    for (version, status) in [
        (&*etag, 206),
        (&weak, 200),
        ("\"x\"", 200),
        ("Tue, 01 Jan 2030 00:00:00 GMT", 200),
    ] {
        let headers = [("range", "bytes=0-1"), ("if-range", version)];
        let reply = ask("GET", "/a.txt", &headers).await;
        assert_eq!(reply.status.as_u16(), status, "{version}");
    }

    let head = ask("HEAD", "/large.bin", &[("range", "bytes=0-1")]).await;
    let length = large.len().to_string();
    assert_eq!(head.headers[header::CONTENT_LENGTH], *length);
    assert!(head.expect(StatusCode::OK).is_empty());
    let reply = ask("GET", "/large.bin", &[]).await;
    assert_eq!(reply.headers[header::CONTENT_LENGTH], *length);
    assert!(reply.expect(StatusCode::OK)[..] == large[..]);
    let (first, last) = (3, 2 * PIECE);
    let range = format!("bytes={first}-{last}");
    let reply = ask("GET", "/large.bin", &[("range", &range)]).await;
    assert!(reply.expect(StatusCode::PARTIAL_CONTENT)[..] == large[first..=last]);

    let empty = ask("GET", "/empty", &[]).await;
    assert_eq!(empty.headers[header::CONTENT_LENGTH], "0");
    empty.expect(StatusCode::OK);
    let empty = ask("GET", "/empty", &[("range", "bytes=0-")]).await;
    assert_eq!(empty.headers[header::CONTENT_RANGE], "bytes */0");
    empty.expect(StatusCode::RANGE_NOT_SATISFIABLE);
}

#[tokio::test]
async fn only_what_everyone_may_open_is_online() {
    let h = Hosted::new(Public, &hello()).await;
    let set = async |visibility| set_visibility(&h.state, "alice/web", visibility).await;
    assert!(!h.is_unknown(PRODUCTION).await);
    for visibility in [Members, Private] {
        set(visibility).await;
        assert!(h.is_unknown(PRODUCTION).await);
        h.sql("UPDATE site_environments SET everyone = 1").await;
        assert!(!h.is_unknown(PRODUCTION).await);
        h.sql("UPDATE site_environments SET everyone = 0").await;
    }
    set(Public).await;
    // The private inputs of the deployment, those that a maintainer allowed, and whether it is closed.
    for (inputs, open, closed) in [
        (r#"["a"]"#, "[]", true),
        (r#"["a"]"#, r#"["a"]"#, false),
        (r#"["a", "source_fetch"]"#, r#"["a"]"#, true),
        (r#"["a"]"#, "[null]", true),
        ("[null]", "[null]", true),
        ("[]", "[]", false),
    ] {
        let set = "UPDATE site_environments SET open_inputs = ?";
        execute(h.db(), set, [open.into()]).await;
        let set = "UPDATE site_deployments SET private_inputs = ?";
        execute(h.db(), set, [inputs.into()]).await;
        let unknown = h.is_unknown(PRODUCTION).await;
        assert_eq!(unknown, closed, "{inputs} {open}");
    }
    for state in ["pending", "waiting", "failed"] {
        let set = "UPDATE site_deployments SET state = ?";
        execute(h.db(), set, [state.into()]).await;
        assert_eq!(
            h.get(PRODUCTION, "/").await.1,
            "Nothing is deployed here yet."
        );
    }
    h.sql("UPDATE site_deployments SET state = 'ready'").await;

    make_preview(&h.state, h.environment).await;
    assert!(h.is_unknown(PRODUCTION).await);
    assert_eq!(h.get(PREVIEW, "/").await, (200, "hello".to_owned()));
    // What production may allow, a preview may not.
    h.sql("UPDATE site_environments SET everyone = 1, open_inputs = '[\"a\"]'")
        .await;
    h.sql("UPDATE site_deployments SET private_inputs = '[\"a\"]'")
        .await;
    assert!(h.is_unknown(PREVIEW).await);
    h.sql("UPDATE site_deployments SET private_inputs = '[]'")
        .await;
    set(Members).await;
    assert!(h.is_unknown(PREVIEW).await);
    set(Public).await;
    h.sql("UPDATE projects SET site_previews = 0").await;
    assert!(h.is_unknown(PREVIEW).await);
    h.sql("UPDATE projects SET site_previews = 1").await;
    for (state, text) in [
        ("draft", "hello"),
        ("closed", "This preview has ended."),
        ("merged", "This preview has ended."),
        ("open", "hello"),
    ] {
        execute(h.db(), "UPDATE proposals SET state = ?", [state.into()]).await;
        assert_eq!(h.get(PREVIEW, "/").await.1, text, "{state}");
    }
}

#[tokio::test]
async fn the_headers_say_who_may_keep_and_use_an_answer() {
    let h = Hosted::new(
        Public,
        &[("app.js", file(b"js")), ("index.html", file(b"hi"))],
    )
    .await;
    let ask = async |host: &str, path: &str, more: &[(&str, &str)]| {
        let headers = [&[("host", host)], more].concat();
        send(&h.sites, "GET", path, &headers, Body::empty()).await
    };
    let worker = [("service-worker", "script")];
    let other_site = [("sec-fetch-site", "cross-site")];
    let production = ask(PRODUCTION, "/app.js", &[]).await;
    assert_eq!(
        ask(PRODUCTION, "/app.js", &worker).await.status,
        StatusCode::OK
    );
    assert_eq!(
        ask(PRODUCTION, "/app.js", &other_site).await.status,
        StatusCode::OK
    );
    assert_eq!(
        production.headers[header::CONTENT_TYPE],
        "text/javascript; charset=utf-8"
    );
    let unknown = ask("other.sites.test", "/", &[]).await;
    make_preview(&h.state, h.environment).await;
    let preview = ask(PREVIEW, "/app.js", &[]).await;
    let refused = ask(PREVIEW, "/app.js", &worker).await;
    let refused_worker = std::str::from_utf8(&refused.body).unwrap();
    assert!(refused_worker.contains("unregister()"));
    let public = "public, max-age=0, must-revalidate";
    for (reply, cache, robots, closed) in [
        (production, public, false, false),
        (preview, public, true, false),
        (refused, "private, no-store", true, false),
        (unknown, "private, no-cache", true, true),
    ] {
        let headers = &reply.headers;
        assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(headers[header::CACHE_CONTROL], cache);
        assert_eq!(headers.contains_key("x-robots-tag"), robots);
        for name in [
            "cross-origin-resource-policy",
            "x-frame-options",
            "referrer-policy",
        ] {
            assert_eq!(headers.contains_key(name), closed, "{name}");
        }
        assert!(!headers.contains_key(header::SET_COOKIE));
    }
}

/// The response with `path` of the site `label` for the client `address` behind the proxy, whose body
/// nobody has read yet.
async fn open(sites: &Router, label: &str, path: &str, address: &str) -> Response {
    let peer: SocketAddr = "10.0.0.1:1".parse().unwrap();
    let request = Request::get(path)
        .header(header::HOST, format!("{label}.sites.test"))
        .header("x-forwarded-for", address)
        .extension(ConnectInfo(peer))
        .body(Body::empty())
        .unwrap();
    tower::ServiceExt::oneshot(sites.clone(), request)
        .await
        .unwrap()
}

#[tokio::test]
async fn large_downloads_have_limits_for_a_client_a_site_and_all() {
    let (_store, state, _) = server().await;
    let files = [
        ("large", file(&vec![0; PIECE + 1])),
        ("small", file(&vec![0; PIECE])),
    ];
    let labels = ["a", "b", "c", "d", "e"];
    for label in labels {
        put_site(&state, &format!("alice/{label}"), Public, label, &files).await;
    }
    let sites = site_listener::router(state, domains(), proxies());
    let refused = async |label, address: &str| {
        let started = tokio::time::Instant::now();
        let response = hurried(open(&sites, label, "/large", address)).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()[header::RETRY_AFTER], "10");
        assert!(started.elapsed() >= Duration::from_secs(30));
    };
    let mut held = Vec::new();
    for (at, label) in labels[..4].iter().enumerate() {
        for client in 0..2 {
            let address = format!("198.51.{at}.{client}");
            for _ in 0..32 {
                let response = open(&sites, label, "/large", &address).await;
                assert_eq!(response.status(), StatusCode::OK);
                held.push(response);
            }
            if held.len() == 32 {
                // The 33rd of a client, also on another site.
                refused("b", &address).await;
            }
        }
        if held.len() == 64 {
            // The 65th of a site.
            refused(label, "203.0.113.1").await;
        }
    }
    // The 257th in all. What is small, or has no body, needs no place.
    refused("e", "203.0.113.1").await;
    let small = open(&sites, "e", "/small", "203.0.113.1").await;
    assert_eq!(small.status(), StatusCode::OK);
    let host = [("host", "e.sites.test")];
    let head = send(&sites, "HEAD", "/large", &host, Body::empty()).await;
    assert_eq!(head.status, StatusCode::OK);

    // One that is read to its end makes room for the one that waits.
    let mut waiting = Box::pin(open(&sites, "e", "/large", "203.0.113.1"));
    let early = tokio::time::timeout(Duration::from_millis(50), &mut waiting).await;
    assert!(early.is_err());
    let body = super::body_bytes(held.pop().unwrap()).await;
    assert_eq!(body.len(), PIECE + 1);
    assert_eq!(waiting.await.status(), StatusCode::OK);
}

#[tokio::test]
async fn a_page_with_100_large_files_loads_also_beside_an_idle_client() {
    let (_store, state, _) = server().await;
    let large = noise(200_000, 3);
    put_site(&state, "alice/a", Public, "a", &[("large", file(&large))]).await;
    let sites = site_listener::router(state, domains(), proxies());
    // It opens all it can and reads nothing.
    let idle = (0..100).map(|_| open(&sites, "a", "/large", "198.51.100.1"));
    let mut idle = Box::pin(futures::future::join_all(idle));
    let stuck = tokio::time::timeout(Duration::from_millis(100), &mut idle).await;
    assert!(stuck.is_err());
    let page = (0..100).map(async |_| {
        let response = open(&sites, "a", "/large", "203.0.113.1").await;
        assert_eq!(response.status(), StatusCode::OK);
        super::body_bytes(response).await == large
    });
    // Without a limit's time passing.
    let page = tokio::time::timeout(Duration::from_secs(20), futures::future::join_all(page));
    assert!(page.await.unwrap().into_iter().all(|whole| whole));
}

#[tokio::test]
async fn a_request_during_a_clean_up_gets_the_next_deployment() {
    let old = [("large", file(&vec![1; PIECE + 1]))];
    let h = Hosted::new(Public, &old).await;
    // The first answer writes to the database, which the clean-up below keeps.
    h.get(PRODUCTION, "/").await;
    let project = row(&h.state, "alice/web").await.id.storage_id();
    let storage = h.state.registry.storage();
    let next = nar(directory(&[("large", file(&vec![2; PIECE + 1]))]));
    let size = next.len() as u64;
    let index = Index::read(&next[..], size, STORE_PATH, "site").unwrap();
    let put = storage.put_site(project, &next[..], size, &index).await;
    let (mut tx, nar_id) = put.unwrap();

    let label = "web-k3f9x2ab7q";
    let ask = || open(&h.sites, label, "/large", "203.0.113.1");
    let mut held = Vec::new();
    for _ in 0..32 {
        held.push(ask().await);
    }
    // This one knows the first deployment and waits for a place.
    let mut waiting = Box::pin(ask());
    let early = tokio::time::timeout(Duration::from_millis(50), &mut waiting).await;
    assert!(early.is_err());
    let switch = "UPDATE site_deployments SET nar_id = ?";
    let switch = sqlx::query(switch).bind(&nar_id);
    switch.execute(&mut *tx).await.unwrap();
    let removed = storage.trim_sites(&mut tx, project, &[&nar_id]).await;
    assert_eq!(removed.unwrap().len(), 1);
    tx.commit().await.unwrap();
    held.clear();
    let response = waiting.await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(super::body_bytes(response).await[..] == vec![2; PIECE + 1]);

    // A project that is deleted loses its files first, whether or not their index is in memory.
    let put = storage.put_site(project, &next[..], size, &index).await;
    let (mut tx, _) = put.unwrap();
    storage.trim_sites(&mut tx, project, &[]).await.unwrap();
    tx.commit().await.unwrap();
    let new = site_listener::router(h.state.clone(), domains(), proxies());
    for sites in [&h.sites, &new] {
        let response = open(sites, label, "/large", "203.0.113.1").await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(&super::body_bytes(response).await[..], UNKNOWN.as_bytes());
    }
}

#[tokio::test]
async fn a_download_breaks_off_when_its_client_takes_nothing() {
    let store = TestStore::new().await;
    let limits = Limits::default();
    let idle = limits.visitor_idle;
    let state = store.state(limits).await;
    let files = [("large", file(&vec![0; 16 * PIECE]))];
    put_site(&state, "alice/a", Public, "a", &files).await;
    let sites = site_listener::router(state, domains(), proxies());
    let mut stalled = open(&sites, "a", "/large", "203.0.113.1")
        .await
        .into_body()
        .into_data_stream();
    let first = futures::StreamExt::next(&mut stalled).await;
    assert!(first.unwrap().is_ok());
    // The next pieces wait for this one, which is dropped only now.
    for _ in 0..4 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        pass(idle).await;
    }
    let rest: Vec<_> = futures::StreamExt::collect(stalled).await;
    assert!(rest.last().unwrap().is_err());
}
