//! Apps ([`crate::server::site_apps`]) from a push to the stored closure, with the real runner and a virtual
//! machine that is none.

use std::collections::HashMap;
use std::io::Write as _;
use std::time::Duration;

use sea_orm::ConnectionTrait as _;
use serde_json::{Value, json};
use shelter_effects::Cgroups;
use shelter_effects::app::AppEnd;
use shelter_proto::ObjectKind;
use shelter_proto::runner::{ClaimedJob, RunnerFileKind, SITE_FILE, SiteBuild, SiteExport};
use shelter_runner::client::refused_status;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::time::Instant;
use treat::axum::body::Body;
use treat::axum::http::{StatusCode, header};

use super::ci_debug::vm;
use super::fake_apps::{Behaviour, FakeApps};
use super::fixture::ProjectFixture;
use super::objects::Objects;
use super::runner::{
    RemoteVms, Runners, SYSTEM, Script, app_closure, drv, export_of, manifest, output_of,
};
use super::site_deployments::{Hosted, MKDIR, hosting, passed, ready, script};
use super::sites::domains;
use super::visibility::set_visibility;
use super::{accept, execute, hurried, push_request, refuse, send, send_as, update};
use crate::AppState;
use crate::server::app_access::{self, UpsertAppSecret};
use crate::server::app_backups::Backups;
use crate::server::app_change::{self, Restore, RollBackData};
use crate::server::app_data::Disks;
use crate::server::app_hosts::{self, AllowAppHost};
use crate::server::client_address::TrustedProxies;
use crate::server::enums::ProjectVisibility::{Members, Private};
use crate::server::enums::{AppEnvironment, ProjectRole, ProjectSecretKind};
use crate::server::nar::testing::{directory, file, link, nar, program};
use crate::server::nix_cache::Bundle;
use crate::server::query::scalar;
use crate::server::site_apps::{Apps, Deployed, MicroVms, Unavailable};
use crate::server::sites::{self, Address, Content, RollBack};
use crate::server::storage::{ProjectId, SITES, Storage, read_all};
use crate::server::{site_listener, site_previews};

pub(super) const APPS: Option<&str> = Some(SYSTEM);
const REFUSAL: &str = "This server runs no apps.";
pub(super) const APP: &str = "[app]\n";

/// [`script`], and `a1` to `a30` with the packages `app` and `site`.
pub(super) fn apps() -> Script {
    let mut script = script();
    for n in 1..=30 {
        let app = &*format!("app-{n}").leak();
        let outputs = [("packages", "site", "site-1"), ("packages", "app", app)];
        script.manifests.insert(format!("a{n}"), manifest(&outputs));
    }
    script
}

impl Hosted {
    pub(super) async fn runs_apps(path: &'static str, script: Script) -> Self {
        let h = Self::with_apps(path, script, APPS, false).await;
        h.switch(true).await.unwrap();
        h
    }

    /// Pushes a commit with `flake` and `config`.
    pub(super) async fn configure(
        &self,
        seed: u8,
        flake: &str,
        config: &str,
        parent: Option<&str>,
    ) -> String {
        let files = [("flake.nix", flake), ("shelter.toml", config)];
        self.push_files(seed, &files, parent).await
    }
}

/// The app that is online for the environment for which `condition` holds.
pub(super) async fn online(state: &AppState, condition: &str) -> Option<Deployed> {
    let label = format!("SELECT label FROM site_environments WHERE {condition}");
    let label: String = scalar(&state.db, label, []).await.unwrap()?;
    let address = match condition {
        PREVIEW => Address::Preview(&label),
        _ => Address::Production(&label),
    };
    match sites::find(&state.db, address).await.unwrap()?.content {
        Content::App(app) => Some(app),
        _ => None,
    }
}

const PREVIEW: &str = "proposal_id IS NOT NULL";
pub(super) const PRODUCTION: &str = "proposal_id IS NULL";

impl Hosted {
    /// Opens the app that is online in production, and gives the flake that built it with its port.
    async fn visit(&self) -> (String, u16) {
        let state = &self.r.f.state;
        let app = online(state, PRODUCTION).await.expect("no app is online");
        let apps = state.apps.as_ref().unwrap();
        let opened = apps.open(&app, Instant::now() + Duration::from_secs(60));
        assert!(opened.await.is_ok());
        let runs =
            self.apps.vms.lock().iter().any(|vm| {
                vm.is_there() && !vm.tried && vm.app == app.app && vm.package == app.package
            });
        assert!(runs, "{app:?}");
        let name = app.package.rsplit_once('-').unwrap().1.to_owned();
        (name, app.app.port)
    }

    /// How many apps were tried before they went online.
    fn tried(&self) -> usize {
        self.apps.vms.lock().iter().filter(|vm| vm.tried).count()
    }

    /// Waits until no app has a machine.
    pub(super) async fn all_stop(&self) {
        hurried(async {
            while self.apps.machines.now() > 0 {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await;
    }
}

/// The closure of the newest deployment, as the job sent it, and `site_deployments.app`.
async fn stored(storage: &Storage, project: ProjectId) -> (Vec<u8>, Value) {
    let newest = "SELECT nar_id, app FROM site_deployments WHERE state = 'ready' ORDER BY id DESC";
    let (id, app): (String, String) = treat::assets::sqlx::query_as(newest)
        .fetch_one(storage.pool())
        .await
        .unwrap();
    let read = storage.read_asset(project, &id, SITES, None).await;
    let compressed = read_all(read.unwrap().unwrap()).await.unwrap();
    let closure = zstd::decode_all(&compressed[..]).unwrap();
    (closure, serde_json::from_str(&app).unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_puts_an_app_online_in_place_of_a_site() {
    let h = Hosted::runs_apps("alice/app", apps()).await;
    let first = h.push(1, "v1", None).await;
    h.run().await;
    h.shows("site-1").await;

    let app = h.configure(2, "a1", APP, Some(&first)).await;
    assert_eq!(h.run().await, ["check app-1", "site app-1"]);
    assert_eq!(h.deployments().await, ready(2));
    let project = h.r.f.project().await;
    let (closure, app_row) = stored(&project.storage, project.id).await;
    assert!(closure == app_closure("app-1"));
    let expected = json!({ "command": ["bin/app"], "port": 8080, "health": null });
    assert_eq!(app_row, expected);
    // It ran once, and starts again with its first visitor.
    assert_eq!((h.tried(), h.apps.starts()), (1, 1));
    assert_eq!(h.apps.machines.now(), 0);
    assert_eq!(h.visit().await, ("1".to_owned(), 8080));
    assert_eq!(h.apps.starts(), 2);

    // A new port alone is a change, and has the same files.
    let port = "[app]\nport = 9000\n";
    let same = h.configure(3, "a1", port, Some(&app)).await;
    assert_eq!(h.run().await, ["check ", "site app-1"]);
    assert_eq!(h.deployments().await, ready(3));
    assert_eq!(h.count("shelter_site_nars").await, 2);
    assert_eq!(h.visit().await, ("1".to_owned(), 9000));
    // The same app again is none.
    let config = format!("{port}command = ['bin/app']\n");
    let same = h.configure(4, "a1", &config, Some(&same)).await;
    assert_eq!(h.run().await, ["check "]);
    assert_eq!(h.deployments().await, ready(3));
    assert_eq!(h.tried(), 2);

    // A rollback to the site holds, also with a push that doesn't change the app.
    let roll_back = async |index: usize| {
        let deployment = h.production().await["deployments"][index]["id"].clone();
        let body = json!({ "deployment": deployment });
        h.r.f.post(&h.r.f.alice, "sites/rollback", body).await
    };
    assert_eq!(roll_back(2).await.0, StatusCode::OK);
    h.shows("site-1").await;
    let next = h.configure(5, "a1", port, Some(&same)).await;
    assert_eq!(h.run().await, ["check "]);
    h.shows("site-1").await;
    assert_eq!(roll_back(1).await.0, StatusCode::OK);
    assert_eq!(h.visit().await, ("1".to_owned(), 8080));
    h.configure(6, "a2", port, Some(&next)).await;
    h.run().await;
    assert_eq!(h.visit().await, ("2".to_owned(), 9000));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_app_that_does_not_start_leaves_the_old_deployment() {
    let h = Hosted::runs_apps("alice/broken", apps()).await;
    let first = h.configure(1, "a1", APP, None).await;
    h.run().await;
    h.apps.behave(Behaviour {
        prints: "no \u{1b}[31mdatabase\n",
        ends: Some(AppEnd::Exited(3)),
        ..Behaviour::default()
    });
    let second = h.configure(2, "a2", APP, Some(&first)).await;
    h.run().await;
    assert_eq!(h.statuses().await, ["passed", "passed"]);
    // As bob sees it, who reads the project as everyone does: without the log.
    let why = "The program ended with code 3 before it answered.";
    let failed = ("failed".to_owned(), why.to_owned());
    assert_eq!(h.deployments().await, [vec![failed], ready(1)].concat());
    assert_eq!(h.count("shelter_site_nars").await, 1);

    let f = &h.r.f;
    f.collaborate(&f.carol.user, ProjectRole::Contributor, false)
        .await;
    let reason = async |user| {
        let sites = f.get(user, "sites").await.1;
        let reason = &sites["production"]["deployments"][0]["reason"];
        reason.as_str().unwrap().to_owned()
    };
    let with_log = format!("{why}\nno \u{1b}[31mdatabase");
    assert_eq!(reason(&f.carol).await, with_log);
    // Nor does a role help who can't see the output of the checks.
    super::create_project(&f.app, "alice/secret").await;
    set_visibility(&f.state, "alice/secret", Private).await;
    let restrict = "INSERT INTO ci_restricted_inputs (project_id, commit_id, input)
                    SELECT e.project_id, d.commit_id, (SELECT id FROM projects WHERE path = 'alice/secret')
                    FROM site_deployments d JOIN site_environments e ON e.id = d.environment_id
                    WHERE d.state = 'failed'";
    h.sql(restrict).await;
    for user in [&f.carol, &f.bob] {
        let hidden = reason(user).await;
        assert!(hidden.starts_with("This output is hidden"), "{hidden}");
    }
    assert_eq!(h.apps.machines.now(), 0);
    h.apps.behave(Behaviour::default());
    assert_eq!(h.visit().await, ("1".to_owned(), 8080));
    h.configure(3, "a3", APP, Some(&second)).await;
    h.run().await;
    assert_eq!(h.visit().await, ("3".to_owned(), 8080));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_app_is_tried_once_however_often_it_is_stored() {
    let h = Hosted::runs_apps("alice/once", apps()).await;
    let first = h.configure(1, "a1", APP, None).await;
    h.run().await;
    h.configure(2, "a2", APP, Some(&first)).await;
    let job = h.r.start(&h.runner).await;
    let db = &h.r.f.state.db;
    refuse(db, "INSERT ON site_deployments").await;
    tokio::join!(h.execute(&h.runner, job, &h.vm), async {
        while h.tried() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        accept(db).await;
    });
    assert_eq!(h.visit().await, ("2".to_owned(), 8080));
    assert_eq!(h.tried(), 2);
}

#[tokio::test]
async fn a_try_ends_when_hosting_is_switched_off() {
    let h = Hosted::runs_apps("alice/tries", apps()).await;
    h.apps.behave(Behaviour {
        deaf: true,
        ..Behaviour::default()
    });
    h.configure(1, "a1", APP, None).await;
    let job = h.r.start(&h.runner).await;
    let started = Instant::now();
    hurried(async {
        tokio::join!(h.execute(&h.runner, job, &h.vm), async {
            while h.apps.machines.now() == 0 {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            h.switch(false).await.unwrap();
        });
    })
    .await;
    assert!(started.elapsed() < Duration::from_secs(60));
    assert_eq!(h.apps.machines.now(), 0);
    assert_eq!(h.statuses().await, ["passed"]);
    assert_eq!(h.count("site_deployments").await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn people_with_a_role_read_the_log_and_maintainers_restart() {
    let h = Hosted::runs_apps("alice/log", apps()).await;
    let f = &h.r.f;
    f.collaborate(&f.carol.user, ProjectRole::Contributor, false)
        .await;
    let first = h.configure(1, "a1", APP, None).await;
    h.run().await;
    let app = async |user| h.r.f.get(user, "sites").await.1["production"]["app"].clone();
    let log = async |user, query: &[(&str, &str)]| {
        let reply = f.rest_reply(user, "GET", "sites/log", query, None).await;
        let kind = reply.headers[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .to_owned();
        let text = String::from_utf8(reply.body.to_vec()).unwrap();
        (reply.status, kind, text)
    };
    // alice owns the project, carol is a collaborator, and bob reads it as everyone does.
    let asleep = json!({ "state": "asleep", "reason": null, "since": null, "doing": null, "storesSince": null, "data": null, "log": true });
    assert_eq!(app(&f.carol).await, asleep);
    assert_eq!(log(&f.carol, &[]).await.2, "");
    h.visit().await;
    h.apps.last().print("a visitor: \u{1b}[31mred <b>\n");
    h.apps.last().end(AppEnd::Exited(3));
    while app(&f.alice).await["state"] == "running" {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    for user in [&f.alice, &f.carol] {
        let failed = app(user).await;
        assert_eq!(failed["state"], "failed");
        assert_eq!(failed["reason"], "The program ended with code 3.");
        assert!(failed["since"].is_string());
        let (status, kind, text) = log(user, &[]).await;
        assert_eq!(
            (status, &*kind),
            (StatusCode::OK, "text/plain; charset=utf-8")
        );
        assert!(text.contains("\na visitor: \u{1b}[31mred <b>\n["), "{text}");
    }
    let seen = app(&f.bob).await;
    assert_eq!(
        (&seen["state"], &seen["log"]),
        (&json!("failed"), &json!(false))
    );
    assert_eq!(seen["reason"], Value::Null);
    let deployment = h.production().await["deployments"][0]["id"].to_string();
    for query in [
        &[][..],
        &[("deployment", &*deployment)],
        &[("deployment", "999")],
    ] {
        let (status, _, text) = log(&f.bob, query).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(
            text.contains("Only people with a role in the project"),
            "{text}"
        );
    }

    // An older deployment keeps its log, and one of another project has none here.
    h.configure(2, "a2", APP, Some(&first)).await;
    h.run().await;
    assert_eq!(log(&f.carol, &[]).await.2, "");
    let old = log(&f.carol, &[("deployment", &deployment)]).await;
    assert!(old.2.contains("a visitor"));
    super::create_project(&f.app, "alice/other").await;
    let other = format!("/api/v1/projects/alice/other/sites/log?deployment={deployment}");
    let foreign = send_as(&f.app, "GET", &other, Some(&f.dave.bearer()), Body::empty()).await;
    assert_eq!(foreign.status, StatusCode::NOT_FOUND);
    for query in [&[("proposal", "1")][..], &[("deployment", "999")]] {
        assert_eq!(log(&f.carol, query).await.0, StatusCode::NOT_FOUND);
    }
    let both = [("proposal", "1"), ("deployment", "1")];
    assert_eq!(log(&f.carol, &both).await.0, StatusCode::BAD_REQUEST);

    // Who can't read an input of the commit can't see the output of its checks, nor this one.
    super::create_project(&f.app, "alice/secret").await;
    set_visibility(&f.state, "alice/secret", Private).await;
    let restrict = "INSERT INTO ci_restricted_inputs (project_id, commit_id, input)
                    SELECT e.project_id, d.commit_id, (SELECT id FROM projects WHERE path = 'alice/secret')
                    FROM site_deployments d JOIN site_environments e ON e.active_id = d.id";
    h.sql(restrict).await;
    let (status, _, text) = log(&f.carol, &[]).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(text.contains("This output is hidden"), "{text}");
    assert_eq!(app(&f.carol).await["log"], false);
    assert_eq!(log(&f.dave, &[]).await.0, StatusCode::OK);

    // A restart ends the pause.
    h.apps.behave(Behaviour {
        broken: true,
        ..Behaviour::default()
    });
    let state = &f.state;
    let online = online(state, PRODUCTION).await.unwrap();
    let apps = state.apps.as_ref().unwrap();
    let open = async || {
        apps.open(&online, Instant::now() + Duration::from_secs(60))
            .await
    };
    assert!(matches!(
        open().await.err(),
        Some(Unavailable::Failed { .. })
    ));
    h.apps.behave(Behaviour::default());
    assert!(matches!(
        open().await.err(),
        Some(Unavailable::Failed { .. })
    ));
    for (user, expected) in [
        (&f.bob, StatusCode::FORBIDDEN),
        (&f.carol, StatusCode::FORBIDDEN),
        (&f.alice, StatusCode::OK),
    ] {
        let (status, sites) = f.post(user, "sites/restart", json!({})).await;
        assert_eq!(status, expected, "{sites}");
    }
    assert!(open().await.is_ok());
    let missing = f
        .post(&f.alice, "sites/restart", json!({ "proposal": 7 }))
        .await;
    assert_eq!(missing.0, StatusCode::NOT_FOUND);
}

/// Without the option, what was deployed with it stays.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_lost_the_option_says_so_at_the_address() {
    let mut h = Hosted::runs_apps("alice/first", apps()).await;
    let first = h.configure(1, "a1", APP, None).await;
    h.run().await;
    let second = h.push(2, "v2", Some(&first)).await;
    h.run().await;
    h.r.f.state.apps = None;
    let (state, path) = (h.r.f.state.clone(), h.r.f.path);
    let alice = &h.r.f.alice.user;
    let app: i64 = scalar(&state.db, "SELECT min(id) FROM site_deployments", [])
        .await
        .unwrap()
        .unwrap();
    let refused = sites::roll_back(&state, alice, path, app).await;
    assert_eq!(refused.err().unwrap().code, "no_apps");
    h.shows("site-2").await;
    h.sql(&format!("UPDATE site_environments SET active_id = {app}"))
        .await;
    h.listener = site_listener::router(state.clone(), domains(), TrustedProxies::default());
    assert_eq!(h.page().await, (404, REFUSAL.to_owned()));
    // Who may not open it learns nothing.
    set_visibility(&state, path, Members).await;
    assert_eq!(h.page().await, (401, "Unauthorized".to_owned()));
    assert_ne!(second, first);
}

#[tokio::test]
async fn an_app_stops_with_whatever_takes_it_offline() {
    let h = Hosted::runs_apps("alice/off", apps()).await;
    let f = &h.r.f;
    let apps = f.state.apps.clone().unwrap();
    apps.spawn_checks();
    let first = h.configure(1, "a1", APP, None).await;
    h.run().await;
    h.visit().await;
    h.configure(2, "a2", APP, Some(&first)).await;
    h.run().await;
    h.all_stop().await;
    h.visit().await;
    h.switch(false).await.unwrap();
    h.all_stop().await;

    // The preview of a proposal: a push, the switch, a closed proposal, and the end of the project.
    execute(&f.state.db, "UPDATE projects SET site_previews = 1", []).await;
    let trunk = bytes::Bytes::from(hex::decode(&first).unwrap());
    let mut objects = Objects::new();
    let files = [("flake.nix", "a3"), ("shelter.toml", APP)];
    let commit = objects.commit_files(3, &[&trunk], "a3", &files);
    let request = push_request(objects.finish(), vec![update("x", None, Some(&commit))]);
    assert!(f.push_as(&f.alice, request).await.accepted);
    let proposal = json!({ "title": "x", "source": { "bookmark": "x" } });
    f.propose(&f.alice, proposal).await;
    h.run().await;
    let tried = h.tried();
    let start = async || {
        let app = online(&f.state, PREVIEW).await.expect("no preview");
        let deadline = Instant::now() + Duration::from_secs(60);
        assert!(app.preview && apps.open(&app, deadline).await.is_ok());
        assert_eq!(h.apps.machines.now(), 1);
        app
    };
    // Nobody may have approved it, so it is not tried.
    assert_eq!(tried, 2);
    for (off, on) in [
        (
            "UPDATE proposals SET state = 'closed'",
            "UPDATE proposals SET state = 'open'",
        ),
        (
            "UPDATE projects SET site_previews = 0",
            "UPDATE projects SET site_previews = 1",
        ),
    ] {
        start().await;
        h.sql(off).await;
        h.all_stop().await;
        h.sql(on).await;
    }
    let app = start().await;
    h.sql("DELETE FROM site_environments").await;
    h.all_stop().await;
    let starts = h.apps.starts();
    let late = apps.open(&app, Instant::now() + Duration::from_secs(60));
    assert_eq!(late.await.err(), Some(Unavailable::Starting));
    assert_eq!(h.apps.starts(), starts);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_no_app_leaves_the_old_deployment() {
    let path = |n: u8| output_of(&drv(&format!("app-{n}")));
    let one = |n: u8, node: Vec<u8>| export_of(&[(path(n), Vec::new(), None, nar(node))]);
    let bin = |name: &str, node: Vec<u8>| directory(&[("bin", directory(&[(name, node)]))]);
    let library = output_of(&drv("library"));
    let lacks_library = vec![library.clone()];
    let mut forged = app_closure("app-9");
    let body = forged
        .windows(5)
        .rposition(|bytes| bytes == b"app-9")
        .unwrap();
    forged[body] = b'b';
    // Its store paths share one NAR of 128 KiB, and all together have 512 MiB. The last one has a little more.
    let shared = nar(bin("app", program(&vec![b'x'; (128 << 10) - 512])));
    let full = |n: u8, extra: usize| {
        let size = 128 << 10;
        let padded = |extra| {
            let rest = size + extra - shared.len();
            nar(bin("app", program(&vec![b'x'; (128 << 10) - 512 + rest])))
        };
        let same = padded(0);
        assert_eq!(same.len(), size);
        let hashed = |index: usize| format!("/nix/store/{index:032}-x");
        let mut paths: Vec<_> = (1..4096)
            .map(|index| (hashed(index), Vec::new(), None, same.clone()))
            .collect();
        paths.push((path(n), Vec::new(), None, padded(extra)));
        export_of(&paths)
    };
    let no_program = "The package `app` has no `bin/app`.";
    // Each flake `a<n>` with its closure, and why it is none.
    let cases: Vec<(u8, Vec<u8>, String)> = vec![
        (2, one(2, bin("other", program(b"x"))), no_program.into()),
        (
            3,
            one(3, bin("app", directory::<&str>(&[]))),
            no_program.into(),
        ),
        (4, one(4, program(b"x")), no_program.into()),
        (
            5,
            one(5, directory(&[("app", program(b"x"))])),
            no_program.into(),
        ),
        (
            6,
            one(6, bin("app", file(b"x"))),
            "`bin/app` of the package `app` is not executable.".into(),
        ),
        (
            7,
            export_of(&[(path(7), lacks_library, None, nar(bin("app", program(b"x"))))]),
            format!("The app can't be read: the bundle lacks {library}"),
        ),
        (
            8,
            export_of(&[(
                library.clone(),
                Vec::new(),
                None,
                nar(bin("app", program(b"x"))),
            )]),
            format!("The runner sent no `{}`.", path(8)),
        ),
        (
            9,
            forged,
            format!(
                "The app can't be read: the NAR of {} does not hash to ",
                path(9)
            ),
        ),
        (10, b"no tar".to_vec(), "The app can't be read: ".into()),
        (
            11,
            full(11, 8),
            "The app and what it needs have 513 MiB. The limit is 512 MiB.".into(),
        ),
        (12, full(12, 0), String::new()),
        // A link counts as the program, wherever it leads to.
        (
            13,
            one(13, bin("app", link(b"/nix/store/x"))),
            String::new(),
        ),
        (
            14,
            one(14, directory(&[("bin", link(b"other"))])),
            String::new(),
        ),
        (15, one(15, link(b"/nix/store/x")), String::new()),
    ];
    let mut script = apps();
    script.sites = cases
        .iter()
        .map(|(n, closure, _)| (drv(&format!("app-{n}")), closure.clone()))
        .collect();
    script.broken = vec![drv("app-16")];
    let h = Hosted::runs_apps("alice/none", script).await;
    let mut last = h.push(1, "v1", None).await;
    h.run().await;
    let mut good = 0;
    let stored = |count: usize| ready(count + 1);
    let refused = async |count: usize, reason: &str, n: u8| {
        assert_eq!(h.statuses().await.last().unwrap(), "passed", "a{n}");
        let mut deployments = h.deployments().await;
        let (state, why) = deployments.remove(0);
        assert_eq!(state, "failed", "a{n}");
        assert!(why.starts_with(reason), "a{n}: {why}");
        assert_eq!(deployments, stored(count), "a{n}");
        match count {
            0 => h.shows("site-1").await,
            // The one that was good last.
            _ => assert_eq!(h.visit().await.0, (11 + count).to_string()),
        }
    };
    for (n, _, reason) in &cases {
        last = h.configure(*n, &format!("a{n}"), APP, Some(&last)).await;
        h.run().await;
        if reason.is_empty() {
            good += 1;
            assert_eq!(h.deployments().await, stored(good), "a{n}");
        } else {
            refused(good, reason, *n).await;
        }
    }
    let both = "`shelter.toml`: use `site` or `app`, not both.";
    let docs = "[app]\npackage = 'docs'\n";
    for (n, config, reason) in [
        (16, APP, "it is broken"),
        (17, "[app]\n[site]\n", both),
        (18, docs, "Trunk has no package `docs`."),
    ] {
        last = h.configure(n, &format!("a{n}"), config, Some(&last)).await;
        h.run().await;
        refused(good, reason, n).await;
    }

    // What the runner says.
    h.configure(19, "a19", APP, Some(&last)).await;
    let job = h.r.start(&h.runner).await;
    let client = h.r.client(&h.runner);
    let evaluated = apps().manifests["a19"].clone();
    let planned = client.plan(&job, &evaluated.to_string()).await.unwrap();
    assert_eq!(
        planned.site,
        Some(SiteBuild {
            derivation: drv("app-19"),
            output: "out".into(),
            closure: true,
        })
    );
    let mut result = passed(&evaluated);
    let bytes = (734 << 20) - 1;
    result.site = Some(SiteExport::TooLarge { bytes });
    client.complete(&job, &result).await.unwrap();
    let reason = "The app and what it needs have 734 MiB. The limit is 512 MiB.";
    refused(good, reason, 19).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_app_for_another_system_fails() {
    let h = Hosted::with_apps("alice/system", apps(), Some("x86_64-linux"), false).await;
    h.switch(true).await.unwrap();
    let first = h.push(1, "v1", None).await;
    h.run().await;
    h.configure(2, "a1", APP, Some(&first)).await;
    assert_eq!(h.run().await, ["check app-1"]);
    assert_eq!(h.statuses().await, ["passed", "passed"]);
    let reason = "This server runs apps for `x86_64-linux`, not for `aarch64-linux`.";
    let failed = ("failed".to_owned(), reason.to_owned());
    assert_eq!(h.deployments().await, [vec![failed], ready(1)].concat());
    h.shows("site-1").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_without_the_option_has_no_apps() {
    let h = Hosted::with("alice/without", apps()).await;
    h.switch(true).await.unwrap();
    let first = h.push(1, "v1", None).await;
    h.run().await;
    let second = h.configure(2, "a1", APP, Some(&first)).await;
    // The job builds none, and passes.
    assert_eq!(h.run().await, ["check app-1"]);
    assert_eq!(h.statuses().await, ["passed", "passed"]);
    let failed = ("failed".to_owned(), REFUSAL.to_owned());
    assert_eq!(h.deployments().await, [vec![failed], ready(1)].concat());
    h.shows("site-1").await;
    let site = "[site]\nspa = true\n";
    h.configure(3, "v2", site, Some(&second)).await;
    assert_eq!(h.run().await, ["check site-2", "site site-2"]);
    h.shows("site-2").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_trusted_runners_send_an_app_for_trunk() {
    let h = Hosted::with_apps("alice/trust", apps(), APPS, false).await;
    let other = h.r.enroll(false).await;
    // It got the job before production went on.
    let first = h.configure(1, "a1", APP, None).await;
    let job = h.r.start(&other).await;
    h.switch(true).await.unwrap();
    let dir = shelter_testing::temp_dir();
    let forged = dir.path().join("closure");
    std::fs::write(&forged, app_closure("app-1")).unwrap();
    let client = h.r.client(&other);
    let upload = async |job: &ClaimedJob| {
        let sent = client.upload_file(job, RunnerFileKind::Site, SITE_FILE, &forged);
        sent.await.map_err(|error| refused_status(&error).unwrap())
    };
    let evaluated = apps().manifests["a1"].clone();
    let sent = SiteExport::Sent {
        store_path: output_of(&drv("app-1")),
    };
    assert_eq!(upload(&job).await, Err(StatusCode::CONFLICT));
    let mut result = passed(&evaluated);
    result.site = Some(sent);
    // The server answered before it had the whole upload, so it closes the connection. A request that still
    // takes that one gets no answer, and a runner sends it again.
    while let Err(error) = client.complete(&job, &result).await {
        assert!(refused_status(&error).is_none(), "{error:#}");
    }
    assert_eq!(h.statuses().await, ["queued"]);
    assert_eq!(h.count("site_deployments").await, 0);
    assert!(h.r.claim(&other).await.is_none());
    h.run().await;
    assert_eq!(h.deployments().await, ready(1));

    // For trunk of a project without production, it may never send one.
    h.switch(false).await.unwrap();
    h.configure(2, "a2", APP, Some(&first)).await;
    let job = h.r.start(&other).await;
    assert_eq!(upload(&job).await, Err(StatusCode::FORBIDDEN));
}

/// Checking one takes much memory.
#[tokio::test(flavor = "multi_thread")]
async fn closures_wait_while_two_bundles_are_checked() {
    let h = Hosted::runs_apps("alice/turns", apps()).await;
    let first = h.configure(1, "a1", APP, None).await;
    h.run().await;
    // This job has nothing for the binary cache, whose bundles wait, too.
    let port = "[app]\nport = 9000\n";
    h.configure(2, "a1", port, Some(&first)).await;
    let job = h.r.start(&h.runner).await;
    let uploads = &h.r.f.state.runner_hub.uploads;
    let others = (uploads.check_bundle().await, uploads.check_bundle().await);
    tokio::join!(h.execute(&h.runner, job, &h.vm), async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(h.count("site_deployments").await, 1);
        assert_eq!(h.statuses().await, ["passed", "running"]);
        drop(others);
    });
    assert_eq!(h.statuses().await, ["passed", "passed"]);
    let stored = "site_deployments WHERE state = 'ready' AND app IS NOT NULL";
    assert_eq!(h.count(stored).await, 2);
}

/// The status and the page of the preview of the only proposal.
async fn preview(h: &Hosted) -> (u16, String) {
    let label = "SELECT label FROM site_environments WHERE proposal_id IS NOT NULL";
    let label: Option<String> = scalar(&h.r.f.state.db, label, []).await.unwrap();
    let host = format!("{}.previews.test", label.unwrap());
    let reply = send(&h.listener, "GET", "/", &[("host", &host)], Body::empty()).await;
    let text = String::from_utf8(reply.body.to_vec()).unwrap();
    (reply.status.as_u16(), text)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_proposal_gets_a_preview_of_its_app() {
    let h = Hosted::with_apps("alice/preview", apps(), APPS, false).await;
    let f = &h.r.f;
    let trunk = h.configure(1, "a1", APP, None).await;
    h.run().await;
    execute(&f.state.db, "UPDATE projects SET site_previews = 1", []).await;
    let trunk = bytes::Bytes::from(hex::decode(trunk).unwrap());
    let mut last = None;
    let mut push = async |seed: u8, flake: &str, config: &str| {
        let files = [("flake.nix", flake), ("shelter.toml", config)];
        let mut objects = Objects::new();
        let commit = objects.commit_files(seed, &[&trunk], flake, &files);
        let moved = update("x", last.as_ref(), Some(&commit));
        let request = push_request(objects.finish(), vec![moved]);
        assert!(f.push_as(&f.bob, request).await.accepted);
        last = Some(commit.clone());
        hex::encode(commit)
    };
    push(2, "a1", "[app]\npackage = 'app'\n").await;
    let proposal = json!({ "title": "x", "source": { "bookmark": "x" } });
    let detail = f.propose(&f.bob, proposal).await;
    let number = i32::try_from(detail["proposal"]["number"].as_i64().unwrap()).unwrap();
    // It is the app of trunk.
    assert_eq!(h.run().await, ["check limited "]);
    assert_eq!(h.count("site_environments").await, 0);

    // A runner that nobody trusts may send another one. bob is an outsider.
    let approve = async |commit: &str| {
        site_previews::approve(&f.state, &f.alice.user, f.path, number, commit).await
    };
    let other = h.r.enroll(false).await;
    let site = push(3, "v2", "").await;
    let job = h.r.start(&other).await;
    h.execute(&other, job, &h.vm).await;
    approve(&site).await.unwrap();
    assert_eq!(preview(&h).await, (200, "site-2".to_owned()));
    let app = push(4, "a1", "[app]\nport = 9000\n").await;
    let job = h.r.start(&other).await;
    h.execute(&other, job, &h.vm).await;
    let waiting =
        "site_deployments WHERE state = 'waiting' AND app IS NOT NULL AND nar_id IS NOT NULL";
    assert_eq!(h.count(waiting).await, 1);
    assert_eq!(preview(&h).await, (200, "site-2".to_owned()));
    // It takes the place of the site once it is approved, and only its visitors start it.
    approve(&app).await.unwrap();
    assert_eq!(h.count("site_deployments").await, 1);
    let shown = online(&f.state, PREVIEW).await.unwrap();
    assert_eq!((shown.preview, shown.app.port), (true, 9000));
    assert_eq!(h.apps.starts(), h.tried());
    let (_, detail) = f.get(&f.bob, &format!("proposals/{number}")).await;
    assert_eq!(detail["site_preview"]["online"]["commit_id"], app);
    assert_eq!(detail["site_preview"]["next"], Value::Null);
    // Its log is for people with a role.
    assert_eq!(detail["site_preview"]["online"]["app"]["log"], false);
    let query = [("proposal", &*number.to_string())];
    for (user, status) in [(&f.bob, StatusCode::FORBIDDEN), (&f.alice, StatusCode::OK)] {
        let reply = f.rest_reply(user, "GET", "sites/log", &query, None).await;
        assert_eq!(reply.status, status);
    }
    let restarted = f
        .post(&f.alice, "sites/restart", json!({ "proposal": number }))
        .await;
    assert_eq!(restarted.0, StatusCode::OK);
}

/// Pushes a flake with an app to `f`, and checks what is stored once `run` has run the jobs.
async fn a_real_app(f: &ProjectFixture, run: impl AsyncFn()) {
    let sql = "INSERT INTO site_environments (project_id, label, system, created_at)
               SELECT id, 'real', 'x86_64-linux', 0 FROM projects WHERE path = ?";
    execute(&f.state.db, sql, [f.path.into()]).await;
    let flake = r#"{ outputs = { self }: { packages.x86_64-linux.web = derivation {
        name = "web"; system = "x86_64-linux"; builder = "/bin/sh";
        args = [ "-c" "p=${self}/mkdir; $p $out; $p $out/bin; $p $p $out/bin/web" ];
    }; }; }"#;
    let mut objects = Objects::new();
    let files: [(&str, &str, &[u8]); 3] = [
        ("100644", "flake.nix", flake.as_bytes()),
        ("100755", "mkdir", MKDIR),
        ("100644", "shelter.toml", b"[app]\npackage = \"web\"\n"),
    ];
    let files = files.map(|(mode, name, body)| (mode, name, objects.raw(ObjectKind::File, body)));
    let entries = files
        .each_ref()
        .map(|(mode, name, id)| (*mode, *name, &id[..]));
    let tree = objects.tree_entries(&entries);
    let commit = objects.commit(1, &[], &tree, "app");
    f.push_new(objects, &[("main", &commit)]).await;
    run().await;
    let log = "SELECT coalesce(max(reason), '') || max(j.log) FROM sandbox_jobs j
               LEFT JOIN site_deployments d ON d.job_id = j.id";
    let log: Option<String> = scalar(&f.state.db, log, []).await.unwrap();
    assert!(online(&f.state, PRODUCTION).await.is_some(), "{log:?}");
    let project = f.project().await;
    let (closure, app) = stored(&project.storage, project.id).await;
    assert_eq!(app["command"], json!(["bin/web"]));
    let mut tar = tempfile::tempfile().unwrap();
    tar.write_all(&closure).unwrap();
    let bundle = Bundle::open(tar).unwrap();
    let paths: Vec<String> = (0..bundle.count())
        .map(|index| bundle.entry(index).unwrap().export().store_path.clone())
        .collect();
    // The program is a link to the source.
    let names: HashMap<&str, usize> = ["-source", "-web"]
        .map(|name| {
            (
                name,
                paths.iter().filter(|path| path.ends_with(name)).count(),
            )
        })
        .into();
    assert_eq!(
        names,
        HashMap::from([("-source", 1), ("-web", 1)]),
        "{paths:?}"
    );
    assert_eq!(paths.len(), 2);
}

/// Needs what the tests of playpen-nix need, and skips itself without it.
#[tokio::test(flavor = "multi_thread")]
async fn an_app_comes_out_of_a_real_vm() {
    let Some((mut local, runner)) = vm::local("alice/here", vm::runner).await else {
        return;
    };
    let mut remote = ProjectFixture::new("alice/there").await;
    for state in [&mut local.state, &mut remote.state] {
        let (vms, background) = (FakeApps::of(state), state.background.clone());
        state.apps = Some(Apps::new("x86_64-linux", 1, vms, background));
    }
    let _ = hosting(&mut local).await;
    let _ = hosting(&mut remote).await;
    let r = Runners::of(remote).await;
    let vms = RemoteVms::new(&r).await;
    // It serves all projects, so it needs an admin's word.
    r.f.state
        .db
        .execute_unprepared("UPDATE ci_runners SET trusted_for_effects = 1")
        .await
        .unwrap();
    tokio::join!(
        a_real_app(&local, async || vm::run_jobs(&local.state, &runner).await),
        a_real_app(&r.f, async || vms.run_jobs(&r).await),
    );
}

/// One real push of an app that goes online, and one of an app that doesn't start. Needs `SHELTER_TEST_APP`,
/// too.
#[test]
fn a_real_app_answers_and_a_broken_one_never_goes_online() {
    // Without optimizations, the test takes more than the usual 2 MiB.
    let thread = std::thread::Builder::new().stack_size(8 << 20);
    let test = || {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(real_apps());
    };
    if let Err(panic) = thread.spawn(test).unwrap().join() {
        std::panic::resume_unwind(panic);
    }
}

async fn real_apps() {
    let Some(program) = std::env::var_os("SHELTER_TEST_APP") else {
        eprintln!("skipped: SHELTER_TEST_APP not set");
        return;
    };
    let Some((mut f, runner)) = vm::local("alice/real", vm::runner).await else {
        return;
    };
    let (vmm, image) = vm::guest_image().unwrap();
    let state_dir = f.state.data_dir.join("playpen");
    let (storage, db) = (f.store.storage.clone(), f.state.db.clone());
    let (cgroups, vault) = (Cgroups::Off, f.state.secrets.clone());
    let vms = MicroVms::open(&vmm, &image, &state_dir, cgroups, storage, db, vault).unwrap();
    let vms = vms.with_network(true);
    let background = f.state.background.clone();
    let apps = Apps::new("x86_64-linux", 1, std::sync::Arc::new(vms), background);
    let disks = Disks::new(
        f.state.db.clone(),
        f.state.data_dir.clone(),
        f.store.storage.clone(),
        f.state.secrets.clone(),
        2048,
    );
    let apps = apps.with_network(true).with_data(disks);
    f.state.apps = Some(apps.clone());
    let _ = hosting(&mut f).await;
    let environment = "INSERT INTO site_environments (project_id, label, system, created_at)
                       SELECT id, 'real', 'x86_64-linux', 0 FROM projects";
    execute(&f.state.db, environment, []).await;

    // The sandbox of the build is offline, so the program comes with its libraries.
    let program = std::path::PathBuf::from(program);
    let closure = std::process::Command::new("nix-store")
        .arg("-qR")
        .arg(&program)
        .output()
        .unwrap();
    let closure = String::from_utf8(closure.stdout).unwrap();
    let library = |name: &str| {
        let mut paths = closure.lines().map(|path| format!("{path}/lib/{name}"));
        let path = paths.find(|path| std::path::Path::new(path).exists());
        std::fs::read(path.expect(name)).unwrap()
    };
    let libraries = ["ld-linux-x86-64.so.2", "libc.so.6", "libgcc_s.so.1"];
    let libraries = libraries.map(|name| (name, library(name)));
    let program = std::fs::read(program.join("bin/test-app")).unwrap();
    let flake = r#"{ outputs = { self }: { packages.x86_64-linux.web = derivation {
        name = "web"; system = "x86_64-linux"; builder = "/bin/sh";
        args = [ "-c" "p=${self}/mkdir; $p $out; $p $out/bin; $p ${self}/web $out/bin/web" ];
    }; }; }"#;
    let web = "#!/bin/sh\nd=$(/bin/readlink -f \"$0\"); d=${d%/*}\n\
               exec \"$d/ld-linux-x86-64.so.2\" --library-path \"$d\" \"$d/test-app\" \"$@\"\n";
    let mut parent: Option<bytes::Bytes> = None;
    let mut push = async |bookmark: &str, seed: u8, config: &str| {
        let mut objects = Objects::new();
        let mut files: Vec<(&str, &str, &[u8])> = vec![
            ("100644", "flake.nix", flake.as_bytes()),
            ("100755", "mkdir", MKDIR),
            ("100644", "shelter.toml", config.as_bytes()),
            ("100755", "test-app", &program),
            ("100755", "web", web.as_bytes()),
        ];
        files.extend(
            libraries
                .iter()
                .map(|(name, body)| ("100755", *name, &body[..])),
        );
        files.sort_by_key(|(_, name, _)| *name);
        let files: Vec<_> = files
            .into_iter()
            .map(|(mode, name, body)| (mode, name, objects.raw(ObjectKind::File, body)))
            .collect();
        let entries: Vec<_> = (files.iter())
            .map(|(mode, name, id)| (*mode, *name, &id[..]))
            .collect();
        let tree = objects.tree_entries(&entries);
        let parents: Vec<&bytes::Bytes> = parent.iter().collect();
        let commit = objects.commit(seed, &parents, &tree, "app");
        let is_main = bookmark == "main";
        let old = parent.as_ref().filter(|_| is_main);
        f.push(objects, vec![update(bookmark, old, Some(&commit))])
            .await;
        if is_main {
            parent = Some(commit);
        } else {
            let source = json!({ "title": bookmark, "source": { "bookmark": bookmark } });
            f.propose(&f.alice, source).await;
        }
        vm::run_jobs(&f.state, &runner).await;
    };
    let left = || {
        ["files", "sandboxes"].map(|name| {
            let dir = state_dir.join("apps").join(name);
            std::fs::read_dir(dir).unwrap().count()
        })
    };
    let secret = UpsertAppSecret {
        name: "SESSION_KEY".into(),
        environment: AppEnvironment::Production,
        kind: ProjectSecretKind::File,
        header_name: None,
        allowed_hosts: Vec::new(),
        value: "hunter2-hunter2".into(),
    };
    let saved = app_access::upsert(&f.state, &f.alice.user, f.path, secret).await;
    saved.unwrap();
    push(
        "main",
        1,
        "[app]\npackage = 'web'\nhealth = '/'\nsecrets = ['SESSION_KEY']\n",
    )
    .await;
    let log = "SELECT coalesce(max(reason), '') || max(j.log) FROM sandbox_jobs j
               LEFT JOIN site_deployments d ON d.job_id = j.id";
    let log: Option<String> = scalar(&f.state.db, log, []).await.unwrap();
    let app = online(&f.state, PRODUCTION).await;
    let app = app.unwrap_or_else(|| panic!("{log:?}"));
    // The try left nothing.
    assert_eq!(left(), [0, 0]);
    let ask = async |app: &Deployed, target: &str| {
        let opened = apps.open(app, Instant::now() + Duration::from_secs(90));
        let mut connection = opened.await.unwrap();
        let request = format!("GET {target} HTTP/1.1\r\nHost: x\r\n\r\n");
        connection.write_all(request.as_bytes()).await.unwrap();
        let mut answer = String::new();
        connection.read_to_string(&mut answer).await.unwrap();
        answer.split_once("\r\n\r\n").unwrap().1.to_owned()
    };
    let get = async |target: &str| ask(&app, target).await;
    let hello = async || assert_eq!(get("/").await, "Hello from a microVM.\n");
    hello().await;
    assert_eq!(get("/secret?SESSION_KEY").await, "1000 400\n1000 500\n");

    push(
        "main",
        2,
        "[app]\npackage = 'web'\ncommand = ['bin/web', '--exit', '7']\n",
    )
    .await;
    let reason = "SELECT reason FROM site_deployments WHERE state = 'failed'";
    let reason: Option<String> = scalar(&f.state.db, reason, []).await.unwrap();
    let reason = reason.unwrap();
    let why = "The program ended with code 7 before it answered.\n";
    assert!(reason.starts_with(why), "{reason}");
    assert!(reason.ends_with("to standard error"), "{reason}");
    assert_eq!(online(&f.state, PRODUCTION).await.unwrap().id, app.id);
    // The try took the only place, so this starts the old one again.
    assert_eq!(left(), [0, 0]);
    hello().await;
    let log = apps.log(app.id).unwrap();
    assert_eq!(log.matches("The app runs.").count(), 2, "{log}");
    assert!(
        log.contains("secret: ***") && !log.contains("hunter2"),
        "{log}"
    );

    // Two versions with the same data, one after the other, on the only place.
    let with_data = "[app]\npackage = 'web'\nhealth = '/'\ndata = true\n";
    push("main", 3, with_data).await;
    let first = online(&f.state, PRODUCTION).await.unwrap();
    assert_eq!(ask(&first, "/data").await, "1000 700 []\n");
    assert_eq!(ask(&first, "/store?one").await, "");
    push("main", 4, &format!("{with_data}port = 9090\n")).await;
    let second = online(&f.state, PRODUCTION).await.unwrap();
    assert_ne!(second.id, first.id);
    assert_eq!(ask(&second, "/store?two").await, "one");
    apps.restart(second.id);
    assert_eq!(ask(&second, "/store?three").await, "two");

    // While it runs. The backup is of the data before this version.
    apps.back_up().await;
    let backups = "SELECT count(*) FROM project_app_backups WHERE verified_at IS NOT NULL";
    let backups: Option<i64> = scalar(&f.state.db, backups, []).await.unwrap();
    assert_eq!(backups, Some(1));
    execute(
        &f.state.db,
        "UPDATE project_app_backups SET created_at = '2026-01-01 00:00:00+00:00'",
        [],
    )
    .await;
    apps.back_up().await;
    assert_eq!(ask(&second, "/store?four").await, "three");
    apps.restart(second.id);
    let disk = "SELECT project_id || '/' || disk FROM project_app_data";
    let disk: Option<String> = scalar(&f.state.db, disk, []).await.unwrap();
    let disk = f.state.data_dir.join("app-data").join(disk.unwrap());
    while left() != [0, 0] {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    std::fs::File::options()
        .write(true)
        .open(&disk)
        .unwrap()
        .write_all(&[0; 64 << 10])
        .unwrap();
    let opened = apps.open(&second, Instant::now() + Duration::from_secs(90));
    assert!(matches!(
        opened.await.err(),
        Some(Unavailable::Failed { .. })
    ));
    assert_eq!(
        apps.status(second.id).reason.as_deref(),
        Some("The data of the app is damaged. Restore a backup.")
    );
    std::fs::remove_file(&disk).unwrap();
    let keeper = Backups::new(
        f.state.db.clone(),
        f.state.data_dir.clone(),
        f.store.storage.clone(),
        f.state.secrets.clone(),
    );
    let restored = keeper.restore_missing().await.unwrap();
    assert!(restored[0].from.is_some());
    apps.restart(second.id);
    assert_eq!(ask(&second, "/store?five").await, "three");

    // A version whose change of the data fails changes nothing.
    apps.restart(second.id);
    while left() != [0, 0] {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let disk = async || {
        let disk = "SELECT project_id || '/' || disk FROM project_app_data";
        let disk: Option<String> = scalar(&f.state.db, disk, []).await.unwrap();
        let disk = f.state.data_dir.join("app-data").join(disk.unwrap());
        <sha2::Sha256 as sha2::Digest>::digest(std::fs::read(disk).unwrap())
    };
    let before = disk().await;
    let command = |command: &str| format!("{with_data}command = ['bin/web', {command}]\n");
    push("main", 5, &command("'--migrate', '-bad', '--exit', '7'")).await;
    assert_eq!(online(&f.state, PRODUCTION).await.unwrap().id, second.id);
    assert_eq!(disk().await, before);
    assert_eq!(left(), [0, 0]);

    // One that works has it, with what was stored since its try.
    assert_eq!(ask(&second, "/store?six").await, "five");
    push("main", 6, &command("'--migrate', '-new'")).await;
    let third = online(&f.state, PRODUCTION).await.unwrap();
    assert_ne!(third.id, second.id);
    assert_eq!(ask(&third, "/store?seven").await, "six-new");
    let back = async |to: &Deployed, data: RollBackData| {
        let to = RollBack {
            deployment: to.id,
            data,
            untried: false,
        };
        let back = sites::roll_back(&f.state, &f.alice.user, f.path, to).await;
        back.map(drop).unwrap();
    };
    back(&second, RollBackData::Before).await;
    assert_eq!(ask(&second, "/store?eight").await, "six");
    back(&third, RollBackData::Keep).await;
    assert_eq!(ask(&third, "/store?nine").await, "eight-new");

    // A restore gives the numbers of the moment of the backup.
    ask(&third, "/number").await;
    let number = async || -> u64 { ask(&third, "/numbered").await.parse().unwrap() };
    while number().await < 100 {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    apps.back_up().await;
    let old = "UPDATE project_app_backups SET created_at = '2026-01-01 00:00:00+00:00'";
    execute(&f.state.db, old, []).await;
    let first = number().await;
    apps.back_up().await;
    let last = number().await;
    let newest = "SELECT id FROM project_app_backups
                  WHERE verified_at IS NOT NULL AND kind = 'time' ORDER BY created_at DESC";
    let backup: Option<String> = scalar(&f.state.db, newest, []).await.unwrap();
    while number().await < last + 100 {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let what = Restore {
        backup: backup.unwrap(),
        untried: false,
    };
    let restored = app_change::restore(&f.state, &f.alice.user, f.path, &what).await;
    restored.map(drop).unwrap();
    let there: u64 = ask(&third, "/numbers").await.parse().unwrap();
    assert!((first..=last).contains(&there), "{first} {there} {last}");

    // A try has no network, unless the app says so: neither the proxy nor a tunnel.
    let calls = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
    let listen = async |name: &str| {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = format!("{name}.localhost:{}", listener.local_addr().unwrap().port());
        let (heard, name) = (calls.clone(), name.to_owned());
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut piece = [0; 1024];
                let read = stream.read(&mut piece).await.unwrap_or(0);
                let text = String::from_utf8_lossy(&piece[..read]).into_owned();
                let target = text.split(' ').nth(1).unwrap_or_default();
                heard.lock().push(format!("{name}{target}"));
                let answer =
                    b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nhello\n";
                let _ = stream.write_all(answer).await;
            }
        });
        host
    };
    let heard = || std::mem::take(&mut *calls.lock());
    let (host, test_host) = (listen("live").await, listen("test").await);
    let mut admin = f.alice.user.clone();
    admin.is_admin = true;
    for (host, environment) in [
        (&host, AppEnvironment::Production),
        (&test_host, AppEnvironment::Preview),
    ] {
        let allowed = AllowAppHost {
            host: host.clone(),
            environment,
            allow_private: true,
        };
        let allowed = app_hosts::allow(&f.state, &admin, f.path, allowed).await;
        allowed.map(drop).unwrap();
    }
    let calls_it = format!(
        "{}hosts = ['{host}']\n",
        command(&format!("'--call', '{host}'"))
    );
    push("main", 7, &calls_it).await;
    let quiet = online(&f.state, PRODUCTION).await.unwrap();
    assert_ne!(quiet.id, third.id);
    assert_eq!(heard(), Vec::<String>::new());
    assert_eq!(ask(&quiet, "/store?called").await, "nine-new");
    assert_eq!(heard(), ["live/proxy=", "live/tunnel="]);
    push("main", 8, &format!("{calls_it}try_network = true\n")).await;
    let loud = online(&f.state, PRODUCTION).await.unwrap();
    assert_ne!(loud.id, quiet.id);
    let tried = ["live/proxy=1", "live/tunnel=1"];
    assert_eq!(heard(), tried);
    assert_eq!(ask(&loud, "/store?live").await, "called");
    heard();

    // A preview has neither the data nor the host of production, and has its own.
    execute(&f.state.db, "UPDATE projects SET site_previews = 1", []).await;
    let both = format!("{with_data}hosts = ['{host}', '{test_host}']\n");
    push("feature", 9, &both).await;
    let preview = online(&f.state, PREVIEW).await.expect("no preview");
    // It gets no place of production's.
    let make_room = async || {
        apps.restart(loud.id);
        while left() != [0, 0] {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    make_room().await;
    assert_eq!(ask(&preview, "/data").await, "1000 700 []\n");
    assert_eq!(ask(&preview, "/store?of-the-preview").await, "");
    let client = async |app: &Deployed, host: &str| ask(app, &format!("/client?{host}")).await;
    let refused = client(&preview, &host).await;
    assert!(refused.starts_with("error: "), "{refused}");
    let refused = ask(&preview, &format!("/tunnel?{host}")).await;
    assert!(refused.contains("403 Forbidden"), "{refused}");
    assert_eq!(heard(), Vec::<String>::new());
    assert!(client(&preview, &test_host).await.ends_with("hello\n"));
    assert_eq!(heard(), ["test/"]);

    // Each version has its own hosts again after a rollback, with the data. So it has after a restore.
    assert_eq!(ask(&loud, "/store?kept").await, "live");
    back(&third, RollBackData::Keep).await;
    heard();
    let refused = client(&third, &host).await;
    assert!(refused.starts_with("error: "), "{refused}");
    assert_eq!(heard(), Vec::<String>::new());
    assert_eq!(ask(&third, "/store?by-the-third").await, "kept-new");
    back(&loud, RollBackData::Before).await;
    heard();
    assert_eq!(ask(&loud, "/store?changed").await, "kept");
    assert!(client(&loud, &host).await.ends_with("hello\n"));
    assert_eq!(heard(), ["live/proxy=", "live/tunnel=", "live/"]);
    // What the rollback replaced is stored after it.
    apps.back_up().await;
    let replaced = "SELECT id FROM project_app_backups
                    WHERE verified_at IS NOT NULL AND kind = 'replaced' ORDER BY created_at DESC";
    let backup: Option<String> = scalar(&f.state.db, replaced, []).await.unwrap();
    let what = Restore {
        backup: backup.unwrap(),
        untried: false,
    };
    let restored = app_change::restore(&f.state, &f.alice.user, f.path, &what).await;
    restored.map(drop).unwrap();
    assert_eq!(ask(&loud, "/store?restored").await, "by-the-third");
    heard();
    assert!(client(&loud, &host).await.ends_with("hello\n"));
    assert_eq!(heard(), ["live/"]);
    make_room().await;
    assert_eq!(ask(&preview, "/store?still").await, "of-the-preview");

    // The end of the server keeps what was written without a sync.
    assert_eq!(ask(&loud, "/write?last").await, "restored");
    let disk = "SELECT project_id || '/' || disk FROM project_app_data";
    let disk: Option<String> = scalar(&f.state.db, disk, []).await.unwrap();
    let disk = f.state.data_dir.join("app-data").join(disk.unwrap());
    let is_clean = || {
        use std::os::unix::fs::FileExt as _;

        let mut block = [0; 1024];
        let file = std::fs::File::open(&disk).unwrap();
        file.read_exact_at(&mut block, 1024).unwrap();
        // The state, and the feature that says that the journal has something.
        block[58] & 1 == 1 && block[96] & 4 == 0
    };
    assert!(!is_clean());
    let background = f.state.background.clone();
    let closed = background.closed();
    let server = async {
        closed.await;
        Ok::<_, std::convert::Infallible>(())
    };
    background.stop();
    let stopped = Instant::now();
    let limit = Duration::from_secs(30);
    let signals = crate::server::background::Signals::new().unwrap();
    background.serve(server, signals, limit).await.unwrap();
    assert!(stopped.elapsed() < Duration::from_secs(15));
    assert!(is_clean());
}
