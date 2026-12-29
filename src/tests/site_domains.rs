//! Custom domains ([`crate::server::site_domains`]): who may set which one, and what a reverse proxy
//! learns of them.

use std::sync::Arc;

use treat::RequestContext;
use treat::axum::body::Body;
use treat::axum::http::header;

use super::auth::signed_in_leah;
use super::sites::{domains, put_site};
use super::{TestStore, execute, router, send, set_owner};
use crate::AppState;
use crate::server::enums::ProjectVisibility::{Private, Public};
use crate::server::error::ApiResult;
use crate::server::nar::testing::file;
use crate::server::query::column;
use crate::server::site_domains::set_custom_domain;
use crate::server::sites::{HostingSettings, hosting_settings, project_sites, set_production};

/// Two projects with a production site, all of leah, who is an admin.
struct Hosted {
    _store: TestStore,
    state: AppState,
    context: Arc<RequestContext>,
}

const OPEN: &str = "leah/open";
const CLOSED: &str = "leah/closed";

impl Hosted {
    async fn new() -> Self {
        let store = TestStore::new().await;
        let (mut state, leah, context) = signed_in_leah(&store).await;
        state.hosting = Some(domains());
        let files = [("index.html", file(b"hello"))];
        for (path, visibility, label) in [(OPEN, Public, "open"), (CLOSED, Private, "closed")] {
            put_site(&state, path, visibility, label, &files).await;
            set_owner(&state, path, &leah).await;
        }
        Self {
            _store: store,
            state,
            context,
        }
    }

    async fn set(&self, path: &str, domain: &str) -> ApiResult<HostingSettings> {
        let viewer = super::guard(&self.context, &self.state).await;
        set_custom_domain(&self.state, viewer, path.into(), domain.into()).await
    }

    /// The domain that the settings of the project show.
    async fn shown(&self, path: &str) -> Option<String> {
        let viewer = super::guard(&self.context, &self.state).await;
        let settings = hosting_settings(&self.state, viewer, path.into()).await;
        settings.unwrap().unwrap().custom_domain
    }

    async fn stored(&self) -> Vec<String> {
        let sql = "SELECT domain FROM site_environments WHERE domain IS NOT NULL ORDER BY id";
        column(&self.state.db, sql, []).await.unwrap()
    }
}

fn code(result: ApiResult<HostingSettings>) -> &'static str {
    result.map_or_else(|error| error.code, |_| "ok")
}

#[tokio::test]
async fn a_server_admin_sets_changes_and_removes_a_domain() {
    let h = Hosted::new().await;
    assert_eq!(h.shown(OPEN).await, None);
    let set = h.set(OPEN, " WWW.B\u{fc}cher.example. ").await.unwrap();
    let name = "www.xn--bcher-kva.example";
    assert_eq!(set.custom_domain.as_deref(), Some(name));
    assert_eq!(h.shown(OPEN).await.as_deref(), Some(name));
    // It belongs to that site, in each way to write it, and setting it again changes nothing.
    assert_eq!(code(h.set(CLOSED, name).await), "domain_taken");
    assert_eq!(
        code(h.set(CLOSED, "www.B\u{dc}CHER.example").await),
        "domain_taken"
    );
    assert_eq!(code(h.set(OPEN, name).await), "ok");
    // A bad one keeps the last.
    for bad in ["*.example.com", "a.sites.test", "shelter.example"] {
        assert_eq!(code(h.set(OPEN, bad).await), "bad_domain", "{bad}");
    }
    assert_eq!(h.stored().await, [name]);
    assert_eq!(code(h.set(OPEN, "example.com").await), "ok");
    assert_eq!(code(h.set(CLOSED, name).await), "ok");
    assert_eq!(h.stored().await, ["example.com", name]);
    // Without one, both are free again.
    assert_eq!(h.set(OPEN, " ").await.unwrap().custom_domain, None);
    let viewer = super::guard(&h.context, &h.state).await;
    let off = set_production(&h.state, viewer, CLOSED.into(), false).await;
    assert_eq!(off.unwrap().custom_domain, None);
    assert!(h.stored().await.is_empty());
    assert_eq!(code(h.set(CLOSED, "example.com").await), "site_not_found");
}

#[tokio::test]
async fn a_maintainer_sees_a_domain_but_does_not_set_it() {
    let h = Hosted::new().await;
    h.set(OPEN, "example.com").await.unwrap();
    execute(&h.state.db, "UPDATE users SET is_admin = 0", []).await;
    for domain in ["example.net", "", "no domain"] {
        assert_eq!(code(h.set(OPEN, domain).await), "forbidden");
    }
    let viewer = super::guard(&h.context, &h.state).await;
    let settings = hosting_settings(&h.state, viewer, OPEN.into()).await;
    let settings = settings.unwrap().unwrap();
    assert_eq!(settings.custom_domain.as_deref(), Some("example.com"));
    assert!(!settings.can_set_domain);
    assert_eq!(h.stored().await, ["example.com"]);
    // Nor does the answer tell of a project that they can't read.
    execute(&h.state.db, "UPDATE projects SET owner_id = NULL", []).await;
    assert_eq!(
        code(h.set(CLOSED, "example.net").await),
        "project_not_found"
    );
}

/// The Site card and `shl site status` show the custom domain, and the settings what it points to.
#[tokio::test]
async fn the_address_of_a_site_is_its_custom_domain() {
    let h = Hosted::new().await;
    let address = async || {
        let viewer = super::guard(&h.context, &h.state).await;
        let sites = project_sites(&h.state, viewer, OPEN.into()).await.unwrap();
        sites.production.unwrap().url
    };
    let own = "https://open.sites.test";
    assert_eq!(address().await, own);
    let set = h.set(OPEN, "www.example.com").await.unwrap();
    assert_eq!(set.production.as_deref(), Some(own));
    assert!(set.can_set_domain);
    assert_eq!(address().await, "https://www.example.com");
    h.set(OPEN, "").await.unwrap();
    assert_eq!(address().await, own);
}

#[tokio::test]
async fn one_of_two_projects_gets_a_domain_that_both_want_at_once() {
    let h = Hosted::new().await;
    for round in 0..10 {
        let domain = format!("{round}.example.com");
        let (a, b) = tokio::join!(h.set(OPEN, &domain), h.set(CLOSED, &domain));
        let mut codes = [code(a), code(b)];
        codes.sort_unstable();
        assert_eq!(codes, ["domain_taken", "ok"]);
        assert_eq!(
            h.stored().await.iter().filter(|it| **it == domain).count(),
            1
        );
    }
}

#[tokio::test]
async fn a_proxy_learns_only_which_names_are_custom_domains() {
    let mut h = Hosted::new().await;
    h.set(OPEN, "open.example.com").await.unwrap();
    h.set(CLOSED, "closed.example.com").await.unwrap();
    let ask = async |state: &AppState, query: &str| {
        let url = format!("/api/v1/sites/custom-domain{query}");
        let app = router(state.clone());
        let reply = send(
            &app,
            "GET",
            &url,
            &[("host", "127.0.0.1:7070")],
            Body::empty(),
        )
        .await;
        assert_eq!(reply.headers[header::CACHE_CONTROL], "private, no-store");
        (reply.status.as_u16(), reply.body.len())
    };
    for (name, status) in [
        ("open.example.com", 200),
        // Whether everyone may open the site makes no difference.
        ("closed.example.com", 200),
        ("OPEN.example.com.", 200),
        ("other.example.com", 404),
        ("example.com", 404),
        ("a.open.example.com", 404),
        // The hosts below the hosting domains, with a site or without.
        ("open.sites.test", 404),
        ("closed.sites.test", 404),
        ("other.sites.test", 404),
        ("open.previews.test", 404),
        ("sites.test", 404),
        ("shelter.example", 404),
        ("open.example.com:443", 404),
        ("%25", 404),
        ("192.0.2.1", 404),
        ("", 404),
    ] {
        let answer = ask(&h.state, &format!("?domain={name}")).await;
        assert_eq!(answer, (status, 0), "{name}");
    }
    assert_eq!(ask(&h.state, "").await.0, 400);
    execute(
        &h.state.db,
        "UPDATE projects SET visibility = ?",
        ["private".into()],
    )
    .await;
    assert_eq!(ask(&h.state, "?domain=open.example.com").await, (200, 0));
    // Without hosting, no name gets a certificate.
    h.state.hosting = None;
    assert_eq!(ask(&h.state, "?domain=open.example.com").await, (404, 0));
}
