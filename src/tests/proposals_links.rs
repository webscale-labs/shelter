//! Links between proposals and the merge gate of their dependencies
//! ([`crate::server::proposals::links`]).

use std::collections::BTreeSet;
use std::ops::Deref;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use prost::Message as _;
use sea_orm::{ActiveModelTrait, ActiveValue::Set, ConnectionTrait, EntityTrait};
use serde_json::{Value, json};
use shelter_proto::pb;
use treat::axum::http::StatusCode;

use super::fixture::ProjectFixture;
use super::objects::{Objects, change};
use super::{TestUser, call, code, project_uri, update};
use crate::server::db;
use crate::server::entities::{project, proposal_link, user};
use crate::server::enums::{ProjectRole, ProjectVisibility, ProposalLinkKind};
use crate::server::projects;
use crate::server::proposals::merge::hooks;
use crate::server::proposals::service::{self, ProposalFilter, ProposalSort};
use crate::server::query::statement;
use crate::server::storage::ProjectPath;

pub(super) const WEB: &str = "alice/web";
pub(super) const API: &str = "bob/api";
/// The bookmarks of [`Fixture::open`], one per proposal.
const BOOKMARKS: u8 = 6;

/// Two projects on one server that merge without approvals: `web` of alice and `api` of bob.
/// Each has the bookmarks `p1`, `p2`, …, with one change each, and `stack` with the changes 21
/// and 22, on `main`.
pub(super) struct Fixture {
    web: ProjectFixture,
    pub(super) api: &'static str,
}

impl Deref for Fixture {
    type Target = ProjectFixture;

    fn deref(&self) -> &ProjectFixture {
        &self.web
    }
}

impl Fixture {
    pub(super) async fn new(web: &'static str, api: &'static str) -> Self {
        let web = ProjectFixture::new(web).await;
        super::create_project(&web.app, api).await;
        super::set_owner(&web.state, api, &web.bob).await;
        for path in [web.path, api] {
            let row = projects::find_by_path(&web.state.db, path)
                .await
                .unwrap()
                .unwrap();
            project::ActiveModel {
                trunk_merge_approvals_required: Set(0),
                ..row.into()
            }
            .update(&web.state.db)
            .await
            .unwrap();
            let mut objects = Objects::new();
            let trunk = objects.commit_files(1, &[], "trunk", &[("a.txt", "a\n")]);
            let mut updates = vec![update("main", None, Some(&trunk))];
            for n in 1..=BOOKMARKS {
                let file = format!("p{n}.txt");
                let files = [("a.txt", "a\n"), (file.as_str(), "p\n")];
                let head = objects.commit_files(10 + n, &[&trunk], "p", &files);
                updates.push(update(&format!("p{n}"), None, Some(&head)));
            }
            let files = [("a.txt", "a\n"), ("s.txt", "1\n")];
            let first = objects.commit_files(21, &[&trunk], "s1", &files);
            let files = [("a.txt", "a\n"), ("s.txt", "2\n")];
            let second = objects.commit_files(22, &[&first], "s2", &files);
            updates.push(update("stack", None, Some(&second)));
            super::push_pack(&web.app, path, objects.finish(), updates).await;
        }
        Self { web, api }
    }

    pub(super) async fn at(
        &self,
        path: &str,
        caller: &TestUser,
        method: &str,
        resource: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let reply = super::rest(&self.app, caller, method, path, resource, &[], body).await;
        (reply.status, reply.json())
    }

    /// Opens the proposal `#n` of the project at `path` from its bookmark `pN`, by `author`.
    pub(super) async fn open(&self, path: &str, author: &TestUser, n: u8) {
        let body = json!({ "title": format!("P{n} of {path}"), "source": { "bookmark": format!("p{n}") } });
        let (status, detail) = self.at(path, author, "POST", "proposals", Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{detail}");
        assert_eq!(detail["proposal"]["number"], n);
    }

    /// Opens a proposal of `stack` in the project at `path` by `author`, with a merge group for
    /// each of its two changes.
    pub(super) async fn open_stack(&self, path: &str, author: &TestUser) {
        let body = json!({
            "title": format!("Stack of {path}"),
            "source": { "bookmark": "stack" },
            "cuts": [change(21)],
        });
        let (status, detail) = self.at(path, author, "POST", "proposals", Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{detail}");
        assert_eq!(detail["groups"].as_array().unwrap().len(), 2);
    }

    /// Links proposal `#number` of the project at `path` to `to` as `caller`.
    async fn link(
        &self,
        path: &str,
        caller: &TestUser,
        number: u8,
        to: &str,
        kind: &str,
    ) -> (StatusCode, Value) {
        let body = json!({ "to": to, "kind": kind });
        let resource = format!("proposals/{number}/links");
        self.at(path, caller, "POST", &resource, Some(body)).await
    }

    /// Like [`Self::link`] as dave (a server admin); the link must be accepted.
    pub(super) async fn linked(&self, path: &str, number: u8, to: &str, kind: &str) {
        let (status, body) = self.link(path, &self.dave, number, to, kind).await;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "{path}#{number} -> {to}: {body}"
        );
    }

    /// Removes the link from proposal `#number` of the project at `path` to `to`
    /// (`owner/name/N`) as `caller`.
    pub(super) async fn unlink(
        &self,
        path: &str,
        caller: &TestUser,
        number: u8,
        to: &str,
    ) -> (StatusCode, Value) {
        let resource = format!("proposals/{number}/links/{to}");
        self.at(path, caller, "DELETE", &resource, None).await
    }

    /// The links of proposal `#number` as `(outgoing, incoming)`, each `kind path#N`.
    async fn links(&self, path: &str, number: u8) -> (Vec<String>, Vec<String>) {
        let resource = format!("proposals/{number}/links");
        let (status, links) = self.at(path, &self.carol, "GET", &resource, None).await;
        assert_eq!(status, StatusCode::OK, "{links}");
        (names(&links["outgoing"]), names(&links["incoming"]))
    }

    /// Moves proposal `#number` to `state` as dave.
    pub(super) async fn set_state(&self, path: &str, number: u8, state: &str) {
        let resource = format!("proposals/{number}");
        let body = json!({ "state": state });
        let (status, detail) = self
            .at(path, &self.dave, "PATCH", &resource, Some(body))
            .await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        assert_eq!(detail["proposal"]["state"], state);
    }

    pub(super) async fn detail(&self, path: &str, number: u8) -> Value {
        let resource = format!("proposals/{number}");
        let (status, detail) = self.at(path, &self.dave, "GET", &resource, None).await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        detail
    }

    /// Merges the next group of proposal `#number` as dave.
    async fn merge(&self, path: &str, number: u8) -> (StatusCode, Value) {
        self.merge_groups(path, number, 1, false).await
    }

    /// Merges the next `groups` groups of proposal `#number` as dave, or plans to (`dry_run`).
    async fn merge_groups(
        &self,
        path: &str,
        number: u8,
        groups: u8,
        dry_run: bool,
    ) -> (StatusCode, Value) {
        let head = self.detail(path, number).await["proposal"]["head_commit_id"].clone();
        let resource = format!("proposals/{number}/merge");
        let query: &[_] = if dry_run { &[("dry_run", "true")] } else { &[] };
        let body = json!({ "head_commit_id": head, "groups": groups });
        let reply = super::rest(
            &self.app,
            &self.dave,
            "POST",
            path,
            &resource,
            query,
            Some(body),
        )
        .await;
        (reply.status, reply.json())
    }

    /// Merges the next group of proposal `#number`, which must work.
    pub(super) async fn merged(&self, path: &str, number: u8) {
        let (status, body) = self.merge(path, number).await;
        assert_eq!(status, StatusCode::OK, "{path}#{number}: {body}");
    }

    /// Asserts that a merge and a preview of proposal `#number` are refused for the unmerged
    /// dependencies `unmerged`, as is the first group the detail shows.
    async fn assert_blocked(&self, path: &str, number: u8, unmerged: &Value) {
        for dry_run in [true, false] {
            let (status, body) = self.merge_groups(path, number, 1, dry_run).await;
            assert_eq!(
                (status, code(&body)),
                (StatusCode::CONFLICT, "not_mergeable"),
                "{body}"
            );
            let gate = &body["details"]["groups"][0]["dependencies"];
            assert_eq!(gate["satisfied"], false);
            assert_eq!(gate["unmerged"], *unmerged);
            for dependency in unmerged.as_array().unwrap() {
                let named = format!(
                    "{}#{} ({})",
                    dependency["path"].as_str().unwrap(),
                    dependency["number"],
                    dependency["state"].as_str().unwrap()
                );
                let message = body["message"].as_str().unwrap();
                assert!(message.contains(&named), "{message}");
            }
        }
        let detail = self.detail(path, number).await;
        assert_eq!(detail["proposal"]["next_group_mergeable"], false);
        let gates = &detail["groups"][0]["gates"];
        assert_eq!(gates["mergeable"], false);
        assert_eq!(gates["dependencies"]["unmerged"], *unmerged);
    }

    /// The `(kind, payload, actor)` of the link events on a proposal's timeline.
    async fn link_events(&self, path: &str, number: u8) -> Vec<(String, Value, String)> {
        let resource = format!("proposals/{number}/timeline");
        let (status, timeline) = self.at(path, &self.carol, "GET", &resource, None).await;
        assert_eq!(status, StatusCode::OK, "{timeline}");
        let text = |value: &Value| value.as_str().unwrap().to_owned();
        (timeline["items"].as_array().unwrap().iter())
            .filter(|item| item["kind"] == "event")
            .filter(|item| text(&item["event"]["kind"]).starts_with("link_"))
            .map(|item| {
                let payload = serde_json::from_str(&text(&item["event"]["payload"])).unwrap();
                (text(&item["event"]["kind"]), payload, text(&item["actor"]))
            })
            .collect()
    }

    /// The live stamps of both projects.
    fn stamps(&self) -> [i64; 2] {
        [self.path, self.api].map(|path| self.state.live.stamp(path))
    }
}

/// A list of links, each as `kind path#N`.
fn names(links: &Value) -> Vec<String> {
    (links.as_array().unwrap().iter())
        .map(|link| {
            let text = |name: &str| link[name].as_str().unwrap();
            format!("{} {}#{}", text("kind"), text("path"), link["number"])
        })
        .collect()
}

/// Asserts that a request failed with `status` and `code`.
#[track_caller]
pub(super) fn assert_refused(
    (status, body): (StatusCode, Value),
    expected: StatusCode,
    expected_code: &str,
) {
    assert_eq!((status, code(&body)), (expected, expected_code), "{body}");
}

#[tokio::test]
async fn links_show_at_both_ends_until_the_linking_side_removes_them() {
    let f = Fixture::new(WEB, API).await;
    f.open(WEB, &f.alice, 1).await;
    f.open(WEB, &f.alice, 2).await;
    f.open(API, &f.bob, 1).await;

    let before = f.stamps();
    let (status, links) = f.link(WEB, &f.alice, 1, "#2", "related").await;
    assert_eq!(status, StatusCode::CREATED, "{links}");
    assert_eq!(names(&links["outgoing"]), ["related alice/web#2"]);
    let (status, links) = f.link(WEB, &f.alice, 1, "bob/api#1", "depends_on").await;
    assert_eq!(status, StatusCode::CREATED, "{links}");
    // Dependencies come first.
    let expected = json!({
        "kind": "depends_on",
        "path": API,
        "number": 1,
        "title": "P1 of bob/api",
        "state": "open",
        "checks": null,
    });
    assert_eq!(links["outgoing"][0], expected);
    assert_eq!(
        names(&links["outgoing"]),
        ["depends_on bob/api#1", "related alice/web#2"]
    );
    assert_eq!(links["incoming"], json!([]));
    let added = f.stamps();
    assert!(
        added[0] > before[0] && added[1] > before[1],
        "{before:?} {added:?}"
    );

    assert_eq!(
        f.links(API, 1).await,
        (vec![], vec!["depends_on alice/web#1".to_owned()])
    );
    assert_eq!(
        f.links(WEB, 2).await,
        (vec![], vec!["related alice/web#1".to_owned()])
    );

    // The link belongs to web#1: api#1 has none to remove, though its author asks.
    let refused = f.unlink(API, &f.bob, 1, "alice/web/1").await;
    assert_refused(refused, StatusCode::NOT_FOUND, "link_not_found");

    let (status, links) = f.unlink(WEB, &f.alice, 1, "bob/api/1").await;
    assert_eq!(status, StatusCode::OK, "{links}");
    assert_eq!(names(&links["outgoing"]), ["related alice/web#2"]);
    let removed = f.stamps();
    assert!(
        removed[0] > added[0] && removed[1] > added[1],
        "{added:?} {removed:?}"
    );
    assert_eq!(f.links(API, 1).await, (vec![], vec![]));
    let refused = f.unlink(WEB, &f.alice, 1, "bob/api/1").await;
    assert_refused(refused, StatusCode::NOT_FOUND, "link_not_found");

    // Only the linking proposal's timeline tells of it.
    let event = |event: &str, kind: &str, path: &str, number: u8| {
        let payload = json!({ "kind": kind, "path": path, "number": number });
        (event.to_owned(), payload, "alice".to_owned())
    };
    assert_eq!(
        f.link_events(WEB, 1).await,
        [
            event("link_added", "related", WEB, 2),
            event("link_added", "depends_on", API, 1),
            event("link_removed", "depends_on", API, 1),
        ]
    );
    assert!(f.link_events(API, 1).await.is_empty());
}

/// alice's `web#1` depends on bob's `api#1` and relates to `api#2`; `api#1` depends on `web#2`.
/// Then `api` becomes private, and alice can't read it.
#[tokio::test]
async fn links_into_a_private_project_reveal_nothing_of_it() {
    let f = Fixture::new(WEB, API).await;
    for number in [1, 2] {
        f.open(WEB, &f.alice, number).await;
        f.open(API, &f.bob, number).await;
    }
    f.linked(WEB, 1, "bob/api#1", "depends_on").await;
    f.linked(WEB, 1, "bob/api#2", "related").await;
    f.linked(API, 1, "alice/web#2", "depends_on").await;
    let mut row = super::project_row(&f.state, API).await;
    row.visibility = Set(ProjectVisibility::Private);
    row.update(&f.state.db).await.unwrap();

    // Nothing that alice can ask for names the project or its proposals, but an admin sees them.
    let head = f.detail(WEB, 1).await["proposal"]["head_commit_id"].clone();
    let merge = json!({ "head_commit_id": head });
    let dry_run: &[_] = &[("dry_run", "true")];
    let answers = async |caller: &TestUser| {
        let mut answers = Vec::new();
        for (method, resource, query, body) in [
            ("GET", "proposals", &[][..], None),
            ("GET", "proposals/1", &[], None),
            ("GET", "proposals/1/links", &[], None),
            ("GET", "proposals/2/links", &[], None),
            ("GET", "proposals/1/timeline", &[], None),
            ("POST", "proposals/1/merge", dry_run, Some(merge.clone())),
            ("POST", "proposals/1/merge-set", dry_run, None),
            (
                "POST",
                "proposals/1/merge-set",
                &[],
                Some(json!({ "proposals": [
                { "path": WEB, "number": 1, "head_commit_id": head },
            ] })),
            ),
        ] {
            let reply = super::rest(&f.app, caller, method, WEB, resource, query, body).await;
            answers.push((resource, reply.json()));
        }
        answers
    };
    for (resource, answer) in answers(&f.alice).await {
        let text = answer.to_string();
        assert!(
            !text.contains("bob/api") && !text.contains(" of bob"),
            "{resource}: {text}"
        );
    }
    let seen = answers(&f.dave).await;
    for index in [1, 2, 3, 4, 5, 6] {
        let (resource, answer) = &seen[index];
        assert!(
            answer.to_string().contains("bob/api"),
            "{resource}: {answer}"
        );
    }

    let links = async |caller: &TestUser| {
        let (status, links) = f.at(WEB, caller, "GET", "proposals/1/links", None).await;
        assert_eq!(status, StatusCode::OK, "{links}");
        links
    };
    let hidden =
        json!({ "outgoing": [], "incoming": [], "hidden": { "depends_on": 1, "related": 1 } });
    assert_eq!(links(&f.alice).await, hidden);
    assert_eq!(
        links(&f.dave).await["hidden"],
        json!({ "depends_on": 0, "related": 0 })
    );

    // The dependency still blocks, and the plan ends at it, without what only it needs.
    let (status, refused) = f
        .at(
            WEB,
            &f.alice,
            "POST",
            "proposals/1/merge",
            Some(merge.clone()),
        )
        .await;
    assert_eq!(
        (status, code(&refused)),
        (StatusCode::CONFLICT, "not_mergeable")
    );
    let message = refused["message"].as_str().unwrap();
    assert!(
        message.ends_with("not merged: one in a private project"),
        "{message}"
    );
    let gate = &refused["details"]["groups"][0]["dependencies"];
    assert_eq!(
        *gate,
        json!({ "unmerged": [], "hidden": 1, "satisfied": false })
    );
    let plan = super::rest(
        &f.app,
        &f.alice,
        "POST",
        WEB,
        "proposals/1/merge-set",
        dry_run,
        None,
    );
    let plan = plan.await.json();
    assert_eq!(plan["ready"], false, "{plan}");
    let planned: Vec<_> = (plan["proposals"].as_array().unwrap().iter())
        .map(|proposal| {
            (
                proposal["path"].as_str().unwrap(),
                proposal["number"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(planned, [(WEB, 1)]);

    // Existing links, a cycle, and existing or missing proposals all answer like no project.
    for number in ["1", "2", "99"] {
        for kind in ["depends_on", "related"] {
            let refused = f
                .link(WEB, &f.alice, 2, &format!("bob/api#{number}"), kind)
                .await;
            assert_refused(refused, StatusCode::NOT_FOUND, "project_not_found");
        }
        let refused = f
            .unlink(WEB, &f.alice, 1, &format!("bob/api/{number}"))
            .await;
        assert_refused(refused, StatusCode::NOT_FOUND, "project_not_found");
    }

    // Who may edit the proposal can still get rid of the links, one kind at a time.
    let remove = async |caller: &TestUser, kind: &str| {
        let resource = format!("proposals/1/links/hidden/{kind}");
        f.at(WEB, caller, "DELETE", &resource, None).await
    };
    assert_refused(
        remove(&f.carol, "depends_on").await,
        StatusCode::FORBIDDEN,
        "not_allowed",
    );
    assert_refused(
        remove(&f.alice, "other").await,
        StatusCode::BAD_REQUEST,
        "bad_link_kind",
    );
    // An admin sees the links, so none is hidden from them.
    assert_refused(
        remove(&f.dave, "depends_on").await,
        StatusCode::NOT_FOUND,
        "link_not_found",
    );
    let (status, left) = remove(&f.alice, "depends_on").await;
    assert_eq!(status, StatusCode::OK, "{left}");
    assert_eq!(left["hidden"], json!({ "depends_on": 0, "related": 1 }));
    assert_refused(
        remove(&f.alice, "depends_on").await,
        StatusCode::NOT_FOUND,
        "link_not_found",
    );
    assert_eq!(
        links(&f.dave).await["outgoing"].as_array().unwrap().len(),
        1
    );
    let events = f.link_events(WEB, 1).await;
    let (event, payload, actor) = events.last().unwrap();
    assert_eq!((event.as_str(), actor.as_str()), ("link_removed", "alice"));
    // `link_events` reads as carol, an outsider like alice.
    assert_eq!(*payload, json!({ "kind": "depends_on" }));
    let (_, timeline) = f
        .at(WEB, &f.dave, "GET", "proposals/1/timeline", None)
        .await;
    let removed = (timeline["items"].as_array().unwrap().iter())
        .find(|item| item["event"]["kind"] == "link_removed")
        .unwrap();
    let payload: Value =
        serde_json::from_str(removed["event"]["payload"].as_str().unwrap()).unwrap();
    assert_eq!(
        payload,
        json!({ "kind": "depends_on", "path": API, "number": 1 })
    );
    let (status, merged) = f
        .at(WEB, &f.alice, "POST", "proposals/1/merge", Some(merge))
        .await;
    assert_eq!(status, StatusCode::OK, "{merged}");
}

#[tokio::test]
async fn links_show_the_check_of_the_latest_head() {
    let f = Fixture::new(WEB, API).await;
    f.open(WEB, &f.alice, 1).await;
    f.open(API, &f.bob, 1).await;
    f.open(API, &f.bob, 2).await;
    f.linked(WEB, 1, "bob/api#1", "depends_on").await;
    f.linked(WEB, 1, "bob/api#2", "related").await;
    f.linked(API, 1, "alice/web#1", "related").await;
    // Both ends show checks, each its own.
    let checks = async || {
        let (status, links) = f.at(WEB, &f.carol, "GET", "proposals/1/links", None).await;
        assert_eq!(status, StatusCode::OK, "{links}");
        assert_eq!(
            links["incoming"][0]["checks"],
            links["outgoing"][0]["checks"]
        );
        [0, 1].map(|index| links["outgoing"][index]["checks"].clone())
    };
    let run = async |number: u8, status: &str| {
        let head = f.detail(API, number).await["proposal"]["head_commit_id"].clone();
        let sql = "INSERT INTO proposal_ci_runs (proposal_id, commit_id, status)
             SELECT r.proposal_id, r.head_commit_id, ?2 FROM proposal_revisions r
             JOIN proposals q ON q.id = r.proposal_id JOIN work_items w ON w.id = q.work_item_id
             WHERE r.head_commit_id = ?1 AND w.scoped_id = ?3 AND w.project_id =
                 (SELECT id FROM projects WHERE path = 'bob/api')
             ON CONFLICT DO UPDATE SET status = excluded.status";
        let values = [
            head.as_str().unwrap().into(),
            status.into(),
            i32::from(number).into(),
        ];
        let done = f
            .state
            .db
            .execute_raw(statement(sql, values))
            .await
            .unwrap();
        assert_eq!(done.rows_affected(), 1);
    };
    run(1, "running").await;
    assert_eq!(checks().await, [json!("running"), Value::Null]);
    run(1, "failed").await;
    run(2, "timed_out").await;
    assert_eq!(checks().await, [json!("failed"), json!("timed_out")]);

    // A push makes a new head, which no check has covered.
    let head = f.detail(API, 1).await["proposal"]["head_commit_id"].clone();
    let head = hex::decode(head.as_str().unwrap()).unwrap().into();
    let base = f.detail(API, 1).await["proposal"]["base_commit_id"].clone();
    let base = hex::decode(base.as_str().unwrap()).unwrap().into();
    let mut objects = Objects::new();
    let files = [("a.txt", "a\n"), ("p1.txt", "again\n")];
    let pushed = objects.commit_files(11, &[&base], "p", &files);
    let updates = vec![update("p1", Some(&head), Some(&pushed))];
    super::push_pack(&f.app, API, objects.finish(), updates).await;
    assert_eq!(checks().await, [Value::Null, json!("timed_out")]);
}

#[tokio::test]
async fn references_must_name_an_existing_proposal() {
    let f = Fixture::new(WEB, API).await;
    f.open(WEB, &f.alice, 1).await;
    f.open(API, &f.bob, 1).await;
    for (to, status, code) in [
        ("", StatusCode::BAD_REQUEST, "bad_reference"),
        ("1", StatusCode::BAD_REQUEST, "bad_reference"),
        ("bob/api", StatusCode::BAD_REQUEST, "bad_reference"),
        ("bob/api#", StatusCode::BAD_REQUEST, "bad_reference"),
        ("bob/api#0", StatusCode::BAD_REQUEST, "bad_reference"),
        ("bob/api#+1", StatusCode::BAD_REQUEST, "bad_reference"),
        (
            "bob/api#99999999999",
            StatusCode::BAD_REQUEST,
            "bad_reference",
        ),
        ("api#1", StatusCode::BAD_REQUEST, "bad_project_path"),
        ("bob/../api#1", StatusCode::BAD_REQUEST, "bad_project_path"),
        ("bob/none#1", StatusCode::NOT_FOUND, "project_not_found"),
        ("bob/api#2", StatusCode::NOT_FOUND, "proposal_not_found"),
        ("#2", StatusCode::NOT_FOUND, "proposal_not_found"),
    ] {
        let (found, body) = f.link(WEB, &f.alice, 1, to, "depends_on").await;
        assert_eq!(
            (found, super::code(&body)),
            (status, code),
            "{to:?}: {body}"
        );
    }
    let refused = f.link(WEB, &f.alice, 1, "bob/api#1", "blocks").await;
    assert_refused(refused, StatusCode::BAD_REQUEST, "bad_json");
    assert_eq!(f.links(WEB, 1).await, (vec![], vec![]));
}

#[tokio::test]
async fn only_the_author_and_maintainers_of_the_linking_project_change_links() {
    let f = Fixture::new(WEB, API).await;
    let erin = super::user_with_token(&f.state, "erin", false).await;
    f.collaborate(&erin, ProjectRole::Contributor, false).await;
    let frank = super::user_with_token(&f.state, "frank", false).await;
    f.collaborate(&frank, ProjectRole::Maintainer, false).await;
    // Carol has no role in either project, but wrote web#1.
    f.open(WEB, &f.carol, 1).await;
    f.open(API, &f.bob, 1).await;

    // Bob owns the project linked to, which gives him no say.
    for caller in [&f.bob, &erin] {
        let refused = f.link(WEB, caller, 1, "bob/api#1", "depends_on").await;
        assert_refused(refused, StatusCode::FORBIDDEN, "not_allowed");
    }
    assert_eq!(f.links(WEB, 1).await, (vec![], vec![]));
    for caller in [&f.carol, &f.alice, &frank] {
        let (status, body) = f.link(WEB, caller, 1, "bob/api#1", "depends_on").await;
        assert_eq!(status, StatusCode::CREATED, "{}: {body}", caller.username);
        for refused in [&f.bob, &erin] {
            let refused = f.unlink(WEB, refused, 1, "bob/api/1").await;
            assert_refused(refused, StatusCode::FORBIDDEN, "not_allowed");
        }
        let (status, body) = f.unlink(WEB, caller, 1, "bob/api/1").await;
        assert_eq!(status, StatusCode::OK, "{}: {body}", caller.username);
    }
}

#[tokio::test]
async fn self_links_and_second_links_are_refused() {
    let f = Fixture::new(WEB, API).await;
    f.open(WEB, &f.alice, 1).await;
    f.open(API, &f.bob, 1).await;
    for kind in ["depends_on", "related"] {
        for to in ["#1", "alice/web#1"] {
            let refused = f.link(WEB, &f.alice, 1, to, kind).await;
            assert_refused(refused, StatusCode::BAD_REQUEST, "self_link");
        }
    }

    f.linked(WEB, 1, "bob/api#1", "related").await;
    // A pair has one link in a direction, whatever its kind; the first one stays as it is.
    for kind in ["related", "depends_on"] {
        let refused = f.link(WEB, &f.alice, 1, "bob/api#1", kind).await;
        assert_refused(refused, StatusCode::CONFLICT, "link_exists");
    }
    assert_eq!(
        f.links(WEB, 1).await,
        (vec!["related bob/api#1".to_owned()], vec![])
    );
    // The opposite direction is another link.
    f.linked(API, 1, "alice/web#1", "depends_on").await;
    assert_eq!(
        f.links(WEB, 1).await,
        (
            vec!["related bob/api#1".to_owned()],
            vec!["depends_on bob/api#1".to_owned()]
        )
    );
}

#[tokio::test]
async fn a_dependency_that_closes_a_cycle_is_refused() {
    let f = Fixture::new(WEB, API).await;
    f.open(WEB, &f.alice, 1).await;
    f.open(WEB, &f.alice, 2).await;
    f.open(API, &f.bob, 1).await;
    f.open(API, &f.bob, 2).await;

    // web#1 -> api#1 -> web#2, which must not depend on web#1.
    f.linked(WEB, 1, "bob/api#1", "depends_on").await;
    f.linked(API, 1, "alice/web#2", "depends_on").await;
    let refused = f.link(WEB, &f.alice, 2, "#1", "depends_on").await;
    assert_refused(refused, StatusCode::CONFLICT, "link_cycle");
    assert!(f.links(WEB, 2).await.0.is_empty());

    // A related link closes no cycle, and leads to none.
    f.linked(WEB, 2, "#1", "related").await;
    f.linked(API, 2, "alice/web#2", "related").await;
    f.linked(WEB, 2, "bob/api#2", "depends_on").await;

    // Without the link in the middle there is no cycle left to close.
    let (status, body) = f.unlink(API, &f.bob, 1, "alice/web/2").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = f.unlink(WEB, &f.alice, 2, "alice/web/1").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    f.linked(WEB, 2, "#1", "depends_on").await;
}

#[tokio::test]
async fn opposite_dependencies_added_at_once_cannot_both_succeed() {
    let f = Fixture::new(WEB, API).await;
    for n in 1..=BOOKMARKS {
        f.open(WEB, &f.alice, n).await;
        f.open(API, &f.bob, n).await;
        let (to_api, to_web) = (format!("bob/api#{n}"), format!("alice/web#{n}"));
        // The projects have a lock each, so only the transaction keeps these apart.
        let (web, api) = tokio::join!(
            f.link(WEB, &f.alice, n, &to_api, "depends_on"),
            f.link(API, &f.bob, n, &to_web, "depends_on"),
        );
        let refused = match (web.0, api.0) {
            (StatusCode::CREATED, _) => api,
            (_, StatusCode::CREATED) => web,
            _ => panic!("both were refused: {web:?} {api:?}"),
        };
        assert_refused(refused, StatusCode::CONFLICT, "link_cycle");
    }
}

#[tokio::test]
async fn merged_and_closed_proposals_keep_their_links() {
    let f = Fixture::new(WEB, API).await;
    f.open(API, &f.bob, 1).await;
    f.open(API, &f.bob, 2).await;
    for n in 1..=3 {
        f.open(WEB, &f.alice, n).await;
    }
    f.linked(WEB, 1, "bob/api#1", "related").await;
    f.linked(WEB, 2, "bob/api#1", "related").await;
    f.set_state(WEB, 1, "closed").await;
    let (status, body) = f.merge(WEB, 2).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for (n, code) in [(1, "proposal_closed"), (2, "proposal_merged")] {
        let refused = f.link(WEB, &f.alice, n, "bob/api#2", "related").await;
        assert_refused(refused, StatusCode::CONFLICT, code);
        let refused = f.unlink(WEB, &f.alice, n, "bob/api/1").await;
        assert_refused(refused, StatusCode::CONFLICT, code);
        assert_eq!(f.links(WEB, n).await.0, ["related bob/api#1"]);
    }
    // Others may still link to them.
    f.linked(WEB, 3, "#1", "depends_on").await;
    f.linked(API, 2, "alice/web#2", "depends_on").await;
}

#[tokio::test]
async fn a_link_waits_for_the_merge_of_its_proposal() {
    let (web, api) = ("alice/web-merging", "bob/api-merging");
    let f = Arc::new(Fixture::new(web, api).await);
    f.open(web, &f.alice, 1).await;
    f.open(api, &f.bob, 1).await;
    let (started, mut link) = tokio::sync::mpsc::unbounded_channel();
    let during = f.clone();
    hooks::BEFORE_PUBLISH.lock().insert(
        web.to_owned(),
        Box::new(move || {
            let (f, started) = (during.clone(), started.clone());
            Box::pin(async move {
                let mut link = tokio::spawn(async move {
                    f.link(web, &f.alice, 1, "bob/api-merging#1", "depends_on")
                        .await
                });
                let early = tokio::time::timeout(Duration::from_millis(300), &mut link).await;
                assert!(early.is_err(), "a link got into the merge: {early:?}");
                started.send(link).unwrap();
            })
        }),
    );
    let (status, body) = f.merge(web, 1).await;
    hooks::BEFORE_PUBLISH.lock().remove(web);
    assert_eq!(status, StatusCode::OK, "{body}");
    let refused = link.recv().await.unwrap().await.unwrap();
    assert_refused(refused, StatusCode::CONFLICT, "proposal_merged");
}

#[tokio::test]
async fn deleting_a_linked_project_removes_its_links() {
    let f = Fixture::new(WEB, API).await;
    f.open(WEB, &f.alice, 1).await;
    f.open(WEB, &f.alice, 2).await;
    f.open(API, &f.bob, 1).await;
    f.linked(WEB, 1, "bob/api#1", "depends_on").await;
    f.linked(API, 1, "alice/web#2", "depends_on").await;
    // The link outlives the account that made it.
    let frank = super::user_with_token(&f.state, "frank", false).await;
    f.collaborate(&frank, ProjectRole::Maintainer, false).await;
    let (status, body) = f.link(WEB, &frank, 1, "#2", "related").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    user::Entity::delete_by_id(frank.id.clone())
        .exec(&f.state.db)
        .await
        .unwrap();

    super::delete_project(&f.state, API).await;
    let links = proposal_link::Entity::find()
        .all(&f.state.db)
        .await
        .unwrap();
    assert_eq!(links.len(), 1, "{links:?}");
    assert_eq!(links[0].kind, ProposalLinkKind::Related);
    assert_eq!(links[0].created_by_id, None);
    assert_eq!(
        f.links(WEB, 1).await,
        (vec!["related alice/web#2".to_owned()], vec![])
    );
    assert_eq!(f.links(WEB, 2).await.1, ["related alice/web#1"]);
}

#[tokio::test]
async fn a_database_from_before_the_links_gets_their_table() {
    let f = Fixture::new(WEB, API).await;
    f.open(WEB, &f.alice, 1).await;
    f.open(API, &f.bob, 1).await;
    f.state
        .db
        .execute_raw(statement("DROP TABLE proposal_links", []))
        .await
        .unwrap();
    db::sync_schema(&f.state.db).await.unwrap();
    let indexed = f
        .state
        .db
        .query_all_raw(statement(
            "SELECT i.name FROM pragma_index_list('proposal_links') l
             JOIN pragma_index_info(l.name) i WHERE i.seqno = 0",
            [],
        ))
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.try_get("", "name").unwrap())
        .collect::<BTreeSet<String>>();
    // Both directions are looked up by an index, which deletions need too, also of a user.
    assert_eq!(
        indexed,
        ["created_by_id", "from_proposal_id", "to_proposal_id"]
            .map(str::to_owned)
            .into()
    );
    f.linked(WEB, 1, "bob/api#1", "depends_on").await;
    assert_eq!(f.links(API, 1).await.1, ["depends_on alice/web#1"]);
}

#[tokio::test]
async fn a_proposal_merges_only_after_its_dependencies() {
    let f = Fixture::new(WEB, API).await;
    f.open(WEB, &f.alice, 1).await;
    f.open(API, &f.bob, 1).await;
    f.open(API, &f.bob, 2).await;
    f.linked(WEB, 1, "bob/api#1", "depends_on").await;
    // Only for context, so it blocks nothing.
    f.linked(WEB, 1, "bob/api#2", "related").await;

    let unmerged = |state: &str| {
        json!([{
            "path": API,
            "number": 1,
            "title": "P1 of bob/api",
            "state": state,
            "merged_groups": 0,
        }])
    };
    f.assert_blocked(WEB, 1, &unmerged("open")).await;
    f.set_state(API, 1, "draft").await;
    f.assert_blocked(WEB, 1, &unmerged("draft")).await;
    // Closing it lands nothing.
    f.set_state(API, 1, "closed").await;
    f.assert_blocked(WEB, 1, &unmerged("closed")).await;
    f.set_state(API, 1, "open").await;

    // The dependency itself does not wait for its dependent.
    f.merged(API, 1).await;
    let detail = f.detail(WEB, 1).await;
    assert_eq!(detail["proposal"]["next_group_mergeable"], true);
    assert_eq!(
        detail["groups"][0]["gates"]["dependencies"],
        json!({ "unmerged": [], "hidden": 0, "satisfied": true })
    );
    f.merged(WEB, 1).await;
}

#[tokio::test]
async fn a_link_added_after_a_preview_blocks_until_it_is_removed() {
    let f = Fixture::new(WEB, API).await;
    f.open(WEB, &f.alice, 1).await;
    f.open(API, &f.bob, 1).await;
    f.open(API, &f.bob, 2).await;
    f.set_state(API, 2, "closed").await;
    let (status, plan) = f.merge_groups(WEB, 1, 1, true).await;
    assert_eq!(status, StatusCode::OK, "{plan}");

    f.linked(WEB, 1, "bob/api#2", "depends_on").await;
    f.linked(WEB, 1, "bob/api#1", "depends_on").await;
    let unmerged = |number: u8, state: &str| {
        json!({
            "path": API,
            "number": number,
            "title": format!("P{number} of bob/api"),
            "state": state,
            "merged_groups": 0,
        })
    };
    let (open, closed) = (unmerged(1, "open"), unmerged(2, "closed"));
    f.assert_blocked(WEB, 1, &json!([open, closed])).await;
    let (status, body) = f.unlink(WEB, &f.alice, 1, "bob/api/1").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    f.assert_blocked(WEB, 1, &json!([closed])).await;
    let (status, body) = f.unlink(WEB, &f.alice, 1, "bob/api/2").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    f.merged(WEB, 1).await;
}

#[tokio::test]
async fn a_dependency_blocks_every_group_until_its_last_one_lands() {
    let f = Fixture::new(WEB, API).await;
    f.open_stack(WEB, &f.alice).await;
    f.open_stack(API, &f.bob).await;
    f.linked(WEB, 1, "bob/api#1", "depends_on").await;

    for landed in 0..2 {
        let unmerged = json!([{
            "path": API,
            "number": 1,
            "title": "Stack of bob/api",
            "state": "open",
            "merged_groups": landed,
        }]);
        f.assert_blocked(WEB, 1, &unmerged).await;
        let detail = f.detail(WEB, 1).await;
        for group in detail["groups"].as_array().unwrap() {
            assert_eq!(group["gates"]["mergeable"], false);
            assert_eq!(group["gates"]["dependencies"]["unmerged"], unmerged);
        }
        // The dependencies block the second group themselves, not through the first one.
        assert_eq!(detail["groups"][1]["gates"]["blocked_above"], false);
        let (status, body) = f.merge_groups(WEB, 1, 2, false).await;
        assert_refused((status, body), StatusCode::CONFLICT, "not_mergeable");
        f.merged(API, 1).await;
    }
    assert_eq!(f.detail(API, 1).await["proposal"]["state"], "merged");
    let (status, body) = f.merge_groups(WEB, 1, 2, false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn ready_to_merge_leaves_out_blocked_proposals_and_pages_the_rest() {
    let f = Fixture::new(WEB, API).await;
    for n in 1..=6 {
        f.open(WEB, &f.alice, n).await;
    }
    f.open(API, &f.bob, 1).await;
    f.open(API, &f.bob, 2).await;
    f.merged(API, 2).await;
    f.linked(WEB, 2, "bob/api#1", "depends_on").await;
    f.linked(WEB, 5, "bob/api#1", "depends_on").await;
    f.linked(WEB, 4, "bob/api#2", "depends_on").await;
    f.linked(WEB, 6, "bob/api#1", "related").await;

    let path = ProjectPath::parse(WEB).unwrap();
    let list = async |ready_only, offset, limit| {
        let filter = ProposalFilter {
            sort: ProposalSort::Oldest,
            ready_only,
            offset,
            limit: Some(limit),
            ..ProposalFilter::default()
        };
        let page = service::list(&f.state, &f.dave, &path, filter)
            .await
            .unwrap();
        let ready: Vec<(i64, bool)> = (page.proposals.iter())
            .map(|proposal| (proposal.number, proposal.next_group_mergeable))
            .collect();
        (ready, page.more)
    };
    // Without the filter, each proposal of the page still has its own gate.
    let all = [
        (1, true),
        (2, false),
        (3, true),
        (4, true),
        (5, false),
        (6, true),
    ];
    assert_eq!(list(false, 0, 10).await, (all.to_vec(), false));
    assert_eq!(list(false, 4, 2).await, (all[4..].to_vec(), false));

    assert_eq!(list(true, 0, 2).await, (vec![(1, true), (3, true)], true));
    assert_eq!(list(true, 2, 2).await, (vec![(4, true), (6, true)], false));
    f.merged(API, 1).await;
    assert_eq!(list(true, 4, 2).await, (vec![(5, true), (6, true)], false));
}

#[tokio::test]
async fn linked_projects_refresh_when_a_proposal_lands_or_closes() {
    let f = Fixture::new(WEB, API).await;
    f.open(WEB, &f.alice, 1).await;
    for n in 1..=3 {
        f.open(API, &f.bob, n).await;
        f.linked(WEB, 1, &format!("bob/api#{n}"), "depends_on")
            .await;
    }
    let stamp = || f.state.live.stamp(WEB);
    // Reads touch nothing, so each change below shows by itself.
    let before = stamp();
    f.detail(WEB, 1).await;
    assert_eq!(stamp(), before);

    f.set_state(API, 1, "closed").await;
    let closed = stamp();
    assert!(closed > before);
    f.merged(API, 2).await;
    let merged = stamp();
    assert!(merged > closed);
    // A push that deletes the source bookmark closes the proposal through the indexer.
    let head = f.detail(API, 3).await["proposal"]["head_commit_id"].clone();
    let head = hex::decode(head.as_str().unwrap()).unwrap().into();
    let deletion = vec![update("p3", Some(&head), None)];
    super::push_pack(&f.app, API, Objects::new().finish(), deletion).await;
    assert_eq!(f.detail(API, 3).await["proposal"]["state"], "closed");
    let deleted = stamp();
    assert!(deleted > merged);

    // The pages of a dependency show the state of its dependents.
    let before = f.state.live.stamp(API);
    f.set_state(WEB, 1, "closed").await;
    assert!(f.state.live.stamp(API) > before);
}

#[tokio::test]
async fn linked_projects_refresh_when_a_title_changes_or_a_project_moves_or_goes() {
    let f = Fixture::new(WEB, API).await;
    f.open(WEB, &f.alice, 1).await;
    f.open(API, &f.bob, 1).await;
    f.open(API, &f.bob, 2).await;
    f.linked(WEB, 1, "bob/api#1", "depends_on").await;
    f.linked(API, 2, "alice/web#1", "related").await;
    let stamp = || f.state.live.stamp(WEB);
    let edit = async |body: Value| {
        let (status, body) = f.at(API, &f.bob, "PATCH", "proposals/1", Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    };

    let before = stamp();
    edit(json!({ "title": "P1 of bob/api", "body": "Links don't show this." })).await;
    assert_eq!(stamp(), before);
    edit(json!({ "title": "Another title" })).await;
    let titled = stamp();
    assert!(titled > before);

    let move_api = async |request: pb::UpdateProjectRequest| {
        let (status, body) =
            call(&f.app, "PATCH", &project_uri(API), request.encode_to_vec()).await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
    };
    move_api(pb::UpdateProjectRequest {
        description: Some("Links don't show this either.".into()),
        ..Default::default()
    })
    .await;
    assert_eq!(stamp(), titled);
    move_api(pb::UpdateProjectRequest {
        path: Some("bob/service".into()),
        ..Default::default()
    })
    .await;
    let moved = stamp();
    assert!(moved > titled);
    assert_eq!(
        f.links(WEB, 1).await,
        (
            vec!["depends_on bob/service#1".to_owned()],
            vec!["related bob/service#2".to_owned()]
        )
    );

    super::delete_project(&f.state, "bob/service").await;
    assert!(stamp() > moved);
    assert_eq!(
        f.detail(WEB, 1).await["proposal"]["next_group_mergeable"],
        true
    );
}

#[tokio::test]
async fn a_list_page_reads_all_dependencies_in_one_query() {
    let f = Fixture::new(WEB, API).await;
    f.open(API, &f.bob, 1).await;
    for n in 1..=BOOKMARKS {
        f.open(WEB, &f.alice, n).await;
        f.linked(WEB, n, "bob/api#1", "depends_on").await;
    }
    let queries = Arc::new(AtomicUsize::new(0));
    let mut state = f.state.clone();
    let counted = queries.clone();
    state.db.set_metric_callback(move |query| {
        if query.statement.sql.contains("proposal_links") {
            counted.fetch_add(1, Ordering::Relaxed);
        }
    });
    let path = ProjectPath::parse(WEB).unwrap();
    for ready_only in [false, true] {
        let filter = ProposalFilter {
            ready_only,
            ..ProposalFilter::default()
        };
        let page = service::list(&state, &f.dave, &path, filter).await.unwrap();
        let shown = if ready_only {
            0
        } else {
            usize::from(BOOKMARKS)
        };
        assert_eq!(page.proposals.len(), shown);
        assert_eq!(
            queries.swap(0, Ordering::Relaxed),
            1,
            "ready_only: {ready_only}"
        );
    }
}
