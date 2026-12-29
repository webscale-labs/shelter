//! The second listener, which serves the hosted sites ([`sites`]) and nothing else: it has no route,
//! session, or page cache of Shelter. The first one refuses the hosts of this one ([`refuse_sites`]).
//!
//! The host of each request picks the site, as browsers share a connection between the hosts below one
//! wildcard certificate. `X-Forwarded-Host` doesn't count. A file is a byte range of the stored NAR,
//! and only the index of the NAR says which one: no path of a file system is made of a request.
//!
//! A site that not everyone may open answers those who may not as if it didn't exist: a page asks them to
//! sign in ([`site_access`]), as on every host without a site, and anything else gets `401`.
//!
//! The requests to an app go on to its program ([`site_proxy`]), once all of this is checked. One that Shelter
//! refuses never reaches it, and doesn't start it.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, ensure};
use bytes::Bytes;
use clap::Args;
use futures::{Stream, TryStreamExt as _};
use hyper::upgrade::OnUpgrade;
use shelter_proto::byte_lru::ByteLru;
use tokio::net::TcpListener;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::{Instant, timeout};
use tower_http::trace::TraceLayer;
use treat::assets::{AssetPart, ByteRange};
use treat::axum::body::Body;
use treat::axum::extract::{ConnectInfo, Request, State};
use treat::axum::http::request::Parts;
use treat::axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, header};
use treat::axum::middleware::{Next, from_fn_with_state};
use treat::axum::response::{IntoResponse as _, Response};
use treat::axum::serve::ListenerExt as _;
use treat::axum::{self, Router};

use crate::AppState;
use crate::server::api::if_none_match;
use crate::server::background::Background;
use crate::server::client_address::TrustedProxies;
use crate::server::error::{ApiError, ApiResult};
use crate::server::permits::Keyed;
use crate::server::site_access::{self, Pass, UNKNOWN};
use crate::server::site_apps::{self, Deployed, Unavailable};
use crate::server::site_files::{Answer, File, Index};
use crate::server::site_proxy::{self, Front, Leave, Sent};
use crate::server::sites::{self, Address, Content, Shown, Site};
use crate::server::storage::{self, SITES};
use crate::server::typeid::UserId;
use crate::server::{auth, data_lock, visitors};

/// Responses over [`visitors::PIECE`] bytes that all sites together send at once.
const DOWNLOADS: usize = 256;

/// Those of one site.
const SITE_DOWNLOADS: usize = 64;

/// Those of one client address.
const CLIENT_DOWNLOADS: usize = 32;

/// How long such a response waits for a place.
const DOWNLOAD_WAIT: Duration = Duration::from_secs(30);

/// Requests and WebSockets that all apps together have at once.
const APP_REQUESTS: usize = 512;

/// Those of one app.
const ONE_APP_REQUESTS: usize = 100;

/// Those of one client address.
const CLIENT_REQUESTS: usize = 32;

/// The files that all of these have open at most, with the places of readers: a connection to the client, and
/// one to the app or a file.
pub fn open_files(apps: bool) -> u64 {
    let requests = DOWNLOADS + if apps { APP_REQUESTS } else { 0 };
    2 * 2 * requests as u64
}

/// How long such a request waits for a place.
const REQUEST_WAIT: Duration = Duration::from_secs(10);

/// How long a page waits for an app that starts, before it says so.
const PAGE_START: Duration = Duration::from_secs(3);

/// How long any other request waits for that.
const START: Duration = Duration::from_secs(90);

/// How long a request waits before it looks for the next deployment, if its app went offline.
const OFFLINE_WAIT: Duration = Duration::from_millis(250);

/// How often a request to an app checks that its reader may still open the site.
const APP_RECHECK: Duration = Duration::from_secs(5);

/// Indexes that are read from the database at once: one takes up to 7 MB meanwhile.
const INDEX_READS: usize = 4;

/// Bytes of the indexes that stay in memory.
const INDEX_BYTES: usize = 32 << 20;

/// How long a server in a development session waits before it tries to take the port again.
const REBIND: Duration = Duration::from_millis(100);

/// How long it waits before it says so. The last process ends sooner.
const REBIND_QUIET: Duration = Duration::from_secs(10);

/// How often a download checks that its reader may still open the site.
const RECHECK: Duration = Duration::from_secs(1);

/// The path that belongs to Shelter on every site.
const OWN: &str = "_shelter";

const SERVICE_WORKER: HeaderName = HeaderName::from_static("service-worker");

/// Hosting of static sites: all three options, or none.
#[derive(Args, Debug)]
pub struct SiteArgs {
    /// Address on which the hosted sites are served.
    #[arg(
        long,
        env = "SHELTER_SITES_LISTEN",
        requires = "preview_domain",
        requires = "site_domain"
    )]
    sites_listen: Option<SocketAddr>,

    /// Domain below which the previews of proposals are hosted.
    #[arg(long, env = "SHELTER_PREVIEW_DOMAIN", requires = "sites_listen", value_parser = domain)]
    preview_domain: Option<String>,

    /// Domain below which the production sites are hosted.
    #[arg(long, env = "SHELTER_SITE_DOMAIN", requires = "sites_listen", value_parser = domain)]
    site_domain: Option<String>,
}

impl SiteArgs {
    /// Takes the port, if sites are hosted, for a server with the public `origin` behind
    /// `trusted_proxies`.
    pub async fn listen(
        self,
        origin: &str,
        trusted_proxies: &[String],
    ) -> anyhow::Result<Option<Hosting>> {
        let (Some(address), Some(preview), Some(production)) =
            (self.sites_listen, self.preview_domain, self.site_domain)
        else {
            return Ok(None);
        };
        let mut domains = Domains::new(preview, production, origin)?;
        if !domains.is_https() && domains.port.is_some() {
            // Without a proxy, each listener is reached at its own port.
            domains.port = Some(address.port());
        }
        let proxies = TrustedProxies::parse(trusted_proxies)?;
        let listener = match TcpListener::bind(address).await {
            Ok(listener) => Some(listener),
            // The last process ends when this one answers.
            Err(err) if in_use(&err) && data_lock::in_dev_session() => None,
            Err(err) => return Err(err).with_context(|| format!("failed to listen on {address}")),
        };
        Ok(Some(Hosting {
            domains,
            proxies,
            address,
            listener,
        }))
    }
}

fn in_use(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::AddrInUse
}

/// Whether `name` is a domain name in ASCII with two parts or more, of any length.
pub(crate) fn is_domain(name: &str) -> bool {
    let valid = |part: &str| {
        (1..=63).contains(&part.len())
            && !part.starts_with('-')
            && !part.ends_with('-')
            && (part.bytes()).all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    };
    let address = (name.rsplit('.').next()).is_some_and(|last| last.parse::<u64>().is_ok());
    name.contains('.') && name.split('.').all(valid) && !address
}

/// A domain name in lower case. A label of a site must fit before it.
fn domain(text: &str) -> Result<String, String> {
    let name = text.to_ascii_lowercase();
    if name.len() <= 253 - 64 && is_domain(&name) {
        Ok(name)
    } else {
        Err("not a domain name such as sites.example.com".to_owned())
    }
}

/// The hosting domains, and how browsers reach them.
#[derive(Clone, Debug)]
pub struct Domains {
    /// The host of Shelter itself.
    own: String,
    preview: String,
    production: String,
    scheme: &'static str,
    /// `None` for the default one of the scheme.
    port: Option<u16>,
}

/// Whether `host` is `domain` or below it.
fn is_in(host: &str, domain: &str) -> bool {
    (host.strip_suffix(domain)).is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
}

impl Domains {
    /// Refuses domains that contain one another or the host of `origin`: a site could then set cookies
    /// for the other one.
    pub fn new(preview: String, production: String, origin: &str) -> anyhow::Result<Self> {
        let uri: Uri = (origin.parse()).with_context(|| format!("{origin} is not an origin"))?;
        let own = (uri.host().and_then(host_name))
            .with_context(|| format!("the origin {origin} has no host"))?;
        for (a, b) in [
            (&own, &preview),
            (&own, &production),
            (&preview, &production),
        ] {
            // Browsers keep no cookies for all of `localhost`, as for a top-level domain.
            let local = a == "localhost" && a != b;
            ensure!(
                local || !(is_in(a, b) || is_in(b, a)),
                "{a} and {b} must not contain one another: Shelter, previews and sites need \
                 domains of their own"
            );
            let last_two = |name: &str| {
                let mut parts = name.rsplitn(3, '.');
                Some((parts.next()?.to_owned(), parts.next()?.to_owned()))
            };
            if last_two(a) == last_two(b) && !b.ends_with(".localhost") {
                tracing::warn!(
                    "{a} and {b} may be the same site for browsers; use different domains"
                );
            }
        }
        Ok(Self {
            own,
            preview,
            production,
            scheme: match uri.scheme_str() {
                Some("https") => "https",
                _ => "http",
            },
            port: uri.port_u16(),
        })
    }

    /// Whether browsers reach the sites, and Shelter, over HTTPS.
    pub fn is_https(&self) -> bool {
        self.scheme == "https"
    }

    /// Whether `host` is the host of Shelter or a hosting domain, or below one. All other names below
    /// `localhost` are free, as in [`Domains::new`].
    pub(crate) fn has(&self, host: &str) -> bool {
        let below_own = self.own != "localhost" && is_in(host, &self.own);
        host == self.own || below_own || !matches!(self.address(host), Address::Custom(_))
    }

    /// The URL of the site at `address`, without a `/` at the end.
    pub fn url(&self, address: Address<'_>) -> String {
        let host = match address {
            Address::Preview(label) => format!("{label}.{}", self.preview),
            Address::Production(label) => format!("{label}.{}", self.production),
            Address::Custom(host) => host.to_owned(),
        };
        let port = self.port.map(|port| format!(":{port}")).unwrap_or_default();
        format!("{}://{host}{port}", self.scheme)
    }

    pub(crate) fn address<'a>(&self, host: &'a str) -> Address<'a> {
        let label = |domain: &str| {
            let rest = host.strip_suffix(domain).filter(|_| is_in(host, domain))?;
            Some(rest.strip_suffix('.').unwrap_or(rest))
        };
        if let Some(label) = label(&self.preview) {
            Address::Preview(label)
        } else if let Some(label) = label(&self.production) {
            Address::Production(label)
        } else {
            Address::Custom(host)
        }
    }
}

/// The name in a `Host` header or an authority: in lower case, without the port and one final dot.
pub(crate) fn host_name(text: &str) -> Option<String> {
    let (name, port) = match text.rsplit_once(':') {
        Some(split) if !text.ends_with(']') => split,
        _ => (text, ""),
    };
    let name = name.strip_suffix('.').unwrap_or(name);
    let valid = !name.is_empty()
        && (name.bytes()).all(|byte| byte.is_ascii_alphanumeric() || b"-._:[]".contains(&byte))
        && port.bytes().all(|byte| byte.is_ascii_digit());
    valid.then(|| name.to_ascii_lowercase())
}

/// The names of all hosts that a request gives: the authority of its target, as HTTP/2 has it, and its
/// `Host` headers. `None` stands for one that is no name.
fn host_names(uri: &Uri, headers: &HeaderMap) -> Vec<Option<String>> {
    let authority = uri.authority().map(|authority| authority.as_str());
    let hosts = headers.get_all(header::HOST).iter();
    (authority.map(Some).into_iter())
        .chain(hosts.map(|host| host.to_str().ok()))
        .map(|host| host.and_then(host_name))
        .collect()
}

/// The host of a request: `None` if it has none, more than one `Host`, or an authority that differs.
fn host(parts: &Parts) -> Option<String> {
    if parts.headers.get_all(header::HOST).iter().count() > 1 {
        return None;
    }
    let mut names = host_names(&parts.uri, &parts.headers).into_iter();
    let host = names.next()??;
    names
        .all(|name| name.as_ref() == Some(&host))
        .then_some(host)
}

/// Lets `router`, which serves Shelter, answer `421` to a request for a host of the sites.
pub fn refuse_sites(router: Router, domains: Domains) -> Router {
    router.layer(from_fn_with_state(
        domains,
        async |State(domains): State<Domains>, request: Request, next: Next| {
            let hosts = host_names(request.uri(), request.headers());
            let hosted = |host: &String| !matches!(domains.address(host), Address::Custom(_));
            if hosts.iter().flatten().any(hosted) {
                return StatusCode::MISDIRECTED_REQUEST.into_response();
            }
            next.run(request).await
        },
    ))
}

/// The hosting of a server that starts.
pub struct Hosting {
    domains: Domains,
    proxies: TrustedProxies,
    address: SocketAddr,
    /// `None` while the last process of a development session has the port.
    listener: Option<TcpListener>,
}

impl Hosting {
    pub fn domains(&self) -> &Domains {
        &self.domains
    }

    /// Serves the sites until `background` closes the ports and the open requests end.
    pub async fn serve(self, state: AppState, background: &Background) -> std::io::Result<()> {
        let bind = async {
            if let Some(listener) = self.listener {
                return Ok(listener);
            }
            let start = Instant::now();
            let mut quiet = true;
            loop {
                match TcpListener::bind(self.address).await {
                    Err(err) if in_use(&err) => tokio::time::sleep(REBIND).await,
                    bound => return bound,
                }
                if quiet && start.elapsed() > REBIND_QUIET {
                    quiet = false;
                    let address = self.address;
                    tracing::warn!("no sites are served: another program still has {address}");
                }
            }
        };
        let Some(listener) = background.until_close(bind).await.transpose()? else {
            return Ok(());
        };
        tracing::info!("serving hosted sites on http://{}", listener.local_addr()?);
        let listener = listener.tap_io(|connection| {
            // Else the last piece of a file waits for the client. A failure only costs that time.
            let _ = connection.set_nodelay(true);
        });
        let service = router(state, self.domains, self.proxies)
            .into_make_service_with_connect_info::<SocketAddr>();
        axum::serve(listener, service)
            .with_graceful_shutdown(background.closed())
            .await
    }
}

/// The places of the large responses that are sent at once, or of the requests to apps.
struct Places {
    all: Arc<Semaphore>,
    sites: Keyed<i64>,
    clients: Keyed<Option<IpAddr>>,
    wait: Duration,
}

/// A place, until it is dropped.
type Place = [OwnedSemaphorePermit; 3];

impl Places {
    fn of_downloads() -> Self {
        Self {
            all: Arc::new(Semaphore::new(DOWNLOADS)),
            sites: Keyed::new(SITE_DOWNLOADS),
            clients: Keyed::new(CLIENT_DOWNLOADS),
            wait: DOWNLOAD_WAIT,
        }
    }

    fn of_apps() -> Self {
        Self {
            all: Arc::new(Semaphore::new(APP_REQUESTS)),
            sites: Keyed::new(ONE_APP_REQUESTS),
            clients: Keyed::new(CLIENT_REQUESTS),
            wait: REQUEST_WAIT,
        }
    }

    /// Waits for a place for the site `environment`; `None` if there is none in time.
    ///
    /// The order matters: who waits for the places of a client or a site takes none that others could
    /// have.
    async fn take(&self, environment: i64, client: Option<IpAddr>) -> Option<Place> {
        let take = async {
            let client = self.clients.of(client).acquire_owned().await.ok()?;
            let site = self.sites.of(environment).acquire_owned().await.ok()?;
            let all = self.all.clone().acquire_owned().await.ok()?;
            Some([client, site, all])
        };
        timeout(self.wait, take).await.ok()?
    }
}

struct Server {
    state: AppState,
    domains: Domains,
    proxies: TrustedProxies,
    /// The indexes of the NARs that were asked for last.
    indexes: ByteLru<IndexKey, Arc<Index>>,
    /// One index is read once at a time.
    index_reads: Keyed<IndexKey>,
    all_index_reads: Semaphore,
    /// Of requests without an account.
    visitor_places: Places,
    /// Of readers who signed in, so that visitors can't keep them waiting.
    reader_places: Places,
    /// The same for requests to apps.
    app_visitor_places: Places,
    app_reader_places: Places,
}

/// A request to a site that its caller may open.
struct Visit<'a> {
    parts: &'a Parts,
    host: &'a str,
    pass: Option<Pass>,
    site: Site,
    /// Who signed in, unless everyone may open the site.
    reader: Option<UserId>,
    /// Before the check that they may.
    checked: Instant,
}

/// What only an app gets of a request.
struct Rest {
    body: Sent,
    /// The connection to the client, if it may become one for another protocol.
    upgrade: Option<OnUpgrade>,
}

/// A project and the asset ID of a NAR.
type IndexKey = (storage::ProjectId, String);

impl Server {
    fn new(state: AppState, domains: Domains, proxies: TrustedProxies) -> Self {
        Self {
            state,
            domains,
            proxies,
            indexes: ByteLru::new(INDEX_BYTES),
            index_reads: Keyed::new(1),
            all_index_reads: Semaphore::new(INDEX_READS),
            visitor_places: Places::of_downloads(),
            reader_places: Places::of_downloads(),
            app_visitor_places: Places::of_apps(),
            app_reader_places: Places::of_apps(),
        }
    }
}

pub fn router(state: AppState, domains: Domains, proxies: TrustedProxies) -> Router {
    let server = Arc::new(Server::new(state, domains, proxies));
    let trace = TraceLayer::new_for_http()
        .make_span_with(|request: &Request| {
            // Without the query, which may hold a secret.
            tracing::debug_span!("site", method = %request.method(), path = request.uri().path())
        })
        // An app may answer 500 as it likes, and one that starts answers 503. What fails here has a line
        // of its own.
        .on_failure(());
    Router::new()
        .fallback(answer)
        .with_state(server)
        .layer(trace)
}

async fn answer(State(server): State<Arc<Server>>, request: Request) -> Response {
    let (mut parts, body) = request.into_parts();
    let mut rest = Some(Rest {
        body: Sent::new(body, &server.state.background),
        upgrade: parts.extensions.remove(),
    });
    let (response, site) = match host(&parts) {
        Some(host) => server.answer(&host, &parts, &mut rest).await,
        None => (page(StatusCode::BAD_REQUEST, "Bad request"), None),
    };
    let response = finish(response, site.as_ref());
    match rest {
        Some(rest) => rest.body.read_after(response),
        None => response,
    }
}

fn page(status: StatusCode, text: &'static str) -> Response {
    (status, text).into_response()
}

fn not_found() -> Response {
    page(StatusCode::NOT_FOUND, "Not found")
}

fn failed(host: &str, err: ApiError) -> Response {
    tracing::error!(
        host,
        code = err.code,
        "a site can't answer: {}",
        err.message
    );
    page(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
}

/// `response` with the headers that every answer of `site` has, except where it has stricter ones.
/// `None` is a host without a site, or with one that the caller may not open.
fn finish(mut response: Response, site: Option<&Site>) -> Response {
    let headers = response.headers_mut();
    let mut set = |name: HeaderName, value| {
        let value = HeaderValue::from_static(value);
        headers.entry(name).or_insert(value);
    };
    set(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    let everyone = site.is_some_and(|site| site.everyone);
    if everyone {
        set(header::CACHE_CONTROL, "public, max-age=0, must-revalidate");
    } else {
        set(header::CACHE_CONTROL, "private, no-cache");
        set(
            HeaderName::from_static("cross-origin-resource-policy"),
            "same-origin",
        );
        set(header::X_FRAME_OPTIONS, "SAMEORIGIN");
        set(header::REFERRER_POLICY, "same-origin");
    }
    if !everyone || site.is_some_and(|site| site.preview) {
        set(HeaderName::from_static("x-robots-tag"), "noindex");
    }
    response
}

/// Whether `site` refuses a request because another site makes it. `None` refuses what any site for some
/// does.
///
/// Previews are the same site as their neighbours for a browser, so one could load the scripts of
/// another with the cookie of a reader.
fn refuses(site: Option<&Site>, method: &Method, headers: &HeaderMap) -> bool {
    let everyone = site.is_some_and(|site| site.everyone);
    let foreign = (headers.get_all("sec-fetch-site").iter())
        .any(|from| from != "same-origin" && from != "none");
    !everyone && foreign && !site_access::opens_page(method, headers)
}

/// Whether a request wants the script of a service worker that `site` must not have: it could show a page
/// after its reader lost access, or after the next commit.
fn wants_worker(site: Option<&Site>, headers: &HeaderMap) -> bool {
    let allowed = site.is_some_and(|site| site.everyone && !site.preview);
    headers.contains_key(SERVICE_WORKER) && !allowed
}

fn wrong_method(allow: &'static str) -> Response {
    let mut response = page(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed");
    let allow = HeaderValue::from_static(allow);
    response.headers_mut().insert(header::ALLOW, allow);
    response
}

/// The answer to a request that a site with files refuses, whatever it has.
fn refusal(site: Option<&Site>, parts: &Parts) -> Option<Response> {
    if ![Method::GET, Method::HEAD].contains(&parts.method) {
        return Some(wrong_method("GET, HEAD"));
    }
    refusal_to_neighbour(site, parts)
}

/// The answer to a request that `site` refuses because of who makes it, or for a service worker.
fn refusal_to_neighbour(site: Option<&Site>, parts: &Parts) -> Option<Response> {
    if refuses(site, &parts.method, &parts.headers) {
        return Some(page(StatusCode::FORBIDDEN, "Forbidden"));
    }
    wants_worker(site, &parts.headers).then(site_access::no_worker)
}

/// Whether the raw `path` of a request is one of Shelter's own.
fn is_own(path: &str) -> bool {
    let path = percent_encoding::percent_decode_str(path).collect::<Vec<u8>>();
    let first = path
        .split(|byte| *byte == b'/')
        .find(|part| !part.is_empty());
    first == Some(OWN.as_bytes())
}

/// The part of a file of `size` bytes that a `GET` with `headers` asks for. Like a header that is no
/// range, several ranges get the whole file, and so does the range of another version.
fn asked_part(headers: &HeaderMap, etag: &str, size: u64) -> AssetPart {
    let range = || {
        let mut ranges = headers.get_all(header::RANGE).iter();
        let range = ranges.next().filter(|_| ranges.next().is_none())?;
        let (unit, range) = range.to_str().ok()?.split_once('=')?;
        let (first, last) = range.trim().split_once('-')?;
        let number = |text: &str| {
            let digits = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
            // One that doesn't fit is past the end of every file.
            digits.then(|| text.parse().unwrap_or(u64::MAX))
        };
        let range = match (first, last) {
            ("", count) => size.saturating_sub(number(count)?)..size,
            (first, "") => number(first)?..size,
            (first, last) => {
                let (first, last) = (number(first)?, number(last)?);
                if first > last {
                    return None;
                }
                first..last.saturating_add(1).min(size)
            }
        };
        unit.eq_ignore_ascii_case("bytes").then_some(range)
    };
    let mut versions = headers.get_all(header::IF_RANGE).iter();
    match range().filter(|_| versions.all(|version| version == etag)) {
        None => AssetPart::Whole,
        Some(range) if range.is_empty() => AssetPart::Unsatisfiable,
        Some(range) => AssetPart::Range(range),
    }
}

/// The `Content-Type` of the file `name`.
fn content_type(name: &str) -> String {
    let mime = mime_guess::from_path(name).first_or_octet_stream();
    match mime.type_() {
        mime_guess::mime::TEXT => format!("{}; charset=utf-8", mime.essence_str()),
        _ => mime.essence_str().to_owned(),
    }
}

impl Server {
    /// The answer of `host`, and its site if the caller may open that. An app takes `rest`.
    async fn answer(
        self: &Arc<Self>,
        host: &str,
        parts: &Parts,
        rest: &mut Option<Rest>,
    ) -> (Response, Option<Site>) {
        let https = self.domains.is_https();
        let access = &self.state.auth_runtime.site_access;
        if parts.uri.path() == site_access::SESSION {
            let response = refusal(None, parts)
                .map_or_else(
                    || site_access::finish_sign_in(&self.state, https, host, parts),
                    Ok,
                )
                .unwrap_or_else(|err| failed(host, err));
            return (response, None);
        }
        let pass = access.pass(&parts.headers, https, host);
        let mut gone = None;
        let mut starts_until = None;
        loop {
            let checked = Instant::now();
            let (site, reader) = match self.open(host, pass.as_ref(), None).await {
                Ok(Some(open)) => open,
                Ok(None) => {
                    let response = self.closed(host, parts);
                    site_access::even_out(checked).await;
                    return (response, None);
                }
                Err(err) => return (failed(host, err), None),
            };
            if site.everyone && !site.preview && !site.was_open {
                let noted = sites::opened(&self.state.db, site.environment).await;
                if let Err(err) = noted {
                    return (failed(host, err.into()), None);
                }
            }
            let visit = Visit {
                parts,
                host,
                pass,
                site,
                reader,
                checked,
            };
            let response = match &visit.site.content {
                Content::App(app) => self.app(&visit, app, rest, &mut starts_until).await,
                _ => self.respond(&visit).await,
            };
            let site = visit.site;
            match response {
                Ok(Some(mut response)) => {
                    let mut noted = site_access::let_in(&mut response, &parts.headers, https);
                    if noted.is_ok() && visit.reader.is_none() {
                        noted = site_access::end_pass(&mut response, &parts.headers, https);
                    }
                    if let Err(err) = noted {
                        return (failed(host, err), Some(site));
                    }
                    return (response, Some(site));
                }
                Err(err) => return (failed(host, err), Some(site)),
                // Another deployment came online meanwhile, and a clean-up took the files of this one.
                Ok(None) => {}
            }
            let nar_id = match site.content {
                Content::Files { nar_id, .. } => nar_id,
                Content::App(_) => continue,
                _ => return (not_found(), Some(site)),
            };
            if gone.as_ref() == Some(&nar_id) {
                // The deletion of a project takes the files first.
                tracing::warn!(host, nar_id, "the files of a site are gone");
                return (page(StatusCode::NOT_FOUND, UNKNOWN), None);
            }
            gone = Some(nar_id);
        }
    }

    /// The site of `host`, if a caller with `pass` may open it, and who that is, unless everyone may. For
    /// one who already gets files, `shown` says of which deployment.
    async fn open(
        &self,
        host: &str,
        pass: Option<&Pass>,
        shown: Option<&Shown>,
    ) -> ApiResult<Option<(Site, Option<UserId>)>> {
        let state = &self.state;
        let site = sites::find_for(&state.db, self.domains.address(host), shown).await?;
        let Some(site) = site else {
            return Ok(None);
        };
        if site.everyone {
            return Ok(Some((site, None)));
        }
        let Some(pass) = pass.filter(|pass| pass.environment == site.environment) else {
            return Ok(None);
        };
        let Some(user) = auth::session_user(state, &pass.session).await? else {
            return Ok(None);
        };
        let may = site_access::may_view(state, &site, &user).await?;
        Ok(may.then_some((site, Some(user))))
    }

    /// The answer of `host` to a caller who may open no site there, if there is one: it is the same for
    /// all hosts.
    fn closed(&self, host: &str, parts: &Parts) -> Response {
        // Not what the method says, which an app might allow.
        if let Some(refusal) = refusal_to_neighbour(None, parts) {
            return refusal;
        }
        // The rest of a file must not become a page.
        if !site_access::opens_page(&parts.method, &parts.headers)
            || parts.headers.contains_key(header::RANGE)
        {
            return page(StatusCode::UNAUTHORIZED, "Unauthorized");
        }
        let https = self.domains.is_https();
        site_access::ask_to_sign_in(&self.state, https, host, parts)
            .unwrap_or_else(|err| failed(host, err))
    }

    /// The answer to `visit`. `None` if the files of its site are gone.
    async fn respond(self: &Arc<Self>, visit: &Visit<'_>) -> ApiResult<Option<Response>> {
        let Visit { parts, site, .. } = visit;
        if let Some(refusal) = refusal(Some(site), parts) {
            return Ok(Some(refusal));
        }
        let (nar_id, spa) = match &site.content {
            Content::Nothing => {
                let text = "Nothing is deployed here yet.";
                return Ok(Some(page(StatusCode::NOT_FOUND, text)));
            }
            Content::Ended => {
                let text = "This preview has ended.";
                return Ok(Some(page(StatusCode::NOT_FOUND, text)));
            }
            Content::App(_) => {
                return Ok(Some(page(StatusCode::NOT_FOUND, site_apps::REFUSAL)));
            }
            Content::Files { nar_id, spa } => (nar_id, *spa),
        };
        let path = parts.uri.path();
        if is_own(path) {
            return Ok(Some(not_found()));
        }
        let Some(index) = self.index(site, nar_id).await? else {
            return Ok(None);
        };
        match index.lookup(path, spa) {
            Answer::File(file) => self.file(visit, nar_id, &file, StatusCode::OK).await,
            Answer::Redirect(location) => {
                let to = [(header::LOCATION, location)];
                Ok(Some((StatusCode::PERMANENT_REDIRECT, to).into_response()))
            }
            Answer::NotFound(Some(file)) => {
                let status = StatusCode::NOT_FOUND;
                self.file(visit, nar_id, &file, status).await
            }
            Answer::NotFound(None) => Ok(Some(not_found())),
        }
    }

    async fn index(&self, site: &Site, nar_id: &str) -> ApiResult<Option<Arc<Index>>> {
        let key = (site.project.storage_id(), nar_id.to_owned());
        if let Some(index) = self.indexes.get(&key) {
            return Ok(Some(index));
        }
        let turn = self.index_reads.of(key.clone()).acquire_owned().await;
        let _turn = turn.map_err(ApiError::internal)?;
        if let Some(index) = self.indexes.get(&key) {
            return Ok(Some(index));
        }
        let read = self.all_index_reads.acquire().await;
        let _read = read.map_err(ApiError::internal)?;
        let storage = self.state.registry.storage();
        let Some(index) = storage.site_index(key.0, nar_id).await? else {
            return Ok(None);
        };
        let (size, index) = (index.memory(), Arc::new(index));
        self.indexes.insert_sized(key, index.clone(), size);
        Ok(Some(index))
    }

    /// The answer to `visit` from `app`, which takes `rest`. `None` if it went offline meanwhile: another
    /// deployment may be online. All of that ends at `starts_until`.
    async fn app(
        self: &Arc<Self>,
        visit: &Visit<'_>,
        app: &Deployed,
        rest: &mut Option<Rest>,
        starts_until: &mut Option<Instant>,
    ) -> ApiResult<Option<Response>> {
        let (parts, site) = (visit.parts, &visit.site);
        if is_own(parts.uri.path()) {
            return Ok(Some(not_found()));
        }
        if [Method::CONNECT, Method::TRACE].contains(&parts.method) {
            let allow = "GET, HEAD, POST, PUT, PATCH, DELETE, OPTIONS";
            return Ok(Some(wrong_method(allow)));
        }
        let url = self.domains.url(self.domains.address(visit.host));
        let front = Front {
            client: self.client(parts),
            everyone: site.everyone,
            preview: site.preview,
            origin: url,
        };
        if !site.everyone && front.is_foreign(&parts.headers) {
            return Ok(Some(page(StatusCode::FORBIDDEN, "Forbidden")));
        }
        if let Some(refusal) = refusal_to_neighbour(Some(site), parts) {
            return Ok(Some(refusal));
        }
        if let Some(refusal) = site_proxy::wrong_coding(&parts.headers) {
            return Ok(Some(refusal));
        }
        if (rest.as_ref()).is_some_and(|rest| rest.body.least() > site_proxy::MAX_BODY) {
            return Ok(Some(site_proxy::too_large()));
        }
        let Some(apps) = &self.state.apps else {
            return Ok(Some(page(StatusCode::NOT_FOUND, site_apps::REFUSAL)));
        };
        let unavailable = |text| site_proxy::page(StatusCode::SERVICE_UNAVAILABLE, text);
        let retry = |text, after: HeaderValue| {
            let mut response = unavailable(text);
            response.headers_mut().insert(header::RETRY_AFTER, after);
            Ok(Some(response))
        };
        let places = match visit.reader {
            Some(_) => &self.app_reader_places,
            None => &self.app_visitor_places,
        };
        let Some(place) = self.place(visit, places).await else {
            return retry("Too many requests at once", visitors::RETRY_AFTER);
        };
        let is_page = site_access::opens_page(&parts.method, &parts.headers);
        let wait = if is_page { PAGE_START } else { START };
        let until = *starts_until.get_or_insert_with(|| Instant::now() + wait);
        let leave = Leave::after(self.clone().closes(visit));
        let Some(opened) = leave.until(apps.open(app, until)).await else {
            return Ok(Some(site_proxy::page(
                StatusCode::BAD_GATEWAY,
                site_proxy::STOPPED,
            )));
        };
        let connection = match opened {
            Ok(connection) => connection,
            Err(Unavailable::Starting) if Instant::now() < until => {
                tokio::time::sleep(OFFLINE_WAIT).await;
                return Ok(None);
            }
            Err(Unavailable::Starting) => {
                let mut response = unavailable("Starting…");
                let headers = response.headers_mut();
                let soon = HeaderValue::from_static("2");
                headers.insert(header::RETRY_AFTER, soon.clone());
                if is_page {
                    headers.insert(header::REFRESH, soon);
                }
                return Ok(Some(response));
            }
            Err(Unavailable::Failed { retry_after }) => {
                let after = retry_after.as_secs_f64().ceil().max(1.0) as u64;
                return retry("The app doesn't start. Try again later.", after.into());
            }
            Err(Unavailable::NoPlace) => {
                let text = "All places for apps are taken. Try again soon.";
                return retry(text, visitors::RETRY_AFTER);
            }
            Err(Unavailable::NoAnswer) => {
                let response = site_proxy::page(StatusCode::BAD_GATEWAY, site_proxy::INVALID);
                return Ok(Some(response));
            }
        };
        let rest = rest
            .take()
            .ok_or_else(|| ApiError::internal("a request went to two apps"))?;
        let passed = site_proxy::pass(
            &self.state,
            &front,
            parts,
            (rest.body, rest.upgrade),
            connection,
            leave,
            place,
        );
        Ok(Some(passed.await))
    }

    /// Completes when the caller of `visit` may no longer open what they saw, or when the server stops.
    fn closes(self: Arc<Self>, visit: &Visit<'_>) -> impl Future<Output = ()> + Send + 'static {
        let (host, pass) = (visit.host.to_owned(), visit.pass);
        let shown = visit.site.shown.clone();
        let environment = visit.site.environment;
        async move {
            let closed = async {
                loop {
                    tokio::time::sleep(APP_RECHECK).await;
                    let open = self.still_open(&host, pass.as_ref(), &shown, environment);
                    match open.await {
                        Ok(true) => {}
                        Ok(false) => return,
                        Err(err) => {
                            return tracing::error!(host, "a request to an app ends: {err}");
                        }
                    }
                }
            };
            self.state.background.until_close(closed).await;
        }
    }

    /// The address that the limits count for.
    fn client(&self, parts: &Parts) -> Option<IpAddr> {
        let peer = parts.extensions.get::<ConnectInfo<SocketAddr>>();
        peer.map(|peer| self.proxies.client(peer.0.ip(), &parts.headers))
    }

    /// Waits for one of `places` for `visit`, but not when the server stops.
    async fn place(&self, visit: &Visit<'_>, places: &Places) -> Option<Place> {
        let place = places.take(visit.site.environment, self.client(visit.parts));
        self.state.background.until_close(place).await?
    }

    /// Whether a caller with `pass` may still open what they were `shown` of `environment` at `host`.
    async fn still_open(
        &self,
        host: &str,
        pass: Option<&Pass>,
        shown: &Shown,
        environment: i64,
    ) -> ApiResult<bool> {
        let open = self.open(host, pass, Some(shown)).await?;
        Ok(open.is_some_and(|(site, _)| {
            site.environment == environment && !matches!(site.content, Content::Ended)
        }))
    }

    /// `pieces` of a response to `visit`, as long as the caller may open the site: the rest of a large
    /// file would else go on for hours after a role or a session ended.
    fn while_open(
        self: &Arc<Self>,
        visit: &Visit<'_>,
        pieces: impl Stream<Item = ApiResult<Bytes>> + Send + 'static,
    ) -> impl Stream<Item = ApiResult<Bytes>> + Send + 'static {
        let server = self.clone();
        let (host, pass) = (visit.host.to_owned(), visit.pass);
        let shown = visit.site.shown.clone();
        let environment = visit.site.environment;
        let start = (Box::pin(pieces), visit.checked);
        futures::stream::try_unfold(start, move |(mut pieces, mut checked)| {
            let (server, host, shown) = (server.clone(), host.clone(), shown.clone());
            async move {
                let Some(piece) = pieces.try_next().await? else {
                    return Ok(None);
                };
                if checked.elapsed() >= RECHECK {
                    checked = Instant::now();
                    let open = server.still_open(&host, pass.as_ref(), &shown, environment);
                    if !open.await? {
                        let text = "the reader may no longer open the site";
                        return Err(ApiError::forbidden(text));
                    }
                }
                Ok(Some((piece, (pieces, checked))))
            }
        })
    }

    /// The answer with `file` of the NAR `nar_id`. Conditions and ranges count only with `200`.
    /// `None` if the NAR is gone.
    async fn file(
        self: &Arc<Self>,
        visit: &Visit<'_>,
        nar_id: &str,
        file: &File,
        status: StatusCode,
    ) -> ApiResult<Option<Response>> {
        let parts = visit.parts;
        let etag = format!("\"{}\"", file.sha256);
        let get = parts.method == Method::GET;
        let mut response = Response::new(Body::empty());
        *response.status_mut() = status;
        let headers = response.headers_mut();
        let value = |text: String| HeaderValue::try_from(text).map_err(ApiError::internal);
        let mut range = 0..file.size;
        if status == StatusCode::OK {
            headers.insert(header::ETAG, value(etag.clone())?);
            headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
            if if_none_match(&parts.headers, &etag) {
                *response.status_mut() = StatusCode::NOT_MODIFIED;
                return Ok(Some(response));
            }
            let part = match get {
                true => asked_part(&parts.headers, &etag, file.size),
                false => AssetPart::Whole,
            };
            match part {
                AssetPart::Whole => {}
                AssetPart::Range(part) => {
                    let text = format!("bytes {}-{}/{}", part.start, part.end - 1, file.size);
                    headers.insert(header::CONTENT_RANGE, value(text)?);
                    *response.status_mut() = StatusCode::PARTIAL_CONTENT;
                    range = part;
                }
                AssetPart::Unsatisfiable => {
                    let text = format!("bytes */{}", file.size);
                    headers.insert(header::CONTENT_RANGE, value(text)?);
                    *response.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
                    return Ok(Some(response));
                }
            }
        }
        let length = range.end - range.start;
        let headers = response.headers_mut();
        headers.insert(header::CONTENT_TYPE, value(content_type(&file.name))?);
        headers.insert(header::CONTENT_LENGTH, length.into());
        if !get || length == 0 {
            return Ok(Some(response));
        }
        let large = length > visitors::PIECE as u64;
        let place = if large {
            let places = match visit.reader {
                Some(_) => &self.reader_places,
                None => &self.visitor_places,
            };
            let Some(place) = self.place(visit, places).await else {
                let text = "Too many downloads at once";
                let mut response = page(StatusCode::SERVICE_UNAVAILABLE, text);
                let headers = response.headers_mut();
                headers.insert(header::RETRY_AFTER, visitors::RETRY_AFTER);
                return Ok(Some(response));
            };
            Some(place)
        } else {
            None
        };
        let start = file.offset + range.start;
        let asked = ByteRange::Closed(start, start + length - 1);
        let storage = self.state.registry.storage();
        let project = visit.site.project.storage_id();
        let Some(read) = (storage.read_asset(project, nar_id, SITES, Some(asked))).await? else {
            return Ok(None);
        };
        if *read.part() != AssetPart::Range(start..start + length) {
            let text = format!("the site {nar_id} is not stored whole");
            return Err(ApiError::internal(text));
        }
        if !large {
            *response.body_mut() = storage::read_all(read).await?.into();
            return Ok(Some(response));
        }
        let pieces = storage::pieces(read)
            .inspect_err(|err| tracing::error!("a download of a site broke off: {err}"));
        *response.body_mut() = Body::from_stream(self.while_open(visit, pieces));
        let reader = visit.reader.as_ref();
        Ok(Some(visitors::hold(&self.state, response, reader, place)))
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpStream;

    use super::*;
    use crate::server::background::Signals;
    use crate::server::enums::ProjectVisibility::Public;
    use crate::server::nar::testing::file;
    use crate::server::typeid::ProjectId;
    use crate::tests::server;
    use crate::tests::sites::{domains, put_site};

    #[test]
    fn hosting_needs_all_three_options() {
        #[derive(clap::Parser)]
        struct Command {
            #[command(flatten)]
            _sites: SiteArgs,
        }
        let options = [
            "--sites-listen=127.0.0.1:0",
            "--preview-domain=example.net",
            "--site-domain=example.org",
        ];
        for given in 0..8 {
            let chosen = (0..3)
                .filter(|at| given >> at & 1 == 1)
                .map(|at| options[at]);
            let parsed =
                <Command as clap::Parser>::try_parse_from(["test"].into_iter().chain(chosen));
            assert_eq!(parsed.is_ok(), given == 0 || given == 7, "{given:03b}");
        }
    }

    #[test]
    fn a_domain_is_a_plain_name() {
        for (text, name) in [
            ("sites.example.com", Some("sites.example.com")),
            ("Preview.LocalHost", Some("preview.localhost")),
            ("localhost", None),
            ("example.com.", None),
            (".example.com", None),
            ("*.example.com", None),
            ("example.com:80", None),
            ("https://example.com", None),
            ("-a.example.com", None),
            ("127.0.0.1", None),
            ("", None),
        ] {
            assert_eq!(domain(text).ok().as_deref(), name, "{text}");
        }
        // The longest label of a site and a dot fit before the longest domain.
        let long = |last: usize| format!("{0}.{0}.{1}", "a".repeat(63), "b".repeat(last));
        assert_eq!(long(61).len(), 189);
        assert!(domain(&long(61)).is_ok());
        assert!(domain(&long(62)).is_err());
    }

    #[test]
    fn domains_must_not_contain_one_another() {
        for (preview, production, origin, works) in [
            (
                "example.net",
                "example.org",
                "https://shelter.example.com",
                true,
            ),
            (
                "previews.example.com",
                "sites.example.com",
                "https://shelter.example.com",
                true,
            ),
            (
                "preview.localhost",
                "site.localhost",
                "http://localhost:7070",
                true,
            ),
            (
                "preview.localhost",
                "site.localhost",
                "http://127.0.0.1:7070",
                true,
            ),
            (
                "previews.example.com",
                "sites.example.com",
                "https://example.com",
                false,
            ),
            (
                "example.com",
                "example.org",
                "https://Shelter.Example.com",
                false,
            ),
            ("example.net", "example.com", "https://example.com", false),
            ("example.net", "example.net", "https://example.com", false),
            ("a.example.net", "example.net", "https://example.com", false),
            ("example.net", "a.example.net", "https://example.com", false),
            ("a.localhost", "b.a.localhost", "http://localhost", false),
            ("example.net", "example.org", "shelter", true),
            ("example.net", "example.org", "/", false),
        ] {
            let domains = Domains::new(preview.to_owned(), production.to_owned(), origin);
            assert_eq!(domains.is_ok(), works, "{preview} {production} {origin}");
        }
    }

    #[tokio::test]
    async fn links_have_the_scheme_and_port_that_browsers_use() {
        for (origin, scheme, port) in [
            ("https://shelter.example.com", "https", None),
            ("https://shelter.example.com:8443", "https", Some(8443)),
            ("http://shelter.example.com", "http", None),
            ("http://localhost:7070", "http", Some(0)),
        ] {
            let args = SiteArgs {
                sites_listen: Some("127.0.0.1:0".parse().unwrap()),
                preview_domain: Some("preview.localhost".to_owned()),
                site_domain: Some("site.localhost".to_owned()),
            };
            let hosting = args.listen(origin, &[]).await.unwrap().unwrap();
            let port = port.map(|port: u16| format!(":{port}")).unwrap_or_default();
            for (address, host) in [
                (Address::Preview("a"), "a.preview.localhost"),
                (Address::Production("a"), "a.site.localhost"),
                (Address::Custom("www.example.com"), "www.example.com"),
            ] {
                let url = hosting.domains().url(address);
                assert_eq!(url, format!("{scheme}://{host}{port}"));
            }
        }
    }

    fn site(preview: bool, everyone: bool) -> Site {
        Site {
            environment: 1,
            project: ProjectId::new(),
            preview,
            everyone,
            was_open: false,
            shown: Shown::default(),
            content: Content::Nothing,
        }
    }

    #[test]
    fn a_neighbour_gets_nothing_of_a_site_for_some() {
        let load = |from: &'static str, mode: &'static str, dest: &'static str| {
            let mut headers = HeaderMap::new();
            for (name, value) in [
                ("sec-fetch-site", from),
                ("sec-fetch-mode", mode),
                ("sec-fetch-dest", dest),
            ] {
                headers.insert(name, HeaderValue::from_static(value));
            }
            headers
        };
        for (method, headers, refused) in [
            (Method::GET, HeaderMap::new(), false),
            (Method::GET, load("same-origin", "no-cors", "script"), false),
            (Method::GET, load("none", "navigate", "document"), false),
            (
                Method::GET,
                load("same-site", "navigate", "document"),
                false,
            ),
            (
                Method::GET,
                load("cross-site", "navigate", "document"),
                false,
            ),
            (Method::GET, load("same-site", "no-cors", "script"), true),
            (Method::GET, load("cross-site", "cors", "empty"), true),
            (Method::GET, load("same-site", "navigate", "iframe"), true),
            (Method::GET, load("unheard-of", "no-cors", "image"), true),
            (
                Method::HEAD,
                load("same-site", "navigate", "document"),
                true,
            ),
        ] {
            for preview in [false, true] {
                let given = refuses(Some(&site(preview, false)), &method, &headers);
                assert_eq!(given, refused, "{method} {headers:?}");
                assert_eq!(refuses(None, &method, &headers), refused);
                assert!(!refuses(Some(&site(preview, true)), &method, &headers));
            }
        }
        let worker = HeaderMap::from_iter([(SERVICE_WORKER, HeaderValue::from_static("script"))]);
        for (preview, everyone, refused) in [
            (false, true, false),
            (true, true, true),
            (false, false, true),
            (true, false, true),
        ] {
            let given = wants_worker(Some(&site(preview, everyone)), &worker);
            assert_eq!(given, refused, "{preview} {everyone}");
        }
        let response = finish(not_found(), Some(&site(false, false)));
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "private, no-cache"
        );
        assert_eq!(
            response.headers()["cross-origin-resource-policy"],
            "same-origin"
        );
        assert_eq!(response.headers()["x-robots-tag"], "noindex");
    }

    #[tokio::test]
    async fn four_indexes_are_read_at_once() {
        let (_store, state, _) = server().await;
        put_site(&state, "alice/a", Public, "a", &[("a", file(b"a"))]).await;
        let server = Arc::new(Server::new(state, domains(), TrustedProxies::default()));
        let (parts, ()) = Request::get("/a").body(()).unwrap().into_parts();
        let ask = async || {
            let (response, _) = server.answer("a.sites.test", &parts, &mut None).await;
            response.status()
        };
        let others = server.all_index_reads.acquire_many(4).await.unwrap();
        let mut waiting = Box::pin(ask());
        assert!(
            timeout(Duration::from_millis(50), &mut waiting)
                .await
                .is_err()
        );
        drop(others);
        let _others = server.all_index_reads.acquire_many(3).await.unwrap();
        assert_eq!(waiting.await, StatusCode::OK);
    }

    #[tokio::test]
    async fn the_next_process_gets_the_port_once_the_last_one_ends() {
        let (_store, state, _) = server().await;
        let last = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = last.local_addr().unwrap();
        let hosting = || Hosting {
            domains: domains(),
            proxies: TrustedProxies::default(),
            address,
            listener: None,
        };
        let background = Background::default();
        let ask = async {
            tokio::time::sleep(REBIND / 2).await;
            drop(last);
            loop {
                match reqwest::get(format!("http://{address}")).await {
                    Ok(reply) => break assert_eq!(reply.status(), StatusCode::UNAUTHORIZED),
                    Err(_) => tokio::time::sleep(REBIND / 10).await,
                }
            }
            background.stop();
        };
        let signals = Signals::new().unwrap();
        let limit = Duration::from_secs(60);
        let served = hosting().serve(state.clone(), &background);
        let (served, ()) = tokio::join!(background.serve(served, signals, limit), ask);
        served.unwrap();

        // One that is stopped while it waits ends, too.
        let _last = until_some(async || TcpListener::bind(address).await.ok()).await;
        let background = Background::default();
        let served = hosting().serve(state, &background);
        background.stop();
        let signals = Signals::new().unwrap();
        let served = tokio::time::timeout(limit, background.serve(served, signals, limit));
        served.await.unwrap().unwrap();
    }

    /// Tries again for a while: a process that another test starts has a copy of a closed listener
    /// until its `exec`.
    async fn until_some<T>(mut get: impl AsyncFnMut() -> Option<T>) -> T {
        let tries = async {
            loop {
                match get().await {
                    Some(got) => break got,
                    None => tokio::time::sleep(Duration::from_millis(5)).await,
                }
            }
        };
        timeout(Duration::from_secs(10), tries).await.unwrap()
    }

    /// Reads up to the end of the head of a response.
    async fn read_head(client: &mut TcpStream) -> String {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(client.read_u8().await.unwrap());
        }
        String::from_utf8(head).unwrap()
    }

    #[tokio::test]
    async fn both_servers_end_after_their_open_downloads() {
        // More than the buffers of a connection take.
        const SIZE: usize = 24 << 20;
        let (_store, state, _) = server().await;
        let files = [("large", file(&vec![7; SIZE]))];
        put_site(&state, "alice/a", Public, "a", &files).await;
        // Whether the clients go on to read, and how long the server may take.
        for (reads, limit) in [
            (true, Duration::from_secs(60)),
            (false, Duration::from_millis(500)),
        ] {
            let background = Background::default();
            let main = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addresses = [main.local_addr().unwrap(), listener.local_addr().unwrap()];
            let hosting = Hosting {
                domains: domains(),
                proxies: TrustedProxies::default(),
                address: addresses[1],
                listener: Some(listener),
            };
            let shelter = Router::new().fallback(async || vec![7; SIZE]);
            let main = axum::serve(main, refuse_sites(shelter, domains()))
                .with_graceful_shutdown(background.closed());
            let servers = async {
                tokio::try_join!(
                    main.into_future(),
                    hosting.serve(state.clone(), &background)
                )
            };
            let clients = async {
                let mut open = Vec::new();
                for (address, host) in addresses.into_iter().zip(["shelter", "a.sites.test"]) {
                    let mut client = TcpStream::connect(address).await.unwrap();
                    let ask = format!("GET /large HTTP/1.1\r\nHost: {host}\r\n\r\n");
                    client.write_all(ask.as_bytes()).await.unwrap();
                    let head = read_head(&mut client).await;
                    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
                    open.push(client);
                }
                background.stop();
                background.closed().await;
                if reads {
                    for client in &mut open {
                        let mut body = Vec::new();
                        client.read_to_end(&mut body).await.unwrap();
                        assert_eq!(body.len(), SIZE);
                    }
                }
                open
            };
            let signals = Signals::new().unwrap();
            let started = std::time::Instant::now();
            let (served, _open) = tokio::join!(
                background.serve(async { servers.await.map(drop) }, signals, limit),
                clients
            );
            served.unwrap();
            assert!(started.elapsed() < Duration::from_secs(20));
            for address in addresses {
                until_some(async || TcpStream::connect(address).await.err()).await;
            }
        }
    }
}
