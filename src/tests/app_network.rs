//! What apps get of a network, on a server with `--apps-network`: the hosts and the HTTP secrets of their own
//! environment, and what the audit log says of it.

use std::time::Duration;

use serde_json::{Value, json};
use shelter_effects::app::{Reachable, TokenUse};
use treat::axum::http::StatusCode;

use super::app_access::{LIVE, Project, TEST};
use super::fake_apps::Behaviour;
use super::{Answer as _, pass};
use crate::server::entities::secret_audit_event;
use crate::server::enums::AppEnvironment;
use crate::server::site_apps::Unavailable;

const API: &str = "api.example.com";
const CONFIG: &str =
    "[app]\nsecrets = ['KEY', 'STRIPE']\nhosts = ['api.example.com', 'db.example.com:5432']\n";

impl Project {
    async fn save_http(&self, environment: &str, name: &str, value: &str) {
        let http = json!({
            "environment": environment, "name": name, "kind": "http_header", "headerName": null,
            "allowedHosts": [API], "value": value,
        });
        self.try_save(http).await.expect(StatusCode::CREATED);
    }

    async fn open_host(&self, environment: &str, host: &str) {
        let f = &self.h.r.f;
        let host = json!({ "environment": environment, "host": host, "allowPrivate": false });
        let allowed = f.post(&f.alice, "app-hosts", host).await;
        allowed.expect(StatusCode::CREATED);
    }

    async fn close_host(&self, environment: &str, host: &str) {
        let f = &self.h.r.f;
        let resource = format!("app-hosts/{environment}/{host}");
        let removed = f.remove(&f.alice, &resource).await;
        removed.expect(StatusCode::NO_CONTENT);
    }

    async fn uses(&self) -> Vec<secret_audit_event::Model> {
        let rows = self.audit().await;
        rows.into_iter()
            .filter(|row| row.action == "app_use")
            .collect()
    }
}

fn reachable(host: &str) -> Reachable {
    Reachable {
        host: host.into(),
        allow_private: false,
    }
}

fn used(count: u64) -> Vec<TokenUse> {
    vec![TokenUse {
        name: "STRIPE".into(),
        host: format!("{API}:443"),
        count,
    }]
}

#[tokio::test]
async fn each_environment_has_hosts_and_http_secrets_of_its_own() {
    let p = Project::on("alice/network", true).await;
    let f = &p.h.r.f;
    for (environment, value) in [(LIVE, "live"), (TEST, "test")] {
        p.save(environment, "KEY", &format!("{value}-file")).await;
        p.save_http(environment, "STRIPE", &format!("{value}-http"))
            .await;
    }
    for host in [API, "db.example.com:5432"] {
        p.open_host(LIVE, host).await;
    }
    p.open_host(TEST, API).await;
    let trunk = p.h.configure(1, "a1", CONFIG, None).await;
    p.h.run().await;
    // The one that was tried, and the one for visitors.
    let tried = p.h.apps.last();
    let live = p.visit(&p.production().await).await;
    for vm in [&tried, &live] {
        assert_eq!(vm.provided.files["KEY"], "live-file");
        let hosts = [API, "db.example.com:5432"].map(reachable);
        assert_eq!(vm.provided.hosts, hosts);
    }
    let token = &live.provided.tokens[0];
    assert_eq!(token.value, "live-http");
    assert_eq!((&*token.name, &*token.header), ("STRIPE", "authorization"));
    assert_eq!(token.hosts, [API]);
    // Worthless elsewhere, and in the next run.
    assert!(token.placeholder.starts_with("shlsec_"));
    assert_ne!(token.placeholder, tried.provided.tokens[0].placeholder);

    let (number, _) = p.propose_app(&f.carol, &trunk, (2, "a2"), CONFIG).await;
    p.h.run().await;
    let app = p.preview(number).await;
    let vm = p.visit(&app).await;
    assert_eq!(vm.provided.hosts, [reachable(API)]);
    assert_eq!(vm.provided.files["KEY"], "test-file");
    let values = vm.provided.tokens.iter().map(|token| &*token.value);
    assert_eq!(Vec::from_iter(values), ["test-http"]);
    let log = p.log(&app);
    assert!(
        log.contains("Previews may not reach db.example.com:5432.\n"),
        "{log}"
    );
    assert!(!log.contains("no network"), "{log}");

    // An outsider's gets none, until a maintainer says so for this commit.
    let (number, commit) = p.propose_app(&f.bob, &trunk, (3, "a3"), CONFIG).await;
    p.h.run().await;
    p.show((number, &commit)).await;
    let app = p.preview(number).await;
    let vm = p.visit(&app).await;
    let provided = &vm.provided;
    assert!(provided.hosts.is_empty() && provided.tokens.is_empty() && provided.files.is_empty());
    let [data, _] = p.data(&f.alice, number).await;
    assert_eq!(
        (&data["names"], &data["network"]),
        (&json!(["KEY", "STRIPE"]), &json!(true))
    );
    let allow = json!({
        "proposal": number, "commit": commit, "names": data["names"], "hosts": data["hosts"], "private_inputs": [],
    });
    f.post(&f.alice, "sites/allow-data", allow)
        .await
        .expect(StatusCode::OK);
    p.stops(&vm).await;
    let vm = p.visit(&app).await;
    assert_eq!(vm.provided.hosts, [reachable(API)]);
    assert_eq!(vm.provided.tokens[0].value, "test-http");
}

/// Else one that was allowed after the app went online could go again without a word.
#[tokio::test]
async fn an_app_needs_each_host_that_it_once_had() {
    let p = Project::on("alice/had", true).await;
    p.open_host(TEST, API).await;
    let config = format!("[app]\nhosts = ['{API}']\n");
    p.h.configure(1, "a1", &config, None).await;
    p.h.run().await;
    let app = p.production().await;
    let vm = p.visit(&app).await;
    assert!(vm.provided.hosts.is_empty());
    p.open_host(LIVE, API).await;
    p.stops(&vm).await;
    let vm = p.visit(&app).await;
    assert_eq!(vm.provided.hosts, [reachable(API)]);

    p.close_host(LIVE, API).await;
    p.stops(&vm).await;
    let refused = p.open(&app).await;
    assert!(
        matches!(refused, Err(Unavailable::Failed { .. })),
        "{refused:?}"
    );
    let reason = p.apps().status(app.id).reason.unwrap();
    let text = "This version asks for the host `api.example.com`, which this project doesn't allow its app.";
    assert!(reason.starts_with(text), "{reason}");
    p.open_host(LIVE, API).await;
    p.apps().restart(app.id);
    p.visit(&app).await;
}

#[tokio::test]
async fn the_audit_log_counts_the_uses_of_a_day() {
    let p = Project::on("alice/uses", true).await;
    p.save_http(LIVE, "STRIPE", "real-value").await;
    p.open_host(LIVE, API).await;
    let config = format!("[app]\nsecrets = ['STRIPE']\nhosts = ['{API}']\n");
    let trunk = p.h.configure(1, "a1", &config, None).await;
    p.h.run().await;
    let app = p.production().await;
    let vm = p.visit(&app).await;
    assert!(p.uses().await.is_empty());
    let counts = async || Vec::from_iter(p.uses().await.iter().map(|row| row.hit_count));
    *vm.uses.lock() = used(3);
    pass(Duration::from_secs(60)).await;
    while counts().await != [3] {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // The rest once it ends, in the row of the day.
    *vm.uses.lock() = used(5);
    p.apps().restart(app.id);
    p.stops(&vm).await;
    while counts().await != [5] {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let vm = p.visit(&app).await;
    *vm.uses.lock() = used(2);
    // It isn't lost if the log can't be written now.
    p.h.sql("CREATE TRIGGER full BEFORE UPDATE ON secret_audit_events BEGIN SELECT RAISE(ABORT, 'full'); END")
        .await;
    pass(Duration::from_secs(60)).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(counts().await, [5]);
    p.h.sql("DROP TRIGGER full").await;
    p.apps().restart(app.id);
    p.stops(&vm).await;
    while counts().await != [7] {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let rows = p.uses().await;
    let row = &rows[0];
    assert_eq!(
        (&*row.secret_name, &*row.host, row.port),
        ("STRIPE", API, 443)
    );
    assert_eq!(row.commit_id.as_deref(), Some(&*trunk));
    assert_eq!(row.environment, Some(AppEnvironment::Production));
    assert!(!format!("{:?}", p.audit().await).contains("real-value"));
}

#[tokio::test]
async fn the_log_says_what_an_app_can_not_reach_and_no_value() {
    let p = Project::on("alice/blocked", true).await;
    p.save(LIVE, "KEY", "Hunter2-Hunter2").await;
    p.save_http(LIVE, "STRIPE", "real-value").await;
    p.open_host(LIVE, "db.example.com:5432").await;
    let config = "[app]\nsecrets = ['KEY', 'STRIPE']\nhosts = ['db.example.com:5432']\n";
    p.h.configure(1, "a1", config, None).await;
    p.h.run().await;
    let app = p.production().await;
    let vm = p.visit(&app).await;
    // The host of the secret isn't one of the app.
    let note = "The app reaches no host that may get STRIPE.\n";
    assert!(p.log(&app).contains(note), "{}", p.log(&app));
    vm.blocked("Blocked: hunter2-hunter2:443 is not allowed.");
    vm.blocked("Blocked: other.example:443 is not allowed.");
    // Its host sent it back.
    vm.print("you are real-value\n");
    p.apps().restart(app.id);
    p.stops(&vm).await;
    let log = p.log(&app);
    for line in [
        "] Blocked: ***:443 is not allowed.\n",
        "] Blocked: other.example:443 is not allowed.\n",
        "you are ***\n",
    ] {
        assert!(log.contains(line), "{line} is not in {log}");
    }
    let lower = log.to_lowercase();
    assert!(
        !lower.contains("hunter2") && !lower.contains("real-value"),
        "{log}"
    );
}

/// Such as two hosts that get the same address in the VM.
#[tokio::test]
async fn people_read_why_an_app_can_not_have_its_hosts() {
    let p = Project::on("alice/refused", true).await;
    let old = p.h.configure(1, "a1", "[app]\n", None).await;
    p.h.run().await;
    let online = p.production().await.id;
    let why = "The app can't have both hosts.";
    p.h.apps.behave(Behaviour {
        refused: Some(why),
        ..Behaviour::default()
    });
    p.h.configure(2, "a2", "[app]\n", Some(&old)).await;
    p.h.run().await;
    let failed = p.h.deployments().await.remove(0);
    assert_eq!(failed, ("failed".to_owned(), why.to_owned()));
    // What is online says it as well, and stays.
    let app = p.production().await;
    assert_eq!(app.id, online);
    p.open(&app).await.unwrap_err();
    assert_eq!(p.apps().status(app.id).reason.as_deref(), Some(why));
}

/// A version that names some goes online, with all that it asks for.
#[tokio::test]
async fn production_still_needs_what_nobody_allowed() {
    let p = Project::on("alice/missing", true).await;
    p.h.configure(1, "a1", CONFIG, None).await;
    p.h.run().await;
    let (state, reason) = p.h.deployments().await.remove(0);
    let text = "Trunk asks for the secrets `KEY` and `STRIPE` and the hosts `api.example.com` and \
                `db.example.com:5432`, which this project doesn't allow its app. A maintainer can allow them in \
                the settings and then deploy trunk.";
    assert_eq!((&*state, &*reason), ("failed", text));
    let hosts: Value =
        json!({ "environment": LIVE, "host": "mail.example.com:25", "allowPrivate": false });
    let f = &p.h.r.f;
    let refused = f.post(&f.alice, "app-hosts", hosts).await;
    refused.refused(StatusCode::FORBIDDEN, "forbidden");
}
