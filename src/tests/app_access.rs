//! What apps get of their project's secrets ([`crate::server::app_access`]), from a push to the program, with
//! the real runner and a virtual machine that is none.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPathBuf;
use sea_orm::{EntityTrait as _, FromQueryResult as _, QueryOrder as _};
use serde_json::{Value, json};
use shelter_effects::app::{App, AppEnd};
use shelter_proto::pb::RefUpdate;
use shelter_proto::runner::{RunnerFileKind, SITE_FILE, SiteExport};
use tokio::time::Instant;
use treat::axum::http::StatusCode;

use super::fake_apps::{Behaviour, FakeVm};
use super::objects::Objects;
use super::runner::{app_closure, drv, output_of};
use super::site_apps::{APPS, PRODUCTION, apps, online};
use super::site_deployments::{Hosted, passed};
use super::visibility::set_visibility;
use super::{
    Answer as _, TestUser, accept, create_project, execute, hurried, push_request, refuse,
    set_owner, update,
};
use crate::server::accounts::{self, AccountChange};
use crate::server::app_access::{self, Version};
use crate::server::ci_runners;
use crate::server::entities::{project, project_app_secret, secret_audit_event};
use crate::server::enums::ProjectRole::{Contributor, Maintainer};
use crate::server::enums::ProjectVisibility::{Private, Public};
use crate::server::enums::{
    AppEnvironment, ProjectSecretKind, ProposalRevisionTrigger, SecretAvailability,
};
use crate::server::proposals::file_edit::{self, FileEdit, SaveTo};
use crate::server::proposals::indexer::{self, Actor};
use crate::server::query::{column, scalar, statement};
use crate::server::secrets::{self, SecretVault, UpsertProjectSecret};
use crate::server::site_apps::{AppPhase, Apps, Deployed, Unavailable};
use crate::server::site_previews;
use crate::server::sites::{self, Address, Content};

pub(super) const LIVE: &str = "production";
pub(super) const TEST: &str = "preview";

/// A `shelter.toml` whose app needs the secrets `names`.
fn needs(names: &[&str]) -> String {
    format!("[app]\nsecrets = {names:?}\n")
}

fn files(files: &[(&str, &str)]) -> BTreeMap<String, String> {
    let owned = files
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()));
    owned.collect()
}

/// The hosted project of alice with previews, on a server that runs apps. carol is a contributor and bob an
/// outsider.
pub(super) struct Project {
    pub(super) h: Hosted,
}

impl Project {
    pub(super) async fn new(path: &'static str) -> Self {
        Self::on(path, false).await
    }

    /// On a server whose apps have a network, or not.
    pub(super) async fn on(path: &'static str, network: bool) -> Self {
        Self::of(Hosted::with_apps(path, apps(), APPS, network).await).await
    }

    pub(super) async fn of(h: Hosted) -> Self {
        h.switch(true).await.unwrap();
        h.sql("UPDATE projects SET site_previews = 1").await;
        let f = &h.r.f;
        f.collaborate(&f.carol.user, Contributor, false).await;
        f.state.apps.as_ref().unwrap().spawn_checks();
        Self { h }
    }

    pub(super) fn apps(&self) -> &Apps {
        self.h.r.f.state.apps.as_ref().unwrap()
    }

    /// The answer to alice, who saves a secret.
    pub(super) async fn try_save(&self, secret: Value) -> (StatusCode, Value) {
        let f = &self.h.r.f;
        f.post(&f.alice, "app-secrets", secret).await
    }

    pub(super) async fn save(&self, environment: &str, name: &str, value: &str) {
        let secret = json!({
            "environment": environment,
            "name": name,
            "kind": "file",
            "headerName": null, "allowedHosts": [],
            "value": value,
        });
        let saved = self.try_save(secret).await.expect(StatusCode::CREATED);
        assert!(!saved.to_string().contains(value), "{saved}");
    }

    async fn delete(&self, environment: &str, name: &str) {
        let f = &self.h.r.f;
        let resource = format!("app-secrets/{environment}/{name}");
        let deleted = f.remove(&f.alice, &resource).await;
        deleted.expect(StatusCode::NO_CONTENT);
    }

    /// Pushes a commit of `user` with an app that needs `names`, and proposes it. Gives its number.
    async fn propose(
        &self,
        user: &TestUser,
        trunk: &str,
        (seed, flake): (u8, &str),
        names: &[&str],
    ) -> (i64, String) {
        self.propose_app(user, trunk, (seed, flake), &needs(names))
            .await
    }

    /// As [`Self::propose`], with this `shelter.toml`.
    pub(super) async fn propose_app(
        &self,
        user: &TestUser,
        trunk: &str,
        (seed, flake): (u8, &str),
        config: &str,
    ) -> (i64, String) {
        let f = &self.h.r.f;
        let trunk = Bytes::from(hex::decode(trunk).unwrap());
        let mut objects = Objects::new();
        let files = [("flake.nix", flake), ("shelter.toml", config)];
        let commit = objects.commit_files(seed, &[&trunk], flake, &files);
        let moved = update(flake, None, Some(&commit));
        let pushed = f
            .push_as(user, push_request(objects.finish(), vec![moved]))
            .await;
        assert!(pushed.accepted, "{pushed:?}");
        let proposal = json!({ "title": flake, "source": { "bookmark": flake } });
        let detail = f.propose(user, proposal).await;
        let number = detail["proposal"]["number"].as_i64().unwrap();
        (number, hex::encode(commit))
    }

    /// The app that production shows.
    pub(super) async fn production(&self) -> Deployed {
        let app = online(&self.h.r.f.state, PRODUCTION).await;
        app.expect("no app is online")
    }

    /// The app that the preview of proposal `#number` shows.
    pub(super) async fn preview(&self, number: i64) -> Deployed {
        let db = &self.h.r.f.state.db;
        let label =
            "SELECT e.label FROM site_environments e JOIN proposals q ON q.id = e.proposal_id
                         JOIN work_items w ON w.id = q.work_item_id WHERE w.scoped_id = ?";
        let label: Option<String> = scalar(db, label, [number.into()]).await.unwrap();
        let label = label.expect("it has no preview");
        let site = sites::find(db, Address::Preview(&label)).await.unwrap();
        match site.unwrap().content {
            Content::App(app) => app,
            other => panic!("{other:?}"),
        }
    }

    pub(super) async fn open(&self, app: &Deployed) -> Result<(), Unavailable> {
        let deadline = Instant::now() + Duration::from_secs(60);
        self.apps().open(app, deadline).await.map(drop)
    }

    /// Opens `app`, and gives its machine.
    pub(super) async fn visit(&self, app: &Deployed) -> Arc<FakeVm> {
        assert_eq!(self.open(app).await, Ok(()), "{:?}", self.log(app));
        let vms = self.h.apps.vms.lock();
        let is_its = |vm: &&Arc<FakeVm>| vm.is_there() && !vm.tried && vm.package == app.package;
        vms.iter().find(is_its).unwrap().clone()
    }

    pub(super) fn log(&self, app: &Deployed) -> String {
        self.apps().log(app.id).unwrap_or_default()
    }

    /// Waits until the program on `vm` is stopped.
    pub(super) async fn stops(&self, vm: &FakeVm) {
        let changed = Instant::now();
        hurried(async {
            while vm.is_there() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await;
        assert!(changed.elapsed() <= Duration::from_secs(20));
    }

    /// Lets the checks of the running apps see all that changed.
    pub(super) async fn wait(&self) {
        hurried(tokio::time::sleep(Duration::from_secs(12))).await;
    }

    pub(super) async fn audit(&self) -> Vec<secret_audit_event::Model> {
        let rows = secret_audit_event::Entity::find()
            .order_by_asc(secret_audit_event::Column::CreatedAt)
            .order_by_asc(secret_audit_event::Column::SecretName);
        rows.all(&self.h.r.f.state.db).await.unwrap()
    }
}

/// All that the machine got, as text.
fn all_of(vm: &FakeVm) -> String {
    format!("{:?} {:?} {:?}", vm.app, vm.provided, vm.provided.files)
}

#[tokio::test]
async fn each_environment_has_values_of_its_own() {
    let p = Project::new("alice/apart").await;
    let f = &p.h.r.f;
    p.save(LIVE, "BOTH", "live-both").await;
    p.save(TEST, "BOTH", "test-both").await;
    p.save(LIVE, "LIVE_ONLY", "live-only").await;
    p.save(TEST, "TEST_ONLY", "test-only").await;
    let effects = UpsertProjectSecret {
        name: "EFFECT".into(),
        kind: ProjectSecretKind::File,
        header_name: None,
        allowed_hosts: Vec::new(),
        availability: Some(SecretAvailability::TrunkAndScheduled),
        value: "effect-value".into(),
        dry_run_value: None,
    };
    let saved = secrets::upsert(&f.state, &f.alice.user, f.path, effects).await;
    saved.unwrap();

    // Production gets what it names, also when it is tried, and else it stays as it was.
    let config = needs(&["LIVE_ONLY", "BOTH"]);
    let first = p.h.configure(1, "a1", &config, None).await;
    p.h.run().await;
    let live = files(&[("BOTH", "live-both"), ("LIVE_ONLY", "live-only")]);
    let tried = p.h.apps.last();
    assert_eq!((tried.tried, &tried.provided.files), (true, &live));
    let app = p.production().await;
    let vm = p.visit(&app).await;
    assert_eq!((&vm.provided.files, vm.provided.preview), (&live, false));
    assert!(!all_of(&vm).contains("test-"), "{}", all_of(&vm));

    let every = ["EFFECT", "NOWHERE", "BOTH", "LIVE_ONLY", "TEST_ONLY"];
    let starts = p.h.apps.starts();
    let second = p.h.configure(2, "a2", &needs(&every), Some(&first)).await;
    // It isn't even built.
    assert_eq!(p.h.run().await, ["check app-2"]);
    let refusal = "Trunk asks for the secrets `EFFECT`, `NOWHERE` and `TEST_ONLY`, which this project doesn't \
                   allow its app. A maintainer can allow them in the settings and then deploy trunk.";
    let failed = ("failed".to_owned(), refusal.to_owned());
    assert_eq!(p.h.deployments().await[0], failed);
    assert_eq!(
        (p.production().await.id, p.h.apps.starts()),
        (app.id, starts)
    );
    p.h.configure(3, "a3", &needs(&["EFFECT"]), Some(&second))
        .await;
    p.h.run().await;
    let refusal = "Trunk asks for the secret `EFFECT`, which this project doesn't allow its app. A maintainer can \
                   allow it in the settings and then deploy trunk.";
    assert_eq!(p.h.deployments().await[0].1, refusal);

    // A preview starts without what it can't get, and says so.
    let (number, _) = p.propose(&f.carol, &first, (4, "a4"), &every).await;
    p.h.run().await;
    let preview = p.preview(number).await;
    let vm = p.visit(&preview).await;
    let test = files(&[("BOTH", "test-both"), ("TEST_ONLY", "test-only")]);
    assert_eq!((&vm.provided.files, vm.provided.preview), (&test, true));
    let (got, log) = (all_of(&vm), p.log(&preview));
    for other in ["live-", "effect-value"] {
        assert!(!got.contains(other) && !log.contains(other), "{got}\n{log}");
    }
    let note = "Previews have no value for EFFECT, LIVE_ONLY and NOWHERE.\n";
    assert!(log.contains(note), "{log}");
}

#[tokio::test]
async fn effects_and_input_fetches_get_no_secret_of_apps() {
    let p = Project::new("alice/effects").await;
    let (f, state) = (&p.h.r.f, &p.h.r.f.state);
    let project = &p.h.r.project;
    for environment in [LIVE, TEST] {
        p.save(environment, "TOKEN", "app-value").await;
        let http = json!({
            "environment": environment,
            "name": "GIT",
            "kind": "http_header",
            "headerName": null, "allowedHosts": ["git.example.org"],
            "value": "app-value",
        });
        p.try_save(http).await.expect(StatusCode::CREATED);
    }
    for scheduled in [true, false] {
        let given = secrets::decrypt_for_job(state, project, scheduled).await;
        assert!(given.unwrap().is_empty());
    }
    let fetches = secrets::fetch_credentials_for_project(state, project).await;
    assert!(fetches.unwrap().is_none());
    assert_eq!(f.get(&f.alice, "secrets").await.ok(), json!([]));

    let effect = UpsertProjectSecret {
        name: "TOKEN".into(),
        kind: ProjectSecretKind::File,
        header_name: None,
        allowed_hosts: Vec::new(),
        availability: None,
        value: "effect-value".into(),
        dry_run_value: None,
    };
    let saved = secrets::upsert(state, &f.alice.user, f.path, effect).await;
    saved.unwrap();
    let given = secrets::decrypt_for_job(state, project, false).await;
    let given: Vec<String> = given.unwrap().into_iter().map(|s| s.value).collect();
    assert_eq!(given, ["effect-value"]);
    p.h.configure(1, "a1", &needs(&["TOKEN"]), None).await;
    p.h.run().await;
    let vm = p.visit(&p.production().await).await;
    assert_eq!(vm.provided.files, files(&[("TOKEN", "app-value")]));
    // Nor does the end of one touch the other.
    let deleted = secrets::delete(state, &f.alice.user, f.path, "TOKEN").await;
    assert!(deleted.unwrap());
    p.wait().await;
    assert!(vm.is_there());
}

#[tokio::test]
async fn a_changed_secret_restarts_the_apps_of_its_environment() {
    let p = Project::new("alice/rotated").await;
    let f = &p.h.r.f;
    p.save(LIVE, "KEY", "live-first").await;
    p.save(TEST, "KEY", "test-first").await;
    let trunk = p.h.configure(1, "a1", &needs(&["KEY"]), None).await;
    p.h.run().await;
    let (number, _) = p
        .propose(&f.carol, &trunk, (2, "a2"), &["KEY", "LATER"])
        .await;
    p.h.run().await;
    let (production, preview) = (p.production().await, p.preview(number).await);
    let (live, test) = (p.visit(&production).await, p.visit(&preview).await);
    // One that no app names, and the same name elsewhere.
    p.save(LIVE, "LATER", "live-later").await;
    p.save(TEST, "OTHER", "test-other").await;
    p.wait().await;
    assert!(live.is_there() && test.is_there());

    p.save(TEST, "KEY", "test-second").await;
    p.stops(&test).await;
    let test = p.visit(&preview).await;
    assert_eq!(test.provided.files, files(&[("KEY", "test-second")]));
    // A value that was missing.
    p.save(TEST, "LATER", "test-later").await;
    p.stops(&test).await;
    let test = p.visit(&preview).await;
    let both = files(&[("KEY", "test-second"), ("LATER", "test-later")]);
    assert_eq!(test.provided.files, both);
    p.delete(TEST, "KEY").await;
    p.stops(&test).await;
    let test = p.visit(&preview).await;
    assert_eq!(test.provided.files, files(&[("LATER", "test-later")]));
    assert!(live.is_there());

    // Deleted and saved again, it may have the same version.
    p.delete(LIVE, "KEY").await;
    p.save(LIVE, "KEY", "live-second").await;
    p.stops(&live).await;
    let live = p.visit(&production).await;
    assert_eq!(live.provided.files, files(&[("KEY", "live-second")]));
    assert!(test.is_there());

    // Production doesn't start without it, and says why to those who may read the log.
    p.delete(LIVE, "KEY").await;
    p.stops(&live).await;
    let starts = p.h.apps.starts();
    let failed = p.open(&production).await;
    assert!(
        matches!(failed, Err(Unavailable::Failed { .. })),
        "{failed:?}"
    );
    assert_eq!(p.h.apps.starts(), starts);
    let refusal = "This version asks for the secret `KEY`, which this project doesn't allow its app. A maintainer \
                   can allow it in the settings.";
    let status = p.apps().status(production.id);
    assert_eq!(
        (status.state, status.reason.as_deref()),
        (AppPhase::Failed, Some(refusal))
    );
    let seen = p.h.production().await["app"].clone();
    assert_eq!(
        (&seen["state"], &seen["reason"]),
        (&json!("failed"), &Value::Null)
    );
    p.save(LIVE, "KEY", "live-third").await;
    let restarted = f.post(&f.alice, "sites/restart", json!({})).await;
    restarted.expect(StatusCode::OK);
    let live = p.visit(&production).await;
    assert_eq!(live.provided.files, files(&[("KEY", "live-third")]));
    assert!(test.is_there());
}

#[tokio::test]
async fn a_secret_that_changes_during_a_start_ends_that() {
    let p = Project::new("alice/meanwhile").await;
    p.save(LIVE, "KEY", "first").await;
    let first = p.h.configure(1, "a1", &needs(&["KEY"]), None).await;
    p.h.run().await;
    let app = p.production().await;
    // While the machine boots, and while the program doesn't answer yet.
    let slow = Duration::from_secs(60);
    for (index, behaviour) in [
        Behaviour {
            boot: slow,
            ..Behaviour::default()
        },
        Behaviour {
            listens: slow,
            ..Behaviour::default()
        },
    ]
    .into_iter()
    .enumerate()
    {
        p.h.apps.behave(behaviour);
        let value = format!("new-{index}");
        let (opened, ()) = hurried(async {
            tokio::join!(p.open(&app), async {
                while p.h.apps.machines.now() == 0 {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                p.save(LIVE, "KEY", &value).await;
            })
        })
        .await;
        assert_eq!(opened, Err(Unavailable::Starting));
        p.h.all_stop().await;
        p.h.apps.behave(Behaviour::default());
        let vm = p.visit(&app).await;
        assert_eq!(vm.provided.files, files(&[("KEY", &value)]));
        p.apps().restart(app.id);
        p.stops(&vm).await;
    }

    // While it is tried. Then nobody knows whether it starts.
    p.h.apps.behave(Behaviour {
        deaf: true,
        ..Behaviour::default()
    });
    p.h.configure(2, "a2", &needs(&["KEY"]), Some(&first)).await;
    let job = p.h.r.start(&p.h.runner).await;
    let started = Instant::now();
    hurried(async {
        tokio::join!(p.h.execute(&p.h.runner, job, &p.h.vm), async {
            while p.h.apps.machines.now() == 0 {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            p.save(LIVE, "KEY", "last").await;
        })
    })
    .await;
    assert!(started.elapsed() < Duration::from_secs(60));
    assert_eq!(p.h.apps.machines.now(), 0);
    let why = "The secrets or hosts of the app changed while it started. Try again.";
    let failed = ("failed".to_owned(), why.to_owned());
    assert_eq!(p.h.deployments().await[0], failed);
    assert_eq!(p.production().await.id, app.id);
}

#[tokio::test]
async fn no_version_goes_online_by_hand_without_its_secrets() {
    let p = Project::new("alice/back").await;
    let f = &p.h.r.f;
    p.save(LIVE, "OLD", "old").await;
    let first = p.h.configure(1, "a1", &needs(&["OLD"]), None).await;
    p.h.run().await;
    let old = p.production().await;
    let second = p.h.configure(2, "a2", "[app]\n", Some(&first)).await;
    p.h.run().await;
    let new = p.production().await;
    p.delete(LIVE, "OLD").await;
    p.save(TEST, "OLD", "test").await;
    let back = async || {
        let body = json!({ "deployment": old.id });
        f.post(&f.alice, "sites/rollback", body).await
    };
    let refused = back()
        .await
        .refused(StatusCode::CONFLICT, "missing_secrets");
    let refusal = "This version asks for the secret `OLD`, which this project doesn't allow its app. A maintainer \
                   can allow it in the settings.";
    assert_eq!(refused["message"], refusal);
    assert_eq!(p.production().await.id, new.id);
    p.save(LIVE, "OLD", "newer").await;
    back().await.expect(StatusCode::OK);
    let vm = p.visit(&p.production().await).await;
    assert_eq!(vm.provided.files, files(&[("OLD", "newer")]));

    // A version that waits for its private inputs until its secret is gone.
    create_project(&f.app, "alice/lib").await;
    set_owner(&f.state, "alice/lib", &f.alice).await;
    set_visibility(&f.state, "alice/lib", Private).await;
    let third =
        p.h.configure(3, "a3", &needs(&["OLD"]), Some(&second))
            .await;
    p.pin(&third, "alice/lib").await;
    p.h.run().await;
    let waiting = "SELECT id FROM site_deployments WHERE state = 'waiting'";
    let waiting: Option<i64> = scalar(&f.state.db, waiting, []).await.unwrap();
    p.delete(LIVE, "OLD").await;
    let publish = async || {
        let (user, inputs) = (&f.alice.user, ["alice/lib".to_owned()]);
        site_previews::publish(&f.state, user, f.path, waiting.unwrap(), &inputs).await
    };
    let refused = publish().await.err().unwrap();
    assert_eq!(
        (refused.code, &*refused.message),
        ("missing_secrets", refusal)
    );
    assert_eq!(p.production().await.id, old.id);
    p.save(LIVE, "OLD", "newest").await;
    publish().await.unwrap();
    let vm = p.visit(&p.production().await).await;
    assert_eq!(vm.provided.files, files(&[("OLD", "newest")]));
}

impl Project {
    /// Queues another check of the head of the proposal that was checked last.
    pub(super) async fn check_again(&self) {
        let sql = "INSERT INTO sandbox_jobs (project_id, kind, job_key, proposal_id, proposal_number, commit_id,
                       target_system)
                   SELECT project_id, kind, 'again:' || id || ':' || target_system, proposal_id, proposal_number,
                       (SELECT r.head_commit_id FROM proposal_revisions r
                        WHERE r.proposal_id = j.proposal_id ORDER BY r.version DESC LIMIT 1), target_system
                   FROM sandbox_jobs j WHERE kind = 'proposal' ORDER BY id DESC LIMIT 1";
        self.h.sql(sql).await;
    }

    /// Pushes a commit of `user` to `bookmark`, on top of `parent` there, whose app needs `KEY`.
    async fn add_to(
        &self,
        user: &TestUser,
        (bookmark, parent): (&str, &str),
        (seed, flake): (u8, &str),
    ) -> String {
        let parent = Bytes::from(hex::decode(parent).unwrap());
        let mut objects = Objects::new();
        let (text, config) = (seed.to_string(), needs(&["KEY"]));
        let files = [
            ("README", &*text),
            ("flake.nix", flake),
            ("shelter.toml", &*config),
        ];
        let commit = objects.commit_files(seed, &[&parent], "more", &files);
        self.move_to(
            user,
            objects,
            update(bookmark, Some(&parent), Some(&commit)),
        )
        .await;
        hex::encode(commit)
    }

    async fn move_to(&self, user: &TestUser, objects: Objects, moved: RefUpdate) {
        let request = push_request(objects.finish(), vec![moved]);
        let pushed = self.h.r.f.push_as(user, request).await;
        assert!(pushed.accepted, "{pushed:?}");
    }

    /// Checks that the preview of proposal `#number` starts with the test value, or says why it has none.
    async fn starts(&self, number: i64, has_value: bool) {
        let app = self.preview(number).await;
        let vm = self.visit(&app).await;
        let log = self.log(&app);
        assert_eq!(vm.provided.files, self.expected(has_value), "{log}");
        assert!(has_value || log.contains(NOT_FOR_IT), "{log}");
        self.apps().restart(app.id);
        self.stops(&vm).await;
    }

    /// The private inputs of the preview that waits, if there is one.
    async fn waiting(&self) -> Option<(i64, String)> {
        let db = &self.h.r.f.state.db;
        let sql = |what| format!("SELECT {what} FROM site_deployments WHERE state = 'waiting'");
        let id = scalar(db, sql("id"), []).await.unwrap()?;
        let paths = sql(
            "(SELECT coalesce(group_concat(p.path), '') FROM json_each(private_inputs) i
                              JOIN projects p ON p.id = i.value)",
        );
        Some((id, scalar(db, paths, []).await.unwrap().unwrap()))
    }

    async fn publish(&self, deployment: i64, input: &str) {
        let (f, inputs) = (&self.h.r.f, [input.to_owned()]);
        let user = &f.alice.user;
        let published = site_previews::publish(&f.state, user, f.path, deployment, &inputs).await;
        published.unwrap();
    }

    /// Gives `commit` the input `path`, a project.
    async fn pin(&self, commit: &str, path: &str) {
        let sql = "INSERT INTO ci_restricted_inputs (project_id, commit_id, input)
                   SELECT ?, ?, id FROM projects WHERE path = ?";
        let project = self.h.r.project.as_str();
        let values = [project, commit, path].map(Into::into);
        execute(&self.h.r.f.state.db, sql, values).await;
    }

    /// Checks that the preview starts with the test value or with none, stops, and so on.
    async fn turns(&self, app: &Deployed, vm: Arc<FakeVm>, has_value: bool) -> Arc<FakeVm> {
        self.stops(&vm).await;
        let vm = self.visit(app).await;
        assert_eq!(vm.provided.files, self.expected(has_value));
        vm
    }

    fn expected(&self, has_value: bool) -> BTreeMap<String, String> {
        match has_value {
            true => files(&[("KEY", "test-value")]),
            false => BTreeMap::new(),
        }
    }

    /// What `user` sees of the preview data of proposal `#number`: of the commit that is online, and of the head.
    pub(super) async fn data(&self, user: &TestUser, number: i64) -> [Value; 2] {
        let detail = self.h.r.f.get(user, &format!("proposals/{number}")).await;
        let preview = detail.ok()["site_preview"].clone();
        ["online", "next"].map(|which| preview[which]["data"].clone())
    }

    /// The answer to `user`, who allows `commit` of proposal `#number` what they were shown.
    async fn allow(
        &self,
        user: &TestUser,
        (number, commit): (i64, &str),
        names: &[&str],
        inputs: &[&str],
    ) -> (StatusCode, Value) {
        let shown = json!({
            "proposal": number, "commit": commit, "names": names, "hosts": [], "private_inputs": inputs,
        });
        self.h.r.f.post(user, "sites/allow-data", shown).await
    }

    async fn withdraw(
        &self,
        user: &TestUser,
        (number, commit): (i64, &str),
    ) -> (StatusCode, Value) {
        let of = json!({ "proposal": number, "commit": commit });
        self.h.r.f.post(user, "sites/withdraw-data", of).await
    }

    /// Shows the preview of `commit`, as alice.
    pub(super) async fn show(&self, (number, commit): (i64, &str)) {
        let (f, number) = (&self.h.r.f, i32::try_from(number).unwrap());
        let shown = site_previews::approve(&f.state, &f.alice.user, f.path, number, commit).await;
        shown.unwrap();
    }

    /// The rows of the audit log about what maintainers allowed, oldest first.
    async fn words(&self) -> Vec<(String, String, Option<String>)> {
        let mut rows = self.audit().await;
        rows.retain(|row| row.action.starts_with("preview_"));
        let alice = &self.h.r.f.alice.user.id;
        let preview = Some(AppEnvironment::Preview);
        let by_alice = |row: &secret_audit_event::Model| {
            row.actor_id.as_ref() == Some(alice) && row.environment == preview
        };
        assert!(rows.iter().all(by_alice), "{rows:?}");
        let rows = rows.into_iter();
        rows.map(|row| (row.action, row.secret_name, row.commit_id))
            .collect()
    }

    /// The private projects `paths` of alice.
    async fn private(&self, paths: &[&str]) {
        let f = &self.h.r.f;
        for path in paths {
            create_project(&f.app, path).await;
            set_owner(&f.state, path, &f.alice).await;
            set_visibility(&f.state, path, Private).await;
        }
    }
}

/// The `code` of a refusal.
fn refused(answer: (StatusCode, Value), status: StatusCode, code: &str) {
    assert_eq!((answer.0, &answer.1["code"]), (status, &json!(code)));
}

#[tokio::test]
async fn a_maintainer_allows_one_commit_the_secrets_that_they_were_shown() {
    let p = Project::new("alice/allows").await;
    let f = &p.h.r.f;
    p.save(LIVE, "KEY", "live-value").await;
    p.save(LIVE, "ONLY_LIVE", "live-value").await;
    p.save(TEST, "KEY", "test-value").await;
    let trunk = p.h.configure(1, "a1", "[app]\n", None).await;
    p.h.run().await;
    let names = ["KEY", "LATER", "ONLY_LIVE"];
    let (number, commit) = p.propose(&f.bob, &trunk, (2, "a2"), &names).await;
    p.h.run().await;
    let of = (number, &*commit);
    let expected = |names: &[&str], allowed: &[&str]| {
        json!({
            "names": names, "hosts": [], "allowed": allowed, "allowed_hosts": [], "outsiders": ["bob"], "unknown_changes": false,
            "private_inputs": [], "hidden_inputs": false, "untrusted_build": false, "network": false,
        })
    };
    let nothing = [Value::Null, Value::Null];
    let next = [Value::Null, expected(&["KEY"], &[])];
    assert_eq!(p.data(&f.alice, number).await, next);
    // Who can't allow it doesn't see it, and can't call it either.
    for user in [&f.carol, &f.bob] {
        assert_eq!(p.data(user, number).await, nothing);
        let answer = p.allow(user, of, &["KEY"], &[]).await;
        refused(answer, StatusCode::FORBIDDEN, "forbidden");
        let answer = p.withdraw(user, of).await;
        refused(answer, StatusCode::FORBIDDEN, "forbidden");
    }
    let row = project::Entity::find().one(&f.state.db).await.unwrap();
    let proposal = f.row(number).await.unwrap().proposal.id;
    let visitor = site_previews::of_proposal(&f.state, None, &row.unwrap(), &proposal).await;
    let visitor = visitor.unwrap().unwrap().next.unwrap();
    assert!(visitor.waiting && visitor.data.is_none());

    // Whoever shows it gives it nothing.
    p.show(of).await;
    let app = p.preview(number).await;
    let vm = p.visit(&app).await;
    assert_eq!(vm.provided.files, p.expected(false));
    let online = [expected(&["KEY"], &[]), Value::Null];
    assert_eq!(p.data(&f.alice, number).await, online);
    for (names, inputs) in [
        (&["KEY", "LATER"][..], &[][..]),
        (&[], &[]),
        (&["KEY"], &["alice/lib"]),
    ] {
        let answer = p.allow(&f.alice, of, names, inputs).await;
        refused(answer, StatusCode::CONFLICT, "stale_state");
    }
    let answer = p.allow(&f.alice, (number, &trunk), &["KEY"], &[]).await;
    refused(answer, StatusCode::CONFLICT, "stale_state");
    assert_eq!(p.words().await, []);

    // Twice is once.
    for _ in 0..2 {
        p.allow(&f.alice, of, &["KEY"], &[]).await.ok();
    }
    let row = |action: &str| (action.to_owned(), "KEY".to_owned(), Some(commit.clone()));
    assert_eq!(p.words().await, [row("preview_allowed")]);
    let vm = p.turns(&app, vm, true).await;
    let note = "Previews have no value for LATER and ONLY_LIVE.\n";
    assert!(p.log(&app).contains(note), "{}", p.log(&app));
    let online = [expected(&["KEY"], &["KEY"]), Value::Null];
    assert_eq!(p.data(&f.alice, number).await, online);

    // What becomes allowed for previews later isn't for this commit, until someone saw that too.
    p.save(TEST, "LATER", "later-value").await;
    p.wait().await;
    assert!(vm.is_there());
    let online = [expected(&["KEY", "LATER"], &["KEY"]), Value::Null];
    assert_eq!(p.data(&f.alice, number).await, online);
    p.apps().restart(app.id);
    let vm = p.turns(&app, vm, true).await;
    for note in [
        "No maintainer allowed this preview LATER.\n",
        "Previews have no value for ONLY_LIVE.\n",
    ] {
        assert!(p.log(&app).contains(note), "{}", p.log(&app));
    }
    let answer = p.allow(&f.alice, of, &["KEY"], &[]).await;
    refused(answer, StatusCode::CONFLICT, "stale_state");
    p.allow(&f.alice, of, &["KEY", "LATER"], &[]).await.ok();
    p.stops(&vm).await;
    let vm = p.visit(&app).await;
    let both = files(&[("KEY", "test-value"), ("LATER", "later-value")]);
    assert_eq!(vm.provided.files, both);

    // Another deployment of the same commit keeps it.
    p.h.sql("UPDATE site_deployments SET trusted_build = 0")
        .await;
    p.check_again().await;
    p.h.run().await;
    p.stops(&vm).await;
    assert_ne!(p.preview(number).await.id, app.id);
    let app = p.preview(number).await;
    let vm = p.visit(&app).await;
    assert_eq!(vm.provided.files, both);

    // Without the row nothing changes. Then it is taken back, once.
    refuse(&f.state.db, "INSERT ON secret_audit_events").await;
    let failed = p.withdraw(&f.alice, of).await.0;
    assert_eq!(failed, StatusCode::INTERNAL_SERVER_ERROR);
    accept(&f.state.db).await;
    p.wait().await;
    assert!(vm.is_there());
    let before = p.words().await.len();
    for _ in 0..2 {
        p.withdraw(&f.alice, of).await.ok();
    }
    let words = p.words().await;
    let names: Vec<&str> = words[before..].iter().map(|row| &*row.1).collect();
    assert_eq!(names, ["KEY", "LATER"]);
    assert!(
        words[before..]
            .iter()
            .all(|row| row.0 == "preview_withdrawn")
    );
    p.turns(&app, vm, false).await;
}

/// One that a maintainer deletes, as it leaked through this preview, and that someone saves again.
#[tokio::test]
async fn a_new_secret_with_the_name_of_one_that_was_allowed_needs_a_word_of_its_own() {
    let p = Project::new("alice/again").await;
    let f = &p.h.r.f;
    p.save(TEST, "KEY", "leaked").await;
    let trunk = p.h.configure(1, "a1", "[app]\n", None).await;
    p.h.run().await;
    let (number, commit) = p.propose(&f.bob, &trunk, (2, "a2"), &["KEY"]).await;
    p.h.run().await;
    let of = (number, &*commit);
    p.show(of).await;
    p.allow(&f.alice, of, &["KEY"], &[]).await.ok();
    let app = p.preview(number).await;
    let vm = p.visit(&app).await;
    assert_eq!(vm.provided.files, files(&[("KEY", "leaked")]));
    // Another value of the same one is for whoever has it.
    p.save(TEST, "KEY", "replaced").await;
    p.stops(&vm).await;
    let vm = p.visit(&app).await;
    assert_eq!(vm.provided.files, files(&[("KEY", "replaced")]));

    p.delete(TEST, "KEY").await;
    p.stops(&vm).await;
    assert_eq!(p.data(&f.alice, number).await, [Value::Null, Value::Null]);
    p.save(TEST, "KEY", "test-value").await;
    let vm = p.visit(&app).await;
    assert_eq!(vm.provided.files, p.expected(false));
    let [data, _] = p.data(&f.alice, number).await;
    assert_eq!(
        (&data["names"], &data["allowed"]),
        (&json!(["KEY"]), &json!([]))
    );
    p.allow(&f.alice, of, &["KEY"], &[]).await.ok();
    p.turns(&app, vm, true).await;
    p.withdraw(&f.alice, of).await.ok();
    let words = p.words().await;
    let actions: Vec<&str> = words.iter().map(|row| &*row.0).collect();
    assert_eq!(
        actions,
        ["preview_allowed", "preview_allowed", "preview_withdrawn"]
    );
}

/// No app gets one yet, so nobody can allow one.
#[tokio::test]
async fn an_http_secret_is_none_that_a_maintainer_can_allow() {
    let p = Project::new("alice/proxied").await;
    let f = &p.h.r.f;
    let http = json!({
        "environment": TEST, "name": "STRIPE", "kind": "http_header", "headerName": null,
        "allowedHosts": ["api.stripe.com"], "value": "http-value",
    });
    p.try_save(http).await.expect(StatusCode::CREATED);
    let trunk = p.h.configure(1, "a1", "[app]\n", None).await;
    p.h.run().await;
    let (only, commit) = p.propose(&f.bob, &trunk, (2, "a2"), &["STRIPE"]).await;
    p.h.run().await;
    p.show((only, &commit)).await;
    assert_eq!(p.data(&f.alice, only).await, [Value::Null, Value::Null]);

    p.save(TEST, "KEY", "test-value").await;
    let (both, commit) = p
        .propose(&f.bob, &trunk, (3, "a3"), &["KEY", "STRIPE"])
        .await;
    p.h.run().await;
    p.show((both, &commit)).await;
    let [data, _] = p.data(&f.alice, both).await;
    assert_eq!(data["names"], json!(["KEY"]));
    p.allow(&f.alice, (both, &commit), &["KEY"], &[]).await.ok();
    p.starts(both, true).await;
    let log = p.log(&p.preview(both).await);
    let note = "This server gives apps no network. The app starts without STRIPE.\n";
    assert!(
        log.contains(note) && !log.contains("No maintainer"),
        "{log}"
    );
}

#[tokio::test]
async fn the_next_commit_needs_a_word_of_its_own() {
    let p = Project::new("alice/next").await;
    let f = &p.h.r.f;
    p.save(TEST, "KEY", "test-value").await;
    let trunk = p.h.configure(1, "a1", "[app]\n", None).await;
    p.h.run().await;
    // The commit of a dialog that was open while the next one came.
    let (number, old) = p.propose(&f.bob, &trunk, (7, "a7"), &["KEY"]).await;
    p.h.run().await;
    let first = p.add_to(&f.bob, ("a7", &old), (2, "a2")).await;
    p.h.run().await;
    let gone = p.allow(&f.alice, (number, &old), &["KEY"], &[]).await;
    refused(gone, StatusCode::CONFLICT, "stale_state");
    // Also before it is shown, which it doesn't do.
    p.allow(&f.alice, (number, &first), &["KEY"], &[])
        .await
        .ok();
    assert!(p.waiting().await.is_some());
    p.show((number, &first)).await;
    p.starts(number, true).await;

    let second = p.add_to(&f.bob, ("a7", &first), (3, "a3")).await;
    p.h.run().await;
    // The first one is still online, and exactly what was allowed.
    p.starts(number, true).await;
    let [online, next] = p.data(&f.alice, number).await;
    assert_eq!(
        (&online["allowed"], &next["allowed"]),
        (&json!(["KEY"]), &json!([]))
    );
    p.show((number, &second)).await;
    p.starts(number, false).await;
    let gone = p.allow(&f.alice, (number, &first), &["KEY"], &[]).await;
    refused(gone, StatusCode::CONFLICT, "stale_state");
    p.allow(&f.alice, (number, &second), &["KEY"], &[])
        .await
        .ok();
    p.starts(number, true).await;
    // Nor does it count in another proposal.
    let head = Bytes::from(hex::decode(&second).unwrap());
    p.move_to(&f.bob, Objects::new(), update("other", None, Some(&head)))
        .await;
    let source = json!({ "title": "other", "source": { "bookmark": "other" } });
    let other = f.propose(&f.bob, source).await["proposal"]["number"].clone();
    let other = other.as_i64().unwrap();
    p.h.run().await;
    p.show((other, &second)).await;
    p.starts(other, false).await;
}

/// The preview of a contributor is online when an outsider pushes to the bookmark.
#[tokio::test]
async fn a_maintainer_can_allow_what_an_outsider_took_the_secrets_from() {
    let p = Project::new("alice/rescue").await;
    let f = &p.h.r.f;
    p.save(TEST, "KEY", "test-value").await;
    let trunk = p.h.configure(1, "a1", "[app]\n", None).await;
    p.h.run().await;
    let (number, first) = p.propose(&f.carol, &trunk, (2, "a2"), &["KEY"]).await;
    p.h.run().await;
    p.starts(number, true).await;
    // Nothing to allow.
    assert_eq!(p.data(&f.alice, number).await, [Value::Null, Value::Null]);
    let answer = p.allow(&f.alice, (number, &first), &["KEY"], &[]).await;
    refused(answer, StatusCode::CONFLICT, "stale_state");

    let second = p.add_to(&f.bob, ("a2", &first), (3, "a3")).await;
    p.h.run().await;
    p.starts(number, false).await;
    for data in p.data(&f.alice, number).await {
        assert_eq!(
            (&data["outsiders"], &data["allowed"]),
            (&json!(["bob"]), &json!([]))
        );
    }
    p.allow(&f.alice, (number, &first), &["KEY"], &[])
        .await
        .ok();
    p.starts(number, true).await;

    // She pushes on top, which goes online by itself.
    let third = p.add_to(&f.carol, ("a2", &second), (4, "a4")).await;
    p.h.run().await;
    p.starts(number, false).await;
    let [online, next] = p.data(&f.alice, number).await;
    assert_eq!((&online["outsiders"], next), (&json!(["bob"]), Value::Null));
    p.allow(&f.alice, (number, &third), &["KEY"], &[])
        .await
        .ok();
    p.starts(number, true).await;
}

#[tokio::test]
async fn who_allows_a_preview_with_private_inputs_can_read_them() {
    let p = Project::new("alice/reads").await;
    let f = &p.h.r.f;
    p.save(TEST, "KEY", "test-value").await;
    p.private(&["alice/lib", "alice/more"]).await;
    set_visibility(&f.state, "alice/more", Public).await;
    f.collaborate(&f.bob.user, Maintainer, false).await;
    let trunk = p.h.configure(1, "a1", "[app]\n", None).await;
    p.h.run().await;
    set_visibility(&f.state, f.path, Private).await;
    let (number, commit) = p.propose(&f.carol, &trunk, (2, "a2"), &["KEY"]).await;
    for path in ["alice/lib", "alice/more"] {
        p.pin(&commit, path).await;
    }
    p.h.run().await;
    let of = (number, &*commit);
    let app = p.preview(number).await;
    let vm = p.visit(&app).await;
    assert_eq!(vm.provided.files, p.expected(false));
    let [data, _] = p.data(&f.alice, number).await;
    assert_eq!(
        (&data["private_inputs"], &data["outsiders"]),
        (&json!(["alice/lib"]), &json!([]))
    );
    assert_eq!(data["unknown_changes"], false);
    // He may not even open it.
    assert_eq!(p.data(&f.bob, number).await, [Value::Null, Value::Null]);
    for inputs in [&[][..], &["alice/lib"]] {
        let answer = p.allow(&f.bob, of, &["KEY"], inputs).await;
        refused(answer, StatusCode::FORBIDDEN, "private_inputs");
    }
    let answer = p.allow(&f.alice, of, &["KEY"], &[]).await;
    refused(answer, StatusCode::CONFLICT, "stale_state");
    p.allow(&f.alice, of, &["KEY"], &["alice/lib"]).await.ok();
    let vm = p.turns(&app, vm, true).await;
    // Nobody saw this one when they allowed it.
    set_visibility(&f.state, "alice/more", Private).await;
    let vm = p.turns(&app, vm, false).await;
    let [data, _] = p.data(&f.alice, number).await;
    assert_eq!(data["allowed"], json!([]));
    let both = ["alice/lib", "alice/more"];
    assert_eq!(data["private_inputs"], json!(both));
    p.allow(&f.alice, of, &["KEY"], &both).await.ok();
    let vm = p.turns(&app, vm, true).await;
    // He can still take it back.
    p.withdraw(&f.bob, of).await.ok();
    p.turns(&app, vm, false).await;
}

/// To publish the inputs of an outsider's commit, and to show it, is no word about the secrets.
#[tokio::test]
async fn publishing_an_outsiders_preview_gives_it_no_secrets() {
    let p = Project::new("alice/shown").await;
    let f = &p.h.r.f;
    p.save(TEST, "KEY", "test-value").await;
    p.private(&["alice/lib"]).await;
    let trunk = p.h.configure(1, "a1", "[app]\n", None).await;
    p.h.run().await;
    let (number, commit) = p.propose(&f.bob, &trunk, (2, "a2"), &["KEY"]).await;
    p.pin(&commit, "alice/lib").await;
    p.h.run().await;
    p.publish(p.waiting().await.unwrap().0, "alice/lib").await;
    p.show((number, &commit)).await;
    p.starts(number, false).await;
}

/// The same app without the private input is another deployment, as that one gets the secrets.
#[tokio::test]
async fn a_preview_gets_its_secrets_back_with_a_commit_without_the_private_input() {
    let p = Project::new("alice/dropped").await;
    let f = &p.h.r.f;
    p.save(TEST, "KEY", "test-value").await;
    p.private(&["alice/lib"]).await;
    let trunk = p.h.configure(1, "a1", "[app]\n", None).await;
    p.h.run().await;
    set_visibility(&f.state, f.path, Private).await;
    let (number, first) = p.propose(&f.carol, &trunk, (2, "a2"), &["KEY"]).await;
    p.pin(&first, "alice/lib").await;
    p.h.run().await;
    let app = p.preview(number).await;
    let vm = p.visit(&app).await;
    assert_eq!(vm.provided.files, p.expected(false));
    // One that still has it changes nothing.
    let second = p.add_to(&f.carol, ("a2", &first), (3, "a2")).await;
    p.pin(&second, "alice/lib").await;
    p.h.run().await;
    assert_eq!(p.preview(number).await.id, app.id);
    p.add_to(&f.carol, ("a2", &second), (4, "a2")).await;
    p.h.run().await;
    p.stops(&vm).await;
    p.starts(number, true).await;
}

#[tokio::test]
async fn nobody_allows_what_a_runner_without_secrets_built() {
    let p = Project::new("alice/unbuilt").await;
    let f = &p.h.r.f;
    p.save(TEST, "KEY", "test-value").await;
    let trunk = p.h.configure(1, "a1", "[app]\n", None).await;
    p.h.run().await;
    let (number, commit) = p.propose(&f.bob, &trunk, (2, "a2"), &["KEY"]).await;
    let of = (number, &*commit);
    let other = p.h.r.enroll(false).await;
    let job = p.h.r.start(&other).await;
    p.h.execute(&other, job, &p.h.vm).await;
    p.show(of).await;
    let [data, _] = p.data(&f.alice, number).await;
    assert_eq!(data["untrusted_build"], true);
    let answer = p.allow(&f.alice, of, &["KEY"], &[]).await;
    refused(answer, StatusCode::CONFLICT, "untrusted_build");
    // The next check by another one replaces it, although it gets nothing yet.
    p.check_again().await;
    p.h.run().await;
    p.starts(number, false).await;
    p.allow(&f.alice, of, &["KEY"], &[]).await.ok();
    p.starts(number, true).await;
}

const NOT_FOR_IT: &str = "This preview gets no preview data, as not every push to its proposal is by someone with a role \
                          in the project.\n";
const NOT_OPEN: &str =
    "This preview gets no preview data, as not everyone may read all that it was built from.\n";

#[tokio::test]
async fn the_secrets_of_previews_are_for_commits_of_people_with_a_role() {
    let p = Project::new("alice/roles").await;
    let f = &p.h.r.f;
    p.save(LIVE, "KEY", "live-value").await;
    p.save(TEST, "KEY", "test-value").await;
    let trunk = p.h.configure(1, "a1", "[app]\n", None).await;
    p.h.run().await;
    let (own, _) = p.propose(&f.carol, &trunk, (2, "a2"), &["KEY"]).await;
    let (other, theirs) = p.propose(&f.bob, &trunk, (3, "a3"), &["KEY"]).await;
    p.h.run().await;
    // An approval lets it go online, and gives it nothing.
    let number = i32::try_from(other).unwrap();
    let approved = site_previews::approve(&f.state, &f.alice.user, f.path, number, &theirs).await;
    approved.unwrap();
    let other = p.preview(other).await;
    let outsider = p.visit(&other).await;
    assert_eq!(outsider.provided.files, BTreeMap::new());
    assert!(outsider.provided.preview && !all_of(&outsider).contains("-value"));
    assert!(p.log(&other).contains(NOT_FOR_IT), "{}", p.log(&other));

    let own = p.preview(own).await;
    let mut vm = p.visit(&own).await;
    assert_eq!(vm.provided.files, p.expected(true));
    // Whatever takes her role, or gives it back.
    for (sql, has_value) in [
        ("DELETE FROM project_collaborators", false),
        ("INSERT INTO project_collaborators SELECT * FROM kept", true),
        ("UPDATE project_collaborators SET pending_invite = 1", false),
        ("UPDATE project_collaborators SET pending_invite = 0", true),
    ] {
        if !has_value {
            p.h.sql("DROP TABLE IF EXISTS kept").await;
            p.h.sql("CREATE TABLE kept AS SELECT * FROM project_collaborators")
                .await;
        }
        p.h.sql(sql).await;
        vm = p.turns(&own, vm, has_value).await;
    }
    let state = &f.state;
    for (change, has_value) in [(AccountChange::Ban, false), (AccountChange::Unban, true)] {
        let changed = accounts::apply(state, &f.dave.user, &f.carol.user.id, change).await;
        changed.unwrap();
        vm = p.turns(&own, vm, has_value).await;
    }
    assert!(outsider.is_there());
}

#[tokio::test]
async fn a_preview_with_a_private_input_gets_no_secrets() {
    let p = Project::new("alice/inputs").await;
    let f = &p.h.r.f;
    p.save(TEST, "KEY", "test-value").await;
    create_project(&f.app, "alice/lib").await;
    set_owner(&f.state, "alice/lib", &f.alice).await;
    set_visibility(&f.state, "alice/lib", Private).await;
    let trunk = p.h.configure(1, "a1", "[app]\n", None).await;
    p.h.run().await;

    // Nobody but its readers may open it, so it waits for nothing.
    set_visibility(&f.state, f.path, Private).await;
    let (plain, _) = p.propose(&f.carol, &trunk, (2, "a2"), &["KEY"]).await;
    let (pinned, commit) = p.propose(&f.carol, &trunk, (3, "a3"), &["KEY"]).await;
    p.pin(&commit, "alice/lib").await;
    p.h.run().await;
    let (plain, pinned) = (p.preview(plain).await, p.preview(pinned).await);
    let of_plain = p.visit(&plain).await;
    assert_eq!(of_plain.provided.files, p.expected(true));
    let mut vm = p.visit(&pinned).await;
    assert_eq!(vm.provided.files, p.expected(false));
    assert!(p.log(&pinned).contains(NOT_OPEN), "{}", p.log(&pinned));
    // Once everyone may read the input, and no longer.
    for (visibility, has_value) in [(Public, true), (Private, false)] {
        set_visibility(&f.state, "alice/lib", visibility).await;
        vm = p.turns(&pinned, vm, has_value).await;
    }
    assert!(of_plain.is_there());

    // In a public project it waits. Who shows it to everyone shows what the input has, too.
    set_visibility(&f.state, f.path, Public).await;
    let (public, commit) = p.propose(&f.carol, &trunk, (4, "a4"), &["KEY"]).await;
    p.pin(&commit, "alice/lib").await;
    p.h.run().await;
    p.publish(p.waiting().await.unwrap().0, "alice/lib").await;
    p.apps().restart(plain.id);
    let vm = p.visit(&p.preview(public).await).await;
    assert_eq!(vm.provided.files, p.expected(true));
}

/// Who pushes on top of an outsider's commits lets them go online. That gives them no secrets.
#[tokio::test]
async fn a_push_of_an_outsider_ends_the_secrets_of_a_proposal() {
    let p = Project::new("alice/pushes").await;
    let f = &p.h.r.f;
    p.save(TEST, "KEY", "test-value").await;
    let trunk = p.h.configure(1, "a1", "[app]\n", None).await;
    p.h.run().await;
    let (theirs, commit) = p.propose(&f.bob, &trunk, (2, "a2"), &["KEY"]).await;
    let on_top = p.add_to(&f.carol, ("a2", &commit), (3, "a2")).await;
    p.h.run().await;
    p.starts(theirs, false).await;

    // The very same commit: as the outsider's next proposal, and as one of hers, for which she vouches.
    let head = Bytes::from(hex::decode(&on_top).unwrap());
    p.move_to(&f.bob, Objects::new(), update("again", None, Some(&head)))
        .await;
    let propose = async |user, source: Value| {
        let detail = f.propose(user, json!({ "title": "again", "source": source }));
        detail.await["proposal"]["number"].as_i64().unwrap()
    };
    let again = propose(&f.bob, json!({ "bookmark": "again" })).await;
    let source = json!({ "anonymous": { "head_commit_id": on_top, "packs": [] } });
    let own = propose(&f.carol, source).await;
    p.h.run().await;
    p.starts(again, false).await;
    p.starts(own, true).await;

    // The outsider pushes to the bookmark of another one of hers, and then she does.
    let (number, first) = p.propose(&f.carol, &trunk, (4, "a4"), &["KEY"]).await;
    p.h.run().await;
    let app = p.preview(number).await;
    let vm = p.visit(&app).await;
    assert_eq!(vm.provided.files, p.expected(true));
    let next = p.add_to(&f.bob, ("a4", &first), (5, "a5")).await;
    p.turns(&app, vm, false).await;
    p.add_to(&f.carol, ("a4", &next), (6, "a6")).await;
    p.h.run().await;
    assert_ne!(p.preview(number).await.id, app.id);
    p.starts(number, false).await;
}

/// What the server writes in someone's name may bring the commits of others, and is no push of theirs.
#[tokio::test]
async fn an_edit_of_the_server_ends_the_secrets_of_a_proposal() {
    let p = Project::new("alice/edits").await;
    let f = &p.h.r.f;
    p.save(TEST, "KEY", "test-value").await;
    let trunk = p.h.configure(1, "a1", "[app]\n", None).await;
    let (number, commit) = p.propose(&f.carol, &trunk, (2, "a2"), &["KEY"]).await;
    p.h.run().await;
    p.starts(number, true).await;
    let edit = FileEdit {
        file: RepoPathBuf::from_internal_string("flake.lock").unwrap(),
        base: CommitId::try_from_hex(&commit).unwrap(),
        contents: "{}".into(),
        more: Vec::new(),
        message: "update".into(),
        key: "update".into(),
        updater: false,
        by_hand: false,
    };
    let to = SaveTo::Proposal {
        number: i32::try_from(number).unwrap(),
        to: "main".into(),
    };
    let saved = file_edit::save(&f.state, &f.carol.user.id, &f.project_path(), edit, to).await;
    let edited = saved.unwrap().commit_id.hex();
    p.add_to(&f.carol, ("a2", &edited), (3, "a3")).await;
    p.h.run().await;
    p.starts(number, false).await;
}

/// A merge into trunk brings nothing that wasn't in the proposal or on trunk.
#[tokio::test]
async fn a_proposal_keeps_its_secrets_when_a_part_of_it_lands() {
    a_part_lands("alice/parts", "main").await;
}

/// Outsiders can push to a bookmark that isn't trunk, so a merge there can bring their commits.
#[tokio::test]
async fn a_part_that_lands_beside_an_outsiders_commit_ends_the_secrets() {
    a_part_lands("alice/dev", "dev").await;
}

/// A part of a proposal lands in the bookmark `to`, which has moved on: by an outsider, unless it is trunk.
async fn a_part_lands(path: &'static str, to: &str) {
    let p = Project::new(path).await;
    let f = &p.h.r.f;
    f.require_approvals(0).await;
    p.save(TEST, "KEY", "test-value").await;
    let app = [("flake.nix", "a1"), ("shelter.toml", "[app]\n")];
    let trunk = p.h.push_files(1, &app, None).await;
    let mut objects = Objects::new();
    let base = Bytes::from(hex::decode(&trunk).unwrap());
    let [flake, config] = app;
    let lower = objects.commit_files(2, &[&base], "lower", &[("README", "x"), flake, config]);
    let config = needs(&["KEY"]);
    let files = [
        ("README", "x"),
        ("flake.nix", "a2"),
        ("shelter.toml", &*config),
    ];
    let top = objects.commit_files(3, &[&lower], "top", &files);
    p.move_to(&f.carol, objects, update("x", None, Some(&top)))
        .await;
    if to != "main" {
        p.move_to(&f.carol, Objects::new(), update(to, None, Some(&base)))
            .await;
    }
    let source = json!({ "bookmark": "x" });
    let proposal = json!({
        "title": "x", "source": source, "to_bookmark": to, "cuts": [super::objects::change(2)],
    });
    let number = f.propose(&f.carol, proposal).await["proposal"]["number"].clone();
    let number = number.as_i64().unwrap();
    // The target moves on, so that the rest of the proposal has to become another commit.
    let [flake, config] = app;
    let files = [flake, config, ("trunk", "x")];
    if to == "main" {
        p.h.push_files(4, &files, Some(&trunk)).await;
    } else {
        let mut objects = Objects::new();
        let theirs = objects.commit_files(4, &[&base], "theirs", &files);
        p.move_to(&f.bob, objects, update(to, Some(&base), Some(&theirs)))
            .await;
    }
    let merge = json!({ "head_commit_id": hex::encode(&top) });
    let resource = format!("proposals/{number}/merge");
    f.post(&f.alice, &resource, merge).await.ok();
    let rest = f.revisions(number).await.pop().unwrap();
    assert_eq!(rest.trigger, ProposalRevisionTrigger::GroupMerged);
    assert_ne!(rest.head_commit_id, hex::encode(&top));

    // Nobody pushed the new commit, so that a maintainer has to show it, and it gets nothing.
    p.check_again().await;
    p.h.run().await;
    let (rest, id) = (rest.head_commit_id, i32::try_from(number).unwrap());
    let approved = site_previews::approve(&f.state, &f.alice.user, f.path, id, &rest).await;
    approved.unwrap();
    p.starts(number, false).await;
    // Her next push has the same app.
    p.add_to(&f.carol, ("x", &rest), (5, "a2")).await;
    p.h.run().await;
    p.starts(number, to == "main").await;
}

/// Whoever pushes next may index a push first, and doesn't know whose it is.
#[tokio::test]
async fn a_push_that_another_one_indexed_counts_for_who_made_it() {
    let p = Project::new("alice/indexed").await;
    let f = &p.h.r.f;
    p.save(TEST, "KEY", "test-value").await;
    let trunk = p.h.configure(1, "a1", "[app]\n", None).await;
    let (number, commit) = p.propose(&f.carol, &trunk, (2, "a2"), &["KEY"]).await;
    p.add_to(&f.carol, ("a2", &commit), (3, "a3")).await;
    p.h.sql("UPDATE proposal_revisions SET actor_id = NULL WHERE version = 2")
        .await;
    p.h.run().await;
    p.starts(number, false).await;
    let project = f.state.registry.get(&f.project_path()).await.unwrap();
    let actor = Actor {
        op_seq: project.current_op().seq,
        user: f.carol.user.id.clone(),
        by_hand: true,
    };
    let indexed = indexer::index_project(&f.state, &project, Some(actor.clone())).await;
    indexed.unwrap();
    p.starts(number, true).await;

    // Her run records what an outsider opened, as theirs failed. The commit is hers, and the proposal isn't.
    let (theirs, _) = p.propose(&f.carol, &trunk, (4, "a4"), &["KEY"]).await;
    let opened = "FROM proposals WHERE source_ref = 'a4'";
    let bob = [f.bob.user.id.as_str().into()];
    let sql = format!("UPDATE proposals SET author_id = ? WHERE id = (SELECT id {opened})");
    execute(&f.state.db, &sql, bob).await;
    let sql = format!("DELETE FROM proposal_revisions WHERE proposal_id = (SELECT id {opened})");
    p.h.sql(&sql).await;
    let actor = Actor {
        op_seq: project.current_op().seq,
        ..actor
    };
    let indexed = indexer::index_project(&f.state, &project, Some(actor)).await;
    indexed.unwrap();
    p.h.run().await;
    p.starts(theirs, false).await;
}

/// What a maintainer published counts for each app of that commit, and for no other input.
#[tokio::test]
async fn another_check_of_a_commit_keeps_the_inputs_that_a_maintainer_published() {
    let p = Project::new("alice/published").await;
    let f = &p.h.r.f;
    p.save(TEST, "KEY", "test-value").await;
    for path in ["alice/lib", "alice/more"] {
        create_project(&f.app, path).await;
        set_owner(&f.state, path, &f.alice).await;
        set_visibility(&f.state, path, Private).await;
    }
    let trunk = p.h.configure(1, "a1", "[app]\n", None).await;
    p.h.run().await;
    let (number, commit) = p.propose(&f.carol, &trunk, (2, "a2"), &["KEY"]).await;
    p.pin(&commit, "alice/lib").await;
    let other = p.h.r.enroll(false).await;
    let job = p.h.r.start(&other).await;
    p.h.execute(&other, job, &p.h.vm).await;
    let (id, inputs) = p.waiting().await.unwrap();
    assert_eq!(inputs, "alice/lib");
    p.publish(id, "alice/lib").await;
    let first = p.preview(number).await;

    // A runner that may have secrets sends it again.
    p.check_again().await;
    p.h.run().await;
    assert_eq!(p.waiting().await, None);
    assert_ne!(p.preview(number).await.id, first.id);
    p.starts(number, true).await;

    p.pin(&commit, "alice/more").await;
    p.h.sql("UPDATE site_deployments SET trusted_build = 0")
        .await;
    p.check_again().await;
    p.h.run().await;
    let (id, inputs) = p.waiting().await.unwrap();
    assert_eq!(inputs, "alice/more");
    p.publish(id, "alice/more").await;
    p.h.sql("UPDATE site_deployments SET trusted_build = 0")
        .await;
    p.check_again().await;
    p.h.run().await;
    assert_eq!(p.waiting().await, None);
    p.starts(number, true).await;
}

/// A maintainer deletes the secret after the try of the new version.
#[tokio::test]
async fn an_app_whose_secret_goes_during_its_job_stays_offline() {
    let p = Project::new("alice/during").await;
    let f = &p.h.r.f;
    let trunk = p.h.configure(1, "a1", "[app]\n", None).await;
    p.h.run().await;
    let old = p.production().await;
    p.save(LIVE, "KEY", "live-value").await;
    p.h.configure(2, "a2", &needs(&["KEY"]), Some(&trunk)).await;
    let gone = "CREATE TRIGGER gone AFTER INSERT ON site_deployments WHEN new.state = 'pending'
                BEGIN DELETE FROM project_app_secrets; END";
    p.h.sql(gone).await;
    p.h.run().await;
    assert!(p.h.apps.last().tried);
    let refusal = "Trunk asks for the secret `KEY`, which this project doesn't allow its app. A maintainer can \
                   allow it in the settings and then deploy trunk.";
    let failed = ("failed".to_owned(), refusal.to_owned());
    assert_eq!(p.h.deployments().await[0], failed);
    assert_eq!(p.production().await.id, old.id);
    assert_eq!(p.h.count("shelter_site_nars").await, 1);

    p.h.sql("DROP TRIGGER gone").await;
    p.save(LIVE, "KEY", "live-value").await;
    let deploy = f.post(&f.alice, "sites/deploy", json!({})).await;
    assert!(deploy.0.is_success(), "{deploy:?}");
    p.h.run().await;
    let vm = p.visit(&p.production().await).await;
    assert_eq!(vm.provided.files, files(&[("KEY", "live-value")]));
}

/// Who writes to the database still can't give an app the value of another environment or name.
#[tokio::test]
async fn the_value_of_a_secret_is_no_good_in_another_row() {
    let p = Project::new("alice/swapped").await;
    let f = &p.h.r.f;
    p.save(LIVE, "KEY", "live-value").await;
    p.save(TEST, "KEY", "test-value").await;
    p.save(TEST, "OTHER", "other-value").await;
    let trunk = p.h.configure(1, "a1", "[app]\n", None).await;
    let (number, _) = p.propose(&f.carol, &trunk, (2, "a2"), &["KEY"]).await;
    p.h.run().await;
    let app = p.preview(number).await;
    let version = Version::Deployment {
        id: app.id,
        preview: true,
    };
    let take =
        async || app_access::take(&f.state.db, &f.state.secrets, &app.app, &version, false).await;
    let taken = take().await.unwrap().unwrap();
    assert_eq!(taken.provided.files, p.expected(true));
    for from in ["environment = 'production'", "name = 'OTHER'"] {
        let swap = format!(
            "UPDATE project_app_secrets
             SET ciphertext = (SELECT ciphertext FROM project_app_secrets WHERE {from})
             WHERE environment = 'preview' AND name = 'KEY'"
        );
        p.h.sql(&swap).await;
        assert!(take().await.is_err());
    }
}

const NOT_FROM_IT: &str =
    "This preview gets no preview data, as a runner built it that may not have it.\n";

/// As in production, it counts what the runner may have when its job ends.
#[tokio::test]
async fn a_preview_gets_secrets_only_if_its_builder_may_have_them() {
    let p = Project::new("alice/built").await;
    let (f, db) = (&p.h.r.f, &p.h.r.f.state.db);
    p.save(TEST, "KEY", "test-value").await;
    let trunk = p.h.configure(1, "a1", "[app]\n", None).await;
    p.h.run().await;
    // It serves all projects, so an admin has to say that it may have secrets.
    let other = p.h.r.enroll(false).await;
    let trust = async |trusted| {
        let set = ci_runners::set_runner_effects_trust(db, &other.runner.id, trusted).await;
        assert!(set.unwrap());
    };
    let build = async || {
        let job = p.h.r.start(&other).await;
        p.h.vm.calls();
        p.h.execute(&other, job, &p.h.vm).await;
        let mut calls = p.h.vm.calls();
        calls.retain(|call| call.starts_with("site "));
        calls
    };
    let (number, _) = p.propose(&f.carol, &trunk, (2, "a2"), &["KEY"]).await;
    assert_eq!(build().await, ["site app-2"]);
    let app = p.preview(number).await;
    let vm = p.visit(&app).await;
    assert_eq!(vm.provided.files, p.expected(false));
    assert!(!all_of(&vm).contains("test-value"));
    assert!(p.log(&app).contains(NOT_FROM_IT), "{}", p.log(&app));
    let given = async || {
        let rows = p.audit().await;
        rows.iter().filter(|row| row.action == "app_start").count()
    };
    assert_eq!(given().await, 0);

    // Trust says nothing of what it sent before, but the next check replaces that.
    trust(true).await;
    p.wait().await;
    assert!(vm.is_there());
    p.check_again().await;
    assert_eq!(build().await, ["site app-2"]);
    p.stops(&vm).await;
    let app = p.preview(number).await;
    let vm = p.visit(&app).await;
    assert_eq!(vm.provided.files, p.expected(true));
    assert!(!p.log(&app).contains("no preview data"), "{}", p.log(&app));

    // What went online stays as it is when the runner loses the trust, as in production. What the runner says
    // from then on doesn't replace it.
    trust(false).await;
    p.check_again().await;
    assert_eq!(build().await, Vec::<String>::new());
    p.wait().await;
    assert!(vm.is_there());
    p.apps().restart(app.id);
    p.stops(&vm).await;
    assert_eq!(p.preview(number).await.id, app.id);
    let vm = p.visit(&app).await;
    assert_eq!(vm.provided.files, p.expected(true));

    // It loses the trust between its upload and the end of its job.
    trust(true).await;
    let (number, _) = p.propose(&f.carol, &trunk, (3, "a3"), &["KEY"]).await;
    let job = p.h.r.start(&other).await;
    let dir = shelter_testing::temp_dir();
    let closure = dir.path().join("closure");
    std::fs::write(&closure, app_closure("app-3")).unwrap();
    let client = p.h.r.client(&other);
    let sent = client.upload_file(&job, RunnerFileKind::Site, SITE_FILE, &closure);
    sent.await.unwrap();
    trust(false).await;
    let mut result = passed(&apps().manifests["a3"]);
    result.site = Some(SiteExport::Sent {
        store_path: output_of(&drv("app-3")),
    });
    client.complete(&job, &result).await.unwrap();
    let late = p.visit(&p.preview(number).await).await;
    assert_eq!(late.provided.files, p.expected(false));

    // The runner of the project itself needs no word of an admin.
    let (number, _) = p.propose(&f.carol, &trunk, (4, "a4"), &["KEY"]).await;
    p.h.run().await;
    p.apps().restart(app.id);
    p.stops(&vm).await;
    let own = p.visit(&p.preview(number).await).await;
    assert_eq!(own.provided.files, p.expected(true));
}

#[tokio::test]
async fn an_app_starts_only_after_the_audit_log_says_what_it_gets() {
    let p = Project::new("alice/audited").await;
    let (f, db) = (&p.h.r.f, &p.h.r.f.state.db);
    p.save(LIVE, "KEY", "first").await;
    p.save(LIVE, "UNUSED", "unused").await;
    let trunk = p.h.configure(1, "a1", &needs(&["KEY"]), None).await;
    p.h.run().await;
    let app = p.production().await;
    let starts = p.h.apps.starts();
    for write in [
        "INSERT ON secret_audit_events",
        "UPDATE ON secret_audit_events",
    ] {
        // The try has the row of today.
        if write.starts_with("INSERT") {
            p.h.sql("UPDATE secret_audit_events SET created_at = '2020-01-01 00:00:00 +00:00'")
                .await;
        }
        refuse(db, write).await;
        let failed = p.open(&app).await;
        assert!(
            matches!(failed, Err(Unavailable::Failed { .. })),
            "{failed:?}"
        );
        accept(db).await;
        assert_eq!(p.h.apps.starts(), starts);
        assert!(p.log(&app).ends_with("Shelter could not start the app.\n"));
        p.apps().restart(app.id);
        p.visit(&app).await;
        p.apps().restart(app.id);
        p.h.all_stop().await;
        p.h.apps.vms.lock().truncate(starts);
    }

    // Many starts of a day are one row, for each version and environment.
    p.save(TEST, "KEY", "test").await;
    let (number, commit) = p.propose(&f.carol, &trunk, (2, "a2"), &["KEY"]).await;
    p.h.run().await;
    let preview = p.preview(number).await;
    let version = |app: &Deployed| Version::Deployment {
        id: app.id,
        preview: app.preview,
    };
    p.h.sql("DELETE FROM secret_audit_events").await;
    for _ in 0..100 {
        let taken = app_access::take(db, &f.state.secrets, &app.app, &version(&app), false).await;
        taken.unwrap().unwrap();
    }
    let taken = app_access::take(
        db,
        &f.state.secrets,
        &preview.app,
        &version(&preview),
        false,
    )
    .await;
    taken.unwrap().unwrap();
    let rows = p.audit().await;
    let rows: Vec<_> = (rows.iter())
        .map(|row| {
            assert_eq!(
                (&row.secret_id, &row.job_id, &row.actor_id),
                (&None, &None, &None)
            );
            let commit = row.commit_id.as_deref().unwrap();
            (
                &*row.secret_name,
                &*row.action,
                row.environment.unwrap(),
                commit,
                row.hit_count,
            )
        })
        .collect();
    let live = AppEnvironment::Production;
    let expected = [
        ("KEY", "app_start", live, &*trunk, 100),
        ("KEY", "app_start", AppEnvironment::Preview, &commit, 1),
    ];
    assert_eq!(rows, expected);
    // The next day has one of its own.
    p.h.sql("UPDATE secret_audit_events SET created_at = '2020-01-01 23:59:59 +00:00'")
        .await;
    p.visit(&app).await;
    assert_eq!(p.audit().await.len(), 3);
}

/// It holds the write lock, and the log has no limit.
#[tokio::test]
async fn a_start_reads_only_the_audit_log_of_today() {
    #[derive(sea_orm::FromQueryResult)]
    struct Step {
        detail: String,
    }
    let p = Project::new("alice/plan").await;
    let plan = format!("EXPLAIN QUERY PLAN {}", app_access::COUNT_MORE);
    let of = [""; 9].map(Into::into);
    let plan = Step::find_by_statement(statement(plan, of));
    let plan = plan.all(&p.h.r.f.state.db).await.unwrap();
    let plan: Vec<String> = plan.into_iter().map(|step| step.detail).collect();
    let [step] = &plan[..] else {
        panic!("{plan:?}");
    };
    assert!(step.contains("(project_id=? AND created_at>?)"), "{step}");
}

#[tokio::test]
async fn the_audit_log_has_who_changed_a_secret() {
    let p = Project::new("alice/changes").await;
    let (f, db) = (&p.h.r.f, &p.h.r.f.state.db);
    p.save(LIVE, "KEY", "first").await;
    p.save(LIVE, "KEY", "second").await;
    p.delete(LIVE, "KEY").await;
    let effect = |value: &str| {
        json!({
            "name": "TOKEN", "kind": "file", "headerName": null, "allowedHosts": [], "availability": null,
            "value": value, "dryRunValue": null,
        })
    };
    for value in ["one", "two"] {
        let saved = f.post(&f.dave, "secrets", effect(value)).await;
        saved.expect(StatusCode::CREATED);
    }
    let deleted = f.remove(&f.dave, "secrets/TOKEN").await;
    deleted.expect(StatusCode::NO_CONTENT);
    let audit = f.get(&f.alice, "secrets/audit").await.ok();
    let mut audit: Vec<Value> = audit.as_array().unwrap().clone();
    audit.reverse();
    let rows: Vec<Value> = (audit.iter())
        .map(|row| json!([row["name"], row["action"], row["environment"], row["actor"]]))
        .collect();
    let expected = [
        json!(["KEY", "secret_set", "production", "alice"]),
        json!(["KEY", "secret_replaced", "production", "alice"]),
        json!(["KEY", "secret_deleted", "production", "alice"]),
        json!(["TOKEN", "secret_set", null, "dave"]),
        json!(["TOKEN", "secret_replaced", null, "dave"]),
        json!(["TOKEN", "secret_deleted", null, "dave"]),
    ];
    assert_eq!(rows, expected);

    // Without the row there is no change.
    p.save(TEST, "KEY", "kept").await;
    f.post(&f.dave, "secrets", effect("kept"))
        .await
        .expect(StatusCode::CREATED);
    let secrets = async || {
        let sql = "SELECT id || version || hex(ciphertext) FROM project_app_secrets
                   UNION ALL SELECT id || version || hex(ciphertext) FROM project_secrets";
        let rows: Vec<String> = column(db, sql, []).await.unwrap();
        rows
    };
    let before = secrets().await;
    refuse(db, "INSERT ON secret_audit_events").await;
    let secret = json!({
        "environment": TEST, "name": "KEY", "kind": "file", "headerName": null, "allowedHosts": [], "value": "new",
    });
    let failed = [
        p.try_save(secret).await,
        f.remove(&f.alice, "app-secrets/preview/KEY").await,
        f.post(&f.dave, "secrets", effect("new")).await,
        f.remove(&f.dave, "secrets/TOKEN").await,
    ];
    for (status, _) in failed {
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    }
    accept(db).await;
    assert_eq!(secrets().await, before);
}

#[tokio::test]
async fn an_http_secret_waits_for_apps_with_a_network() {
    let p = Project::new("alice/http").await;
    let f = &p.h.r.f;
    for environment in [LIVE, TEST] {
        p.save(environment, "KEY", "file-value").await;
        let http = json!({
            "environment": environment,
            "name": "STRIPE",
            "kind": "http_header",
            "headerName": null, "allowedHosts": ["API.stripe.com"],
            "value": "http-value",
        });
        let saved = p.try_save(http).await.expect(StatusCode::CREATED);
        assert_eq!(saved["headerName"], "authorization");
        assert_eq!(saved["allowedHosts"], json!(["api.stripe.com"]));
    }
    let trunk = p.h.configure(1, "a1", "[app]\n", None).await;
    let names = ["KEY", "STRIPE"];
    p.h.configure(2, "a2", &needs(&names), Some(&trunk)).await;
    let (number, _) = p.propose(&f.carol, &trunk, (3, "a3"), &names).await;
    p.h.run().await;
    let why = "This server gives apps no network.";
    assert_eq!(p.h.deployments().await[0].1, why);
    let preview = p.preview(number).await;
    let vm = p.visit(&preview).await;
    assert_eq!(vm.provided.files, files(&[("KEY", "file-value")]));
    let note = "This server gives apps no network. The app starts without STRIPE.\n";
    assert!(p.log(&preview).contains(note), "{}", p.log(&preview));
    let rows = p.audit().await;
    let started = rows.iter().filter(|row| row.action == "app_start");
    assert!(started.clone().count() > 0);
    assert!(started.clone().all(|row| row.secret_name == "KEY"));
}

#[tokio::test]
async fn an_app_can_not_print_its_secrets() {
    let p = Project::new("alice/prints").await;
    p.save(LIVE, "KEY", "hunter2-hunter2").await;
    p.h.apps.behave(Behaviour {
        prints: "key: hunter2-hunter2.\nlost",
        ends: Some(AppEnd::Exited(3)),
        ..Behaviour::default()
    });
    let first = p.h.configure(1, "a1", &needs(&["KEY"]), None).await;
    p.h.run().await;
    let reason = "SELECT reason FROM site_deployments";
    let reason: Option<String> = scalar(&p.h.r.f.state.db, reason, []).await.unwrap();
    let why = "The program ended with code 3 before it answered.\nkey: ***.\nlost";
    assert_eq!(reason.as_deref(), Some(why));
    p.h.apps.behave(Behaviour::default());
    p.h.configure(2, "a2", &needs(&["KEY"]), Some(&first)).await;
    p.h.run().await;
    let app = p.production().await;
    let vm = p.visit(&app).await;
    // The new value is masked as soon as the app has it, and the old one stays masked.
    vm.print("old hunter2-hunter2\n");
    p.save(LIVE, "KEY", "swordfish").await;
    p.stops(&vm).await;
    let vm = p.visit(&app).await;
    vm.print("new swordfish\n");
    vm.end(AppEnd::Exited(0));
    p.h.all_stop().await;
    let log = p.log(&app);
    assert!(
        log.contains("old ***\n") && log.contains("new ***\n"),
        "{log}"
    );
}

#[tokio::test]
async fn maintainers_save_the_secrets_of_apps() {
    let p = Project::new("alice/settings").await;
    let f = &p.h.r.f;
    let secret = |name: &str, kind: &str, value: &str| {
        let hosts = match kind {
            "file" => json!([]),
            _ => json!(["api.example.com"]),
        };
        json!({ "environment": TEST, "name": name, "kind": kind, "headerName": null, "allowedHosts": hosts, "value": value })
    };
    for user in [&f.bob, &f.carol] {
        let saved = f.post(user, "app-secrets", secret("A", "file", "x")).await;
        saved.refused(StatusCode::FORBIDDEN, "forbidden");
        let listed = f.get(user, "app-secrets").await;
        listed.refused(StatusCode::FORBIDDEN, "forbidden");
        let deleted = f.remove(user, "app-secrets/preview/A").await;
        deleted.refused(StatusCode::FORBIDDEN, "forbidden");
    }
    let refused = [
        (secret("PORT", "file", "x"), "bad_secret_name"),
        (secret("A-B", "file", "x"), "bad_secret_name"),
        (secret("A", "ssh_key", "x"), "bad_secret_kind"),
        (secret("A", "http_header", "x\ny"), "bad_secret_value"),
        (secret("A", "http_header", "schlüssel"), "bad_secret_value"),
        (secret("A", "file", ""), "bad_secret_value"),
    ];
    for (secret, code) in refused {
        let refused = p.try_save(secret).await;
        refused.refused(StatusCode::BAD_REQUEST, code);
    }
    let mut with_host = secret("A", "file", "x");
    with_host["allowedHosts"] = json!(["api.example.com"]);
    let refused = p.try_save(with_host).await;
    refused.refused(StatusCode::BAD_REQUEST, "hosts_not_enforced");

    // The secrets of an environment have 16 KiB together.
    let kib = |count: usize| "x".repeat(count << 10);
    for environment in [LIVE, TEST] {
        p.save(environment, "A", &kib(10)).await;
        p.save(environment, "B", &kib(6)).await;
    }
    for (name, value) in [("B", format!("{}x", kib(6))), ("C", "x".to_owned())] {
        let refused = p.try_save(secret(name, "file", &value)).await;
        let refused = refused.refused(StatusCode::BAD_REQUEST, "secrets_too_large");
        let text = "The secrets of previews can have at most 16 KiB together.";
        assert_eq!(refused["message"], text);
    }
    // As the log is searched for the value of an HTTP secret, too.
    let http = p.try_save(secret("C", "http_header", "x")).await;
    http.refused(StatusCode::BAD_REQUEST, "secrets_too_large");
    p.save(TEST, "B", "xxxx").await;
    let http = p.try_save(secret("C", "http_header", "x")).await;
    http.expect(StatusCode::CREATED);
    p.save(LIVE, "A", "xxxx").await;

    // 32 names, each in one environment or both.
    for index in 3..32 {
        p.save(LIVE, &format!("N{index}"), "xxxx").await;
    }
    let refused = p.try_save(secret("MORE", "file", "xxxx")).await;
    refused.refused(StatusCode::BAD_REQUEST, "too_many_secrets");
    p.save(TEST, "N31", "xxxx").await;
    let listed = f.get(&f.alice, "app-secrets").await.ok();
    let listed = listed.as_array().unwrap();
    assert_eq!(listed.len(), 2 + 3 + 29 + 1);
    let of_b: Vec<_> = (listed.iter())
        .filter(|secret| secret["name"] == "B")
        .map(|secret| (&secret["environment"], &secret["version"]))
        .collect();
    assert_eq!(of_b, [(&json!(TEST), &json!(2)), (&json!(LIVE), &json!(1))]);
    let deleted = f.remove(&f.alice, "app-secrets/preview/NONE").await;
    deleted.refused(StatusCode::NOT_FOUND, "secret_not_found");
    let deleted = f.remove(&f.alice, "app-secrets/previews/A").await;
    deleted.refused(StatusCode::NOT_FOUND, "secret_not_found");

    // They stay, and can be deleted, on a server that runs no apps.
    let mut state = f.state.clone();
    state.apps = None;
    let secret: app_access::UpsertAppSecret =
        serde_json::from_value(secret("A", "file", "xxxx")).unwrap();
    assert!(!format!("{secret:?}").contains("xxxx"));
    let saved = app_access::upsert(&state, &f.alice.user, f.path, secret).await;
    assert_eq!(saved.unwrap_err().code, "no_apps");
    let environment = AppEnvironment::Preview;
    let deleted = app_access::delete(&state, &f.alice.user, f.path, environment, "A").await;
    assert!(deleted.unwrap());
}

/// The file `KEY` is in `KEY_FILE`, and the HTTP secret `KEY_FILE` would be there, too.
#[tokio::test]
async fn no_two_secrets_want_the_same_variable() {
    let p = Project::new("alice/variables").await;
    let http = |environment: &str, name: &str| {
        json!({
            "environment": environment, "name": name, "kind": "http_header", "headerName": null,
            "allowedHosts": ["api.example.com"], "value": "http-value",
        })
    };
    let file = |environment: &str, name: &str| {
        json!({
            "environment": environment, "name": name, "kind": "file", "headerName": null,
            "allowedHosts": [], "value": "file-value",
        })
    };
    let (saved, taken) = (StatusCode::CREATED, StatusCode::BAD_REQUEST);
    p.try_save(file(TEST, "KEY")).await.expect(saved);
    let refused = p.try_save(http(TEST, "KEY_FILE")).await;
    refused.refused(taken, "secret_name_taken");
    // Each environment is apart, and a file has its own variable.
    p.try_save(http(LIVE, "KEY_FILE")).await.expect(saved);
    p.try_save(file(TEST, "KEY_FILE")).await.expect(saved);
    let refused = p.try_save(file(LIVE, "KEY")).await;
    refused.refused(taken, "secret_name_taken");
    // Nor by changing what one is.
    let refused = p.try_save(http(TEST, "KEY_FILE")).await;
    refused.refused(taken, "secret_name_taken");
    p.try_save(http(TEST, "KEY")).await.expect(saved);
    p.try_save(http(TEST, "KEY_FILE")).await.expect(saved);
}

/// With secrets of apps alone, too, a lost key is an error and not a reason for a new one.
#[tokio::test]
async fn the_secrets_of_apps_need_the_key() {
    let p = Project::new("alice/key").await;
    p.save(TEST, "KEY", "test-value").await;
    let db = &p.h.r.f.state.db;
    let row = project_app_secret::Entity::find().one(db).await.unwrap();
    let row = row.unwrap();
    let plain = b"test-value";
    assert!(!(row.ciphertext.windows(plain.len())).any(|part| part == plain));

    let dir = shelter_testing::temp_dir();
    let key = dir.path().join("secrets.key");
    let error = async || {
        let opened = SecretVault::open(dir.path(), db).await;
        opened.err().unwrap().to_string()
    };
    let missing = error().await;
    assert!(missing.contains("is missing") && !key.exists(), "{missing}");
    std::fs::write(&key, format!("{}\n", "00".repeat(32))).unwrap();
    let other = error().await;
    assert!(other.contains("is another key"), "{other}");
    std::fs::write(&key, format!("{}\n", "07".repeat(32))).unwrap();
    SecretVault::open(dir.path(), db).await.unwrap();
}

/// A `shelter.toml` that names no secrets and hosts is stored as before, so its app doesn't deploy again.
#[test]
fn an_app_without_secrets_and_hosts_has_none_in_its_json() {
    let app = App {
        command: vec!["bin/app".into()],
        port: 8080,
        health: None,
        secrets: BTreeSet::new(),
        hosts: BTreeSet::new(),
        data: false,
        try_network: false,
    };
    let old = json!({ "command": ["bin/app"], "port": 8080, "health": null });
    assert_eq!(json!(app), old);
    assert_eq!(serde_json::from_value::<App>(old).unwrap(), app);
}
