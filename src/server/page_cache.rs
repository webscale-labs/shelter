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
//!
//! The pages of visitors, also those that are not kept, render within a limit of their own
//! ([`Limits::visitor_renders`]), and the rest get a `503` ([`busy`]). None of their limits holds
//! for a shared document that renders for a user, nor for its reads, and a user doesn't wait for
//! the render of a visitor, but gets a page of their own. Who is a user, the session tells
//! ([`auth::has_user`]), not that there is a cookie.
//!
//! [`Limits::visitor_renders`]: crate::server::project::Limits::visitor_renders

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
use tokio::sync::{Notify, OwnedMutexGuard};
use treat::axum::body::{Body, BodyDataStream, HttpBody as _};
use treat::axum::extract::{Request, State};
use treat::axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use treat::axum::middleware::Next;
use treat::axum::response::{Html, IntoResponse as _, Response};

use crate::AppState;
use crate::server::storage::ProjectPath;
use crate::server::{access, api, auth, error, git_http, projects, subprojects, visitors};

/// How long a page answers without a new render, here and in a shared cache together.
const FRESH: Duration = Duration::from_secs(60);

/// The `Cache-Control` of a document that a shared cache may keep, for [`FRESH`]. Its `Age` counts
/// from the render. Without `stale-while-revalidate`, which would show a project for longer after
/// it became private.
const SHARED: HeaderValue = HeaderValue::from_static("public, max-age=0, s-maxage=60");

/// Most bytes of all pages.
const BUDGET: usize = 64 << 20;

/// Most bytes of one page to keep.
const MAX_PAGE: usize = 4 << 20;

/// What a page costs beside its key and its body.
const OVERHEAD: usize = 1 << 10;

/// The mark of the render of a page for the cache, in the extensions of its request.
#[derive(Clone)]
pub struct Fill {
    failure: Arc<Failure>,
    of_user: bool,
}

#[derive(Default)]
struct Failure {
    failed: AtomicBool,
    now: Notify,
}

impl Fill {
    /// The mark of a render for a user, or for a visitor.
    fn new(of_user: bool) -> Self {
        Self {
            failure: Arc::default(),
            of_user,
        }
    }

    /// Whether the page renders for a user, though it shows what a visitor gets.
    pub fn is_of_user(&self) -> bool {
        self.of_user
    }

    /// Keeps the page out of the cache, as a read of it failed.
    pub fn fail(&self) {
        self.failure.failed.store(true, Ordering::Relaxed);
        self.failure.now.notify_one();
    }

    fn failed(&self) -> bool {
        self.failure.failed.load(Ordering::Relaxed)
    }

    /// Waits for [`Fill::fail`]. One caller can wait.
    async fn wait(&self) {
        self.failure.now.notified().await;
    }
}

pub struct PageCache {
    pages: Mutex<Pages>,
    /// Each page that renders now.
    renders: Mutex<HashMap<String, Render>>,
}

struct Render {
    /// Held until the render ends.
    running: Weak<tokio::sync::Mutex<()>>,
    of_user: bool,
}

/// Whose turn it is to render a page.
enum Turn {
    /// The caller's, as long as it keeps this.
    Own(OwnedMutexGuard<()>),
    /// Someone else renders it. The lock is free when that ends.
    Other {
        running: Arc<tokio::sync::Mutex<()>>,
        of_user: bool,
    },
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
            renders: Mutex::default(),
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

    /// The turn to render the page at `key`, for a user or a visitor.
    fn turn(&self, key: &str, of_user: bool) -> Turn {
        let mut renders = self.renders.lock();
        if let Some(render) = renders.get(key)
            && let Some(running) = render.running.upgrade()
            && running.try_lock().is_err()
        {
            let of_user = render.of_user;
            return Turn::Other { running, of_user };
        }
        renders.retain(|_, render| render.running.strong_count() > 0);
        let running = Arc::new(tokio::sync::Mutex::new(()));
        let render = Render {
            running: Arc::downgrade(&running),
            of_user,
        };
        renders.insert(key.to_owned(), render);
        let turn = running.try_lock_owned();
        Turn::Own(turn.expect("nobody else has the lock"))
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
    let path = request.uri().path();
    if path.starts_with("/_treat/") {
        return serve_call(&state, request, next).await;
    }
    if path == "/healthz" || git_http::is_reserved_prefix(path) || git_http::is_git(&request) {
        // No pages. Git and the API have limits of their own.
        return next.run(request).await;
    }
    if path == auth::GITHUB_CALLBACK && request.method() == Method::GET {
        // It renders nothing, and would keep others from signing in while it waits for GitHub.
        return next.run(request).await;
    }
    let target = target(&request);
    let mut of_user = None;
    if !target.as_ref().is_some_and(|target| target.shared) {
        if auth::has_user(&state, request.headers()).await {
            return next.run(request).await;
        }
        of_user = Some(false);
    }
    let version = match &target {
        Some(target) => version(&state, target).await,
        None => None,
    };
    let caches = state.registry.caches();
    let cache = &caches.pages;
    let key = request.uri().to_string();
    let old = version.and_then(|version| cache.get(&key, version));
    if let Some((page, target)) = old.as_ref().zip(target.as_ref())
        && page.is_fresh()
        && page.body.len() <= visitors::PIECE
    {
        return page.respond(target);
    }
    // Not before, as a small shared document that is fresh is for everybody, without a limit.
    let of_user = match of_user {
        Some(of_user) => of_user,
        None => auth::has_user(&state, request.headers()).await,
    };
    let Some((target, version)) = target.zip(version) else {
        return if of_user {
            next.run(request).await
        } else {
            serve_visitor(&state, request, next).await
        };
    };
    let answer = |page: &Page| {
        let response = page.respond(&target);
        if of_user {
            response
        } else {
            sent(&state, response)
        }
    };
    if let Some(page) = old.as_ref().filter(|page| page.is_fresh()) {
        return answer(page);
    }
    let turn = match cache.turn(&key, of_user) {
        Turn::Own(turn) => Some(turn),
        Turn::Other {
            running,
            of_user: by_user,
        } => {
            if let Some(old) = &old {
                return answer(old);
            }
            if of_user && !by_user {
                // That render may wait for the limits of visitors.
                return next.run(request).await;
            }
            drop(running.lock().await);
            None
        }
    };
    if let Some(page) = cache.get(&key, version).filter(|page| page.is_fresh()) {
        return answer(&page);
    }
    if turn.is_none() && of_user {
        // That render gave no page to keep, and another one hardly would.
        return next.run(request).await;
    }
    let permit = if of_user {
        None
    } else {
        match visitors::admit(&caches.visitor_renders, None).await {
            Ok(permit) => permit,
            Err(_) => return old.map_or_else(busy, |old| answer(&old)),
        }
    };

    let (mut parts, _) = request.into_parts();
    // A user doesn't get the page without what a visitor may not read, or with a failed read.
    let own = of_user.then(|| (parts.clone(), next.clone()));
    parts.headers.remove(header::COOKIE);
    let mark = Fill::new(of_user);
    parts.extensions.insert(mark.clone());
    let errors = error::server_errors();
    let rendered = Instant::now();
    let render = async {
        let response = next.run(Request::from_parts(parts, Body::empty())).await;
        let failed = response.status().is_server_error();
        let (response, body) = read(response).await;
        (response, body, failed)
    };
    let done = tokio::select! {
        done = render => Some(done),
        // The rest of a page that nobody gets isn't worth the wait.
        () = mark.wait(), if own.is_some() || old.is_some() => None,
    };
    let (response, body, failed) = match done {
        Some((response, body, failed)) => (Some(response), body, failed),
        None => (None, None, true),
    };
    let failed = failed || mark.failed() || errors != error::server_errors();
    if let Some((body, response)) = body.clone().zip(response.as_ref()).filter(|_| !failed) {
        let page = Arc::new(Page {
            version,
            rendered,
            headers: response.headers().clone(),
            body,
        });
        cache.insert(key, page.clone());
        return answer(&page);
    }
    if let Some(old) = old.filter(|_| failed) {
        return answer(&old);
    }
    if let Some((parts, next)) = own {
        drop(turn);
        return next.run(Request::from_parts(parts, Body::empty())).await;
    }
    let response = response.expect("only a page with another one to show stops early");
    complete(&state, response, permit).await
}

/// Answers a browser call. Its reads have limits of their own, but not its body and its answer.
async fn serve_call(state: &AppState, request: Request, next: Next) -> Response {
    let headers = request.headers().clone();
    let mut of_user = None;
    let mut form = None;
    let request = if request.body().is_end_stream() {
        request
    } else if auth::has_user(state, &headers).await {
        of_user = Some(true);
        request
    } else {
        of_user = Some(false);
        let (parts, body) = request.into_parts();
        let read = match visitors::read_form(state, body).await {
            Ok(read) => form.insert(read),
            Err(err) => return err.into_response(),
        };
        Request::from_parts(parts, Body::from(read.bytes.clone()))
    };
    let response = next.run(request).await;
    drop(form);
    let size = response.body().size_hint().exact();
    if size.is_none_or(|size| size <= visitors::PIECE as u64) {
        return response;
    }
    let of_user = match of_user {
        Some(of_user) => of_user,
        None => auth::has_user(state, &headers).await,
    };
    if of_user {
        response
    } else {
        sent(state, response)
    }
}

/// Answers a visitor's request for a page that the cache doesn't have, within the limit of such
/// pages.
async fn serve_visitor(state: &AppState, request: Request, next: Next) -> Response {
    let (parts, body) = request.into_parts();
    let form = match visitors::read_form(state, body).await {
        Ok(form) => form,
        Err(err) => return err.into_response(),
    };
    let request = Request::from_parts(parts, Body::from(form.bytes.clone()));
    let caches = state.registry.caches();
    let path = request.uri().path();
    let limit = if matches!(path, "/sign-in" | "/device") || path.starts_with("/sign-in/") {
        &caches.visitor_sign_ins
    } else {
        &caches.visitor_renders
    };
    match visitors::admit(limit, None).await {
        Ok(permit) => complete(state, next.run(request).await, permit).await,
        Err(_) => busy(),
    }
}

/// A visitor's `response`, which has rendered to its end. Only then the `render` permit is free, so
/// a client that reads slowly keeps no one from rendering.
async fn complete<P>(state: &AppState, response: Response, render: P) -> Response {
    let (parts, body) = response.into_parts();
    let mut stream = body.into_data_stream();
    let mut read = Vec::new();
    while let Some(chunk) = stream.next().await {
        match chunk {
            Ok(chunk) => read.extend_from_slice(&chunk),
            Err(err) => {
                // What is there tells how it ends.
                read.truncate(visitors::PIECE);
                let broken = resume(read, Err(err), stream);
                return Response::from_parts(parts, broken);
            }
        }
    }
    drop(render);
    sent(state, Response::from_parts(parts, Body::from(read)))
}

/// A visitor's `response`, which waits for its client only within the limit of such pages.
fn sent(state: &AppState, response: Response) -> Response {
    visitors::hold_page(state, response).unwrap_or_else(busy)
}

/// The page that a visitor gets when too many others render. It takes no render itself.
fn busy() -> Response {
    let page = Html(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width\"><title>Busy</title>\
         <p>Too many visitors are reading at once. <a href=\"/sign-in\">Sign in</a>, or try again \
         in a few seconds.</p></html>",
    );
    let headers = [
        (header::RETRY_AFTER, visitors::RETRY_AFTER),
        (header::CACHE_CONTROL, api::PRIVATE),
    ];
    (StatusCode::SERVICE_UNAVAILABLE, headers, page).into_response()
}

/// A page that the cache may answer.
struct Target {
    /// The project that the page is of; `None` for the home page.
    project: Option<ProjectPath>,
    /// It is a shared document.
    shared: bool,
}

/// The page that `request` asks for, if the cache may answer it. One that isn't shared is for
/// visitors only.
fn target(request: &Request) -> Option<Target> {
    let uri = request.uri();
    let authorized = request.headers().contains_key(header::AUTHORIZATION);
    if request.method() != Method::GET || authorized {
        return None;
    }
    if uri.path() == "/" {
        return Some(Target {
            project: None,
            shared: false,
        });
    }
    let (path, page) = subprojects::page_project(uri)?;
    Some(Target {
        project: Some(path),
        shared: shared(page) && !for_navigation(uri),
    })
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
