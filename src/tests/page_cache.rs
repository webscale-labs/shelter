//! The cache of the pages of visitors, in front of pages that count their renders.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use serde_json::json;
use sha2::Digest as _;
use tokio::sync::Notify;
use treat::axum::Router;
use treat::axum::body::Body;
use treat::axum::extract::Request;
use treat::axum::http::{HeaderMap, StatusCode, header};
use treat::axum::middleware::from_fn_with_state;
use treat::axum::response::{IntoResponse as _, Response};
use treat::{IntoError as _, RequestContext};
use treat_auth::{AuthSession, AuthStore as _, SessionKey};

use super::fixture::ProjectFixture;
use super::objects::Objects;
use super::visibility::set_visibility;
use super::visitors::{all_given_back, bodies};
use super::{TestUser, body_bytes, create_project, hurried, pass, rest, send_as, update};
use crate::server::auth::Visitor;
use crate::server::enums::ProjectVisibility::{Members, Private, Public};
use crate::server::error::ApiError;
use crate::server::page_cache::{self, Fill};
use crate::server::project::Limits;
use crate::server::reads;

const PATH: &str = "alice/demo";
const PAGE: &str = "/alice/demo/flake";
const OVERVIEW: &str = "/alice/demo";
const SHARED: &str = "public, max-age=0, s-maxage=60";

/// Whether the page renders for a user: for the cache, or for that user alone.
fn of_user(request: &Request) -> bool {
    let fill = request.extensions().get::<Fill>();
    fill.map_or_else(
        || request.headers().contains_key(header::COOKIE),
        Fill::is_of_user,
    )
}

struct Pages {
    fixture: ProjectFixture,
    app: Router,
    renders: Arc<AtomicUsize>,
    /// Lets the page `?slow-visitor` go on.
    go_on: Arc<Notify>,
}

impl Pages {
    /// The pages of a public project. The query of a page says how its render goes.
    async fn new() -> Self {
        Self::with_limits(Limits::default()).await
    }

    async fn with_limits(limits: Limits) -> Self {
        let fixture = ProjectFixture::with_limits(PATH, limits).await;
        set_visibility(&fixture.state, PATH, Public).await;
        let renders = Arc::new(AtomicUsize::new(0));
        let go_on = Arc::new(Notify::new());
        let (count, may_go_on) = (renders.clone(), go_on.clone());
        let state = fixture.state.clone();
        let render = async move |request: Request| -> Response {
            let render = count.fetch_add(1, Ordering::SeqCst) + 1;
            let (parts, body) = request.into_parts();
            // As Treat does for a form.
            let form = body_bytes(Response::new(body)).await;
            let form = String::from_utf8_lossy(&form);
            let request = Request::from_parts(parts, Body::empty());
            let html = [(header::CONTENT_TYPE, "text/html; charset=utf-8")];
            let reader = request
                .headers()
                .get(header::COOKIE)
                .map(|cookie| cookie.to_str().unwrap());
            let body = format!(
                "render {render}{form}{}",
                reader
                    .map(|cookie| format!(" for {cookie}"))
                    .unwrap_or_default()
            );
            match request.uri().query().unwrap_or_default() {
                "slow" => tokio::time::sleep(Duration::from_millis(200)).await,
                "slow-visitor" if !of_user(&request) => may_go_on.notified().await,
                "reads" => {
                    let (parts, _) = request.into_parts();
                    let mut head = super::request_head(&state, &parts);
                    *head.extensions_mut() = parts.extensions;
                    head.extensions_mut().insert(state.auth.clone());
                    let context = RequestContext::for_test(head);
                    let visitor = super::guard::<Visitor>(&context, &state).await;
                    let refs = reads::project_refs(&state, visitor, PATH.into()).await;
                    assert!(refs.is_ok(), "{refs:?}");
                }
                "busy" if render > 1 => request.extensions().get::<Fill>().unwrap().fail(),
                "timeout" => {
                    let status = StatusCode::SERVICE_UNAVAILABLE;
                    let _ = ApiError::new(status, "timeout", "timed out").into_error();
                }
                // Only the page of a user knows who reads it.
                "own" if !request.headers().contains_key(header::COOKIE) => {
                    request.extensions().get::<Fill>().unwrap().fail();
                }
                "stuck" if !request.headers().contains_key(header::COOKIE) => {
                    request.extensions().get::<Fill>().unwrap().fail();
                    std::future::pending::<()>().await;
                }
                "missing" => return (StatusCode::NOT_FOUND, html, body).into_response(),
                "error" => return (StatusCode::INTERNAL_SERVER_ERROR, html, body).into_response(),
                "json" => {
                    return ([(header::CONTENT_TYPE, "application/json")], body).into_response();
                }
                "cookie" => return (html, [(header::SET_COOKIE, "a=b")], body).into_response(),
                "medium" => return (html, vec![b'x'; 1 << 20]).into_response(),
                "large" => {
                    let chunks =
                        (0..5).map(|_| Ok::<_, std::io::Error>(Bytes::from(vec![b'x'; 1 << 20])));
                    return (html, Body::from_stream(futures::stream::iter(chunks)))
                        .into_response();
                }
                "broken" => {
                    let chunks = [
                        Ok(Bytes::from("start")),
                        Err(std::io::Error::other("broken")),
                    ];
                    return (html, Body::from_stream(futures::stream::iter(chunks)))
                        .into_response();
                }
                _ => {}
            }
            (html, body).into_response()
        };
        let app = Router::new()
            .fallback(render)
            .layer(from_fn_with_state(fixture.state.clone(), page_cache::serve));
        Self {
            fixture,
            app,
            renders,
            go_on,
        }
    }

    /// The body of the page at `uri` for a visitor, and its headers.
    async fn get(&self, uri: &str) -> (String, HeaderMap) {
        let reply = send_as(&self.app, "GET", uri, None, Vec::new()).await;
        (
            String::from_utf8(reply.body.to_vec()).unwrap(),
            reply.headers,
        )
    }

    async fn body(&self, uri: &str) -> String {
        self.get(uri).await.0
    }

    /// The cookie of a new session of `user` that ends at `expires`.
    async fn session(&self, user: &TestUser, expires: i64) -> String {
        let mut id = [0; 32];
        getrandom::fill(&mut id).unwrap();
        let id = hex::encode(id);
        let store = &self.fixture.state.auth_runtime.tokens;
        let version = store.session_version(user.id.as_str()).await.unwrap();
        let session = AuthSession {
            key: SessionKey::from_bytes(sha2::Sha256::digest(&id).into()),
            user: user.id.to_string(),
            session_version: version.unwrap(),
            signed_in: 0,
            last_use: 0,
            expires: expires.try_into().unwrap(),
            methods: Vec::new(),
            user_agent: None,
            client_address: None,
        };
        store.add_session(&session).await.unwrap();
        format!("__Host-treat-auth={id}")
    }

    /// The cookie of a session of alice.
    async fn signed_in(&self) -> String {
        let end = chrono::Utc::now().timestamp() + 3600;
        self.session(&self.fixture.alice, end).await
    }

    fn renders(&self) -> usize {
        self.renders.load(Ordering::SeqCst)
    }
}

#[tokio::test]
async fn visitors_share_a_page_until_its_project_changes() {
    let pages = Pages::new().await;
    let state = &pages.fixture.state;
    let (body, headers) = pages.get(PAGE).await;
    assert_eq!(body, "render 1");
    // It keeps the headers of its render, which keep it out of shared caches.
    assert!(!headers.contains_key(header::CACHE_CONTROL));
    assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
    assert_eq!(pages.body(PAGE).await, "render 1");
    // The output for a navigation has a URL of its own.
    assert_eq!(
        pages.body("/alice/demo/flake?treat-build=x").await,
        "render 2"
    );

    let mut objects = Objects::new();
    let trunk = objects.commit_files(1, &[], "trunk", &[("a.txt", "a\n")]);
    let head = objects.commit_files(2, &[&trunk], "p", &[("a.txt", "b\n")]);
    let refs = vec![
        update("main", None, Some(&trunk)),
        update("p", None, Some(&head)),
    ];
    pages.fixture.push(objects, refs).await;
    assert_eq!(pages.body(PAGE).await, "render 3");
    let proposal = json!({ "title": "P", "source": { "bookmark": "p" } });
    let caller = &pages.fixture.alice;
    let reply = rest(
        &pages.fixture.app,
        caller,
        "POST",
        PATH,
        "proposals",
        &[],
        Some(proposal),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED);
    assert_eq!(pages.body(PAGE).await, "render 4");
    // The parent of a subproject counts what its pages show of it.
    state.live.touch("alice/demo+wiki").await;
    assert_eq!(pages.body(PAGE).await, "render 5");
    create_project(&pages.fixture.app, "alice/other").await;
    state.live.touch("alice/other").await;
    assert_eq!(pages.body(PAGE).await, "render 5");
    state.registry.caches().pages.expire();
    assert_eq!(pages.body(PAGE).await, "render 6");
    assert_eq!(pages.body(PAGE).await, "render 6");
}

#[tokio::test]
async fn the_home_page_changes_with_the_public_projects() {
    let pages = Pages::new().await;
    let state = &pages.fixture.state;
    assert_eq!(pages.body("/").await, "render 1");
    create_project(&pages.fixture.app, "alice/other").await;
    set_visibility(state, "alice/other", Members).await;
    assert_eq!(pages.body("/").await, "render 1");
    set_visibility(state, "alice/other", Public).await;
    assert_eq!(pages.body("/").await, "render 2");
    set_visibility(state, "alice/other", Private).await;
    assert_eq!(pages.body("/").await, "render 3");
}

/// The cache holds pages of visitors, for visitors, of what is public now.
#[tokio::test]
async fn nobody_else_gets_or_fills_a_page_of_visitors() {
    let pages = Pages::new().await;
    let state = &pages.fixture.state;
    assert_eq!(pages.body(PAGE).await, "render 1");
    let send = async |method: &str, uri: &str, name: header::HeaderName, value: &str| {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header(name, value);
        let request = request.body(Body::empty()).unwrap();
        tower::ServiceExt::oneshot(pages.app.clone(), request)
            .await
            .unwrap()
    };
    let session = pages.signed_in().await;
    let unprefixed = session.strip_prefix("__Host-").unwrap();
    let session = &*format!("theme=dark; {session}");
    for (method, uri, name, value) in [
        ("GET", PAGE, header::COOKIE, session),
        ("GET", PAGE, header::COOKIE, unprefixed),
        ("GET", PAGE, header::AUTHORIZATION, "Bearer x"),
        ("GET", "/", header::COOKIE, session),
        ("POST", PAGE, header::ACCEPT, "*/*"),
        ("GET", "/alice/missing", header::ACCEPT, "*/*"),
        ("GET", "/api/v1/projects/alice/demo", header::ACCEPT, "*/*"),
        ("GET", "/sign-in", header::ACCEPT, "*/*"),
    ] {
        let before = pages.renders();
        for _ in 0..2 {
            let response = send(method, uri, name.clone(), value).await;
            assert!(
                !response.headers().contains_key(header::CACHE_CONTROL),
                "{method} {uri} {value}"
            );
        }
        assert_eq!(pages.renders(), before + 2, "{method} {uri} {value}");
    }
    // Another cookie is no session.
    let before = pages.renders();
    send("GET", PAGE, header::COOKIE, "theme=dark").await;
    assert_eq!(pages.renders(), before);

    for visibility in [Members, Private] {
        set_visibility(state, PATH, visibility).await;
        let (body, headers) = pages.get(PAGE).await;
        assert_eq!(body, format!("render {}", pages.renders()));
        assert!(
            !headers.contains_key(header::CACHE_CONTROL),
            "{visibility:?}"
        );
    }
}

/// Some documents are the same for visitors and users. Their render never learns who reads them,
/// unless it fails: then a user gets a page of their own.
#[tokio::test]
async fn everyone_shares_some_documents_of_a_public_project() {
    let pages = Pages::new().await;
    let state = &pages.fixture.state;
    let session = &*pages.signed_in().await;
    let user = async |uri: &str| {
        let request = Request::builder().uri(uri).header(header::COOKIE, session);
        let request = request.body(Body::empty()).unwrap();
        let response = tower::ServiceExt::oneshot(pages.app.clone(), request)
            .await
            .unwrap();
        let headers = response.headers().clone();
        let body = body_bytes(response).await;
        (String::from_utf8(body.to_vec()).unwrap(), headers)
    };
    let shared = [
        "",
        "/code",
        "/code/main",
        "/code/main/src/a.rs",
        "/releases",
        "/releases/v1",
        "/releases/new/1",
        "/issues",
        "/issues/12",
        "/proposals",
        "/proposals/3",
        "/proposals/3/files",
        "/proposals/3/changes",
        "/wiki",
        "/wiki/latest",
        "/wiki/v1/guide/setup",
        "/changes/main",
    ];
    for page in shared {
        let uri = format!("{OVERVIEW}{page}");
        let (body, headers) = user(&uri).await;
        assert_eq!(body, format!("render {}", pages.renders()), "{page}");
        assert_eq!(headers[header::CACHE_CONTROL], SHARED, "{page}");
        assert_eq!(headers[header::AGE], "0", "{page}");
        let visitor = pages.get(&uri).await;
        assert_eq!((visitor.0, &visitor.1), (body, &headers), "{page}");

        // The output for a navigation is of its reader.
        let own = format!("{uri}?x=1&treat-build=y");
        let (body, headers) = user(&own).await;
        assert_eq!(
            body,
            format!("render {} for {session}", pages.renders()),
            "{page}"
        );
        assert!(!headers.contains_key(header::CACHE_CONTROL), "{page}");
        assert!(
            !pages.get(&own).await.1.contains_key(header::CACHE_CONTROL),
            "{page}"
        );
    }
    let own = [
        "/releases/new",
        "/issues/new",
        "/issues/new/bug",
        "/issues/1/edit",
        "/proposals/new",
        "/proposals/3/checks",
        "/proposals/3/evolution",
        "/flake",
        "/changes",
        "/compare",
        "/codes",
    ];
    for page in own {
        let (body, headers) = user(&format!("{OVERVIEW}{page}")).await;
        assert_eq!(
            body,
            format!("render {} for {session}", pages.renders()),
            "{page}"
        );
        assert!(!headers.contains_key(header::CACHE_CONTROL), "{page}");
    }

    let (body, headers) = user(&format!("{OVERVIEW}?own")).await;
    assert_eq!(body, format!("render {} for {session}", pages.renders()));
    assert!(!headers.contains_key(header::CACHE_CONTROL));

    set_visibility(state, PATH, Members).await;
    for page in shared {
        let (body, headers) = user(&format!("{OVERVIEW}{page}")).await;
        assert_eq!(
            body,
            format!("render {} for {session}", pages.renders()),
            "{page}"
        );
        assert!(!headers.contains_key(header::CACHE_CONTROL), "{page}");
    }
}

/// The browser learns with its session that it has one, and with the end of it that it has none.
#[tokio::test]
async fn the_account_cookie_follows_the_session() {
    let app = |cookie: &'static str| {
        Router::new()
            .fallback(move || async move { [(header::SET_COOKIE, cookie)] })
            .layer(treat::axum::middleware::from_fn(page_cache::hint_account))
    };
    let set = "shelter-account=1; Path=/; Max-Age=31536000; SameSite=Lax";
    let clear = "shelter-account=; Path=/; Max-Age=0; SameSite=Lax";
    for (session, hint) in [
        ("__Host-treat-auth=x; Path=/; Secure", Some(set)),
        ("treat-auth=x; Path=/", Some(set)),
        ("__Host-treat-auth=; Path=/; Max-Age=0", Some(clear)),
        ("__Host-treat-auth-signup=x; Path=/", None),
        ("other=x", None),
    ] {
        let reply = send_as(&app(session), "GET", "/", None, Vec::new()).await;
        let cookies: Vec<_> = reply.headers.get_all(header::SET_COOKIE).iter().collect();
        assert_eq!(cookies[0], session);
        assert_eq!(
            cookies.get(1).map(|value| value.to_str().unwrap()),
            hint,
            "{session}"
        );
    }
}

#[tokio::test]
async fn failed_and_other_answers_are_not_kept() {
    let pages = Pages::new().await;
    for how in ["timeout", "missing", "error", "json", "cookie", "large"] {
        let uri = format!("{PAGE}?{how}");
        let before = pages.renders();
        for _ in 0..2 {
            let (body, headers) = pages.get(&uri).await;
            assert!(!headers.contains_key(header::CACHE_CONTROL), "{how}");
            assert_eq!(body.len() == 5 << 20, how == "large", "{how}");
        }
        assert_eq!(pages.renders(), before + 2, "{how}");
    }
    let broken = Request::builder()
        .uri(format!("{PAGE}?broken"))
        .body(Body::empty())
        .unwrap();
    let broken = tower::ServiceExt::oneshot(pages.app.clone(), broken)
        .await
        .unwrap();
    assert!(
        http_body_util::BodyExt::collect(broken.into_body())
            .await
            .is_err()
    );
}

/// A read that fails keeps the page from before, but only of the same project state.
#[tokio::test]
async fn a_failed_render_leaves_the_page_from_before() {
    let pages = Pages::new().await;
    let state = &pages.fixture.state;
    let uri = &format!("{OVERVIEW}?busy");
    assert_eq!(pages.body(uri).await, "render 1");
    state.registry.caches().pages.expire();
    let (body, headers) = pages.get(uri).await;
    assert_eq!(body, "render 1");
    assert_eq!(headers[header::AGE], "60");
    assert_eq!(pages.renders(), 2);
    state.live.touch(PATH).await;
    let (body, headers) = pages.get(uri).await;
    assert_eq!(body, "render 3");
    assert!(!headers.contains_key(header::CACHE_CONTROL));
}

/// The pages of visitors have room of their own, so theirs never keep a user from a page, nor
/// anyone from signing in.
#[tokio::test]
async fn visitors_render_within_their_limit() {
    let pages = Pages::new().await;
    let caches = pages.fixture.state.registry.caches();
    let session = &*pages.signed_in().await;
    let get = async |uri: &str, cookie: &str| {
        let request = Request::builder().uri(uri).header(header::COOKIE, cookie);
        let request = request.body(Body::empty()).unwrap();
        tower::ServiceExt::oneshot(pages.app.clone(), request)
            .await
            .unwrap()
    };
    assert_eq!(pages.body(PAGE).await, "render 1");
    let all = caches.visitor_renders.available_permits() as u32;
    let taken = caches
        .visitor_renders
        .clone()
        .acquire_many_owned(all)
        .await
        .unwrap();
    // One that is there needs no render.
    assert_eq!(pages.body(PAGE).await, "render 1");
    let uncached = format!("{OVERVIEW}?new");
    for uri in [&*uncached, "/alice/missing", "/@alice"] {
        let busy = hurried(get(uri, "theme=dark")).await;
        assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE, "{uri}");
        assert_eq!(
            busy.headers()[header::CACHE_CONTROL],
            "private, no-store",
            "{uri}"
        );
        assert!(busy.headers().contains_key(header::RETRY_AFTER), "{uri}");
    }
    assert_eq!(pages.renders(), 1);
    for uri in [
        "/sign-in",
        "/sign-in/github/callback?code=x",
        "/device?user_code=y",
    ] {
        assert_eq!(
            get(uri, "theme=dark").await.status(),
            StatusCode::OK,
            "{uri}"
        );
    }
    // One that waited for a place would get none.
    let shared = super::body_bytes(get(&uncached, session).await).await;
    assert_eq!(shared, "render 5");
    // It is there for visitors then.
    assert_eq!(pages.body(&uncached).await, "render 5");
    drop(taken);

    // A user doesn't wait for the rest of a page that already failed.
    let stuck = super::body_bytes(get(&format!("{OVERVIEW}?stuck"), session).await).await;
    assert_eq!(stuck, format!("render 7 for {session}"));
}

/// A user waits neither for the render of a visitor nor for the reads that visitors may do.
#[tokio::test]
async fn users_wait_for_no_visitor() {
    let pages = Pages::new().await;
    let state = &pages.fixture.state;
    let session = &*pages.signed_in().await;
    let as_user = async |uri: &str| {
        let request = Request::builder().uri(uri).header(header::COOKIE, session);
        let request = request.body(Body::empty()).unwrap();
        let response = tower::ServiceExt::oneshot(pages.app.clone(), request);
        let response = tokio::time::timeout(Duration::from_secs(30), response).await;
        let response = response.expect("a user waits").unwrap();
        (response.headers().clone(), body_bytes(response).await)
    };
    let slow = &format!("{OVERVIEW}?slow-visitor");
    let (of_visitor, ()) = tokio::join!(pages.body(slow), async {
        while pages.renders() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let (_, body) = as_user(slow).await;
        assert_eq!(body, format!("render 2 for {session}"));
        pages.go_on.notify_one();
    });
    assert_eq!(of_visitor, "render 1");

    let mut reads = Vec::new();
    for _ in 0..state.registry.limits().visitor_project_reads {
        let path = pages.fixture.project_path();
        let read = crate::server::visitors::admit_read(state, None, &path);
        reads.push(read.await.unwrap());
    }
    let (headers, body) = as_user(&format!("{OVERVIEW}?reads")).await;
    assert_eq!(
        (&headers[header::CACHE_CONTROL], &*body),
        (&SHARED.parse().unwrap(), &b"render 3"[..])
    );
}

/// Every permit and byte that a page or a call of a visitor takes comes back, however it ends.
#[tokio::test]
async fn visitors_give_everything_back() {
    let pages = Pages::with_limits(Limits {
        visitor_idle: Duration::from_secs(2),
        visitor_body_time: Duration::from_secs(2),
        ..Limits::default()
    })
    .await;
    let state = &pages.fixture.state;
    let open = async |method: &str, uri: &str, body: Body| {
        let request = Request::builder().method(method).uri(uri);
        let request = request.body(body).unwrap();
        tower::ServiceExt::oneshot(pages.app.clone(), request)
            .await
            .unwrap()
    };
    let places = [OVERVIEW, PAGE, "/sign-in", "/_treat/call/x"];
    for place in places {
        for how in [
            "", "slow", "reads", "error", "cookie", "broken", "medium", "large",
        ] {
            let uri = &format!("{place}?{how}");
            // Who keeps all pieces gets no more of a large page.
            let _ = hurried(async {
                let read = open("GET", uri, Body::empty()).await.into_body();
                http_body_util::BodyExt::collect(read).await
            })
            .await;
            all_given_back(state, PATH, uri).await;
            for millis in [0, 1, 50] {
                state.registry.caches().pages.expire();
                let answer = open("GET", uri, Body::empty());
                let left = tokio::time::timeout(Duration::from_millis(millis), answer).await;
                drop(left);
            }
            all_given_back(state, PATH, &format!("a client left {uri}")).await;
            let unread = hurried(open("GET", uri, Body::empty())).await;
            all_given_back(state, PATH, &format!("nobody read {uri}")).await;
            drop(unread);
        }
        for (how, body) in bodies() {
            let status = hurried(open("POST", place, body)).await.status();
            let expected = match how {
                "a body" => StatusCode::OK,
                "a broken body" => StatusCode::BAD_REQUEST,
                _ => StatusCode::REQUEST_TIMEOUT,
            };
            assert_eq!(status, expected, "{how} to {place}");
            all_given_back(state, PATH, &format!("{how} to {place}")).await;
        }
    }

    // The bodies of calls count together, but not those of users.
    let room = state.registry.caches().visitor_body_bytes.clone();
    let taken = room.available_permits() as u32;
    let taken = room.try_acquire_many_owned(taken).unwrap();
    let call = async |cookie: &str| {
        let [(_, body), ..] = bodies();
        let request = Request::builder().method("POST").uri("/_treat/call/x");
        let request = request.header(header::COOKIE, cookie).body(body).unwrap();
        let response = tower::ServiceExt::oneshot(pages.app.clone(), request);
        response.await.unwrap().status()
    };
    assert_eq!(call("a=b").await, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(call(&pages.signed_in().await).await, StatusCode::OK);
    drop(taken);
}

/// Only a live session makes a user. Another cookie, however it looks, gets what a visitor gets.
#[tokio::test]
async fn a_forged_or_ended_session_is_a_visitor() {
    let pages = Pages::new().await;
    let state = &pages.fixture.state;
    let caches = state.registry.caches();
    let now = chrono::Utc::now().timestamp();
    let banned = pages.session(&pages.fixture.bob, now + 3600).await;
    state.auth.ban(&pages.fixture.bob.id).await.unwrap();
    let live = pages.signed_in().await;
    let visitors = [
        "__Host-treat-auth=x".to_owned(),
        format!("__Host-treat-auth={}", "ab".repeat(32)),
        // The first of a name counts.
        format!("__Host-treat-auth={}; {live}", "ab".repeat(32)),
        "__Host-treat-auth-signup=x".to_owned(),
        pages.session(&pages.fixture.alice, now - 1).await,
        banned,
    ];
    let get = async |uri: &str, cookie: &str| {
        let request = Request::builder().uri(uri).header(header::COOKIE, cookie);
        let request = request.body(Body::empty()).unwrap();
        let response = tower::ServiceExt::oneshot(pages.app.clone(), request)
            .await
            .unwrap();
        (response.status(), super::body_bytes(response).await)
    };
    // They share the page of all visitors, which shows nothing of their cookies.
    assert_eq!(pages.body(PAGE).await, "render 1");
    for cookie in &visitors {
        assert_eq!(get(PAGE, cookie).await.1, "render 1", "{cookie}");
    }
    // The cookie of a development build on another port doesn't sign a user out.
    let live = format!("treat-auth={}; {live}", "ab".repeat(32));
    assert_eq!(get(PAGE, &live).await.1, format!("render 2 for {live}"));

    let all = |limit: &Arc<tokio::sync::Semaphore>| {
        let count = limit.available_permits() as u32;
        limit.clone().try_acquire_many_owned(count).unwrap()
    };
    let taken = all(&caches.visitor_renders);
    let own = ["?new", "/flake?new", "/issues/new", "?treat-build=x"];
    let of_visitors = visitors
        .iter()
        .flat_map(|cookie| own.map(|page| (page, cookie)));
    let refused = of_visitors.map(async |(page, cookie)| {
        let (status, _) = get(&format!("{OVERVIEW}{page}"), cookie).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{page} {cookie}");
    });
    hurried(futures::future::join_all(refused)).await;
    assert_eq!(pages.renders(), 2);
    for page in own {
        let (status, _) = get(&format!("{OVERVIEW}{page}"), &live).await;
        assert_eq!(status, StatusCode::OK, "{page}");
    }

    // Signing in has room of its own, which has an end too.
    assert_eq!(get("/sign-in", "theme=dark").await.0, StatusCode::OK);
    let sign_ins = all(&caches.visitor_sign_ins);
    let forged = hurried(get("/sign-in?x", &visitors[1])).await;
    assert_eq!(forged.0, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(get("/device", &live).await.0, StatusCode::OK);
    drop((taken, sign_ins));

    // A session that ends is over with the next request.
    state.auth.ban(&pages.fixture.alice.id).await.unwrap();
    assert_eq!(get(PAGE, &live).await.1, "render 1");
}

/// A form that doesn't arrive, and a page that nobody reads, keep no one from a render.
#[tokio::test]
async fn slow_visitors_hold_no_render() {
    const LIMIT: Duration = Duration::from_secs(60);
    let pages = Pages::with_limits(Limits {
        visitor_renders: 1,
        visitor_sign_ins: 1,
        visitor_page_bytes: 11 << 20,
        visitor_idle: LIMIT,
        visitor_body_bytes: 1000,
        visitor_body_time: LIMIT,
        ..Limits::default()
    })
    .await;
    let caches = pages.fixture.state.registry.caches();
    let post = async |uri: &str, body: Body| {
        let reply = send_as(&pages.app, "POST", uri, None, body).await;
        (reply.status, reply.body)
    };
    let unsent = || {
        let start = futures::stream::iter([Ok::<_, std::io::Error>(Bytes::from("a="))]);
        Body::from_stream(futures::StreamExt::chain(start, futures::stream::pending()))
    };
    let waiting = async {
        let (a, b, c) = tokio::join!(
            post("/sign-in", unsent()),
            post("/", unsent()),
            post(OVERVIEW, unsent()),
        );
        assert_eq!([a.0, b.0, c.0], [StatusCode::REQUEST_TIMEOUT; 3]);
    };
    let others = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let (sign_in, page) = tokio::join!(post("/sign-in", "x=1".into()), pages.body(PAGE));
        assert_eq!(sign_in.0, StatusCode::OK);
        assert!(sign_in.1.ends_with(b"x=1"));
        assert!(page.starts_with("render "), "{page}");
        assert_eq!(caches.visitor_body_bytes.available_permits(), 1000);
        pass(LIMIT).await;
    };
    tokio::join!(waiting, others);
    assert_eq!(pages.renders(), 2);

    // Signing in needs none of the room that others use up; a large form does.
    let room = caches.visitor_body_bytes.clone();
    let taken = room.try_acquire_many_owned(1000).unwrap();
    let form = |size| Body::from(vec![b'x'; size]);
    assert_eq!(post("/sign-in", form(1000)).await.0, StatusCode::OK);
    let refused = hurried(post("/sign-in", form(65 << 10))).await.0;
    assert_eq!(refused, StatusCode::SERVICE_UNAVAILABLE);
    drop(taken);
    let refused = post("/sign-in", form(9 << 20)).await.0;
    assert_eq!(refused, StatusCode::PAYLOAD_TOO_LARGE);

    let open = async |uri: &str| {
        let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
        tower::ServiceExt::oneshot(pages.app.clone(), request)
            .await
            .unwrap()
    };
    let unread = [
        open("/sign-in?large").await,
        open(&format!("{OVERVIEW}?large")).await,
    ];
    assert_eq!(caches.visitor_sign_ins.available_permits(), 1);
    assert_eq!(caches.visitor_renders.available_permits(), 1);
    assert_eq!(caches.visitor_page_bytes.available_permits(), 1 << 20);
    let busy = hurried(open("/sign-in?large")).await.status();
    assert_eq!(busy, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(open("/sign-in").await.status(), StatusCode::OK);
    for page in unread {
        assert_eq!(body_bytes(page).await.len(), 5 << 20);
    }
    assert_eq!(caches.visitor_page_bytes.available_permits(), 11 << 20);

    // Pages from the cache count too, and the answers of calls, but not for users.
    let session = pages.signed_in().await;
    let (page, call) = (format!("{OVERVIEW}?medium"), "/_treat/call/x?medium");
    for kept in [&*page, call] {
        let first = open(kept).await;
        let mut unread = Vec::new();
        let refused = loop {
            let response = hurried(open(kept)).await;
            if response.status() != StatusCode::OK {
                break response.status();
            }
            unread.push(response);
        };
        assert_eq!(refused, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(unread.len(), 10, "{kept}");
        assert_eq!(open("/sign-in").await.status(), StatusCode::OK);
        let request = Request::builder()
            .uri(kept)
            .header(header::COOKIE, &session);
        let request = request.body(Body::empty()).unwrap();
        let own = tower::ServiceExt::oneshot(pages.app.clone(), request);
        assert_eq!(body_bytes(own.await.unwrap()).await.len(), 1 << 20);
        // Nobody reads them, so they lose their room. One is read slowly, to its end.
        let mut slow = first.into_body().into_data_stream();
        let mut read = 0;
        while let Some(chunk) = futures::StreamExt::next(&mut slow).await {
            read += chunk.unwrap().len();
            pass(LIMIT / 10).await;
        }
        assert_eq!(read, 1 << 20);
        assert_eq!(caches.visitor_page_bytes.available_permits(), 11 << 20);
        for response in unread {
            let body = http_body_util::BodyExt::collect(response.into_body());
            assert!(body.await.is_err());
        }
    }
}

/// A connection takes a few pieces of a page, however many streams it has, and gives up a page
/// that nobody reads.
#[tokio::test]
async fn unread_pages_leave_their_connection() {
    let pages = Pages::with_limits(Limits {
        visitor_idle: Duration::from_secs(1),
        ..Limits::default()
    })
    .await;
    let room = pages
        .fixture
        .state
        .registry
        .caches()
        .visitor_page_bytes
        .clone();
    let all = room.available_permits();
    let request = Request::builder()
        .uri(format!("{OVERVIEW}?large"))
        .body(Body::empty())
        .unwrap();
    let page = tower::ServiceExt::oneshot(pages.app.clone(), request)
        .await
        .unwrap();
    let mut body = page.into_body().into_data_stream();
    // As a connection that has nothing sent yet.
    let mut waiting = Vec::new();
    let end = loop {
        match futures::StreamExt::next(&mut body).await {
            Some(Ok(piece)) => waiting.push(piece),
            end => break end,
        }
        assert_eq!(room.available_permits(), all - (5 << 20));
    };
    assert!(end.unwrap().is_err());
    assert_eq!(waiting.len(), 4);
    assert_eq!(room.available_permits(), all);
}

#[tokio::test]
async fn one_render_answers_everyone_who_waits() {
    let pages = Pages::new().await;
    let uri = &format!("{PAGE}?slow");
    let all = futures::future::join_all((0..10).map(|_| pages.body(uri))).await;
    assert_eq!(all, vec!["render 1"; 10]);

    // An old page answers while its next one renders.
    pages.fixture.state.registry.caches().pages.expire();
    let (first, second) = tokio::join!(pages.body(uri), async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        pages.body(uri).await
    });
    assert_eq!((&*first, &*second), ("render 2", "render 1"));

    // A visitor who leaves takes nobody along.
    pages.fixture.state.live.touch(PATH).await;
    let left = tokio::time::timeout(Duration::from_millis(50), pages.body(uri));
    let (left, stayed) = tokio::join!(left, async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        pages.body(uri).await
    });
    assert!(left.is_err());
    assert_eq!(stayed, "render 4");
}
