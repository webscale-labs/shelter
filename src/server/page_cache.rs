//! The pages of visitors without an account, kept in memory for the next visitor.
//!
//! Such a page holds nothing of its reader, so everyone without a session may get the same one: the
//! home page, and the pages of public projects.
//!
//! - **Shared documents** ([`shared`]) are for users too, and for shared caches. Their render gets
//!   no cookies, so it can't hold anything of its reader. The browser of a user shows one at once,
//!   and then loads the page of its user (`src/components/shell/own-page.ts`), which is a request
//!   for a navigation and never shared. Every other page renders for each user.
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
use treat::axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use treat::axum::middleware::Next;
use treat::axum::response::Response;

use crate::AppState;
use crate::server::storage::ProjectPath;
use crate::server::{access, error, projects, subprojects};

/// How long a page answers without a new render, here and in a shared cache together.
const FRESH: Duration = Duration::from_secs(60);

/// The `Cache-Control` of a document that a shared cache may keep, for [`FRESH`]. Its `Age` counts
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

    /// The answer to a request for `target`.
    fn respond(&self, target: &Target) -> Response {
        let mut response = Response::new(Body::from(self.body.clone()));
        let headers = response.headers_mut();
        headers.clone_from(&self.headers);
        // Another page keeps the header of Treat, which keeps it out of shared caches.
        if target.shared {
            headers.insert(header::CACHE_CONTROL, SHARED);
            headers.insert(header::AGE, self.rendered.elapsed().as_secs().into());
        }
        response
    }
}

/// The application layer that answers from the cache, and fills it.
pub async fn serve(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let Some(target) = target(&request) else {
        return next.run(request).await;
    };
    let Some(version) = version(&state, &target).await else {
        return next.run(request).await;
    };
    let cache = &state.registry.caches().pages;
    let key = request.uri().to_string();
    let old = cache.get(&key, version);
    if let Some(page) = old.as_ref().filter(|page| page.is_fresh()) {
        return page.respond(&target);
    }
    let fill = cache.fill(&key);
    let filling = fill.try_lock();
    if filling.is_err() {
        if let Some(old) = old {
            return old.respond(&target);
        }
        // When that render gives no page to keep, each request that waited renders its own.
        drop(fill.lock().await);
    }
    if let Some(page) = cache.get(&key, version).filter(|page| page.is_fresh()) {
        return page.respond(&target);
    }

    let (mut parts, _) = request.into_parts();
    // A user doesn't get the failed page of a visitor, whose limits don't hold for them.
    let own = has_session(&parts.headers).then(|| (parts.clone(), next.clone()));
    parts.headers.remove(header::COOKIE);
    let mark = Fill::default();
    parts.extensions.insert(mark.clone());
    let errors = error::server_errors();
    let rendered = Instant::now();
    let response = next.run(Request::from_parts(parts, Body::empty())).await;
    let failed = response.status().is_server_error();
    let (response, body) = read(response).await;
    let failed = failed || mark.failed() || errors != error::server_errors();
    if let Some(body) = body.filter(|_| !failed) {
        let page = Arc::new(Page {
            version,
            rendered,
            headers: response.headers().clone(),
            body,
        });
        cache.insert(key, page.clone());
        return page.respond(&target);
    }
    match (old.filter(|_| failed), own) {
        (Some(old), _) => old.respond(&target),
        (None, Some((parts, next))) => next.run(Request::from_parts(parts, Body::empty())).await,
        (None, None) => response,
    }
}

/// A page that the cache may answer.
struct Target {
    /// The project that the page is of; `None` for the home page.
    project: Option<ProjectPath>,
    /// It is a shared document.
    shared: bool,
}

/// The page that `request` asks for, if the cache may answer it.
fn target(request: &Request) -> Option<Target> {
    let (uri, headers) = (request.uri(), request.headers());
    if request.method() != Method::GET || headers.contains_key(header::AUTHORIZATION) {
        return None;
    }
    let target = if uri.path() == "/" {
        Target {
            project: None,
            shared: false,
        }
    } else {
        let (path, page) = subprojects::page_project(uri)?;
        Target {
            project: Some(path),
            shared: shared(page) && !for_navigation(uri),
        }
    };
    (target.shared || !has_session(headers)).then_some(target)
}

/// Whether the document at `page`, below the path of a public project, is the same for everybody.
/// The page must show nothing that only some may see, and its shell loads what a user has besides.
fn shared(page: &str) -> bool {
    let (section, below) = page.split_once('/').unwrap_or((page, ""));
    let number = |text: &str| text.chars().all(|c| c.is_ascii_digit());
    match section {
        "" | "code" | "wiki" => true,
        // One change.
        "changes" => !below.is_empty(),
        // A form, for maintainers only.
        "releases" => below != "new",
        // The list, or one issue. The forms need an account.
        "issues" => number(below),
        // The list, or a tab of one proposal that a visitor has.
        "proposals" => {
            let (proposal, tab) = below.split_once('/').unwrap_or((below, ""));
            number(proposal) && matches!(tab, "" | "files" | "changes")
        }
        _ => false,
    }
}

/// Whether the browser asks for the output for a navigation, and not for a document (DR-65).
fn for_navigation(uri: &Uri) -> bool {
    let query = uri.query().unwrap_or_default();
    query.split('&').any(|pair| pair.starts_with("treat-build"))
}

/// Whether a request with `headers` may be of a user.
fn has_session(headers: &HeaderMap) -> bool {
    headers.get_all(header::COOKIE).iter().any(|cookies| {
        // An unreadable one counts too.
        cookies
            .to_str()
            .map_or(true, |text| text.contains("treat-auth"))
    })
}

/// What the page `target` shows, as a number that changes with it. `None` for a page of a project
/// that isn't public.
async fn version(state: &AppState, target: &Target) -> Option<u64> {
    let mut hasher = DefaultHasher::new();
    match &target.project {
        None => {
            let listed = projects::listed(&state.db, None).await.ok()?;
            format!("{listed:?}").hash(&mut hasher);
        }
        Some(path) => {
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

/// The cookie that tells the browser that it is signed in, before a shared document gives way to its own page
/// (`src/components/shell/own-page.ts`). It proves nothing.
const HINT: &str = "shelter-account";

/// The application layer that sets and clears [`HINT`] with the cookie of the session.
pub async fn hint_account(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let session = |cookie: &HeaderValue| {
        let (name, value) = cookie.to_str().ok()?.split_once('=')?;
        let ends = value.starts_with(';') || value.is_empty();
        matches!(name, "__Host-treat-auth" | "treat-auth").then_some(!ends)
    };
    let headers = response.headers_mut();
    let signed_in = headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(session)
        .last();
    if let Some(signed_in) = signed_in {
        let cookie = if signed_in {
            format!("{HINT}=1; Path=/; Max-Age=31536000; SameSite=Lax")
        } else {
            format!("{HINT}=; Path=/; Max-Age=0; SameSite=Lax")
        };
        let cookie = HeaderValue::from_str(&cookie).expect("the cookie is ASCII");
        headers.append(header::SET_COOKIE, cookie);
    }
    response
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
