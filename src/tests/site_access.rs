//! Sites that not everyone may open ([`crate::server::site_access`]): who gets in, how a browser signs
//! in, and that nobody else notices them.

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt as _;
use parking_lot::Mutex;
use shelter_testing::assert_contains;
use tokio::time::Instant;
use treat::axum::Router;
use treat::axum::body::Body;
use treat::axum::extract::{ConnectInfo, Request};
use treat::axum::http::{HeaderMap, StatusCode, header};
use treat::axum::response::Response;
use treat_auth::AuthStore as _;

use super::ci_output::web_with_private_input;
use super::fixture::ProjectFixture;
use super::sites::{PREVIEW, domains, host, make_preview, proxies, put_site};
use super::visibility::set_visibility;
use super::{Reply, TestUser, execute, hurried, pass, router, send, session_cookie, set_owner};
use crate::AppState;
use crate::server::accounts::{self, AccountChange};
use crate::server::ci_shelter_pins::OutputAudience;
use crate::server::enums::ProjectRole;
use crate::server::enums::ProjectVisibility::{self, Members, Private, Public};
use crate::server::nar::testing::file;
use crate::server::project::Limits;
use crate::server::site_listener::{self, Domains};
use crate::server::tokens;
use crate::server::visitors::PIECE;

const SITE: &str = "web.sites.test";
const SHELTER: &str = "localhost:7070";
/// More than what is read of a file at once.
const LARGE: usize = 64 * PIECE;
const FAILED: &str = "Signing in didn't work. Open the page again.";
const UNKNOWN: &str = "No site at this address.";
const PASS: &str = "__Host-shelter-site";
const STATE: &str = "__Host-shelter-state";

/// A private site at [`SITE`], which alice owns.
struct Hosted {
    f: ProjectFixture,
    main: Router,
    sites: Router,
    environment: i64,
}

impl Hosted {
    async fn new() -> Self {
        Self::with(ProjectFixture::new("alice/web").await).await
    }

    async fn with(mut f: ProjectFixture) -> Self {
        f.state.hosting = Some(domains());
        let files = [
            ("app.js", file(b"js")),
            ("index.html", file(b"secret")),
            ("large", file(&vec![7; LARGE])),
        ];
        let environment = host(&f.state, "alice/web", "web", &files).await;
        set_visibility(&f.state, "alice/web", Private).await;
        let (main, sites) = Self::routers(&f.state);
        Self {
            f,
            main,
            sites,
            environment,
        }
    }

    fn routers(state: &AppState) -> (Router, Router) {
        let main = site_listener::refuse_sites(router(state.clone()), domains());
        let sites = site_listener::router(state.clone(), domains(), proxies());
        (main, sites)
    }

    /// The server starts again.
    async fn restart(&mut self) {
        let mut state = self.f.store.state(Limits::default()).await;
        state.hosting = Some(domains());
        (self.main, self.sites) = Self::routers(&state);
        self.f.state = state;
    }

    async fn sql(&self, sql: &str) {
        execute(&self.f.state.db, sql, []).await;
    }

    async fn show_to(&self, visibility: ProjectVisibility) {
        set_visibility(&self.f.state, "alice/web", visibility).await;
    }

    /// A browser in which `user` has a session of Shelter.
    async fn browser_of(&self, user: &TestUser) -> Browser {
        let mut browser = Browser::default();
        self.sign_in(&mut browser, user).await;
        browser
    }

    async fn sign_in(&self, browser: &mut Browser, user: &TestUser) {
        let end = chrono::Utc::now().timestamp() + 30 * 24 * 3600;
        let cookie = session_cookie(&self.f.state, &user.id, end).await;
        let (name, value) = cookie.split_once('=').unwrap();
        browser.put(SHELTER, name, value);
    }

    /// Ends the Shelter session of `browser`, as signing out does.
    async fn sign_out(&self, browser: &Browser, user: &TestUser) {
        let id = browser.cookie(SHELTER, treat_auth::SESSION_COOKIE).unwrap();
        let key = <sha2::Sha256 as sha2::Digest>::digest(&id).into();
        let key = treat_auth::SessionKey::from_bytes(key);
        let store = &self.f.state.auth_runtime.tokens;
        store.remove_session(user.id.as_str(), &key).await.unwrap();
    }
}

/// What a tab loads.
const PAGE: &[(&str, &str)] = &[
    ("sec-fetch-site", "none"),
    ("sec-fetch-mode", "navigate"),
    ("sec-fetch-dest", "document"),
];

/// What a page loads from its own site.
const SCRIPT: &[(&str, &str)] = &[
    ("sec-fetch-site", "same-origin"),
    ("sec-fetch-mode", "no-cors"),
    ("sec-fetch-dest", "script"),
];

/// Keeps the cookies of each host, and follows redirects as browsers do.
#[derive(Clone, Default)]
struct Browser {
    cookies: BTreeMap<String, BTreeMap<String, String>>,
    /// The cookies that it doesn't keep.
    drops: Vec<&'static str>,
    /// The locations that the last page went through.
    hops: Vec<String>,
}

impl Browser {
    fn put(&mut self, host: &str, name: &str, value: &str) {
        let cookies = self.cookies.entry(host.to_owned()).or_default();
        cookies.insert(name.to_owned(), value.to_owned());
    }

    fn cookie(&self, host: &str, name: &str) -> Option<String> {
        self.cookies.get(host)?.get(name).cloned()
    }

    /// One request to `url`, which names its host.
    async fn ask(&mut self, h: &Hosted, method: &str, url: &str, more: &[(&str, &str)]) -> Reply {
        let (_, rest) = url.split_once("://").unwrap();
        let (host, path) = rest.split_at(rest.find('/').unwrap());
        let known = self.cookies.entry(host.to_owned()).or_default();
        let cookies: Vec<_> = (known.iter())
            .map(|(name, value)| format!("{name}={value}"))
            .collect();
        let cookies = cookies.join("; ");
        let headers = [&[("host", host), ("cookie", &cookies)], more].concat();
        let app = if host == SHELTER { &h.main } else { &h.sites };
        let reply = send(app, method, path, &headers, Body::empty()).await;
        for cookie in reply.headers.get_all(header::SET_COOKIE) {
            let cookie = cookie.to_str().unwrap();
            let (pair, attributes) = cookie.split_once("; ").unwrap();
            let (name, value) = pair.split_once('=').unwrap();
            assert!(!attributes.contains("Domain"), "{cookie}");
            if attributes.contains("Max-Age=0;") {
                known.remove(name);
            } else if !self.drops.contains(&name) {
                known.insert(name.to_owned(), value.to_owned());
            }
        }
        reply
    }

    /// Opens `url` in a tab. A browser that has to sign in to Shelter stops there, with `303`.
    async fn open(&mut self, h: &Hosted, url: &str) -> (u16, String) {
        self.hops.clear();
        let mut url = url.to_owned();
        loop {
            // Safari follows that many.
            assert!(self.hops.len() <= 16, "{:?}", self.hops);
            let reply = self.ask(h, "GET", &url, PAGE).await;
            let status = reply.status.as_u16();
            if status != 303 {
                return (status, String::from_utf8(reply.body.to_vec()).unwrap());
            }
            let location = reply.headers[header::LOCATION].to_str().unwrap().to_owned();
            self.hops.push(location.clone());
            if location.starts_with("/sign-in?") {
                return (status, location);
            }
            url = match location.starts_with('/') {
                true => format!("{}{location}", &url[..url[8..].find('/').unwrap() + 8]),
                false => location,
            };
        }
    }

    /// The location with a ticket that Shelter gives for `url`, which it doesn't open.
    async fn ticket(&mut self, h: &Hosted, url: &str) -> String {
        let reply = self.ask(h, "GET", url, PAGE).await;
        let location = reply.headers[header::LOCATION].to_str().unwrap().to_owned();
        let reply = self.ask(h, "GET", &location, PAGE).await;
        let location = reply.headers[header::LOCATION].to_str().unwrap().to_owned();
        assert_contains(&location, "/_shelter/session?ticket=");
        location
    }
}

fn page(path: &str) -> String {
    format!("https://{SITE}{path}")
}

fn secret() -> (u16, String) {
    (200, "secret".to_owned())
}

fn failed() -> (u16, String) {
    (403, FAILED.to_owned())
}

fn unknown() -> (u16, String) {
    (404, UNKNOWN.to_owned())
}

#[tokio::test]
async fn a_reader_signs_in_once_and_gets_the_page_that_they_asked_for() {
    let h = Hosted::new().await;
    let mut browser = h.browser_of(&h.f.alice).await;
    let asked = page("/index.html?a=1&b=%2F%26");
    assert_eq!(browser.open(&h, &asked).await, secret());
    let [to_shelter, to_site, next] = &browser.hops[..] else {
        panic!("{:?}", browser.hops);
    };
    let state = "state=";
    let (start, state) = to_shelter.split_once(state).unwrap();
    assert_eq!(
        start,
        format!(
            "http://{SHELTER}/api/v1/sites/sign-in?host={SITE}&next=/index.html?a=1%26b=%252F%2526&"
        )
    );
    // The site keeps the secret behind it to itself.
    let kept = browser.cookie(SITE, STATE).unwrap();
    assert!(!kept.contains(state) && state.len() == 64);
    assert!(to_site.starts_with(&page("/_shelter/session?ticket=")));
    assert_eq!(next, "/index.html?a=1&b=%2F%26");
    // The next requests need no redirect.
    for (path, kind) in [("/", PAGE), ("/app.js", SCRIPT)] {
        let reply = browser.ask(&h, "GET", &page(path), kind).await;
        assert_eq!(reply.status, 200);
        assert_eq!(reply.headers[header::CACHE_CONTROL], "private, no-cache");
        assert_eq!(reply.headers["cross-origin-resource-policy"], "same-origin");
    }
    let script = page("/app.js");
    let ranged = browser.ask(&h, "GET", &script, &[("range", "bytes=1-")]);
    assert_eq!(&ranged.await.expect(StatusCode::PARTIAL_CONTENT)[..], b"s");
    let head = browser.ask(&h, "HEAD", &page("/app.js"), &[]).await;
    assert_eq!(head.status, 200);

    // Without a session of Shelter, its sign-in page comes first, and leads on.
    let mut browser = Browser::default();
    let (status, location) = browser.open(&h, &asked).await;
    assert_eq!(status, 303);
    let next = location.strip_prefix("/sign-in?next=").unwrap();
    let next = percent_encoding::percent_decode_str(next).decode_utf8();
    h.sign_in(&mut browser, &h.f.alice).await;
    let next = format!("http://{SHELTER}{}", next.unwrap());
    assert_eq!(browser.open(&h, &next).await, secret());
    assert_eq!(browser.hops[1], "/index.html?a=1&b=%2F%26");
}

#[tokio::test]
async fn cookies_and_answers_of_a_sign_in_stay_in_the_browser_and_with_the_site() {
    let h = Hosted::new().await;
    let mut browser = h.browser_of(&h.f.alice).await;
    let mut url = page("/");
    let mut cookies = Vec::new();
    for _ in 0..3 {
        let reply = browser.ask(&h, "GET", &url, PAGE).await;
        assert_eq!(reply.status, 303);
        assert_eq!(reply.headers[header::REFERRER_POLICY], "no-referrer");
        assert_eq!(reply.headers[header::CACHE_CONTROL], "private, no-store");
        url = reply.headers[header::LOCATION].to_str().unwrap().to_owned();
        for cookie in reply.headers.get_all(header::SET_COOKIE) {
            let (name, rest) = cookie.to_str().unwrap().split_once('=').unwrap();
            let (_, attributes) = rest.split_once("; ").unwrap();
            cookies.push((name.to_owned(), attributes.to_owned()));
        }
    }
    let with = |name: &str, age: u32| {
        let attributes = format!("Path=/; Max-Age={age}; HttpOnly; SameSite=Lax; Secure");
        (name.to_owned(), attributes)
    };
    assert_eq!(
        cookies,
        [with(STATE, 600), with(PASS, 28_800), with(STATE, 600)]
    );
    // It names the session of Shelter, but doesn't have it.
    let session = browser.cookie(SHELTER, treat_auth::SESSION_COOKIE).unwrap();
    assert!(!browser.cookie(SITE, PASS).unwrap().contains(&session));
}

/// In development, the origin has no HTTPS, and the listener has a port.
#[tokio::test]
async fn cookies_work_over_http_in_development() {
    let mut h = Hosted::new().await;
    let domains = Domains::new(
        "previews.test".to_owned(),
        "sites.test".to_owned(),
        "http://localhost:7071",
    )
    .unwrap();
    h.f.state.hosting = Some(domains.clone());
    h.main = router(h.f.state.clone());
    h.sites = site_listener::router(h.f.state.clone(), domains, proxies());
    let mut browser = h.browser_of(&h.f.alice).await;
    let host = format!("{SITE}:7071");
    let url = format!("http://{host}/");
    assert_eq!(browser.open(&h, &url).await, secret());
    assert!(browser.hops[1].starts_with(&format!("{url}_shelter/session?ticket=")));
    let reply = browser.ask(&h, "GET", &url, PAGE).await;
    assert!(!reply.headers.contains_key(header::SET_COOKIE));
    let names: Vec<_> = browser.cookies[&host].keys().collect();
    assert_eq!(names, ["shelter-site", "shelter-state"]);
}

#[tokio::test]
async fn a_ticket_works_once_and_for_a_minute() {
    let mut h = Hosted::new().await;
    let mut browser = h.browser_of(&h.f.alice).await;
    let ticket = browser.ticket(&h, &page("/")).await;
    let head = browser.ask(&h, "HEAD", &ticket, &[]).await;
    assert_eq!(head.status, 403);
    let before = browser.clone();
    assert_eq!(browser.open(&h, &ticket).await, secret());
    let mut browser = before;
    assert_eq!(browser.open(&h, &ticket).await, failed());

    let ticket = browser.ticket(&h, &page("/")).await;
    pass(Duration::from_secs(58)).await;
    assert_eq!(browser.clone().open(&h, &ticket).await, secret());
    let ticket = browser.ticket(&h, &page("/")).await;
    pass(Duration::from_secs(60)).await;
    assert_eq!(browser.open(&h, &ticket).await, failed());

    // A restart ends the tickets, and not the sessions.
    let ticket = browser.ticket(&h, &page("/")).await;
    let mut signed_in = browser.clone();
    assert_eq!(signed_in.open(&h, &page("/")).await, secret());
    h.restart().await;
    assert_eq!(browser.open(&h, &ticket).await, failed());
    assert_eq!(browser.open(&h, &page("/")).await, secret());
    let reply = signed_in.ask(&h, "GET", &page("/"), PAGE).await;
    assert_eq!(reply.status, 200);
}

/// Alice may open both sites, so only the ticket and the cookie say which one is meant.
#[tokio::test]
async fn a_ticket_and_a_cookie_open_no_other_site() {
    let h = Hosted::new().await;
    let files = [("index.html", file(b"other"))];
    put_site(&h.f.state, "alice/other", Private, "other", &files).await;
    set_owner(&h.f.state, "alice/other", &h.f.alice).await;
    let other = "other.sites.test";
    let mut browser = h.browser_of(&h.f.alice).await;
    let opened = browser.open(&h, &format!("https://{other}/")).await;
    assert_eq!(opened, (200, "other".to_owned()));

    let mut thief = Browser::default();
    let ticket = browser.ticket(&h, &page("/")).await;
    for name in [STATE, PASS] {
        if let Some(value) = browser.cookie(SITE, name) {
            thief.put(other, name, &value);
        }
    }
    let moved = ticket.replace(SITE, other);
    assert_eq!(thief.open(&h, &moved).await, failed());
    // That used it up.
    assert_eq!(browser.open(&h, &ticket).await, failed());

    assert_eq!(browser.open(&h, &page("/")).await, secret());
    let sealed = browser.cookie(SITE, PASS).unwrap();
    let script = async |host: &str, sealed: &str| {
        let mut thief = Browser::default();
        thief.put(host, PASS, sealed);
        let url = format!("https://{host}/app.js");
        thief.ask(&h, "GET", &url, SCRIPT).await.status.as_u16()
    };
    assert_eq!(script(SITE, &sealed).await, 200);
    assert_eq!(script(other, &sealed).await, 401);
    // Nor does one that was changed.
    let (environment, rest) = sealed.split_once('.').unwrap();
    assert_eq!(environment, h.environment.to_string());
    for changed in [
        format!("{}.{rest}", h.environment + 1),
        sealed[..sealed.len() - 1].to_owned(),
        sealed.replace('.', ""),
        String::new(),
    ] {
        for host in [SITE, other] {
            assert_eq!(script(host, &changed).await, 401, "{changed}");
        }
    }
}

/// Someone sends a link with a ticket of their own account.
#[tokio::test]
async fn a_ticket_signs_no_other_browser_in() {
    let h = Hosted::new().await;
    h.show_to(Members).await;
    let mut bob = h.browser_of(&h.f.bob).await;
    let mut fresh = h.browser_of(&h.f.alice).await;
    let ticket = bob.ticket(&h, &page("/app.js")).await;
    assert_eq!(fresh.open(&h, &ticket).await, failed());
    assert!(fresh.cookies[SITE].is_empty());

    // One that also signs in just now goes on as itself.
    let mut busy = h.browser_of(&h.f.alice).await;
    busy.ticket(&h, &page("/")).await;
    let ticket = bob.ticket(&h, &page("/app.js")).await;
    let reply = busy.ask(&h, "GET", &ticket, PAGE).await;
    assert_eq!(reply.headers[header::LOCATION], "/app.js");
    assert_eq!(busy.cookie(SITE, PASS), None);
    assert_eq!(busy.open(&h, &page("/")).await, secret());
    h.sql("UPDATE users SET username = 'gone' WHERE username = 'bob'")
        .await;
    h.show_to(Private).await;
    pass(Duration::from_secs(30)).await;
    assert_eq!(busy.open(&h, &page("/")).await, secret());
}

#[tokio::test]
async fn a_sign_in_leads_only_to_a_path_of_the_site() {
    let h = Hosted::new().await;
    let mut browser = h.browser_of(&h.f.alice).await;
    let state = "0123456789abcdef".repeat(4);
    let location = |host: &str, next: &str, state: &str| {
        let next = percent_encoding::utf8_percent_encode(next, percent_encoding::NON_ALPHANUMERIC);
        format!("http://{SHELTER}/api/v1/sites/sign-in?host={host}&next={next}&state={state}")
    };
    let long = |len: usize| format!("/{}", "a".repeat(len - 1));
    let escaped = |count: usize| format!("/{}", "%41".repeat(count));
    for (next, works) in [
        ("/", true),
        ("/a//b?c=//evil.example", true),
        (&long(2048), true),
        (&long(2049), false),
        ("", false),
        ("a", false),
        ("//evil.example", false),
        ("/\\evil.example", false),
        ("https://evil.example/", false),
        ("/\t/evil.example", false),
        ("/a\r\nset-cookie: a=b", false),
        ("/\u{e9}", false),
        ("/a b", false),
    ] {
        let reply = browser
            .ask(&h, "GET", &location(SITE, next, &state), PAGE)
            .await;
        let status = if works { 303 } else { 400 };
        assert_eq!(reply.status.as_u16(), status, "{next:?}");
    }
    for state in ["", "abc", &"g".repeat(64), &state.to_uppercase()] {
        let reply = browser
            .ask(&h, "GET", &location(SITE, "/", state), PAGE)
            .await;
        assert_eq!(reply.status, 400);
    }
    // The host is one of the database.
    for host in [
        "evil.example",
        "web.sites.test.evil.example",
        "sites.test",
        "%2F",
        "",
    ] {
        let reply = browser
            .ask(&h, "GET", &location(host, "/", &state), PAGE)
            .await;
        assert_eq!(reply.status, 404, "{host}");
    }

    // The site asks for no other path, and a long one loses its end.
    for (asked, next) in [
        ("//evil.example/", "/".to_owned()),
        ("//evil.example/?a", "/".to_owned()),
        (
            &format!("/index.html?{}", "a".repeat(3000)),
            "/index.html".to_owned(),
        ),
        (&long(3000), "/".to_owned()),
    ] {
        browser.cookies.remove(SITE);
        browser.open(&h, &page(asked)).await;
        assert_eq!(browser.hops[2], next);
    }
    // Before a sign-in through GitHub, all of it has to fit in a cookie.
    for (asked, next) in [
        (long(1300), long(1300)),
        (long(2048), "/".to_owned()),
        (escaped(250), escaped(250)),
        (escaped(500), "/".to_owned()),
    ] {
        let mut visitor = Browser::default();
        let (_, location) = visitor.open(&h, &page(&asked)).await;
        let decoded = |text: &str| {
            let text = percent_encoding::percent_decode_str(text).decode_utf8();
            text.unwrap().into_owned()
        };
        let back = decoded(location.split_once("next=").unwrap().1);
        assert!(back.len() <= 1500);
        let given = back.split_once("&next=").unwrap().1.split('&').next();
        assert_eq!(decoded(given.unwrap()), next);
    }
}

/// Keeps what is logged.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, text: &[u8]) -> std::io::Result<usize> {
        self.0.lock().write(text)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn no_ticket_is_in_a_log() {
    let h = Hosted::new().await;
    let mut browser = h.browser_of(&h.f.alice).await;
    let log = Log::default();
    let subscriber = || {
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || writer.clone());
        tracing::Dispatch::new(subscriber.finish())
    };
    // With only one, tracing asks the thread that comes first whether anyone wants a span, and another
    // test has no subscriber.
    let _second = subscriber();
    let logged = tracing::dispatcher::set_default(&subscriber());
    assert_eq!(browser.open(&h, &page("/")).await, secret());
    drop(logged);
    let ticket = browser.hops[1].split_once("ticket=").unwrap().1;
    let pass = browser.cookie(SITE, PASS).unwrap();
    let text = String::from_utf8(log.0.lock().clone()).unwrap();
    assert_contains(&text, "/_shelter/session");
    assert!(!text.contains(ticket));
    assert!(!text.contains(&pass));
}

#[tokio::test]
async fn whoever_loses_their_session_or_role_gets_no_file() {
    let h = Hosted::new().await;
    let script = async |browser: &Browser| {
        let mut browser = browser.clone();
        let reply = browser.ask(&h, "GET", &page("/app.js"), SCRIPT).await;
        reply.status.as_u16()
    };
    let kept = Duration::from_secs(30);

    // Signing out counts at once.
    let mut alice = h.browser_of(&h.f.alice).await;
    assert_eq!(alice.open(&h, &page("/")).await, secret());
    h.sign_out(&alice, &h.f.alice).await;
    assert_eq!(script(&alice).await, 401);
    assert_eq!(alice.open(&h, &page("/")).await.0, 303);
    // Someone else who signs in to Shelter in the same browser is no longer alice.
    h.sign_in(&mut alice, &h.f.bob).await;
    assert_eq!(alice.open(&h, &page("/")).await, unknown());
    h.show_to(Members).await;
    assert_eq!(alice.open(&h, &page("/")).await, secret());
    h.sign_out(&alice, &h.f.bob).await;
    assert_eq!(script(&alice).await, 401);
    h.show_to(Private).await;
    pass(kept).await;

    // So does a ban.
    h.f.collaborate(&h.f.carol, ProjectRole::Contributor, false)
        .await;
    let mut carol = h.browser_of(&h.f.carol).await;
    assert_eq!(carol.open(&h, &page("/")).await, secret());
    let (state, dave) = (&h.f.state, &h.f.dave);
    accounts::apply(state, dave, &h.f.carol.id, AccountChange::Ban)
        .await
        .unwrap();
    assert_eq!(script(&carol).await, 401);
    assert_eq!(carol.open(&h, &page("/")).await.0, 303);

    // A lost role counts within 30 seconds, and one that is new at once.
    let mut bob = h.browser_of(&h.f.bob).await;
    assert_eq!(bob.open(&h, &page("/")).await, unknown());
    h.f.collaborate(&h.f.bob, ProjectRole::Contributor, false)
        .await;
    assert_eq!(bob.open(&h, &page("/")).await, secret());
    h.sql("DELETE FROM project_collaborators").await;
    pass(kept).await;
    assert_eq!(script(&bob).await, 401);
    assert_eq!(bob.open(&h, &page("/")).await, unknown());

    // The project becomes private for members, and for everyone.
    h.show_to(Members).await;
    assert_eq!(bob.open(&h, &page("/")).await, secret());
    h.show_to(Private).await;
    pass(kept).await;
    assert_eq!(script(&bob).await, 401);
    h.show_to(Public).await;
    let visitor = Browser::default();
    assert_eq!(script(&visitor).await, 200);
    h.show_to(Private).await;
    assert_eq!(script(&visitor).await, 401);
}

/// A restore ends all sessions, and with them the passes of hosted sites.
#[tokio::test]
async fn a_restore_closes_the_sites_until_their_readers_sign_in_again() {
    let mut h = Hosted::new().await;
    let mut alice = h.browser_of(&h.f.alice).await;
    assert_eq!(alice.open(&h, &page("/")).await, secret());
    tokens::end_sign_ins(&h.f.state.db).await.unwrap();
    h.restart().await;
    let reply = alice.ask(&h, "GET", &page("/app.js"), SCRIPT).await;
    assert_eq!(reply.status, 401);
    assert_ne!(alice.open(&h, &page("/")).await, secret());
    h.sign_in(&mut alice, &h.f.alice).await;
    assert_eq!(alice.open(&h, &page("/")).await, secret());
}

#[tokio::test]
async fn a_session_that_ends_by_itself_ends_the_one_of_the_site() {
    let h = Hosted::new().await;
    let mut alice = h.browser_of(&h.f.alice).await;
    assert_eq!(alice.open(&h, &page("/")).await, secret());
    h.sql("UPDATE treat_auth_sessions SET expires_at = 1").await;
    let reply = alice.ask(&h, "GET", &page("/app.js"), SCRIPT).await;
    assert_eq!(reply.status, 401);
    assert_eq!(alice.open(&h, &page("/")).await.0, 303);
}

/// What an answer tells, without what is random.
fn told(reply: Reply, host: &str) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let headers = |headers: &HeaderMap| {
        let mut headers: Vec<_> = (headers.iter())
            .map(|(name, value)| {
                let mut value = value.to_str().unwrap().replace(host, "HOST");
                for word in value.clone().split(|char: char| !char.is_ascii_hexdigit()) {
                    if word.len() == 64 {
                        value = value.replace(word, "RANDOM");
                    }
                }
                (name.to_string(), value)
            })
            .collect();
        headers.sort();
        headers
    };
    let headers = headers(&reply.headers);
    (reply.status.as_u16(), headers, reply.body.to_vec())
}

#[tokio::test]
async fn an_outsider_does_not_notice_a_private_site() {
    let h = Hosted::new().await;
    h.sql("UPDATE site_environments SET domain = 'www.custom.test'")
        .await;
    let html = ("accept", "text/html,*/*;q=0.8");
    let foreign = [
        ("sec-fetch-site", "same-site"),
        ("sec-fetch-mode", "no-cors"),
        ("sec-fetch-dest", "script"),
    ];
    let worker = [SCRIPT, &[("service-worker", "script")]].concat();
    let ranged = [PAGE, &[("range", "bytes=0-1")]].concat();
    let asks: [(&str, &str, &[(&str, &str)], u16); 14] = [
        ("GET", "/", PAGE, 303),
        ("GET", "/missing?x", PAGE, 303),
        ("GET", "/_shelter/x", PAGE, 303),
        // Browsers that send no Sec-Fetch headers.
        ("GET", "/", &[html], 303),
        ("GET", "/app.js", &[("accept", "*/*")], 401),
        ("GET", "/app.js", &[], 401),
        ("GET", "/app.js", SCRIPT, 401),
        ("GET", "/large", &ranged, 401),
        ("HEAD", "/", &[html], 401),
        ("GET", "/app.js", &foreign, 403),
        ("GET", "/app.js", &worker, 200),
        ("GET", "/_shelter/session?ticket=x", PAGE, 403),
        ("POST", "/", &[], 401),
        ("DELETE", "/app.js", PAGE, 401),
    ];
    let hosts = [
        SITE,
        "www.custom.test",
        "none.sites.test",
        "none.example",
        "sites.test",
    ];
    // A visitor, and someone who signed in to another site.
    let mut other = h.browser_of(&h.f.alice).await;
    assert_eq!(other.open(&h, &page("/")).await, secret());
    let files = [("index.html", file(b"other"))];
    put_site(&h.f.state, "bob/own", Private, "own", &files).await;
    set_owner(&h.f.state, "bob/own", &h.f.bob).await;
    let mut bob = h.browser_of(&h.f.bob).await;
    bob.open(&h, "https://own.sites.test/").await;
    let pass = bob.cookie("own.sites.test", PASS).unwrap();
    for with_pass in [false, true] {
        for (method, path, headers, status) in asks {
            let mut answers = Vec::new();
            for host in hosts {
                let mut browser = Browser::default();
                if with_pass {
                    browser.put(host, PASS, &pass);
                }
                let started = Instant::now();
                let url = format!("https://{host}{path}");
                let reply = browser.ask(&h, method, &url, headers).await;
                // The answer waits, whatever the database had.
                let quick = path.starts_with("/_shelter/session");
                assert!(quick || started.elapsed() >= Duration::from_millis(10));
                answers.push(told(reply, host));
            }
            assert_eq!(answers[0].0, status, "{method} {path} {headers:?}");
            for answer in &answers[1..] {
                assert_eq!(answer, &answers[0], "{method} {path}");
            }
        }
    }

    // Neither does Shelter tell, to someone with an account or without.
    let state = "0123456789abcdef".repeat(4);
    for (mut browser, status) in [(bob, 404), (Browser::default(), 303)] {
        let mut answers = Vec::new();
        for host in hosts {
            let location = "/api/v1/sites/sign-in";
            let url = format!("http://{SHELTER}{location}?host={host}&next=/&state={state}");
            let started = Instant::now();
            let reply = browser.ask(&h, "GET", &url, PAGE).await;
            assert!(status == 303 || started.elapsed() >= Duration::from_millis(10));
            answers.push(told(reply, host));
        }
        assert_eq!(answers[0].0, status);
        assert!(answers.iter().all(|answer| *answer == answers[0]));
    }
}

#[tokio::test]
async fn a_page_elsewhere_can_not_use_the_session_of_a_reader() {
    let h = Hosted::new().await;
    let mut alice = h.browser_of(&h.f.alice).await;
    let ticket = alice.ticket(&h, &page("/")).await;
    assert_eq!(alice.clone().open(&h, &page("/")).await, secret());
    assert_eq!(alice.open(&h, &ticket).await, secret());
    for site in ["same-site", "cross-site"] {
        for (mode, dest, status) in [
            ("no-cors", "script", 403),
            ("cors", "empty", 403),
            ("navigate", "iframe", 403),
            ("navigate", "document", 200),
        ] {
            let from = [
                ("sec-fetch-site", site),
                ("sec-fetch-mode", mode),
                ("sec-fetch-dest", dest),
            ];
            let reply = alice.ask(&h, "GET", &page("/app.js"), &from).await;
            assert_eq!(reply.status.as_u16(), status, "{site} {mode} {dest}");
            // Nor may it ask Shelter what they may open, or use up their tickets.
            if status == 403 {
                let ticket = alice.clone().ask(&h, "GET", &ticket, &from).await;
                assert_eq!(ticket.status, 403);
                let state = "0".repeat(64);
                for host in [SITE, "none.sites.test"] {
                    let query = format!("host={host}&next=/&state={state}");
                    let url = format!("http://{SHELTER}/api/v1/sites/sign-in?{query}");
                    let reply = alice.ask(&h, "GET", &url, &from).await;
                    assert_eq!(reply.status, 403);
                }
            }
        }
    }
    let worker = [SCRIPT, &[("service-worker", "script")]].concat();
    let reply = alice.ask(&h, "GET", &page("/app.js"), &worker).await;
    assert_contains(std::str::from_utf8(&reply.body).unwrap(), "unregister");
}

/// Both tabs ask before either has a cookie, so the second one replaces that of the first.
#[tokio::test]
async fn two_tabs_can_sign_in_at_once() {
    let h = Hosted::new().await;
    for first_ends_first in [true, false] {
        let mut browser = h.browser_of(&h.f.alice).await;
        let mut second = browser.clone();
        let a = browser.ticket(&h, &page("/")).await;
        let b = second.ticket(&h, &page("/app.js")).await;
        browser.cookies = second.cookies;
        let (a, b) = ((a, "secret"), (b, "js"));
        let order = if first_ends_first { [a, b] } else { [b, a] };
        for (ticket, text) in order {
            let opened = browser.open(&h, &ticket).await;
            assert_eq!(opened, (200, text.to_owned()));
        }
    }
    // A tab that comes later has the cookie of the first, and both tickets work.
    let mut browser = h.browser_of(&h.f.alice).await;
    let a = browser.ticket(&h, &page("/")).await;
    let b = browser.ticket(&h, &page("/app.js")).await;
    assert_eq!(browser.open(&h, &b).await.0, 200);
    assert_eq!(browser.hops.len(), 1);
    assert_eq!(browser.open(&h, &a).await, secret());
    assert_eq!(browser.hops.len(), 1);
}

#[tokio::test]
async fn a_browser_that_keeps_no_cookie_gets_a_page_in_the_end() {
    let h = Hosted::new().await;
    for (drops, hops) in [(vec![PASS, STATE], 2), (vec![STATE], 2), (vec![PASS], 9)] {
        let mut browser = h.browser_of(&h.f.alice).await;
        browser.drops = drops;
        for _ in 0..2 {
            assert_eq!(browser.open(&h, &page("/")).await, failed());
            assert_eq!(browser.hops.len(), hops);
        }
        // Opened again, the page works as soon as the browser does.
        browser.drops.clear();
        assert_eq!(browser.open(&h, &page("/")).await, secret());
    }
    // Who signs in often doesn't count as such a browser, as the page opens in between.
    let mut browser = h.browser_of(&h.f.alice).await;
    for _ in 0..5 {
        assert_eq!(browser.open(&h, &page("/")).await, secret());
        browser.cookies.get_mut(SITE).unwrap().remove(PASS);
    }
}

/// Each has set a cookie of its own before the browser kept any, and all go on step by step.
#[tokio::test]
async fn many_tabs_can_sign_in_at_once() {
    let h = Hosted::new().await;
    let mut browser = h.browser_of(&h.f.alice).await;
    let mut tabs = Vec::new();
    let mut last = browser.clone();
    for _ in 0..20 {
        last = browser.clone();
        tabs.push(last.ticket(&h, &page("/")).await);
    }
    browser.cookies = last.cookies;
    let mut opened = 0;
    while !tabs.is_empty() {
        let mut next = Vec::new();
        for mut url in tabs {
            // A tab gets two answers at a time, so some ask again before the first one is let in.
            for step in 0..2 {
                let reply = browser.ask(&h, "GET", &url, PAGE).await;
                if reply.status == 200 {
                    opened += 1;
                    break;
                }
                assert_eq!(reply.status, 303, "{url}");
                let location = reply.headers[header::LOCATION].to_str().unwrap();
                url = match location.starts_with('/') {
                    true => page(location),
                    false => location.to_owned(),
                };
                if step == 1 {
                    next.push(url.clone());
                }
            }
        }
        tabs = next;
    }
    assert_eq!(opened, 20);
}

/// A site was open to everyone, and a browser may have a worker or data of a page from then.
#[tokio::test]
async fn nothing_from_the_time_when_a_site_was_open_reads_it_later() {
    let h = Hosted::new().await;
    let clear = async |browser: &mut Browser| {
        browser.cookies.remove(SITE);
        let ticket = browser.ticket(&h, &page("/")).await;
        let reply = browser.ask(&h, "GET", &ticket, PAGE).await;
        assert_eq!(reply.status, 303);
        let value = reply.headers.get("clear-site-data");
        value.map(|value| value.to_str().unwrap().to_owned())
    };
    // The data of a site that was always private stays.
    let mut alice = h.browser_of(&h.f.alice).await;
    assert_eq!(clear(&mut alice).await, None);
    assert!(alice.cookie(SITE, PASS).is_some());

    h.show_to(Public).await;
    let worker = [SCRIPT, &[("service-worker", "script")]].concat();
    let script = async |browser: &mut Browser| {
        let reply = browser.ask(&h, "GET", &page("/app.js"), &worker).await;
        assert_eq!(
            reply.headers[header::CONTENT_TYPE],
            "text/javascript; charset=utf-8"
        );
        String::from_utf8(reply.expect(StatusCode::OK).to_vec()).unwrap()
    };
    // Who has a session of the site meanwhile has to start a new one, which clears the data.
    assert_eq!(script(&mut alice).await, "js");
    assert_eq!(alice.cookie(SITE, PASS), None);
    h.show_to(Private).await;
    // Browsers look for a new version of a worker, and get one that ends it.
    let ends = script(&mut alice).await;
    assert_contains(&ends, "registration.unregister()");
    for _ in 0..2 {
        assert_eq!(clear(&mut alice).await.as_deref(), Some("\"storage\""));
        assert_eq!(script(&mut alice).await, ends);
    }
}

/// Alice may open both sites. Whoever controls the DNS of a custom domain later gets the cookies that her
/// browser has for it.
#[tokio::test]
async fn a_sign_in_on_a_custom_domain_ends_with_it() {
    const CUSTOM: &str = "www.example.com";
    let h = Hosted::new().await;
    let files = [("index.html", file(b"other"))];
    let other = put_site(&h.f.state, "alice/other", Private, "other", &files).await;
    set_owner(&h.f.state, "alice/other", &h.f.alice).await;
    let assign = async |environment: i64| {
        h.sql("UPDATE site_environments SET domain = NULL").await;
        let sql = "UPDATE site_environments SET domain = ? WHERE id = ?";
        execute(&h.f.state.db, sql, [CUSTOM.into(), environment.into()]).await;
    };
    assign(h.environment).await;
    let url = format!("https://{CUSTOM}/");
    let mut browser = h.browser_of(&h.f.alice).await;
    let ticket = browser.ticket(&h, &url).await;
    assert!(ticket.starts_with(&url), "{ticket}");
    // Another server may have had the name before, and left a worker there.
    let reply = browser.ask(&h, "GET", &ticket, PAGE).await;
    assert_eq!(reply.headers["clear-site-data"], "\"storage\"");
    assert_eq!(browser.open(&h, &url).await, secret());

    let sealed = browser.cookie(CUSTOM, PASS).unwrap();
    let script = async |host: &str, sealed: &str| {
        let mut thief = Browser::default();
        thief.put(host, PASS, sealed);
        let url = format!("https://{host}/index.html");
        thief.ask(&h, "GET", &url, SCRIPT).await.status.as_u16()
    };
    assert_eq!(script(CUSTOM, &sealed).await, 200);
    // The site itself is still at its own host, for which this cookie is not.
    assert_eq!(script(SITE, &sealed).await, 401);
    let mut direct = h.browser_of(&h.f.alice).await;
    assert_eq!(direct.open(&h, &page("/")).await, secret());
    let own = direct.cookie(SITE, PASS).unwrap();
    assert_eq!(script(SITE, &own).await, 200);
    assert_eq!(script(CUSTOM, &own).await, 401);

    // The domain moves to another site while a sign-in and a download are under way.
    let large = download(&h, &browser, &format!("{url}large"), "203.0.113.1").await;
    browser.cookies.get_mut(CUSTOM).unwrap().remove(PASS);
    let late = browser.ticket(&h, &url).await;
    assert_eq!(large.status(), StatusCode::OK);
    let mut large = large.into_body().into_data_stream();
    large.next().await.unwrap().unwrap();
    assign(other).await;
    assert_eq!(script(CUSTOM, &sealed).await, 401);
    let opened = browser.open(&h, &late).await;
    assert_eq!(opened, (200, "other".to_owned()));
    pass(Duration::from_secs(2)).await;
    let broken = async {
        while let Some(piece) = large.next().await {
            if piece.is_err() {
                return true;
            }
        }
        false
    };
    assert!(broken.await);

    // Without a site, the name is like any other.
    let sealed = browser.cookie(CUSTOM, PASS).unwrap();
    assert_eq!(script(CUSTOM, &sealed).await, 200);
    h.sql("UPDATE site_environments SET domain = NULL").await;
    assert_eq!(script(CUSTOM, &sealed).await, 401);
    assert_eq!(browser.open(&h, &url).await, unknown());
}

/// Behind nginx, all headers of an answer have to fit into 4 KiB.
#[tokio::test]
async fn every_step_of_a_sign_in_has_small_headers() {
    let h = Hosted::new().await;
    for asked in [
        format!("/{}", "&".repeat(1000)),
        format!("/{}", "&".repeat(2047)),
        format!("/{}", "%41".repeat(682)),
        format!("/{}", "a".repeat(2047)),
        format!("/?{}", "&%22".repeat(500)),
    ] {
        for signed_in in [true, false] {
            let mut browser = match signed_in {
                true => h.browser_of(&h.f.alice).await,
                false => Browser::default(),
            };
            let mut url = page(&asked);
            for _ in 0..4 {
                let reply = browser.ask(&h, "GET", &url, PAGE).await;
                let sizes = (reply.headers.iter())
                    .map(|(name, value)| name.as_str().len() + value.len() + 4);
                let size: usize = sizes.sum();
                assert!(size < 3800, "{size} at {url}");
                if reply.status != 303 {
                    break;
                }
                let location = reply.headers[header::LOCATION].to_str().unwrap();
                if location.starts_with("/sign-in") {
                    break;
                }
                url = match location.starts_with('/') {
                    true => page(location),
                    false => location.to_owned(),
                };
            }
        }
    }
}

#[tokio::test]
async fn an_input_that_becomes_private_closes_the_site_and_its_downloads() {
    let f = ProjectFixture::new("alice/web").await;
    let (web, _, trunk, _) = web_with_private_input(&f).await;
    let h = Hosted::with(f).await;
    let state = &h.f.state;
    let set = async |visibility| set_visibility(state, "alice/api", visibility).await;
    set(Public).await;
    h.show_to(Public).await;
    let audience = OutputAudience::of(state, &web, &trunk).await.unwrap();
    let inputs = audience.private_inputs();
    let inputs = serde_json::to_string(&inputs).unwrap();
    let deploy = "UPDATE site_deployments SET private_inputs = ?, commit_id = ?";
    execute(&state.db, deploy, [inputs.into(), trunk.into()]).await;
    let mut visitor = Browser::default();
    assert_eq!(visitor.open(&h, &page("/")).await, secret());
    for hidden in [Members, Private] {
        set(hidden).await;
        assert_eq!(visitor.open(&h, &page("/")).await.0, 303);
        set(Public).await;
        assert_eq!(visitor.open(&h, &page("/")).await, secret());
    }

    // A download goes on with the deployment that it began with, whatever is online now.
    for (change, whole) in [
        ("SELECT 1", true),
        (
            "UPDATE projects SET visibility = 'private' WHERE path = 'alice/api'",
            false,
        ),
    ] {
        let response = download(&h, &visitor, &page("/large"), "203.0.113.1").await;
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body().into_data_stream();
        body.next().await.unwrap().unwrap();
        h.sql(
            "INSERT INTO site_deployments (environment_id, job_id, commit_id, store_path, nar_id, spa,
                 private_inputs, state, created_at)
             SELECT environment_id, 2, 'c', 's', nar_id, 0, '[]', 'ready', 0 FROM site_deployments LIMIT 1",
        )
        .await;
        h.sql("UPDATE site_environments SET active_id = (SELECT max(id) FROM site_deployments)")
            .await;
        h.sql("DELETE FROM site_deployments WHERE id NOT IN (SELECT active_id FROM site_environments)").await;
        h.sql(change).await;
        pass(Duration::from_secs(2)).await;
        let mut ended = true;
        while let Some(piece) = body.next().await {
            ended &= piece.is_ok();
        }
        assert_eq!(ended, whole, "{change}");
        assert_eq!(visitor.open(&h, &page("/")).await, secret());
        // The first one again, for the next round.
        h.sql("UPDATE site_deployments SET private_inputs = (SELECT json_array(id) FROM projects WHERE path = 'alice/api')").await;
    }
}

#[tokio::test]
async fn a_failing_database_shows_no_file() {
    let h = Hosted::new().await;
    h.f.collaborate(&h.f.bob, ProjectRole::Contributor, false)
        .await;
    let mut bob = h.browser_of(&h.f.bob).await;
    assert_eq!(bob.open(&h, &page("/")).await, secret());
    let error = (500, "Internal server error".to_owned());
    for (table, kept) in [
        ("site_deployments", Duration::ZERO),
        ("treat_auth_sessions", Duration::ZERO),
        ("project_collaborators", Duration::from_secs(30)),
    ] {
        h.sql(&format!("ALTER TABLE {table} RENAME TO away")).await;
        pass(kept).await;
        assert_eq!(bob.open(&h, &page("/")).await, error, "{table}");
        let mut other = bob.clone();
        other.cookies.remove(SITE);
        let (status, text) = other.open(&h, &page("/")).await;
        assert!(status >= 303 && !text.contains("secret"), "{table}: {text}");
        h.sql(&format!("ALTER TABLE away RENAME TO {table}")).await;
        assert_eq!(bob.open(&h, &page("/")).await, secret());
    }
}

/// The response with the large file, whose body nobody has read yet.
async fn download(h: &Hosted, browser: &Browser, url: &str, address: &str) -> Response {
    let (host, path) = url[8..].split_at(url[8..].find('/').unwrap());
    let peer: std::net::SocketAddr = "10.0.0.1:1".parse().unwrap();
    let pass = browser.cookie(host, PASS).unwrap_or_default();
    let request = Request::get(path)
        .header(header::HOST, host)
        .header(header::COOKIE, format!("{PASS}={pass}"))
        .header("x-forwarded-for", address)
        .extension(ConnectInfo(peer))
        .body(Body::empty())
        .unwrap();
    tower::ServiceExt::oneshot(h.sites.clone(), request)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_download_breaks_off_when_its_reader_may_no_longer_open_the_site() {
    let h = Hosted::new().await;
    h.show_to(Members).await;
    let mut bob = h.browser_of(&h.f.bob).await;
    let visitor = Browser::default();
    // Who downloads, for whom the project is meanwhile, what ends it, and after how long.
    let close = "UPDATE projects SET visibility = 'private'";
    let expire = "UPDATE treat_auth_sessions SET expires_at = 1";
    let nothing = "SELECT 1";
    for (reader, visibility, change, after, whole) in [
        (true, Members, nothing, 31, true),
        (true, Members, close, 31, false),
        (false, Public, close, 1, false),
        (true, Members, expire, 1, false),
    ] {
        h.show_to(visibility).await;
        if reader {
            assert_eq!(bob.open(&h, &page("/")).await, secret());
        }
        let browser = if reader { &bob } else { &visitor };
        let response = download(&h, browser, &page("/large"), "203.0.113.1").await;
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body().into_data_stream();
        let mut got = body.next().await.unwrap().unwrap().len();
        h.sql(change).await;
        // A client that reads nothing for long would lose its download anyway.
        let mut left = [Duration::from_secs(after) / 4; 4].into_iter();
        let ended = loop {
            if let Some(time) = left.next() {
                pass(time).await;
            }
            match body.next().await {
                Some(Ok(piece)) => got += piece.len(),
                Some(Err(_)) => break false,
                None => break true,
            }
        };
        assert_eq!(ended, whole, "{change}");
        assert_eq!(got == LARGE, whole, "{change}: {got}");
    }
}

#[tokio::test]
async fn readers_have_places_of_their_own_for_downloads() {
    let h = Hosted::new().await;
    let files = [("large", file(&vec![0; PIECE + 1]))];
    put_site(&h.f.state, "alice/open", Public, "open", &files).await;
    let mut alice = h.browser_of(&h.f.alice).await;
    assert_eq!(alice.open(&h, &page("/")).await, secret());
    let mut held = Vec::new();
    for url in ["https://open.sites.test/large", &page("/large")] {
        for _ in 0..32 {
            let response = download(&h, &alice, url, "203.0.113.1").await;
            assert_eq!(response.status(), StatusCode::OK, "{url}");
            held.push(response);
        }
        let response = hurried(download(&h, &alice, url, "203.0.113.1")).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
}

/// Bob may read the project, but not the private input of its commit.
#[tokio::test]
async fn a_preview_opens_for_those_who_may_see_what_its_commit_built() {
    let f = ProjectFixture::new("alice/web").await;
    let (_, api, _, tip) = web_with_private_input(&f).await;
    let h = Hosted::with(f).await;
    let inputs =
        format!("UPDATE site_deployments SET commit_id = '{tip}', private_inputs = '[\"{api}\"]'");
    h.sql(&inputs).await;
    let mut alice = h.browser_of(&h.f.alice).await;
    let mut bob = h.browser_of(&h.f.bob).await;
    let mut visitor = Browser::default();
    // Production goes on for all readers, and a visitor needs an account, as nobody allowed the input.
    h.show_to(Public).await;
    for browser in [&mut alice, &mut bob] {
        assert_eq!(browser.open(&h, &page("/")).await, secret());
    }
    assert_eq!(visitor.open(&h, &page("/")).await.0, 303);

    make_preview(&h.f.state, h.environment).await;
    let preview = format!("https://{PREVIEW}/");
    assert_eq!(alice.open(&h, &preview).await, secret());
    assert_eq!(bob.open(&h, &preview).await, unknown());
    assert_eq!(visitor.open(&h, &preview).await.0, 303);
    // What the page says without files is for the same people.
    h.sql("UPDATE proposals SET state = 'closed' WHERE id = 'q'")
        .await;
    let ended = (404, "This preview has ended.".to_owned());
    assert_eq!(alice.open(&h, &preview).await, ended);
    assert_eq!(bob.open(&h, &preview).await, unknown());
    h.sql("UPDATE proposals SET state = 'open' WHERE id = 'q'")
        .await;
    // A commit that can't be read opens for nobody but server admins.
    h.sql("UPDATE site_deployments SET commit_id = 'c'").await;
    assert_eq!(alice.open(&h, &preview).await.0, 500);

    h.show_to(Private).await;
    h.sql("UPDATE site_environments SET active_id = NULL").await;
    // Until then, bob is known from the production site that this was.
    pass(Duration::from_secs(30)).await;
    let nothing = (404, "Nothing is deployed here yet.".to_owned());
    assert_eq!(alice.open(&h, &preview).await, nothing);
    assert_eq!(bob.open(&h, &preview).await, unknown());
}
