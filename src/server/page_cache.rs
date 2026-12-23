//! The pages of visitors without an account, kept in memory for the next visitor.
//!
//! Such a page holds nothing of its reader, so everyone without a session may get the same one: the
//! home page, and the pages of public projects. A request with a session never reaches the cache.
//!
//! - **Access** is checked for each request, before the cache, so a project that is no longer
//!   public closes at once.
//! - **Changes:** a page answers only while its project is as it was when the page rendered
//!   ([`version`]): its row, which each push changes, and its live stamp. What moves neither, such
//!   as the name of a user or the result of a check, shows after [`FRESH`].
//! - **Failures** are never kept. A page can show a failed read inside a `200`, so a read that fails
//!   marks its page ([`Fill`]). The page from before then stays, if its project hasn't changed.
//!
//! One request at a time renders a page, and the others wait for it. A page is read completely
//! before it is sent, so a slow reader holds up nobody.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures::StreamExt as _;
use lru::LruCache;
use parking_lot::Mutex;
use shelter_proto::http::split_subproject_path;
use treat::axum::body::{Body, BodyDataStream};
use treat::axum::extract::{Request, State};
use treat::axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use treat::axum::middleware::Next;
use treat::axum::response::Response;

use crate::AppState;
use crate::server::storage::ProjectPath;
use crate::server::{access, error, projects, subprojects};

/// How long a page answers without a new render, here and in a shared cache together.
const FRESH: Duration = Duration::from_secs(60);

/// The `Cache-Control` of a page that a shared cache may keep, for [`FRESH`]. Its `Age` counts
/// from the render. Without `stale-while-revalidate`, which would show a project for longer after
/// it became private.
const SHARED: HeaderValue = HeaderValue::from_static("public, max-age=0, s-maxage=60");

/// Most bytes of all pages.
const BUDGET: usize = 64 << 20;

/// Most bytes of one page. A larger one is sent as it renders, and not kept.
const MAX_PAGE: usize = 4 << 20;

/// What a page costs beside its key and its body.
const OVERHEAD: usize = 1 << 10;

/// The mark of the render of a page for the cache, in the extensions of its request.
#[derive(Clone, Default)]
pub struct Fill(Arc<AtomicBool>);

impl Fill {
    /// Keeps the page out of the cache, as a read of it failed.
    pub fn fail(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    fn failed(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

pub struct PageCache {
    pages: Mutex<Pages>,
    /// The lock of each page that renders now.
    fills: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
}

struct Pages {
    map: LruCache<String, Arc<Page>>,
    total: usize,
}

struct Page {
    version: u64,
    rendered: Instant,
    headers: HeaderMap,
    body: Bytes,
}

impl PageCache {
    pub fn new() -> Self {
        Self {
            pages: Mutex::new(Pages {
                map: LruCache::unbounded(),
                total: 0,
            }),
            fills: Mutex::default(),
        }
    }

    /// The page at `key` of `version`, also when it isn't fresh any more.
    fn get(&self, key: &str, version: u64) -> Option<Arc<Page>> {
        let mut pages = self.pages.lock();
        let page = pages.map.get(key)?;
        (page.version == version).then(|| page.clone())
    }

    fn insert(&self, key: String, page: Arc<Page>) {
        let size = |key: &str, page: &Page| key.len() + page.body.len() + OVERHEAD;
        let mut pages = self.pages.lock();
        pages.total += size(&key, &page);
        if let Some((key, old)) = pages.map.push(key, page) {
            pages.total -= size(&key, &old);
        }
        while pages.total > BUDGET {
            let Some((key, evicted)) = pages.map.pop_lru() else {
                break;
            };
            pages.total -= size(&key, &evicted);
        }
    }

    /// Makes every page as old as [`FRESH`].
    #[cfg(test)]
    pub(crate) fn expire(&self) {
        for (_, page) in self.pages.lock().map.iter_mut() {
            *page = Arc::new(Page {
                version: page.version,
                rendered: page.rendered.checked_sub(FRESH).unwrap(),
                headers: page.headers.clone(),
                body: page.body.clone(),
            });
        }
    }

    /// The lock of the render of the page at `key`.
    fn fill(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut fills = self.fills.lock();
        if let Some(fill) = fills.get(key).and_then(Weak::upgrade) {
            return fill;
        }
        fills.retain(|_, fill| fill.strong_count() > 0);
        let fill = Arc::default();
        fills.insert(key.to_owned(), Arc::downgrade(&fill));
        fill
    }
}

impl Page {
    fn is_fresh(&self) -> bool {
        self.rendered.elapsed() < FRESH
    }

    fn respond(&self) -> Response {
        let mut response = Response::new(Body::from(self.body.clone()));
        let headers = response.headers_mut();
        headers.clone_from(&self.headers);
        headers.insert(header::CACHE_CONTROL, SHARED);
        headers.insert(header::AGE, self.rendered.elapsed().as_secs().into());
        // Someone with a session gets a page of their own.
        headers.append(header::VARY, HeaderValue::from_static("Cookie"));
        response
    }
}

/// The application layer that answers from the cache, and fills it.
pub async fn serve(State(state): State<AppState>, mut request: Request, next: Next) -> Response {
    let version = match target(&request) {
        Some(target) => version(&state, target).await,
        None => None,
    };
    let Some(version) = version else {
        return next.run(request).await;
    };
    let cache = &state.registry.caches().pages;
    let key = request.uri().to_string();
    let old = cache.get(&key, version);
    if let Some(page) = old.as_ref().filter(|page| page.is_fresh()) {
        return page.respond();
    }
    let fill = cache.fill(&key);
    let filling = fill.try_lock();
    if filling.is_err() {
        if let Some(old) = old {
            return old.respond();
        }
        // When that render gives no page to keep, each request that waited renders its own.
        drop(fill.lock().await);
    }
    if let Some(page) = cache.get(&key, version).filter(|page| page.is_fresh()) {
        return page.respond();
    }

    let mark = Fill::default();
    request.extensions_mut().insert(mark.clone());
    let errors = error::server_errors();
    let rendered = Instant::now();
    let response = next.run(request).await;
    let failed = response.status().is_server_error();
    let (response, body) = read(response).await;
    if failed || mark.failed() || errors != error::server_errors() {
        return old.map_or(response, |old| old.respond());
    }
    let Some(body) = body else {
        return response;
    };
    let page = Arc::new(Page {
        version,
        rendered,
        headers: response.headers().clone(),
        body,
    });
    cache.insert(key, page.clone());
    page.respond()
}

/// A page that the cache may answer.
enum Target {
    Home,
    Project(ProjectPath),
}

/// The page that `request` asks for. `None` for one with credentials, and for anything but the home
/// page and what is below the path of a project.
fn target(request: &Request) -> Option<Target> {
    let headers = request.headers();
    let session = |cookies: &HeaderValue| {
        // An unreadable one counts too.
        cookies
            .to_str()
            .map_or(true, |text| text.contains("treat-auth"))
    };
    if request.method() != Method::GET
        || headers.contains_key(header::AUTHORIZATION)
        || headers.get_all(header::COOKIE).iter().any(session)
    {
        return None;
    }
    if request.uri().path() == "/" {
        return Some(Target::Home);
    }
    subprojects::page_project(request.uri()).map(|(path, _)| Target::Project(path))
}

/// What the page `target` shows, as a number that changes with it. `None` for a page of a project
/// that isn't public.
async fn version(state: &AppState, target: Target) -> Option<u64> {
    let mut hasher = DefaultHasher::new();
    match target {
        Target::Home => {
            let listed = projects::listed(&state.db, None).await.ok()?;
            format!("{listed:?}").hash(&mut hasher);
        }
        Target::Project(path) => {
            let project = access::readable(&state.db, None, path.as_str())
                .await
                .ok()?;
            format!("{project:?}").hash(&mut hasher);
            state.live.stamp(path.as_str()).hash(&mut hasher);
            if let Some((parent, _)) = split_subproject_path(path.as_str()) {
                state.live.stamp(parent).hash(&mut hasher);
            }
        }
    }
    Some(hasher.finish())
}

/// `response`, with its whole body if it is a page to keep. A body that is too large or that
/// breaks off is passed on.
async fn read(response: Response) -> (Response, Option<Bytes>) {
    let headers = response.headers();
    let page = (headers.get(header::CONTENT_TYPE))
        .and_then(|value| value.to_str().ok())
        .is_some_and(|kind| kind.starts_with("text/html") || kind.starts_with("text/x-component"));
    if response.status() != StatusCode::OK || !page || headers.contains_key(header::SET_COOKIE) {
        return (response, None);
    }
    let (parts, body) = response.into_parts();
    let mut stream = body.into_data_stream();
    let mut read = Vec::new();
    while let Some(chunk) = stream.next().await {
        match chunk {
            Ok(chunk) if read.len() + chunk.len() <= MAX_PAGE => read.extend_from_slice(&chunk),
            chunk => {
                let body = resume(read, chunk, stream);
                return (Response::from_parts(parts, body), None);
            }
        }
    }
    let read = Bytes::from(read);
    (
        Response::from_parts(parts, Body::from(read.clone())),
        Some(read),
    )
}

/// The body whose first bytes are `read`, whose next chunk is `chunk`, and whose rest is `stream`.
fn resume(read: Vec<u8>, chunk: Result<Bytes, treat::axum::Error>, stream: BodyDataStream) -> Body {
    let start = futures::stream::iter([Ok(Bytes::from(read)), chunk]);
    Body::from_stream(start.chain(stream))
}
