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
const PAGE: &str = "/alice/demo";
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
            let body = format!("render {render}");
            match request.uri().query().unwrap_or_default() {
                "slow" => tokio::time::sleep(Duration::from_millis(200)).await,
                "busy" if render > 1 => request.extensions().get::<Fill>().unwrap().fail(),
                "timeout" => {
                    let status = StatusCode::SERVICE_UNAVAILABLE;
                    let _ = ApiError::new(status, "timeout", "timed out").into_error();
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
    assert_eq!(headers[header::CACHE_CONTROL], SHARED);
    assert_eq!(headers[header::VARY], "Cookie");
    assert_eq!(headers[header::AGE], "0");
    assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
    let (body, headers) = pages.get(PAGE).await;
    assert_eq!(body, "render 1");
    assert_eq!(headers[header::CACHE_CONTROL], SHARED);
    // The output for a navigation has a URL of its own.
    assert_eq!(pages.body("/alice/demo?treat-build=x").await, "render 2");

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
    let response = send("GET", PAGE, header::COOKIE, "theme=dark").await;
    assert_eq!(response.headers()[header::CACHE_CONTROL], SHARED);

    for visibility in [Members, Private] {
        set_visibility(state, PATH, visibility).await;
        let (body, headers) = pages.get(PAGE).await;
        assert_eq!(body, format!("render {}", pages.renders()));
        assert!(!headers.contains_key(header::CACHE_CONTROL), "{visibility:?}");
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
    let uri = &format!("{PAGE}?busy");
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
