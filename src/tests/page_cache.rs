//! The cache of the pages of visitors, in front of pages that count their renders.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use serde_json::json;
use treat::IntoError as _;
use treat::axum::Router;
use treat::axum::body::Body;
use treat::axum::extract::Request;
use treat::axum::http::{HeaderMap, StatusCode, header};
use treat::axum::middleware::from_fn_with_state;
use treat::axum::response::{IntoResponse as _, Response};

use super::fixture::ProjectFixture;
use super::objects::Objects;
use super::visibility::set_visibility;
use super::{create_project, rest, send_as, update};
use crate::server::enums::ProjectVisibility::{Members, Private, Public};
use crate::server::error::ApiError;
use crate::server::page_cache::{self, Fill};

const PATH: &str = "alice/demo";
const PAGE: &str = "/alice/demo/flake";
const OVERVIEW: &str = "/alice/demo";
const SHARED: &str = "public, max-age=0, s-maxage=60";

struct Pages {
    fixture: ProjectFixture,
    app: Router,
    renders: Arc<AtomicUsize>,
}

impl Pages {
    /// The pages of a public project. The query of a page says how its render goes.
    async fn new() -> Self {
        let fixture = ProjectFixture::new(PATH).await;
        set_visibility(&fixture.state, PATH, Public).await;
        let renders = Arc::new(AtomicUsize::new(0));
        let count = renders.clone();
        let render = async move |request: Request| -> Response {
            let render = count.fetch_add(1, Ordering::SeqCst) + 1;
            let html = [(header::CONTENT_TYPE, "text/html; charset=utf-8")];
            let reader = request.headers().get(header::COOKIE).map(|cookie| cookie.to_str().unwrap());
            let body = format!("render {render}{}", reader.map(|cookie| format!(" for {cookie}")).unwrap_or_default());
            match request.uri().query().unwrap_or_default() {
                "slow" => tokio::time::sleep(Duration::from_millis(200)).await,
                "busy" if render > 1 => request.extensions().get::<Fill>().unwrap().fail(),
                "timeout" => {
                    let status = StatusCode::SERVICE_UNAVAILABLE;
                    let _ = ApiError::new(status, "timeout", "timed out").into_error();
                }
                // Only the page of a user knows who reads it.
                "own" if !request.headers().contains_key(header::COOKIE) => {
                    request.extensions().get::<Fill>().unwrap().fail();
                }
                "missing" => return (StatusCode::NOT_FOUND, html, body).into_response(),
                "error" => return (StatusCode::INTERNAL_SERVER_ERROR, html, body).into_response(),
                "json" => return ([(header::CONTENT_TYPE, "application/json")], body).into_response(),
                "cookie" => return (html, [(header::SET_COOKIE, "a=b")], body).into_response(),
                "large" => {
                    let chunks = (0..5).map(|_| Ok::<_, std::io::Error>(Bytes::from(vec![b'x'; 1 << 20])));
                    return (html, Body::from_stream(futures::stream::iter(chunks))).into_response();
                }
                "broken" => {
                    let chunks = [Ok(Bytes::from("start")), Err(std::io::Error::other("broken"))];
                    return (html, Body::from_stream(futures::stream::iter(chunks))).into_response();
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
        }
    }

    /// The body of the page at `uri` for a visitor, and its headers.
    async fn get(&self, uri: &str) -> (String, HeaderMap) {
        let reply = send_as(&self.app, "GET", uri, None, Vec::new()).await;
        (String::from_utf8(reply.body.to_vec()).unwrap(), reply.headers)
    }

    async fn body(&self, uri: &str) -> String {
        self.get(uri).await.0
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
    assert_eq!(pages.body("/alice/demo/flake?treat-build=x").await, "render 2");

    let mut objects = Objects::new();
    let trunk = objects.commit_files(1, &[], "trunk", &[("a.txt", "a\n")]);
    let head = objects.commit_files(2, &[&trunk], "p", &[("a.txt", "b\n")]);
    let refs = vec![update("main", None, Some(&trunk)), update("p", None, Some(&head))];
    pages.fixture.push(objects, refs).await;
    assert_eq!(pages.body(PAGE).await, "render 3");
    let proposal = json!({ "title": "P", "source": { "bookmark": "p" } });
    let caller = &pages.fixture.alice;
    let reply =
        rest(&pages.fixture.app, caller, "POST", PATH, "proposals", &[], Some(proposal)).await;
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
        let request = Request::builder().method(method).uri(uri).header(name, value);
        let request = request.body(Body::empty()).unwrap();
        tower::ServiceExt::oneshot(pages.app.clone(), request).await.unwrap()
    };
    let session = "theme=dark; __Host-treat-auth=x";
    for (method, uri, name, value) in [
        ("GET", PAGE, header::COOKIE, session),
        ("GET", PAGE, header::COOKIE, "treat-auth=x"),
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
            assert!(!response.headers().contains_key(header::CACHE_CONTROL), "{method} {uri} {value}");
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
        assert!(!headers.contains_key(header::CACHE_CONTROL), "{visibility:?}");
    }
}

/// Some documents are the same for visitors and users. Their render never learns who reads them,
/// unless it fails: then a user gets a page of their own.
#[tokio::test]
async fn everyone_shares_some_documents_of_a_public_project() {
    let pages = Pages::new().await;
    let state = &pages.fixture.state;
    let session = "__Host-treat-auth=x";
    let user = async |uri: &str| {
        let request = Request::builder().uri(uri).header(header::COOKIE, session);
        let request = request.body(Body::empty()).unwrap();
        let response = tower::ServiceExt::oneshot(pages.app.clone(), request).await.unwrap();
        let headers = response.headers().clone();
        let body = http_body_util::BodyExt::collect(response.into_body()).await.unwrap().to_bytes();
        (String::from_utf8(body.to_vec()).unwrap(), headers)
    };
    let shared = [
        "", "/code", "/code/main", "/code/main/src/a.rs", "/releases", "/releases/v1", "/releases/new/1", "/issues", "/issues/12", "/proposals", "/proposals/3", "/proposals/3/files", "/proposals/3/changes", "/wiki", "/wiki/latest", "/wiki/v1/guide/setup", "/changes/main",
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
        assert_eq!(body, format!("render {} for {session}", pages.renders()), "{page}");
        assert!(!headers.contains_key(header::CACHE_CONTROL), "{page}");
        assert!(!pages.get(&own).await.1.contains_key(header::CACHE_CONTROL), "{page}");
    }
    let own = [
        "/releases/new", "/issues/new", "/issues/new/bug", "/issues/1/edit", "/proposals/new", "/proposals/3/checks", "/proposals/3/evolution", "/flake", "/changes", "/compare", "/codes",
    ];
    for page in own {
        let (body, headers) = user(&format!("{OVERVIEW}{page}")).await;
        assert_eq!(body, format!("render {} for {session}", pages.renders()), "{page}");
        assert!(!headers.contains_key(header::CACHE_CONTROL), "{page}");
    }

    let (body, headers) = user(&format!("{OVERVIEW}?own")).await;
    assert_eq!(body, format!("render {} for {session}", pages.renders()));
    assert!(!headers.contains_key(header::CACHE_CONTROL));

    set_visibility(state, PATH, Members).await;
    for page in shared {
        let (body, headers) = user(&format!("{OVERVIEW}{page}")).await;
        assert_eq!(body, format!("render {} for {session}", pages.renders()), "{page}");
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
        assert_eq!(cookies.get(1).map(|value| value.to_str().unwrap()), hint, "{session}");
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
    let broken = Request::builder().uri(format!("{PAGE}?broken")).body(Body::empty()).unwrap();
    let broken = tower::ServiceExt::oneshot(pages.app.clone(), broken).await.unwrap();
    assert!(http_body_util::BodyExt::collect(broken.into_body()).await.is_err());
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
