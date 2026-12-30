//! Which hosts the apps of a project may reach ([`crate::server::app_hosts`]), who allows them, and what a version
//! that names some does with them.

use std::time::Duration;

use serde_json::{Value, json};
use treat::axum::http::StatusCode;

use super::app_access::{LIVE, Project, TEST};
use super::fake_apps::FakeApps;
use super::{Answer as _, TestUser, pass};
use crate::server::enums::AppEnvironment;
use crate::server::site_apps::{AppPhase, Apps, Unavailable};

const DATABASE: &str = "db.example.com:5432";

impl Project {
    /// The answer to `user`, who allows `host`, also for private addresses if they say so.
    async fn try_allow(
        &self,
        user: &TestUser,
        (environment, host): (&str, &str),
        allow_private: bool,
    ) -> (StatusCode, Value) {
        let host =
            json!({ "environment": environment, "host": host, "allowPrivate": allow_private });
        self.h.r.f.post(user, "app-hosts", host).await
    }

    async fn allow_host(&self, environment: &str, host: &str) {
        let allowed = self.try_allow(&self.h.r.f.alice, (environment, host), false);
        allowed.await.expect(StatusCode::CREATED);
    }

    async fn remove_host(&self, environment: &str, host: &str) {
        let resource = format!("app-hosts/{environment}/{host}");
        let removed = self.h.r.f.remove(&self.h.r.f.alice, &resource).await;
        removed.expect(StatusCode::NO_CONTENT);
    }

    /// Each host with its environment, and whether it may be private.
    async fn hosts(&self) -> Vec<String> {
        let hosts = self.h.r.f.get(&self.h.r.f.alice, "app-hosts").await.ok();
        let text = |host: &Value| {
            let private = if host["allowPrivate"] == true {
                " private"
            } else {
                ""
            };
            let text = |key: &str| host[key].as_str().unwrap().to_owned();
            format!("{} {}{private}", text("host"), text("environment"))
        };
        hosts.as_array().unwrap().iter().map(text).collect()
    }
}

/// A `shelter.toml` whose app needs `hosts` and no secret.
fn reaches(hosts: &[&str]) -> String {
    format!("[app]\nhosts = {hosts:?}\n")
}

#[tokio::test]
async fn a_maintainer_allows_the_web_and_databases_and_an_admin_the_rest() {
    let p = Project::new("alice/hosts").await;
    let f = &p.h.r.f;
    for user in [&f.bob, &f.carol] {
        let refused = p.try_allow(user, (TEST, "api.example.com"), false).await;
        refused.refused(StatusCode::FORBIDDEN, "forbidden");
        let listed = f.get(user, "app-hosts").await;
        listed.refused(StatusCode::FORBIDDEN, "forbidden");
        let removed = f.remove(user, "app-hosts/preview/api.example.com").await;
        removed.refused(StatusCode::FORBIDDEN, "forbidden");
    }
    for host in ["API.example.com.", "api.example.com:443", "1.1.1.1"] {
        p.allow_host(LIVE, host).await;
    }
    for port in [5432, 6432, 3306, 1433, 27017, 6379, 6380] {
        p.allow_host(TEST, &format!("db.example.com:{port}")).await;
    }
    let before = p.hosts().await;
    assert_eq!(before.len(), 10);
    let (bad, forbidden) = (StatusCode::BAD_REQUEST, StatusCode::FORBIDDEN);
    for (host, private, status, code) in [
        ("*.example.com", false, bad, "bad_app_host"),
        ("*", false, bad, "bad_app_host"),
        ("https://example.com", false, bad, "bad_app_host"),
        ("1.1.1.1:5432", false, bad, "bad_app_host"),
        ("mail.example.com:587", false, forbidden, "forbidden"),
        ("db.example.com:22", false, forbidden, "forbidden"),
        ("db.example.com:5432", true, forbidden, "forbidden"),
        ("api.example.com", true, forbidden, "forbidden"),
        ("10.0.0.1", false, bad, "private_host"),
        ("10.0.0.1", true, forbidden, "forbidden"),
        ("169.254.169.254", false, bad, "private_host"),
        // Of the machines of a cloud, although it looks public.
        ("168.63.129.16", false, bad, "private_host"),
        ("168.63.129.16", true, forbidden, "forbidden"),
        ("[::ffff:127.0.0.1]", false, bad, "private_host"),
        ("localhost:5432", false, bad, "private_host"),
    ] {
        let refused = p.try_allow(&f.alice, (TEST, host), private).await;
        refused.refused(status, code);
    }
    assert_eq!(p.hosts().await, before);

    // An admin has to say that an address is private, too.
    let refused = p.try_allow(&f.dave, (TEST, "10.0.0.1"), false).await;
    refused.refused(StatusCode::BAD_REQUEST, "private_host");
    let refused = p.try_allow(&f.dave, (TEST, "10.0.0.1:22"), true).await;
    refused.refused(StatusCode::BAD_REQUEST, "bad_app_host");
    for (host, private) in [
        ("mail.example.com:587", false),
        ("10.0.0.1", true),
        ("db.internal:5432", true),
    ] {
        let allowed = p.try_allow(&f.dave, (TEST, host), private).await;
        allowed.expect(StatusCode::CREATED);
    }

    // No entry of an admin gets wider, and none gets into the other environment.
    let before = p.hosts().await;
    for (environment, host, private) in [
        (TEST, "db.example.com:5432", true),
        (TEST, "mail.example.com:587", false),
        (TEST, "mail.example.com:587", true),
        (TEST, "10.0.0.1", true),
        (LIVE, "db.internal:5432", true),
        (LIVE, "mail.example.com:587", false),
    ] {
        let refused = p.try_allow(&f.alice, (environment, host), private).await;
        refused.refused(StatusCode::FORBIDDEN, "forbidden");
    }
    assert_eq!(p.hosts().await, before);
    // It can get narrower, and then stays that.
    p.allow_host(TEST, "db.internal:5432").await;
    let refused = p
        .try_allow(&f.alice, (TEST, "db.internal:5432"), true)
        .await;
    refused.refused(StatusCode::FORBIDDEN, "forbidden");
    assert!(
        p.hosts()
            .await
            .contains(&"db.internal:5432 preview".to_owned())
    );
    p.remove_host(TEST, "mail.example.com:587").await;
    let gone = f
        .remove(&f.alice, "app-hosts/preview/mail.example.com:587")
        .await;
    gone.refused(StatusCode::NOT_FOUND, "host_not_found");
    let gone = f.remove(&f.alice, "app-hosts/previews/10.0.0.1").await;
    gone.refused(StatusCode::NOT_FOUND, "host_not_found");

    // 32 hosts, each in one environment or both.
    for index in p.hosts().await.len()..32 {
        p.allow_host(LIVE, &format!("a{index}.example.com")).await;
    }
    let refused = p
        .try_allow(&f.dave, (TEST, "more.example.com"), false)
        .await;
    refused.refused(StatusCode::BAD_REQUEST, "too_many_hosts");
    p.allow_host(TEST, "a31.example.com").await;
}

#[tokio::test]
async fn the_audit_log_has_who_changed_a_host() {
    let p = Project::new("alice/log").await;
    let f = &p.h.r.f;
    // The second time changes nothing.
    for _ in 0..2 {
        p.allow_host(TEST, DATABASE).await;
    }
    let allowed = p.try_allow(&f.dave, (TEST, DATABASE), true).await;
    allowed.expect(StatusCode::CREATED);
    p.allow_host(LIVE, "api.example.com").await;
    p.remove_host(TEST, DATABASE).await;
    let audit = f.get(&f.alice, "secrets/audit").await.ok();
    let row = |row: &Value| {
        let of = ["name", "action", "host", "port", "environment", "actor"];
        json!(of.map(|key| row[key].clone()))
    };
    let mut rows: Vec<Value> = audit.as_array().unwrap().iter().map(row).collect();
    rows.reverse();
    let expected = [
        json!(["", "host_allowed", "db.example.com", 5432, TEST, "alice"]),
        json!([
            "",
            "private_host_allowed",
            "db.example.com",
            5432,
            TEST,
            "dave"
        ]),
        json!(["", "host_allowed", "api.example.com", 0, LIVE, "alice"]),
        json!(["", "host_removed", "db.example.com", 5432, TEST, "alice"]),
    ];
    assert_eq!(rows, expected);

    // Without the row there is no change.
    let before = p.hosts().await;
    super::refuse(&f.state.db, "INSERT ON secret_audit_events").await;
    let failed = [
        p.try_allow(&f.alice, (TEST, DATABASE), false).await,
        p.try_allow(&f.dave, (LIVE, "api.example.com"), true).await,
        f.remove(&f.alice, "app-hosts/production/api.example.com")
            .await,
    ];
    for (status, _) in failed {
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    }
    super::accept(&f.state.db).await;
    assert_eq!(p.hosts().await, before);
}

/// No app has a network yet, so a version of production can't have what it needs.
#[tokio::test]
async fn production_needs_each_host_that_no_environment_allows() {
    let p = Project::new("alice/live").await;
    let f = &p.h.r.f;
    let first = p.h.configure(1, "a1", "[app]\n", None).await;
    p.h.run().await;
    let old = p.production().await;
    let config = "[app]\nsecrets = ['STRIPE_KEY']\nhosts = ['api.stripe.com']\n";
    let mut parent = p.h.configure(2, "a2", config, Some(&first)).await;
    p.h.run().await;
    let reason = async || p.h.deployments().await[0].clone();
    let failed = |text: &str| ("failed".to_owned(), text.to_owned());
    let refusal = "Trunk asks for the secret `STRIPE_KEY` and the host `api.stripe.com`, which this project doesn't \
                   allow its app. A maintainer can allow them in the settings and then deploy trunk.";
    assert_eq!(reason().await, failed(refusal));
    // What takes an admin, by its port or its address.
    let needs = ["api.stripe.com", "mail.example.com:587"];
    parent =
        p.h.configure(3, "a2", &reaches(&needs), Some(&parent))
            .await;
    p.h.run().await;
    let refusal = "Trunk asks for the hosts `api.stripe.com` and `mail.example.com:587`, which this project doesn't \
                   allow its app. A server admin can allow them in the settings and then deploy trunk.";
    assert_eq!(reason().await, failed(refusal));
    p.allow_host(LIVE, "api.stripe.com").await;
    parent =
        p.h.configure(4, "a2", &reaches(&["api.stripe.com"]), Some(&parent))
            .await;
    p.h.run().await;
    let refusal = "This server gives apps no network.";
    assert_eq!(reason().await, failed(refusal));
    assert_eq!(p.production().await.id, old.id);

    // One that only previews may reach is no reason. The log says that production can't.
    p.allow_host(TEST, DATABASE).await;
    p.h.configure(5, "a2", &reaches(&[DATABASE]), Some(&parent))
        .await;
    p.h.run().await;
    let app = p.production().await;
    assert_ne!(app.id, old.id);
    let vm = p.visit(&app).await;
    let note = "Production may not reach db.example.com:5432.\n";
    assert!(p.log(&app).contains(note), "{}", p.log(&app));

    // Neither another host nor one of previews stops it, but its own does.
    p.allow_host(LIVE, "other.example.com").await;
    p.remove_host(TEST, DATABASE).await;
    p.allow_host(TEST, DATABASE).await;
    p.wait().await;
    assert!(vm.is_there());
    p.allow_host(LIVE, DATABASE).await;
    p.stops(&vm).await;
    let refused = p.open(&app).await;
    assert!(
        matches!(refused, Err(Unavailable::Failed { .. })),
        "{refused:?}"
    );
    let status = p.apps().status(app.id);
    assert_eq!(status.state, AppPhase::Failed);
    assert_eq!(status.reason.as_deref(), Some(refusal));
    let back = json!({ "deployment": old.id });
    f.post(&f.alice, "sites/rollback", back)
        .await
        .expect(StatusCode::OK);
    let back = json!({ "deployment": app.id });
    let refused = f.post(&f.alice, "sites/rollback", back).await;
    let refused = refused.refused(StatusCode::CONFLICT, "missing_secrets");
    assert_eq!(refused["message"], refusal);
}

/// The list of previews says what may go online, not what stays there.
#[tokio::test]
async fn production_starts_again_without_a_host_that_it_never_had() {
    let mut p = Project::new("alice/lacks").await;
    p.allow_host(TEST, DATABASE).await;
    let trunk = p.h.configure(1, "a1", &reaches(&[DATABASE]), None).await;
    p.h.run().await;
    let app = p.production().await;
    let mut vm = p.visit(&app).await;
    p.remove_host(TEST, DATABASE).await;
    p.wait().await;
    assert!(vm.is_there());

    // A deploy and a rollback ask again.
    let f = &p.h.r.f;
    let refusal = |whose: &str, then: &str| {
        format!(
            "{whose} asks for the host `{DATABASE}`, which this project doesn't allow its app. A maintainer can \
             allow it in the settings{then}."
        )
    };
    let back = || json!({ "deployment": app.id });
    let refused = f.post(&f.alice, "sites/rollback", back()).await;
    let refused = refused.refused(StatusCode::CONFLICT, "missing_secrets");
    assert_eq!(refused["message"], refusal("This version", ""));
    p.h.configure(2, "a2", &reaches(&[DATABASE]), Some(&trunk))
        .await;
    p.h.run().await;
    let failed = refusal("Trunk", " and then deploy trunk");
    assert_eq!(p.h.deployments().await[0], ("failed".to_owned(), failed));
    assert_eq!(p.production().await.id, app.id);
    assert!(vm.is_there());

    // Asleep, and after a restart of the server.
    pass(Duration::from_secs(15 * 60)).await;
    p.stops(&vm).await;
    vm = p.visit(&app).await;
    let note = "Production may not reach db.example.com:5432.\n";
    assert!(p.log(&app).contains(note), "{}", p.log(&app));
    p.apps().restart(app.id);
    p.stops(&vm).await;
    let state = &mut p.h.r.f.state;
    let host = FakeApps::of(state);
    let apps = Apps::new("x86_64-linux", 4, host.clone(), state.background.clone());
    apps.spawn_checks();
    (state.apps, p.h.apps) = (Some(apps), host);
    vm = p.visit(&app).await;

    let f = &p.h.r.f;
    // As if production had it when this version went online, and lost it since: previews are no way out.
    p.h.sql("UPDATE site_deployments SET lacked_hosts = '[]'")
        .await;
    p.allow_host(TEST, DATABASE).await;
    p.apps().restart(app.id);
    p.stops(&vm).await;
    let refused = p.open(&app).await;
    assert!(
        matches!(refused, Err(Unavailable::Failed { .. })),
        "{refused:?}"
    );
    let status = p.apps().status(app.id);
    assert_eq!(status.reason, Some(refusal("This version", "")));
    // A rollback, also to what is online, notes what production lacks now.
    f.post(&f.alice, "sites/rollback", back())
        .await
        .expect(StatusCode::OK);
    p.remove_host(TEST, DATABASE).await;
    p.apps().restart(app.id);
    p.visit(&app).await;
}

#[tokio::test]
async fn a_preview_starts_without_its_hosts_and_says_so() {
    let p = Project::new("alice/test").await;
    let f = &p.h.r.f;
    let trunk = p.h.configure(1, "a1", "[app]\n", None).await;
    p.h.run().await;
    p.allow_host(LIVE, "live.example.com").await;
    p.allow_host(TEST, DATABASE).await;
    let config = format!(
        "[app]\nsecrets = ['KEY']\nhosts = ['live.example.com', '{DATABASE}', 'none.example.com']\n"
    );
    let (number, _) = p.propose_app(&f.carol, &trunk, (2, "a2"), &config).await;
    p.h.run().await;
    let app = p.preview(number).await;
    let mut vm = p.visit(&app).await;
    let log = p.log(&app);
    for note in [
        "Previews have no value for KEY.\n",
        "Previews may not reach live.example.com and none.example.com.\n",
        "This server gives apps no network. The app starts without db.example.com:5432.\n",
    ] {
        assert!(log.contains(note), "{log}");
    }

    // What isn't for previews, or not for this one, leaves it alone.
    p.remove_host(LIVE, "live.example.com").await;
    p.allow_host(LIVE, DATABASE).await;
    p.allow_host(TEST, "other.example.com").await;
    p.wait().await;
    assert!(vm.is_there());
    // Another host, a word about private addresses that comes and goes, and one less.
    p.allow_host(TEST, "none.example.com").await;
    p.stops(&vm).await;
    vm = p.visit(&app).await;
    let allowed = p.try_allow(&f.dave, (TEST, DATABASE), true).await;
    allowed.expect(StatusCode::CREATED);
    p.stops(&vm).await;
    vm = p.visit(&app).await;
    p.allow_host(TEST, DATABASE).await;
    p.stops(&vm).await;
    vm = p.visit(&app).await;
    p.remove_host(TEST, DATABASE).await;
    p.stops(&vm).await;
    p.visit(&app).await;
    let note = "Previews may not reach db.example.com:5432 and live.example.com.\n";
    assert!(p.log(&app).contains(note), "{}", p.log(&app));
}

/// As with secrets, a maintainer allows an outsider's commit the hosts that they were shown, and no later one.
#[tokio::test]
async fn a_maintainer_allows_one_commit_the_hosts_that_they_were_shown() {
    let p = Project::new("alice/shown").await;
    let f = &p.h.r.f;
    let trunk = p.h.configure(1, "a1", "[app]\n", None).await;
    p.h.run().await;
    p.allow_host(TEST, DATABASE).await;
    let config = reaches(&["api.example.com", DATABASE]);
    let (number, commit) = p.propose_app(&f.bob, &trunk, (2, "a2"), &config).await;
    // It needs no secret, but a runner that may have some has to send it all the same.
    let other = p.h.r.enroll(false).await;
    let job = p.h.r.start(&other).await;
    p.h.execute(&other, job, &p.h.vm).await;
    p.show((number, &commit)).await;
    let first = p.preview(number).await;
    p.check_again().await;
    p.h.run().await;
    let app = p.preview(number).await;
    assert_ne!(app.id, first.id);

    let host = |host: &str, private: bool| json!({ "host": host, "allow_private": private });
    let (database, private) = (host(DATABASE, false), host(DATABASE, true));
    let api = host("api.example.com", false);
    let data = async || p.data(&f.alice, number).await[0].clone();
    let allow = async |hosts: &Value| {
        let shown = json!({
            "proposal": number, "commit": commit, "names": [], "hosts": hosts, "private_inputs": [],
        });
        f.post(&f.alice, "sites/allow-data", shown).await
    };
    let vm = p.visit(&app).await;
    assert!(
        p.log(&app)
            .contains("This preview gets no preview data, as")
    );
    let shown = data().await;
    assert_eq!(shown["hosts"], json!([database]));
    assert_eq!(shown["allowed_hosts"], json!([]));
    for hosts in [json!([]), json!([private]), json!([api, database])] {
        let refused = allow(&hosts).await;
        refused.refused(StatusCode::CONFLICT, "stale_state");
    }
    for _ in 0..2 {
        allow(&json!([database])).await.ok();
    }
    p.stops(&vm).await;
    let mut vm = p.visit(&app).await;
    assert_eq!(data().await["allowed_hosts"], json!([DATABASE]));
    let note = "Previews may not reach api.example.com.\n";
    assert!(p.log(&app).contains(note), "{}", p.log(&app));

    // Neither one that previews may reach later, nor a private address behind the same name.
    p.allow_host(TEST, "api.example.com").await;
    p.wait().await;
    assert!(vm.is_there());
    let shown = data().await;
    assert_eq!(shown["hosts"], json!([api, database]));
    assert_eq!(shown["allowed_hosts"], json!([DATABASE]));
    p.apps().restart(app.id);
    p.stops(&vm).await;
    vm = p.visit(&app).await;
    let note = "No maintainer allowed this preview api.example.com.\n";
    assert!(p.log(&app).contains(note), "{}", p.log(&app));
    let allowed = p.try_allow(&f.dave, (TEST, DATABASE), true).await;
    allowed.expect(StatusCode::CREATED);
    p.stops(&vm).await;
    let shown = data().await;
    assert_eq!(shown["hosts"], json!([api, private]));
    assert_eq!(shown["allowed_hosts"], json!([]));
    vm = p.visit(&app).await;
    let refused = allow(&json!([api, database])).await;
    refused.refused(StatusCode::CONFLICT, "stale_state");
    allow(&json!([api, private])).await.ok();
    p.stops(&vm).await;
    let both = json!(["api.example.com", DATABASE]);
    assert_eq!(data().await["allowed_hosts"], both);
    // One that is removed and allowed again is another one.
    p.remove_host(TEST, "api.example.com").await;
    p.allow_host(TEST, "api.example.com").await;
    assert_eq!(data().await["allowed_hosts"], json!([DATABASE]));

    let words = p.audit().await.into_iter();
    let words = words.filter(|row| row.action == "preview_allowed");
    let words: Vec<_> = words
        .map(|row| (row.host, row.port, row.commit_id, row.environment))
        .collect();
    let row = |host: &str, port| {
        let preview = Some(AppEnvironment::Preview);
        (host.to_owned(), port, Some(commit.clone()), preview)
    };
    let database = || row("db.example.com", 5432);
    assert_eq!(words, [database(), row("api.example.com", 0), database()]);
}
