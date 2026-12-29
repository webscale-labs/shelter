//! Who may open a hosted site ([`may_view`]), and how a browser signs in to one that not everyone may
//! open. The session of Shelter never reaches the host of a site:
//!
//! 1. [`ask_to_sign_in`]: the site sets the [`Attempt`] cookie, and sends the browser to Shelter.
//! 2. [`sign_in`]: Shelter keeps a [`Ticket`] for a user who may open the site, and sends the browser
//!    back with it.
//! 3. [`finish_sign_in`]: the site takes the ticket, which works once and only in the browser of the
//!    first step, and sets the cookie of a [`Pass`].
//!
//! A pass only says which session of Shelter the browser has. Each request looks up whether that is
//! still live and may open the site. It works on the host that set it only: the browser gives it to
//! whoever has the custom domain of a site later, who could else use it on the site's other host.
//!
//! Whoever may not open a site must not learn that there is one. So the first step looks the same for
//! a host without a site, and the second one for a user who may not open it, also in time
//! ([`even_out`]).

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use parking_lot::Mutex;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;
use sha2::Digest as _;
use tokio::time::Instant;
use treat::axum::http::header::Entry;
use treat::axum::http::request::Parts;
use treat::axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use treat::axum::response::{IntoResponse as _, Response};
use treat_auth::SessionKey;

use crate::AppState;
use crate::server::ci_shelter_pins::OutputAudience;
use crate::server::error::{ApiError, ApiResult};
use crate::server::site_listener::host_name;
use crate::server::sites::{self, Address, Site};
use crate::server::typeid::UserId;
use crate::server::{access, api, auth};

/// How long [`may_view`] keeps that a user may open a site.
const VIEW_KEPT: Duration = Duration::from_secs(30);

/// Most answers that it keeps.
const MAX_VIEWS: usize = 10_000;

/// How long a [`Ticket`] works.
const TICKET_KEPT: Duration = Duration::from_secs(60);

/// Most tickets in memory. The oldest go.
const MAX_TICKETS: usize = 10_000;

/// Most tickets of one session of Shelter, whose oldest goes: nobody can use up the room of others.
const MAX_SESSION_TICKETS: usize = 100;

/// How long an [`Attempt`] may take.
const ATTEMPT_KEPT: Duration = Duration::from_secs(10 * 60);

/// How often in a row a browser may come back from Shelter and still not be let in. Each time takes
/// three redirects, and browsers follow 16 or more.
const MAX_RETURNS: u8 = 3;

/// How long a [`Pass`] works, if the session of Shelter lives that long.
const PASS_KEPT: Duration = Duration::from_secs(8 * 60 * 60);

/// How far the clock may go back before a pass seems to come from the future, which ends it.
const CLOCK_ERROR: Duration = Duration::from_secs(60);

/// Bytes of the path and query to which a browser goes back.
const MAX_NEXT: usize = 2 << 10;

/// Bytes of a `Location` with an escaped path in it. With the other headers it has to stay below 4 KiB,
/// which is all that nginx takes by default.
const MAX_LOCATION: usize = 3_000;

/// Bytes of the location to which the sign-in page goes back. The cookie of a sign-in through GitHub
/// holds it, encrypted and in base64, and has the same limit.
const MAX_RETURN: usize = 1_500;

/// The answers that say nothing about a site come after a multiple of this time.
const EVEN: Duration = Duration::from_millis(10);

/// The answer of a host without a site, or with one that the caller may not open.
pub(crate) const UNKNOWN: &str = "No site at this address.";

const FAILED: &str = "Signing in didn't work. Open the page again.";

const SIGN_IN: &str = "/api/v1/sites/sign-in";

/// Where [`finish_sign_in`] is on each host of a site.
pub(crate) const SESSION: &str = "/_shelter/session";

/// Ends the service worker of a site that was open to everyone. A browser asks for the new version of a
/// worker past the worker itself, and runs it in place of the old one.
const END_WORKER: &str = "\
self.addEventListener('install', () => self.skipWaiting());
self.addEventListener('activate', (event) => event.waitUntil(self.registration.unregister()));
";

/// The cookies of a server whose origin has `https`. The others lack the prefix, as browsers want
/// `Secure` with it.
const PASS_COOKIE: &str = "__Host-shelter-site";
const ATTEMPT_COOKIE: &str = "__Host-shelter-state";

const CLEAR_SITE_DATA: HeaderName = HeaderName::from_static("clear-site-data");

/// What a value in a query keeps as it is.
const PLAIN: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~')
    .remove(b'/')
    .remove(b'?')
    .remove(b'=');

/// What the server knows of the people who open sites. It is gone after a restart, except for the key.
pub struct SiteAccess {
    /// Signs the passes.
    key: [u8; 32],
    tickets: Mutex<Tickets>,
    /// Who may open what, and since when that is known.
    views: Mutex<HashMap<View, Instant>>,
}

/// An environment, the commit of a preview, and a user.
type View = (i64, Option<String>, UserId);

/// The tickets by their secrets.
#[derive(Default)]
struct Tickets {
    all: HashMap<String, Ticket>,
    /// The secrets of the tickets of each session, the oldest first.
    sessions: HashMap<SessionKey, VecDeque<String>>,
}

impl Tickets {
    fn remove(&mut self, secret: &str) -> Option<Ticket> {
        let ticket = self.all.remove(secret)?;
        if let Some(secrets) = self.sessions.get_mut(&ticket.session) {
            secrets.retain(|other| other != secret);
            if secrets.is_empty() {
                self.sessions.remove(&ticket.session);
            }
        }
        Some(ticket)
    }

    /// Makes room for one more of `session`.
    fn make_room(&mut self, session: &SessionKey) {
        let secrets = self.sessions.get(session);
        let full = secrets.filter(|secrets| secrets.len() >= MAX_SESSION_TICKETS);
        if let Some(oldest) = full.and_then(|secrets| secrets.front().cloned()) {
            self.remove(&oldest);
        }
        if self.all.len() < MAX_TICKETS {
            return;
        }
        let now = Instant::now();
        let late = |ticket: &Ticket| now.duration_since(ticket.made) >= TICKET_KEPT;
        let mut gone: Vec<_> = (self.all.iter())
            .filter(|(_, ticket)| late(ticket))
            .map(|(secret, _)| secret.clone())
            .collect();
        if gone.is_empty() {
            let oldest = self.all.iter().min_by_key(|(_, ticket)| ticket.made);
            gone.extend(oldest.map(|(secret, _)| secret.clone()));
        }
        for secret in gone {
            self.remove(&secret);
        }
    }
}

/// Lets one browser in to one host as one user.
struct Ticket {
    host: String,
    environment: i64,
    session: SessionKey,
    /// The SHA-256 of [`Attempt::secret`], in hex.
    state: String,
    next: String,
    /// Whether the browser may have a worker or data of the host from before: of the time when everyone
    /// could open the site, or of whatever a custom domain showed then.
    was_open: bool,
    made: Instant,
}

/// The session of Shelter that opens an environment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Pass {
    pub(crate) environment: i64,
    pub(crate) session: SessionKey,
}

impl SiteAccess {
    pub(crate) fn new(auth_key: &[u8]) -> Self {
        Self {
            key: blake3::derive_key("shelter 2026-12-28 session of a hosted site", auth_key),
            tickets: Mutex::default(),
            views: Mutex::default(),
        }
    }

    /// Keeps `ticket`, and gives the secret that [`SiteAccess::take`] wants for it.
    fn keep(&self, ticket: Ticket) -> ApiResult<String> {
        let secret = secret()?;
        let mut tickets = self.tickets.lock();
        tickets.make_room(&ticket.session);
        let secrets = tickets.sessions.entry(ticket.session).or_default();
        secrets.push_back(secret.clone());
        tickets.all.insert(secret.clone(), ticket);
        Ok(secret)
    }

    fn take(&self, secret: &str) -> Option<Ticket> {
        let ticket = self.tickets.lock().remove(secret);
        ticket.filter(|ticket| ticket.made.elapsed() < TICKET_KEPT)
    }

    /// The signature of `text` for `host`, which has no space.
    fn sign(&self, host: &str, text: &str) -> blake3::Hash {
        blake3::keyed_hash(&self.key, format!("{host} {text}").as_bytes())
    }

    /// The value of the cookie of `pass` for `host`, made at the Unix time `now`.
    fn seal(&self, pass: Pass, host: &str, now: i64) -> String {
        let ends = now + PASS_KEPT.as_secs() as i64;
        let text = format!("{}.{}.{ends}", pass.environment, pass.session);
        format!("{text}.{}", self.sign(host, &text).to_hex())
    }

    /// The pass that `sealed` holds, if it works on `host` at the Unix time `now`.
    fn unseal(&self, sealed: &str, host: &str, now: i64) -> Option<Pass> {
        let (text, signature) = sealed.rsplit_once('.')?;
        // This comparison takes the same time for all signatures.
        if self.sign(host, text) != blake3::Hash::from_hex(signature).ok()? {
            return None;
        }
        let mut parts = text.split('.');
        let environment = parts.next()?.parse().ok()?;
        let session = hex::decode(parts.next()?).ok()?;
        let ends: i64 = parts.next()?.parse().ok()?;
        let latest = now + (PASS_KEPT + CLOCK_ERROR).as_secs() as i64;
        (now < ends && ends <= latest).then_some(Pass {
            environment,
            session: SessionKey::from_bytes(session.try_into().ok()?),
        })
    }

    /// The pass of a request to `host` with `headers`.
    pub(crate) fn pass(&self, headers: &HeaderMap, https: bool, host: &str) -> Option<Pass> {
        let sealed = cookie(headers, cookie_name(PASS_COOKIE, https))?;
        self.unseal(sealed, host, unix_now())
    }
}

fn unix_now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// 32 random bytes in hex.
fn secret() -> ApiResult<String> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(ApiError::internal)?;
    Ok(hex::encode(bytes))
}

fn is_secret(text: &str) -> bool {
    text.len() == 64 && shelter_proto::ids::is_lower_hex(text)
}

fn cookie_name(name: &'static str, https: bool) -> &'static str {
    match https {
        true => name,
        false => name.trim_start_matches("__Host-"),
    }
}

/// The name and the value of a part of a `Cookie` header. Only plain spaces are no part of a name, as
/// browsers let a page set a name that begins with another space.
fn split_cookie(cookie: &[u8]) -> Option<(&[u8], &[u8])> {
    fn trimmed(mut text: &[u8]) -> &[u8] {
        while let Some(rest) = text.strip_prefix(b" ") {
            text = rest;
        }
        while let Some(rest) = text.strip_suffix(b" ") {
            text = rest;
        }
        text
    }
    let at = cookie.iter().position(|byte| *byte == b'=')?;
    Some((trimmed(&cookie[..at]), trimmed(&cookie[at + 1..])))
}

/// The value of the first cookie `name` of `headers`. A page can add cookies with any bytes, also for the
/// hosts of its neighbours: they must not hide this one.
fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let cookies = headers.get_all(header::COOKIE).iter();
    let value = cookies
        .flat_map(|cookies| cookies.as_bytes().split(|byte| *byte == b';'))
        .filter_map(split_cookie)
        .find_map(|(given, value)| (given == name.as_bytes()).then_some(value))?;
    std::str::from_utf8(value).ok()
}

/// Whether the cookies `name` are this server's own.
fn is_own_cookie(name: &[u8], https: bool) -> bool {
    [PASS_COOKIE, ATTEMPT_COOKIE]
        .iter()
        .any(|own| cookie_name(own, https).as_bytes() == name)
}

/// The cookies of `headers` in one header, without this server's own: an app must not learn those. The bytes
/// of the others stay.
pub(crate) fn foreign_cookies(headers: &HeaderMap, https: bool) -> Option<HeaderValue> {
    let is_foreign =
        |cookie: &&[u8]| !split_cookie(cookie).is_some_and(|(name, _)| is_own_cookie(name, https));
    let values = headers.get_all(header::COOKIE).iter();
    let kept: Vec<Vec<u8>> = values
        .map(|cookies| {
            let cookies = cookies.as_bytes().split(|byte| *byte == b';');
            let kept: Vec<&[u8]> = cookies.filter(is_foreign).collect();
            kept.join(&b';').trim_ascii().to_vec()
        })
        .filter(|cookies| !cookies.is_empty())
        .collect();
    let kept = kept.join(&b"; "[..]);
    (!kept.is_empty()).then(|| HeaderValue::from_bytes(&kept).ok())?
}

/// Removes each `Set-Cookie` of an app that would replace a cookie of this server.
pub(crate) fn keep_foreign_cookies(headers: &mut HeaderMap, https: bool) {
    let is_foreign = |cookie: &HeaderValue| {
        let pair = cookie.as_bytes().split(|byte| *byte == b';').next();
        // A browser sends a cookie without a name, `=a=b`, as `a=b`.
        let mut pair = pair.unwrap_or_default().trim_ascii();
        while let Some(rest) = pair.strip_prefix(b"=") {
            pair = rest.trim_ascii();
        }
        let name = pair.split(|byte| *byte == b'=').next();
        !is_own_cookie(name.unwrap_or_default().trim_ascii(), https)
    };
    if let Entry::Occupied(cookies) = headers.entry(header::SET_COOKIE) {
        let (name, all) = cookies.remove_entry_mult();
        let kept: Vec<HeaderValue> = all.filter(is_foreign).collect();
        for cookie in kept {
            headers.append(name.clone(), cookie);
        }
    }
}

/// Adds the cookie `name` with `value` to `response`. It goes to this host only, and to no script.
fn set_cookie(
    response: &mut Response,
    name: &'static str,
    value: &str,
    kept: Duration,
    https: bool,
) -> ApiResult<()> {
    let name = cookie_name(name, https);
    let secure = if https { "; Secure" } else { "" };
    let kept = kept.as_secs();
    let cookie = format!("{name}={value}; Path=/; Max-Age={kept}; HttpOnly; SameSite=Lax{secure}");
    let cookie = HeaderValue::try_from(cookie).map_err(ApiError::internal)?;
    response.headers_mut().append(header::SET_COOKIE, cookie);
    Ok(())
}

/// A browser that signs in to a host. All its tabs share the cookie.
struct Attempt {
    /// Only the browser and this host know it.
    secret: String,
    /// How often the browser came back from Shelter with its own ticket since a page of the host last
    /// opened.
    returns: u8,
}

impl Attempt {
    fn new() -> ApiResult<Self> {
        Ok(Self {
            secret: secret()?,
            returns: 0,
        })
    }

    fn of(headers: &HeaderMap, https: bool) -> Option<Self> {
        let value = cookie(headers, cookie_name(ATTEMPT_COOKIE, https))?;
        let (secret, returns) = value.split_once('.')?;
        Some(Self {
            secret: is_secret(secret).then(|| secret.to_owned())?,
            returns: returns.parse().ok()?,
        })
    }

    /// What Shelter may know of it.
    fn state(&self) -> String {
        hex::encode(sha2::Sha256::digest(&self.secret))
    }

    fn save(&self, response: &mut Response, https: bool) -> ApiResult<()> {
        let value = format!("{}.{}", self.secret, self.returns);
        set_cookie(response, ATTEMPT_COOKIE, &value, ATTEMPT_KEPT, https)
    }
}

/// Whether `user` may open `site`. That they may is kept for [`VIEW_KEPT`], so whoever loses the
/// right can open it as long.
///
/// Those who may not open the project get their answer first: an outsider must not notice how long
/// the inputs of a private commit take.
pub(crate) async fn may_view(state: &AppState, site: &Site, user: &UserId) -> ApiResult<bool> {
    if site.everyone {
        return Ok(true);
    }
    let commit = site.shown.commit.as_ref().filter(|_| site.preview);
    let view: View = (site.environment, commit.cloned(), user.clone());
    let views = &state.auth_runtime.site_access.views;
    let known = views.lock().get(&view).copied();
    if known.is_some_and(|since| since.elapsed() < VIEW_KEPT) {
        return Ok(true);
    }
    // What changes while the database is read may be missing in the answer.
    let since = Instant::now();
    if !access::may_read(&state.db, user, &site.project).await? {
        return Ok(false);
    }
    if let Some(commit) = commit {
        let audience = OutputAudience::of(state, &site.project, commit).await?;
        if audience.refusal(&state.db, Some(user)).await?.is_some() {
            return Ok(false);
        }
    }
    let mut views = views.lock();
    if views.len() >= MAX_VIEWS {
        views.retain(|_, since| since.elapsed() < VIEW_KEPT);
    }
    if views.len() < MAX_VIEWS {
        views.insert(view, since);
    }
    Ok(true)
}

/// Whether a request loads a page into a tab. Older browsers send no `Sec-Fetch` headers, and none
/// does over HTTP, except on `localhost`: then it is one that asks for HTML.
pub(crate) fn opens_page(method: &Method, headers: &HeaderMap) -> bool {
    let is = |name: &str, value: &str| headers.get(name).is_some_and(|given| given == value);
    let says = ["sec-fetch-site", "sec-fetch-mode", "sec-fetch-dest"];
    let page = if says.iter().any(|name| headers.contains_key(*name)) {
        is("sec-fetch-mode", "navigate") && is("sec-fetch-dest", "document")
    } else {
        let mut accepted = headers.get_all(header::ACCEPT).iter();
        accepted.any(|types| {
            let types = types.to_str().unwrap_or_default();
            types.to_ascii_lowercase().contains("text/html")
        })
    };
    method == Method::GET && page
}

/// Whether a browser may go to `next` on the host that it is on.
fn is_local(next: &str) -> bool {
    next.len() <= MAX_NEXT
        && next.starts_with('/')
        && !next.starts_with("//")
        && !next.starts_with("/\\")
        && next.bytes().all(|byte| byte.is_ascii_graphic())
}

/// `next`, or as much of it as `fits`.
fn shortened(next: &str, fits: impl Fn(&str) -> bool) -> &str {
    let path = next.split('?').next().unwrap_or_default();
    [next, path].into_iter().find(|it| fits(it)).unwrap_or("/")
}

/// Where Shelter signs a browser in to `host`.
fn sign_in_location(host: &str, next: &str, state: &str) -> String {
    let host = utf8_percent_encode(host, PLAIN);
    let next = utf8_percent_encode(next, PLAIN);
    format!("{SIGN_IN}?host={host}&next={next}&state={state}")
}

/// `response`, which nobody may store, and whose URL no other server gets to know.
fn secretive(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, api::PRIVATE);
    let no_referrer = HeaderValue::from_static("no-referrer");
    headers.insert(header::REFERRER_POLICY, no_referrer);
    response
}

fn page(status: StatusCode, text: &'static str) -> Response {
    secretive((status, text).into_response())
}

fn redirect(location: &str) -> ApiResult<Response> {
    let location = HeaderValue::try_from(location).map_err(ApiError::internal)?;
    let to = [(header::LOCATION, location)];
    Ok(secretive((StatusCode::SEE_OTHER, to).into_response()))
}

/// Waits until a multiple of [`EVEN`] has passed since `started`, so that the time of an answer
/// doesn't tell what the database had.
pub(crate) async fn even_out(started: Instant) {
    let steps = started.elapsed().as_millis() / EVEN.as_millis() + 1;
    let wait = EVEN * u32::try_from(steps).unwrap_or(u32::MAX);
    tokio::time::sleep_until(started + wait).await;
}

/// Sends a browser that opens a page of `host` to Shelter. It says nothing about a site there.
pub(crate) fn ask_to_sign_in(
    state: &AppState,
    https: bool,
    host: &str,
    parts: &Parts,
) -> ApiResult<Response> {
    let attempt = match Attempt::of(&parts.headers, https) {
        // The browser keeps the cookie of the attempt, but not that of the pass.
        Some(attempt) if attempt.returns >= MAX_RETURNS => {
            let mut response = page(StatusCode::FORBIDDEN, FAILED);
            set_cookie(&mut response, ATTEMPT_COOKIE, "", Duration::ZERO, https)?;
            return Ok(response);
        }
        Some(attempt) => attempt,
        None => Attempt::new()?,
    };
    let target = parts.uri.path_and_query();
    let origin = &state.auth_runtime.origin;
    let to = |next: &str| {
        let location = sign_in_location(host, next, &attempt.state());
        format!("{origin}{location}")
    };
    let next = shortened(target.map_or("/", |target| target.as_str()), |next| {
        is_local(next) && to(next).len() <= MAX_LOCATION
    });
    let mut response = redirect(&to(next))?;
    attempt.save(&mut response, https)?;
    Ok(response)
}

/// What a site asks of Shelter for a browser.
#[derive(Debug, Deserialize)]
pub struct SignIn {
    host: String,
    next: String,
    state: String,
}

/// The answer of Shelter to a browser that `asked` to sign in to a site.
pub async fn sign_in(
    state: &AppState,
    user: Option<&UserId>,
    headers: &HeaderMap,
    asked: &SignIn,
) -> Response {
    ticket(state, user, headers, asked)
        .await
        .unwrap_or_else(|err| {
            tracing::error!(code = err.code, "no sign-in to a site: {}", err.message);
            page(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
        })
}

async fn ticket(
    state: &AppState,
    user: Option<&UserId>,
    headers: &HeaderMap,
    asked: &SignIn,
) -> ApiResult<Response> {
    let started = Instant::now();
    if !is_local(&asked.next) || !is_secret(&asked.state) {
        return Ok(page(StatusCode::BAD_REQUEST, "Bad request"));
    }
    // What another page loads tells it nothing. One that knows the host can still find out whether its
    // visitor may open the site, by a form in a new tab whose redirects its own policy forbids.
    if headers.contains_key("sec-fetch-mode") && !opens_page(&Method::GET, headers) {
        return Ok(page(StatusCode::FORBIDDEN, "Forbidden"));
    }
    let session = match user {
        Some(user) => auth::session_of(state, headers, user).await?,
        None => None,
    };
    let Some((user, session)) = user.zip(session) else {
        let back = |next: &str| sign_in_location(&asked.host, next, &asked.state);
        let to = |next: &str| format!("/sign-in?next={}", utf8_percent_encode(&back(next), PLAIN));
        let next = shortened(&asked.next, |next| {
            back(next).len() <= MAX_RETURN && to(next).len() <= MAX_LOCATION
        });
        return redirect(&to(next));
    };
    let found = match (&state.hosting, host_name(&asked.host)) {
        (Some(domains), Some(host)) => {
            let site = sites::find(&state.db, domains.address(&host)).await?;
            site.map(|site| (domains, host, site))
        }
        _ => None,
    };
    if let Some((domains, host, site)) = found
        && may_view(state, &site, user).await?
    {
        // The host is exactly one of the database.
        let address = domains.address(&host);
        let url = domains.url(address);
        let ticket = state.auth_runtime.site_access.keep(Ticket {
            environment: site.environment,
            session,
            state: asked.state.clone(),
            next: asked.next.clone(),
            was_open: site.was_open || matches!(address, Address::Custom(_)),
            made: Instant::now(),
            host,
        })?;
        return redirect(&format!("{url}{SESSION}?ticket={ticket}"));
    }
    even_out(started).await;
    Ok(page(StatusCode::NOT_FOUND, UNKNOWN))
}

/// The answer of `host` to a browser that comes back from Shelter with a ticket.
pub(crate) fn finish_sign_in(
    state: &AppState,
    https: bool,
    host: &str,
    parts: &Parts,
) -> ApiResult<Response> {
    let failed = || Ok(page(StatusCode::FORBIDDEN, FAILED));
    // What only looks at the link must not use it up.
    if parts.method != Method::GET {
        return failed();
    }
    let query = parts.uri.query().unwrap_or_default();
    let secret = query.strip_prefix("ticket=").unwrap_or_default();
    let access = &state.auth_runtime.site_access;
    let ticket = access.take(secret).filter(|ticket| ticket.host == host);
    let attempt = Attempt::of(&parts.headers, https);
    let Some((ticket, attempt)) = ticket.zip(attempt) else {
        return failed();
    };
    let mut response = redirect(&ticket.next)?;
    // Another tab may have started at the same time and set the cookie last. Then the ticket opens
    // nothing, as it could also be of someone else, and the page asks again.
    let matches = attempt.state() == ticket.state;
    if matches {
        let pass = Pass {
            environment: ticket.environment,
            session: ticket.session,
        };
        let sealed = access.seal(pass, host, unix_now());
        set_cookie(&mut response, PASS_COOKIE, &sealed, PASS_KEPT, https)?;
        if ticket.was_open {
            let storage = HeaderValue::from_static("\"storage\"");
            response.headers_mut().insert(CLEAR_SITE_DATA, storage);
        }
    }
    let returns = attempt.returns.saturating_add(u8::from(matches));
    Attempt { returns, ..attempt }.save(&mut response, https)?;
    Ok(response)
}

/// Ends the pass of a browser that gets `response` while everyone may open the site: a page can leave a
/// worker there now, so a later pass has to begin with [`CLEAR_SITE_DATA`].
pub(crate) fn end_pass(response: &mut Response, headers: &HeaderMap, https: bool) -> ApiResult<()> {
    if cookie(headers, cookie_name(PASS_COOKIE, https)).is_none() {
        return Ok(());
    }
    // Else a shared cache would give the cookie to others.
    (response.headers_mut()).insert(header::CACHE_CONTROL, api::PRIVATE);
    set_cookie(response, PASS_COOKIE, "", Duration::ZERO, https)
}

/// The answer to a browser that wants the script of a service worker where there may be none.
pub(crate) fn no_worker() -> Response {
    let kind = HeaderValue::from_static("text/javascript; charset=utf-8");
    let headers = [
        (header::CONTENT_TYPE, kind),
        (header::CACHE_CONTROL, api::PRIVATE),
    ];
    (headers, END_WORKER).into_response()
}

/// Notes in the `response` to a request with `headers` that the browser is let in.
pub(crate) fn let_in(response: &mut Response, headers: &HeaderMap, https: bool) -> ApiResult<()> {
    match Attempt::of(headers, https) {
        Some(attempt) if attempt.returns > 0 => {
            let returns = 0;
            Attempt { returns, ..attempt }.save(response, https)
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::pass as time_passes;

    fn access() -> SiteAccess {
        SiteAccess::new(&[1; 32])
    }

    #[test]
    fn a_pass_works_for_eight_hours_of_a_clock_that_goes_on() {
        let pass = Pass {
            environment: 7,
            session: SessionKey::from_bytes([3; 32]),
        };
        let (access, made) = (access(), 1_800_000_000);
        let sealed = access.seal(pass, "a.test", made);
        let hours = 8 * 60 * 60;
        for (now, works) in [
            (made, true),
            (made + hours - 1, true),
            (made + hours, false),
            // The clock went back.
            (made - 60, true),
            (made - 61, false),
            (0, false),
        ] {
            let given = access.unseal(&sealed, "a.test", now);
            assert_eq!(given, works.then_some(pass), "{now}");
        }
        assert_eq!(access.unseal(&sealed, "b.test", made), None);
        let other = SiteAccess::new(&[2; 32]);
        assert_eq!(other.unseal(&sealed, "a.test", made), None);
    }

    /// A new ticket of the session with the number `session`.
    fn keep(access: &SiteAccess, session: u8) -> String {
        let ticket = Ticket {
            host: String::new(),
            environment: 1,
            session: SessionKey::from_bytes([session; 32]),
            state: String::new(),
            next: String::new(),
            was_open: false,
            made: Instant::now(),
        };
        access.keep(ticket).unwrap()
    }

    #[tokio::test]
    async fn the_oldest_of_too_many_tickets_goes() {
        let access = access();
        let first = keep(&access, 0);
        time_passes(Duration::from_secs(1)).await;
        let second = keep(&access, 0);
        time_passes(Duration::from_secs(1)).await;
        for at in 2..MAX_TICKETS {
            keep(&access, (at / 100) as u8);
        }
        keep(&access, 200);
        assert!(access.take(&first).is_none());
        assert!(access.take(&second).is_some());
        // The late ones go first.
        let late = keep(&access, 0);
        time_passes(TICKET_KEPT).await;
        let last = keep(&access, 0);
        assert!(access.take(&late).is_none());
        assert!(access.take(&last).is_some());
    }

    #[test]
    fn a_session_has_a_hundred_tickets_and_takes_none_of_others() {
        let access = access();
        let other = keep(&access, 1);
        let first = keep(&access, 2);
        let second = keep(&access, 2);
        for _ in 2..100 {
            keep(&access, 2);
        }
        // One that is used makes room.
        let used = keep(&access, 3);
        assert!(access.take(&used).is_some());
        for _ in 0..100 {
            let used = keep(&access, 3);
            assert!(access.take(&used).is_some());
        }
        keep(&access, 2);
        assert!(access.take(&first).is_none());
        assert!(access.take(&second).is_some());
        assert!(access.take(&other).is_some());
    }

    /// A page can set cookies with any letters, also for the hosts of its neighbours.
    #[test]
    fn a_cookie_with_other_letters_hides_no_cookie_and_is_none_of_ours() {
        let access = access();
        let pass = Pass {
            environment: 7,
            session: SessionKey::from_bytes([3; 32]),
        };
        let sealed = access.seal(pass, "a.test", unix_now());
        let read = |cookies: String| {
            let value = HeaderValue::from_bytes(cookies.as_bytes()).unwrap();
            let headers = HeaderMap::from_iter([(header::COOKIE, value)]);
            access.pass(&headers, true, "a.test")
        };
        let ours = format!("{PASS_COOKIE}={sealed}");
        assert_eq!(
            read(format!("name=Zo\u{eb}; {ours}; b=\u{1f600}")),
            Some(pass)
        );
        assert_eq!(read(format!("a; {ours}")), Some(pass));
        for space in ['\u{2000}', '\u{a0}', '\u{85}'] {
            assert_eq!(read(format!("a=b; {space}{ours}")), None);
            assert_eq!(read(format!("{ours}{space}")), None);
        }
    }
}
