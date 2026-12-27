//! Merging a proposal with everything it depends on
//! ([`crate::server::proposals::links::merge_set`]).

use std::sync::Arc;

use bytes::Bytes;
use chrono::Utc;
use sea_orm::{
    ActiveModelTrait as _, ActiveValue::Set, ColumnTrait as _, ConnectionTrait as _,
    EntityTrait as _, IntoActiveModel as _, QueryFilter as _,
};
use serde_json::{Value, json};
use shelter_proto::{ObjectKind, pb};
use ssh_key::PrivateKey;
use treat::axum::http::StatusCode;
use treat::extract::{Extract, FromTreatRequest as _};

use super::auth::signed_in_leah;
use super::objects::{COMMIT_TIME, Objects, change, commit_body};
use super::proposals_links::{API, Fixture, WEB, assert_refused};
use super::proposals_merge::{concurrent_pusher, eventually, wait_at};
use super::signing::{key, public_line, sign};
use super::{TestStore, TestUser, code, project_row, rest, update};
use crate::server::auth::SignedIn;
use crate::server::entities::{
    issue, project_collaborator, proposal_link, proposal_merge_group, user, work_item,
};
use crate::server::enums::{
    IssueState, ProjectRole, ProposalLinkKind, ProposalMergeStrategy, ProposalState, WorkItemKind,
};
use crate::server::error::ApiError;
use crate::server::projects::find_by_path;
use crate::server::proposals::links::{ConfirmedMerge, MAX_LINKS, MAX_SET};
use crate::server::proposals::merge::{MergeOptions, hooks};
use crate::server::proposals::{rows, rpc};
use crate::server::push;
use crate::server::query::statement;
use crate::server::signing_keys;
use crate::server::storage::ProjectPath;
use crate::server::typeid::{IssueId, ProjectCollaboratorId, ProposalId, WorkItemId};

/// The plan of merging proposal `#number` of the project at `path` as `caller`.
async fn plan(f: &Fixture, caller: &TestUser, path: &str, number: u8) -> Value {
    let resource = format!("proposals/{number}/merge-set");
    let query = [("dry_run", "true")];
    let reply = rest(&f.app, caller, "POST", path, &resource, &query, None).await;
    let plan = reply.json();
    assert_eq!(reply.status, StatusCode::OK, "{plan}");
    let ready =
        (plan["proposals"].as_array().unwrap().iter()).all(|proposal| proposal["error"].is_null());
    assert_eq!(plan["ready"], ready, "{plan}");
    plan
}

/// Merges proposal `#number` of the project at `path` as `caller`, who confirms `plan`.
async fn merge(
    f: &Fixture,
    caller: &TestUser,
    path: &str,
    number: u8,
    plan: &Value,
) -> (StatusCode, Value) {
    let confirmed: Vec<Value> = (plan["proposals"].as_array().unwrap().iter())
        .map(|proposal| {
            json!({
                "path": proposal["path"],
                "number": proposal["number"],
                "head_commit_id": proposal["head_commit_id"],
            })
        })
        .collect();
    let resource = format!("proposals/{number}/merge-set");
    let body = json!({ "proposals": confirmed });
    f.at(path, caller, "POST", &resource, Some(body)).await
}

/// The proposals of a plan or of a list of a result, each as `path#N`.
fn names(proposals: &Value) -> Vec<String> {
    (proposals.as_array().unwrap().iter())
        .map(|proposal| {
            format!(
                "{}#{}",
                proposal["path"].as_str().unwrap(),
                proposal["number"]
            )
        })
        .collect()
}

/// The code of the error of each proposal of a plan; empty for a ready one.
fn errors(plan: &Value) -> Vec<&str> {
    (plan["proposals"].as_array().unwrap().iter())
        .map(|proposal| proposal["error"]["code"].as_str().unwrap_or_default())
        .collect()
}

/// Asserts that the whole set merged, in the order `expected`.
#[track_caller]
fn assert_all_merged((status, result): (StatusCode, Value), expected: &[&str]) {
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(names(&result["merged"]), expected);
    assert_eq!(result["failed"], Value::Null);
    assert_eq!(result["not_tried"], json!([]));
}

/// The commit of `main` in the project at `path`.
async fn main_of(f: &Fixture, path: &str) -> Bytes {
    let view = super::view(&f.app, path).await;
    rows::view_target(&view, pb::RefKind::Bookmark, "main")
        .and_then(pb::RefTarget::as_normal)
        .cloned()
        .unwrap()
}

/// The commit of `main` in both projects: a refused merge leaves them as they are.
async fn mains(f: &Fixture) -> [Bytes; 2] {
    [main_of(f, f.path).await, main_of(f, f.api).await]
}

async fn state(f: &Fixture, path: &str, number: u8) -> String {
    let detail = f.detail(path, number).await;
    detail["proposal"]["state"].as_str().unwrap().to_owned()
}

/// The commit in `field` of the summary of proposal `#number`.
async fn commit(f: &Fixture, path: &str, number: u8, field: &str) -> Bytes {
    let detail = f.detail(path, number).await;
    let id = detail["proposal"][field].as_str().unwrap();
    hex::decode(id).unwrap().into()
}

/// Pushes to the bookmark `pN` of proposal `#n` a commit that replaces its change on the current
/// `main` with one that has `files`.
async fn push_again(f: &Fixture, path: &str, n: u8, files: &[(&str, &str)]) {
    let head = commit(f, path, n, "head_commit_id").await;
    let base = main_of(f, path).await;
    let mut objects = Objects::new();
    let pushed = objects.commit_files(10 + n, &[&base], "again", files);
    let updates = vec![update(&format!("p{n}"), Some(&head), Some(&pushed))];
    super::push_pack(&f.app, path, objects.finish(), updates).await;
}

#[tokio::test]
async fn a_chain_merges_dependencies_first() {
    let f = Fixture::new(WEB, API).await;
    f.open(WEB, &f.alice, 1).await;
    f.open(WEB, &f.alice, 2).await;
    f.open(API, &f.bob, 1).await;
    f.open(API, &f.bob, 2).await;
    f.linked(WEB, 1, "bob/api#1", "depends_on").await;
    f.linked(API, 1, "alice/web#2", "depends_on").await;
    // For context only, so it isn't part of the set.
    f.linked(WEB, 1, "bob/api#2", "related").await;

    let before = mains(&f).await;
    let set = plan(&f, &f.dave, WEB, 1).await;
    let order = ["alice/web#2", "bob/api#1", "alice/web#1"];
    assert_eq!(names(&set["proposals"]), order);
    assert_eq!(set["ready"], true, "{set}");
    let last = &set["proposals"][2];
    assert_eq!(last["title"], "P1 of alice/web");
    assert_eq!(last["to_bookmark"], "main");
    assert_eq!(
        last["gates"][0]["dependencies"],
        json!({ "unmerged": [], "hidden": 0, "satisfied": true })
    );
    // A single merge still waits for the dependencies, and planning merged nothing.
    let detail = f.detail(WEB, 1).await;
    assert_eq!(detail["proposal"]["next_group_mergeable"], false);
    assert_eq!(last["head_commit_id"], detail["proposal"]["head_commit_id"]);
    assert_eq!(mains(&f).await, before);

    assert_all_merged(merge(&f, &f.dave, WEB, 1, &set).await, &order);
    for (path, number) in [(WEB, 1), (WEB, 2), (API, 1)] {
        assert_eq!(state(&f, path, number).await, "merged");
    }
    assert_eq!(state(&f, API, 2).await, "open");
    let reply = f.at(WEB, &f.dave, "GET", "files/main", None).await.1;
    for file in ["p1.txt", "p2.txt"] {
        assert!(
            reply.to_string().contains(file),
            "{file} is not on main: {reply}"
        );
    }

    let (status, body) = f
        .at(
            WEB,
            &f.dave,
            "POST",
            "proposals/1/merge-set",
            Some(json!({ "proposals": [] })),
        )
        .await;
    assert_refused((status, body), StatusCode::CONFLICT, "proposal_merged");
}

#[tokio::test]
async fn a_diamond_merges_each_proposal_once() {
    let f = Fixture::new(WEB, API).await;
    for n in 1..=2 {
        f.open(WEB, &f.alice, n).await;
        f.open(API, &f.bob, n).await;
    }
    f.linked(WEB, 1, "bob/api#2", "depends_on").await;
    f.linked(WEB, 1, "bob/api#1", "depends_on").await;
    f.linked(API, 1, "alice/web#2", "depends_on").await;
    f.linked(API, 2, "alice/web#2", "depends_on").await;

    let set = plan(&f, &f.dave, WEB, 1).await;
    let order = ["alice/web#2", "bob/api#1", "bob/api#2", "alice/web#1"];
    assert_eq!(names(&set["proposals"]), order);
    assert_all_merged(merge(&f, &f.dave, WEB, 1, &set).await, &order);
}

#[tokio::test]
async fn a_set_needs_the_right_to_merge_every_proposal() {
    let f = Fixture::new(WEB, API).await;
    f.open(WEB, &f.alice, 1).await;
    f.open(WEB, &f.alice, 2).await;
    f.open(API, &f.bob, 1).await;
    f.linked(WEB, 1, "#2", "depends_on").await;
    f.linked(WEB, 1, "bob/api#1", "depends_on").await;

    // Alice owns web, but has no role in api.
    let before = mains(&f).await;
    let set = plan(&f, &f.alice, WEB, 1).await;
    assert_eq!(
        names(&set["proposals"]),
        ["alice/web#2", "bob/api#1", "alice/web#1"]
    );
    assert_eq!(errors(&set), ["", "not_mergeable", ""], "{set}");
    let gates = &set["proposals"][1]["gates"][0];
    assert_eq!(gates["role"]["satisfied"], false);
    assert_eq!(gates["mergeable"], false);

    let (status, body) = merge(&f, &f.alice, WEB, 1, &set).await;
    let message = body["message"].as_str().unwrap();
    assert!(message.contains("bob/api#1"), "{message}");
    assert_eq!(body["details"]["proposals"], set["proposals"]);
    assert_refused((status, body), StatusCode::CONFLICT, "not_mergeable");
    assert_eq!(mains(&f).await, before);
    assert_eq!(state(&f, WEB, 2).await, "open");
}

#[tokio::test]
async fn a_changed_set_merges_nothing_until_it_is_confirmed_again() {
    let f = Fixture::new(WEB, API).await;
    f.open(WEB, &f.alice, 1).await;
    f.open(WEB, &f.alice, 2).await;
    f.open(API, &f.bob, 1).await;
    f.linked(WEB, 1, "bob/api#1", "depends_on").await;
    let before = mains(&f).await;
    let refused = async |set: &Value| {
        let refused = merge(&f, &f.dave, WEB, 1, set).await;
        assert_refused(refused, StatusCode::CONFLICT, "stale_state");
        assert_eq!(mains(&f).await, before);
        assert_eq!(state(&f, API, 1).await, "open");
    };

    // A push to the last proposal of the set, which the merge would reach after the first landed.
    let set = plan(&f, &f.dave, WEB, 1).await;
    push_again(&f, WEB, 1, &[("a.txt", "a\n"), ("p1.txt", "again\n")]).await;
    refused(&set).await;

    // Another dependency.
    let set = plan(&f, &f.dave, WEB, 1).await;
    f.linked(WEB, 1, "#2", "depends_on").await;
    refused(&set).await;

    // Another order, or a part of the set.
    let set = plan(&f, &f.dave, WEB, 1).await;
    let mut reordered = set.clone();
    reordered["proposals"].as_array_mut().unwrap().swap(0, 1);
    refused(&reordered).await;
    let mut part = set.clone();
    part["proposals"].as_array_mut().unwrap().remove(0);
    refused(&part).await;

    let order = ["alice/web#2", "bob/api#1", "alice/web#1"];
    assert_all_merged(merge(&f, &f.dave, WEB, 1, &set).await, &order);
}

#[tokio::test]
async fn a_push_between_two_merges_stops_the_set() {
    let (web, api) = ("alice/web-pushed", "bob/api-pushed");
    let f = Arc::new(Fixture::new(web, api).await);
    f.open(web, &f.alice, 1).await;
    f.open(web, &f.alice, 2).await;
    f.open(api, &f.bob, 1).await;
    f.linked(web, 1, "bob/api-pushed#1", "depends_on").await;
    f.linked(web, 2, "#1", "depends_on").await;
    let set = plan(&f, &f.dave, web, 2).await;
    let web_main = main_of(&f, web).await;

    let during = f.clone();
    hooks::BEFORE_PUBLISH.lock().insert(
        api.to_owned(),
        Box::new(move || {
            let f = during.clone();
            Box::pin(async move {
                push_again(&f, web, 1, &[("a.txt", "a\n"), ("p1.txt", "again\n")]).await;
            })
        }),
    );
    let (status, result) = merge(&f, &f.dave, web, 2, &set).await;
    hooks::BEFORE_PUBLISH.lock().remove(api);
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(names(&result["merged"]), ["bob/api-pushed#1"]);
    assert_eq!(result["failed"]["proposal"]["number"], 1);
    assert_eq!(result["failed"]["proposal"]["path"], web);
    assert_eq!(result["failed"]["error"]["code"], "stale_state");
    assert_eq!(names(&result["not_tried"]), ["alice/web-pushed#2"]);
    assert_eq!(state(&f, api, 1).await, "merged");
    assert_eq!(main_of(&f, web).await, web_main);

    // Nobody confirmed the pushed head yet; the next plan shows it.
    let set = plan(&f, &f.dave, web, 2).await;
    let order = ["alice/web-pushed#1", "alice/web-pushed#2"];
    assert_eq!(names(&set["proposals"]), order);
    assert_all_merged(merge(&f, &f.dave, web, 2, &set).await, &order);
}

#[tokio::test]
async fn a_failure_of_the_first_merge_is_the_error_of_the_call() {
    let (web, api) = ("alice/web-first", "bob/api-first");
    let f = Fixture::new(web, api).await;
    f.open(web, &f.alice, 1).await;
    f.open(api, &f.bob, 1).await;
    f.linked(web, 1, "bob/api-first#1", "depends_on").await;
    let set = plan(&f, &f.dave, web, 1).await;
    let before = mains(&f).await;

    // The dependency moves after the set was compared with the confirmed one.
    let path = ProjectPath::parse(api).unwrap();
    let project = f.state.registry.get(&path).await.unwrap();
    let other = rows::view_target(&project.current_view(), pb::RefKind::Bookmark, "p2")
        .and_then(pb::RefTarget::as_normal)
        .cloned()
        .unwrap();
    hooks::BEFORE_PUBLISH.lock().insert(
        api.to_owned(),
        concurrent_pusher(project, "p1", vec![other]),
    );
    let (status, body) = merge(&f, &f.dave, web, 1, &set).await;
    hooks::BEFORE_PUBLISH.lock().remove(api);
    let message = body["message"].as_str().unwrap();
    assert!(message.starts_with("bob/api-first#1: "), "{message}");
    assert_refused((status, body), StatusCode::CONFLICT, "stale_state");
    assert_eq!(mains(&f).await, before);
    assert_eq!(state(&f, web, 1).await, "open");
}

#[tokio::test]
async fn a_conflict_in_the_middle_keeps_what_merged_and_the_rest_merges_later() {
    let f = Fixture::new(WEB, API).await;
    f.open(WEB, &f.alice, 1).await;
    f.open(API, &f.bob, 1).await;
    f.open(API, &f.bob, 2).await;
    // api#2 adds the file that api#1 adds, with other text.
    push_again(&f, API, 2, &[("a.txt", "a\n"), ("p1.txt", "other\n")]).await;
    f.linked(WEB, 1, "bob/api#1", "depends_on").await;
    f.linked(WEB, 1, "bob/api#2", "depends_on").await;

    // Each of them merges into the main of now, so the plan can't tell.
    let set = plan(&f, &f.dave, WEB, 1).await;
    assert_eq!(
        names(&set["proposals"]),
        ["bob/api#1", "bob/api#2", "alice/web#1"]
    );
    let web_main = main_of(&f, WEB).await;
    let (status, result) = merge(&f, &f.dave, WEB, 1, &set).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(names(&result["merged"]), ["bob/api#1"]);
    let failed = &result["failed"];
    assert_eq!(names(&json!([failed["proposal"]])), ["bob/api#2"]);
    assert_eq!(failed["error"]["code"], "merge_conflict");
    let message = failed["error"]["message"].as_str().unwrap();
    assert!(message.contains("p1.txt"), "{message}");
    assert_eq!(names(&result["not_tried"]), ["alice/web#1"]);
    let states = [
        state(&f, API, 1).await,
        state(&f, API, 2).await,
        state(&f, WEB, 1).await,
    ];
    assert_eq!(states, ["merged", "open", "open"]);
    assert_eq!(main_of(&f, WEB).await, web_main);

    // The conflict is with main itself now, so the plan finds it before anything merges.
    let before = mains(&f).await;
    let set = plan(&f, &f.dave, WEB, 1).await;
    assert_eq!(names(&set["proposals"]), ["bob/api#2", "alice/web#1"]);
    assert_eq!(errors(&set), ["merge_conflict", ""], "{set}");
    let refused = merge(&f, &f.dave, WEB, 1, &set).await;
    assert_refused(refused, StatusCode::CONFLICT, "not_mergeable");
    assert_eq!(mains(&f).await, before);

    push_again(&f, API, 2, &[("a.txt", "a\n"), ("p1.txt", "both\n")]).await;
    let set = plan(&f, &f.dave, WEB, 1).await;
    let rest = ["bob/api#2", "alice/web#1"];
    assert_all_merged(merge(&f, &f.dave, WEB, 1, &set).await, &rest);
}

#[tokio::test]
async fn a_closed_dependency_blocks_the_set_until_its_link_is_removed() {
    let f = Fixture::new(WEB, API).await;
    f.open(WEB, &f.alice, 1).await;
    f.open(WEB, &f.alice, 2).await;
    f.open(API, &f.bob, 1).await;
    f.linked(WEB, 1, "#2", "depends_on").await;
    f.linked(WEB, 2, "bob/api#1", "depends_on").await;
    f.set_state(API, 1, "closed").await;

    let before = mains(&f).await;
    let set = plan(&f, &f.dave, WEB, 1).await;
    assert_eq!(
        names(&set["proposals"]),
        ["bob/api#1", "alice/web#2", "alice/web#1"]
    );
    // The last one only depends on web#2, which the plan counts as merged.
    assert_eq!(
        errors(&set),
        ["proposal_closed", "not_mergeable", ""],
        "{set}"
    );
    assert_eq!(set["proposals"][0]["state"], "closed");
    let gate = &set["proposals"][1]["gates"][0]["dependencies"];
    assert_eq!(names(&gate["unmerged"]), ["bob/api#1"]);
    assert_eq!(gate["unmerged"][0]["state"], "closed");
    let refused = merge(&f, &f.dave, WEB, 1, &set).await;
    assert_refused(refused, StatusCode::CONFLICT, "not_mergeable");
    assert_eq!(mains(&f).await, before);

    let (status, body) = f.unlink(WEB, &f.alice, 2, "bob/api/1").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let set = plan(&f, &f.dave, WEB, 1).await;
    let order = ["alice/web#2", "alice/web#1"];
    assert_all_merged(merge(&f, &f.dave, WEB, 1, &set).await, &order);
    assert_eq!(main_of(&f, API).await, before[1]);
}

/// The second proposal has the change of the first one, and edits the same line. Main moved, so the
/// first one lands under a new commit ID.
#[tokio::test]
async fn a_stack_lands_each_change_once() {
    let f = Fixture::new(WEB, API).await;
    let base = main_of(&f, WEB).await;
    let mut objects = Objects::new();
    let first = objects.commit_files(31, &[&base], "first", &[("a.txt", "a\n"), ("s.txt", "1\n")]);
    let second = objects.commit_files(
        32,
        &[&first],
        "second",
        &[("a.txt", "a\n"), ("s.txt", "2\n")],
    );
    let moved = objects.commit_files(33, &[&base], "moved", &[("a.txt", "a\n"), ("m.txt", "m\n")]);
    let updates = vec![
        update("first", None, Some(&first)),
        update("second", None, Some(&second)),
        update("main", Some(&base), Some(&moved)),
    ];
    super::push_pack(&f.app, WEB, objects.finish(), updates).await;
    for bookmark in ["first", "second"] {
        let body = json!({ "title": bookmark, "source": { "bookmark": bookmark } });
        let (status, detail) = f.at(WEB, &f.alice, "POST", "proposals", Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{detail}");
    }
    f.linked(WEB, 2, "#1", "depends_on").await;
    let set = plan(&f, &f.dave, WEB, 2).await;
    let order = ["alice/web#1", "alice/web#2"];
    assert_all_merged(merge(&f, &f.dave, WEB, 2, &set).await, &order);
    let detail = f.detail(WEB, 2).await;
    let commits = detail["commits"].as_array().unwrap();
    assert_eq!(commits.len(), 1, "{detail}");
    assert_eq!(commits[0]["change_id"], change(32));
}

/// The first of three stacked proposals, which edit the same line, was squashed by itself.
#[tokio::test]
async fn a_set_on_a_squashed_proposal_lands_each_change_once() {
    let f = Fixture::new(WEB, API).await;
    let base = main_of(&f, WEB).await;
    let mut objects = Objects::new();
    let files = |text| [("a.txt", "a\n"), ("s.txt", text)];
    let one = objects.commit_files(31, &[&base], "one", &files("1\n"));
    let two = objects.commit_files(32, &[&one], "two", &files("2\n"));
    let three = objects.commit_files(33, &[&two], "three", &files("3\n"));
    let four = objects.commit_files(34, &[&three], "four", &files("4\n"));
    let updates = [("first", &two), ("second", &three), ("third", &four)]
        .map(|(name, commit)| update(name, None, Some(commit)));
    super::push_pack(&f.app, WEB, objects.finish(), updates.into()).await;
    for (number, bookmark) in [(1, "first"), (2, "second"), (3, "third")] {
        propose(&f, WEB, number, bookmark, "main").await;
    }
    f.linked(WEB, 2, "#1", "depends_on").await;
    f.linked(WEB, 3, "#2", "depends_on").await;
    let body = json!({ "head_commit_id": hex::encode(&two), "strategy": "squash" });
    let (status, merged) = f
        .at(WEB, &f.dave, "POST", "proposals/1/merge", Some(body))
        .await;
    assert_eq!(status, StatusCode::OK, "{merged}");

    let set = plan(&f, &f.dave, WEB, 3).await;
    let order = ["alice/web#2", "alice/web#3"];
    assert_all_merged(merge(&f, &f.dave, WEB, 3, &set).await, &order);
    for (number, seed) in [(2, 33), (3, 34)] {
        let detail = f.detail(WEB, number).await;
        let commits = detail["commits"].as_array().unwrap();
        assert_eq!(commits.len(), 1, "{detail}");
        assert_eq!(commits[0]["change_id"], change(seed));
        assert_eq!(commits[0]["conflicted"], false);
    }
}

#[tokio::test]
async fn a_request_for_another_set_evaluates_nothing() {
    let f = Fixture::new(WEB, API).await;
    f.open(WEB, &f.alice, 1).await;
    f.open(API, &f.bob, 1).await;
    f.linked(WEB, 1, "bob/api#1", "depends_on").await;
    // An evaluation of the dependency would fail with an internal error.
    let row = find_by_path(&f.state.db, API).await.unwrap().unwrap();
    let row = rows::by_number(&f.state.db, &row.id, 1)
        .await
        .unwrap()
        .unwrap();
    let broken = "UPDATE proposal_revisions SET head_commit_id = 'broken' WHERE proposal_id = ?";
    f.state
        .db
        .execute_raw(statement(broken, [row.proposal.id.as_str().into()]))
        .await
        .unwrap();
    let broken = "UPDATE proposals SET source_ref = 'gone' WHERE id = ?";
    f.state
        .db
        .execute_raw(statement(broken, [row.proposal.id.as_str().into()]))
        .await
        .unwrap();
    let body = json!({ "proposals": [] });
    let refused = f
        .at(WEB, &f.dave, "POST", "proposals/1/merge-set", Some(body))
        .await;
    assert_refused(refused, StatusCode::CONFLICT, "stale_state");
}

#[tokio::test]
async fn links_and_sets_have_a_largest_size() {
    let f = Fixture::new(WEB, API).await;
    f.open(WEB, &f.alice, 1).await;
    f.open(API, &f.bob, 1).await;
    f.open(API, &f.bob, 2).await;
    let project = find_by_path(&f.state.db, API).await.unwrap().unwrap().id;
    let row = rows::by_number(&f.state.db, &project, 1)
        .await
        .unwrap()
        .unwrap()
        .proposal;
    // Copies of a proposal, each of which the one before depends on.
    let from = find_by_path(&f.state.db, WEB).await.unwrap().unwrap().id;
    let from = rows::by_number(&f.state.db, &from, 1)
        .await
        .unwrap()
        .unwrap()
        .proposal
        .id;
    let mut last = from.clone();
    let mut copies = Vec::new();
    for number in 0..MAX_SET {
        let item = WorkItemId::new();
        work_item::ActiveModel {
            id: Set(item.clone()),
            project_id: Set(project.clone()),
            scoped_id: Set(100 + number as i32),
            kind: Set(WorkItemKind::Proposal),
            created_at: Set(Utc::now()),
        }
        .insert(&f.state.db)
        .await
        .unwrap();
        let mut copy = row.clone().into_active_model().reset_all();
        let id = ProposalId::new();
        copy.id = Set(id.clone());
        copy.work_item_id = Set(item);
        copy.insert(&f.state.db).await.unwrap();
        copies.push(id.clone());
        link(&f, &last, &id, ProposalLinkKind::DependsOn).await;
        last = id;
    }
    let refused = async |body: Value| {
        let query: &[_] = if body.is_null() {
            &[("dry_run", "true")]
        } else {
            &[]
        };
        let body = Some(body).filter(|body| !body.is_null());
        let resource = "proposals/1/merge-set";
        let reply = rest(&f.app, &f.dave, "POST", WEB, resource, query, body).await;
        let answer = (reply.status, reply.json());
        assert_refused(answer, StatusCode::UNPROCESSABLE_ENTITY, "set_too_large");
    };
    refused(Value::Null).await;
    refused(json!({ "proposals": [] })).await;

    for copy in &copies[1..MAX_LINKS as usize] {
        link(&f, &from, copy, ProposalLinkKind::Related).await;
    }
    let body = json!({ "to": "bob/api#2", "kind": "related" });
    let refused = f
        .at(WEB, &f.alice, "POST", "proposals/1/links", Some(body))
        .await;
    assert_refused(refused, StatusCode::CONFLICT, "too_many_links");
}

async fn link(f: &Fixture, from: &ProposalId, to: &ProposalId, kind: ProposalLinkKind) {
    proposal_link::ActiveModel {
        from_proposal_id: Set(from.clone()),
        to_proposal_id: Set(to.clone()),
        kind: Set(kind),
        created_by_id: Set(None),
        created_at: Set(Utc::now()),
    }
    .insert(&f.state.db)
    .await
    .unwrap();
}

#[tokio::test]
async fn a_draft_in_the_set_blocks_it() {
    let f = Fixture::new(WEB, API).await;
    f.open(WEB, &f.alice, 1).await;
    f.open(API, &f.bob, 1).await;
    f.linked(WEB, 1, "bob/api#1", "depends_on").await;
    f.set_state(API, 1, "draft").await;
    let before = mains(&f).await;
    let set = plan(&f, &f.dave, WEB, 1).await;
    assert_eq!(errors(&set), ["not_mergeable", ""], "{set}");
    let refused = merge(&f, &f.dave, WEB, 1, &set).await;
    assert_refused(refused, StatusCode::CONFLICT, "not_mergeable");
    assert_eq!(mains(&f).await, before);
}

#[tokio::test]
async fn a_set_lands_all_groups_of_its_proposals() {
    let f = Fixture::new(WEB, API).await;
    f.open_stack(WEB, &f.alice).await;
    f.open_stack(API, &f.bob).await;
    f.linked(WEB, 1, "bob/api#1", "depends_on").await;
    f.merged(API, 1).await;

    let cut = format!("proposals/1/cuts/{}", change(21));
    let (status, body) = f.at(WEB, &f.alice, "DELETE", &cut, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let set = plan(&f, &f.dave, WEB, 1).await;
    let groups = |index: usize| {
        let proposal = &set["proposals"][index];
        let gates = proposal["gates"].as_array().unwrap();
        (proposal["merged_groups"].as_i64().unwrap(), gates.len())
    };
    assert_eq!([groups(0), groups(1)], [(1, 1), (0, 1)]);

    // The groups change after the plan, but not what merges.
    let (status, body) = f.at(WEB, &f.alice, "PUT", &cut, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let order = ["bob/api#1", "alice/web#1"];
    assert_all_merged(merge(&f, &f.dave, WEB, 1, &set).await, &order);
    for path in [WEB, API] {
        let detail = f.detail(path, 1).await;
        assert_eq!(detail["proposal"]["state"], "merged");
        let groups = detail["groups"].as_array().unwrap();
        assert_eq!(groups.len(), 2, "{detail}");
        for group in groups {
            assert_eq!(group["state"], "merged");
            assert_eq!(group["merge_strategy"], "rebase");
        }
    }
}

#[tokio::test]
async fn an_interrupted_set_merges_the_rest_when_it_runs_again() {
    let (web, api) = ("alice/web-cut-off", "bob/api-cut-off");
    let f = Arc::new(Fixture::new(web, api).await);
    f.open(web, &f.alice, 1).await;
    f.open(web, &f.alice, 2).await;
    f.open(api, &f.bob, 1).await;
    f.linked(web, 1, "bob/api-cut-off#1", "depends_on").await;
    f.linked(api, 1, "alice/web-cut-off#2", "depends_on").await;
    let set = plan(&f, &f.dave, web, 1).await;

    // The server crashes while the second merge has its intent stored and is about to publish. A
    // panic stops everything at the same place, and still reaches the request.
    hooks::BEFORE_PUBLISH.lock().insert(
        api.to_owned(),
        Box::new(|| Box::pin(async { panic!("the server crashes here") })),
    );
    let during = f.clone();
    let running = tokio::spawn(async move { merge(&during, &during.dave, web, 1, &set).await });
    assert!(running.await.unwrap_err().is_panic());
    hooks::BEFORE_PUBLISH.lock().remove(api);
    assert_eq!(state(&f, web, 2).await, "merged");

    // It had even published, but not recorded it.
    let path = ProjectPath::parse(api).unwrap();
    let project = f.state.registry.get(&path).await.unwrap();
    let (old, new) = (
        main_of(&f, api).await,
        commit(&f, api, 1, "head_commit_id").await,
    );
    let context = push::PushContext::default();
    let response = push::publish(
        &project,
        push::Publish {
            packs: Vec::new(),
            pack: Bytes::new(),
            updates: vec![(
                pb::RefKind::Bookmark,
                update("main", Some(&old), Some(&new)),
            )],
            pins: Vec::new(),
            description: "merge proposal #1".into(),
            client: "shelter-server".into(),
            context: &context,
            authority: push::Authority::Server,
        },
    )
    .await
    .unwrap();
    assert!(response.accepted, "{response:?}");
    assert_eq!(state(&f, api, 1).await, "open");

    let set = plan(&f, &f.dave, web, 1).await;
    let rest = ["alice/web-cut-off#1"];
    assert_eq!(names(&set["proposals"]), rest);
    assert_eq!(state(&f, api, 1).await, "merged");
    assert_all_merged(merge(&f, &f.dave, web, 1, &set).await, &rest);
}

#[tokio::test]
async fn a_merge_set_names_every_proposal_with_its_head() {
    let f = Fixture::new(WEB, API).await;
    f.open(WEB, &f.alice, 1).await;
    let before = mains(&f).await;
    for body in [
        None,
        Some(json!({ "proposals": [{ "path": WEB, "number": 1 }] })),
    ] {
        let (status, body) = f
            .at(WEB, &f.dave, "POST", "proposals/1/merge-set", body)
            .await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::BAD_REQUEST, "bad_json"),
            "{body}"
        );
    }
    assert_eq!(mains(&f).await, before);
    // Without dependencies the set is the proposal alone.
    let set = plan(&f, &f.dave, WEB, 1).await;
    assert_all_merged(merge(&f, &f.dave, WEB, 1, &set).await, &["alice/web#1"]);
}

/// The ID of proposal `#number` of the project at `path`.
async fn id_of(f: &Fixture, path: &str, number: i32) -> ProposalId {
    let project = find_by_path(&f.state.db, path).await.unwrap().unwrap();
    let row = rows::by_number(&f.state.db, &project.id, number)
        .await
        .unwrap();
    row.unwrap().proposal.id
}

/// Opens a proposal of `bookmark` to `to` in the project at `path` as alice, which gets the
/// number `number`.
async fn propose(f: &Fixture, path: &str, number: u8, bookmark: &str, to: &str) {
    let body = json!({
        "title": format!("P{number}"),
        "source": { "bookmark": bookmark },
        "to_bookmark": to,
    });
    let (status, detail) = f.at(path, &f.alice, "POST", "proposals", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{detail}");
    assert_eq!(detail["proposal"]["number"], number);
}

/// Merges proposal `#number` of the project at `path` by itself as dave.
async fn merge_alone(f: &Fixture, path: &str, number: u8) -> (StatusCode, Value) {
    let head = f.detail(path, number).await["proposal"]["head_commit_id"].clone();
    let body = json!({ "head_commit_id": head });
    f.at(
        path,
        &f.dave,
        "POST",
        &format!("proposals/{number}/merge"),
        Some(body),
    )
    .await
}

/// The message why the proposal at `index` of a plan can't merge.
fn reason(plan: &Value, index: usize) -> &str {
    plan["proposals"][index]["error"]["message"]
        .as_str()
        .unwrap()
}

#[tokio::test]
async fn a_dropped_request_does_not_cut_a_set_in_half() {
    let (web, api) = ("alice/web-dropped", "bob/api-dropped");
    for (path, published) in [(api, false), (api, true), (web, false), (web, true)] {
        let f = Fixture::new(web, api).await;
        f.open(web, &f.alice, 1).await;
        f.open(api, &f.bob, 1).await;
        f.linked(web, 1, "bob/api-dropped#1", "depends_on").await;
        let set = plan(&f, &f.dave, web, 1).await;
        let waiting = if published {
            wait_at(&hooks::AFTER_PUBLISH, path, || Ok(()))
        } else {
            wait_at(&hooks::BEFORE_PUBLISH, path, || ())
        };
        waiting.cut(merge(&f, &f.dave, web, 1, &set)).await;
        eventually(async || state(&f, web, 1).await == "merged").await;
        assert_eq!(state(&f, api, 1).await, "merged");
        hooks::BEFORE_PUBLISH.lock().remove(path);
        hooks::AFTER_PUBLISH.lock().remove(path);
    }
}

/// The web's calls merge like REST: a tab that closes stops neither a merge nor a set.
#[tokio::test]
async fn a_dropped_call_of_the_web_stops_neither_a_merge_nor_a_set() {
    let [web, api, alone] = ["leah/web-tab", "leah/api-tab", "leah/alone-tab"];
    let store = TestStore::new().await;
    let (state, leah, context) = signed_in_leah(&store).await;
    let app = super::router(state.clone());
    let leah = super::user_with_token(&state, &leah.username, true).await;
    let mut head = Bytes::new();
    for path in [web, api, alone] {
        super::create_project(&app, path).await;
        let mut row = project_row(&state, path).await;
        row.trunk_merge_approvals_required = Set(0);
        row.update(&state.db).await.unwrap();
        let mut objects = Objects::new();
        let trunk = objects.commit_files(1, &[], "trunk", &[("a.txt", "a\n")]);
        head = objects.commit_files(11, &[&trunk], "p", &[("a.txt", "b\n")]);
        let updates = vec![
            update("main", None, Some(&trunk)),
            update("p1", None, Some(&head)),
        ];
        super::push_pack(&app, path, objects.finish(), updates).await;
        let body = json!({ "title": "P1", "source": { "bookmark": "p1" } });
        let reply = rest(&app, &leah, "POST", path, "proposals", &[], Some(body)).await;
        assert_eq!(reply.status, StatusCode::CREATED);
    }
    let viewer = async || {
        Extract::for_test(
            SignedIn::from_treat_request(&context, &state)
                .await
                .unwrap(),
        )
    };
    let merged = async |path: &str| {
        let project = find_by_path(&state.db, path).await.unwrap().unwrap();
        let row = rows::by_number(&state.db, &project.id, 1).await.unwrap();
        row.unwrap().proposal.state == ProposalState::Merged
    };

    let options = MergeOptions {
        head_commit_id: hex::encode(&head),
        groups: 1,
        strategy: ProposalMergeStrategy::Rebase,
        delete_bookmark: false,
        close_issues: true,
    };
    let call = rpc::merge_proposal(&state, viewer().await, alone.into(), 1, options);
    wait_at(&hooks::AFTER_PUBLISH, alone, || Ok(()))
        .cut(call)
        .await;
    eventually(async || merged(alone).await).await;

    let kind = ProposalLinkKind::DependsOn;
    let to = format!("{api}#1");
    rpc::add_proposal_link(&state, viewer().await, web.into(), 1, to, kind)
        .await
        .unwrap();
    let plan = rpc::plan_merge_set(&state, viewer().await, web.into(), 1)
        .await
        .unwrap();
    let confirmed: Vec<ConfirmedMerge> = (plan.proposals.into_iter())
        .map(|proposal| ConfirmedMerge {
            path: proposal.path,
            number: proposal.number,
            head_commit_id: proposal.head_commit_id.unwrap(),
        })
        .collect();
    assert_eq!(confirmed.len(), 2);
    let call = rpc::merge_set(&state, viewer().await, web.into(), 1, confirmed);
    wait_at(&hooks::AFTER_PUBLISH, api, || Ok(()))
        .cut(call)
        .await;
    eventually(async || merged(web).await).await;
    assert!(merged(api).await);
    for path in [api, alone] {
        hooks::AFTER_PUBLISH.lock().remove(path);
    }
}

#[tokio::test]
async fn a_merge_that_fails_after_its_operation_does_not_stop_the_set() {
    let (web, api) = ("alice/web-late", "bob/api-late");
    let f = Fixture::new(web, api).await;
    f.open(web, &f.alice, 1).await;
    f.open(web, &f.alice, 2).await;
    f.open(api, &f.bob, 1).await;
    f.linked(web, 1, "bob/api-late#1", "depends_on").await;
    f.linked(api, 1, "alice/web-late#2", "depends_on").await;
    let set = plan(&f, &f.dave, web, 1).await;
    // Each merge loses the answer to its operation, also the first one.
    for path in [web, api] {
        let fail = || Err(ApiError::internal("the answer of the storage was lost"));
        hooks::AFTER_PUBLISH.lock().insert(
            path.to_owned(),
            Box::new(move || Box::pin(async move { fail() })),
        );
    }
    let merged = merge(&f, &f.dave, web, 1, &set).await;
    for path in [web, api] {
        hooks::AFTER_PUBLISH.lock().remove(path);
    }
    let order = ["alice/web-late#2", "bob/api-late#1", "alice/web-late#1"];
    assert_all_merged(merged, &order);
}

#[tokio::test]
async fn a_server_error_in_a_set_is_reported_without_its_message() {
    let (web, api) = ("alice/web-broken", "bob/api-broken");
    let f = Fixture::new(web, api).await;
    f.open(web, &f.alice, 1).await;
    f.open(api, &f.bob, 1).await;
    f.linked(web, 1, "bob/api-broken#1", "depends_on").await;
    let set = plan(&f, &f.dave, web, 1).await;
    // While the first proposal merges, the second loses the rows of its merge groups.
    let (state, broken) = (f.state.clone(), id_of(&f, web, 1).await);
    hooks::BEFORE_PUBLISH.lock().insert(
        api.to_owned(),
        Box::new(move || {
            let (db, broken) = (state.db.clone(), broken.clone());
            Box::pin(async move {
                proposal_merge_group::Entity::delete_many()
                    .filter(proposal_merge_group::Column::ProposalId.eq(broken))
                    .exec(&db)
                    .await
                    .unwrap();
            })
        }),
    );
    let (status, result) = merge(&f, &f.dave, web, 1, &set).await;
    hooks::BEFORE_PUBLISH.lock().remove(api);
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(names(&result["merged"]), ["bob/api-broken#1"]);
    assert_eq!(
        result["failed"]["error"],
        json!({ "code": "internal", "message": "the server failed to merge it; try again" })
    );
}

/// Merges the set of web#1, which needs web#2 and api#1, while someone else merges api#1 before
/// its turn, with another change if `pushed`. Merging api#1 rewrites it, as api moved on.
async fn merged_by_someone_else(web: &'static str, api: &'static str, pushed: bool) -> Value {
    let f = Arc::new(Fixture::new(web, api).await);
    f.open(web, &f.alice, 1).await;
    f.open(web, &f.alice, 2).await;
    f.open(api, &f.bob, 1).await;
    f.open(api, &f.bob, 2).await;
    f.merged(api, 2).await;
    f.linked(web, 1, "#2", "depends_on").await;
    f.linked(web, 1, &format!("{api}#1"), "depends_on").await;
    let set = plan(&f, &f.dave, web, 1).await;
    let during = f.clone();
    let mut first = true;
    hooks::BEFORE_PUBLISH.lock().insert(
        web.to_owned(),
        Box::new(move || {
            let (f, now) = (during.clone(), std::mem::take(&mut first));
            Box::pin(async move {
                if now && pushed {
                    let files = [("a.txt", "a\n"), ("p2.txt", "p\n"), ("p1.txt", "again\n")];
                    push_again(&f, api, 1, &files).await;
                }
                if now {
                    f.merged(api, 1).await;
                }
            })
        }),
    );
    let (status, result) = merge(&f, &f.dave, web, 1, &set).await;
    hooks::BEFORE_PUBLISH.lock().remove(web);
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(state(&f, api, 1).await, "merged");
    let last = if pushed { "open" } else { "merged" };
    assert_eq!(state(&f, web, 1).await, last);
    result
}

#[tokio::test]
async fn a_proposal_that_someone_else_merged_counts_as_merged() {
    let result = merged_by_someone_else("alice/web-else", "bob/api-else", false).await;
    let order = ["alice/web-else#2", "bob/api-else#1", "alice/web-else#1"];
    assert_all_merged((StatusCode::OK, result), &order);
}

#[tokio::test]
async fn a_proposal_that_someone_else_merged_with_other_changes_stops_the_set() {
    let result = merged_by_someone_else("alice/web-other", "bob/api-other", true).await;
    assert_eq!(names(&result["merged"]), ["alice/web-other#2"]);
    assert_eq!(result["failed"]["proposal"]["path"], "bob/api-other");
    assert_eq!(result["failed"]["error"]["code"], "stale_state");
    assert_eq!(names(&result["not_tried"]), ["alice/web-other#1"]);
}

/// How the user who merges a set loses the right to.
#[derive(Clone, Copy, Debug)]
enum Lost {
    AdminRight,
    Ban,
    Role,
}

#[tokio::test]
async fn a_user_who_loses_their_rights_merges_no_more_of_the_set() {
    for (web, api, how, expected) in [
        (
            "alice/web-demoted",
            "bob/api-demoted",
            Lost::AdminRight,
            "not_mergeable",
        ),
        ("alice/web-banned", "bob/api-banned", Lost::Ban, "forbidden"),
        (
            "alice/web-removed",
            "bob/api-removed",
            Lost::Role,
            "not_mergeable",
        ),
    ] {
        let f = Fixture::new(web, api).await;
        f.open(web, &f.alice, 1).await;
        f.open(web, &f.alice, 2).await;
        f.open(api, &f.bob, 1).await;
        f.linked(web, 1, "#2", "depends_on").await;
        f.linked(web, 1, &format!("{api}#1"), "depends_on").await;
        // Dave is a server admin; alice owns web, and has a role in api.
        let project = find_by_path(&f.state.db, api).await.unwrap().unwrap();
        let collaborator = project_collaborator::ActiveModel {
            id: Set(ProjectCollaboratorId::new()),
            project_id: Set(project.id),
            user_id: Set(f.alice.id.clone()),
            role: Set(ProjectRole::Admin),
            pending_invite: Set(false),
            created_at: Set(Utc::now()),
        };
        let collaborator = collaborator.insert(&f.state.db).await.unwrap();
        let caller = if matches!(how, Lost::Role) {
            &f.alice
        } else {
            &f.dave
        };
        let set = plan(&f, caller, web, 1).await;
        assert_eq!(set["ready"], true, "{set}");

        let (state, dave) = (f.state.clone(), f.dave.user.clone());
        hooks::BEFORE_PUBLISH.lock().insert(
            web.to_owned(),
            Box::new(move || {
                let (state, dave, role) = (state.clone(), dave.clone(), collaborator.id.clone());
                Box::pin(async move {
                    match how {
                        Lost::AdminRight => {
                            let mut dave: user::ActiveModel = dave.into_active_model();
                            dave.is_admin = Set(false);
                            dave.update(&state.db).await.unwrap();
                        }
                        Lost::Ban => state.auth.ban(&dave.id).await.unwrap(),
                        Lost::Role => {
                            project_collaborator::Entity::delete_by_id(role)
                                .exec(&state.db)
                                .await
                                .unwrap();
                        }
                    }
                })
            }),
        );
        let before = mains(&f).await;
        let (status, result) = merge(&f, caller, web, 1, &set).await;
        hooks::BEFORE_PUBLISH.lock().remove(web);
        assert_eq!(status, StatusCode::OK, "{how:?}: {result}");
        // The merge that was running may finish.
        assert_eq!(names(&result["merged"]), [format!("{web}#2")]);
        assert_eq!(
            names(&json!([result["failed"]["proposal"]])),
            [format!("{api}#1")]
        );
        assert_eq!(
            result["failed"]["error"]["code"], expected,
            "{how:?}: {result}"
        );
        assert_eq!(names(&result["not_tried"]), [format!("{web}#1")]);
        assert_eq!(main_of(&f, api).await, before[1], "{how:?}");
    }
}

/// Records that the check of the head of proposal `#number` passed on the current target.
async fn passed_check(f: &Fixture, path: &str, number: u8) {
    let proposal = f.detail(path, number).await["proposal"].clone();
    let text = |name: &str| proposal[name].as_str().unwrap().into();
    let sql = "INSERT INTO proposal_ci_runs (proposal_id, commit_id, base_commit_id, status)
         VALUES (?, ?, ?, 'passed')
         ON CONFLICT DO UPDATE SET base_commit_id = excluded.base_commit_id";
    let values = [text("id"), text("head_commit_id"), text("base_commit_id")];
    f.state
        .db
        .execute_raw(statement(sql, values))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_check_does_not_outlive_an_earlier_merge_into_the_same_bookmark() {
    let (web, api) = ("alice/web-checked", "bob/api-checked");
    let f = Fixture::new(web, api).await;
    f.configure(|row| row.trunk_merge_checks_pass = Set(true))
        .await;
    hooks::CHECKS.lock().insert(web.to_owned());
    let trunk = main_of(&f, web).await;
    let p1 = rows::view_target(&super::view(&f.app, web).await, pb::RefKind::Bookmark, "p1")
        .and_then(pb::RefTarget::as_normal)
        .cloned()
        .unwrap();
    let mut objects = Objects::new();
    let files = [("a.txt", "a\n"), ("p1.txt", "p\n"), ("on.txt", "on\n")];
    let stacked = objects.commit_files(30, &[&p1], "on p1", &files);
    let updates = vec![
        update("on-p1", None, Some(&stacked)),
        update("release", None, Some(&trunk)),
    ];
    super::push_pack(&f.app, web, objects.finish(), updates).await;
    propose(&f, web, 1, "p1", "main").await;
    propose(&f, web, 2, "p2", "main").await;
    propose(&f, web, 3, "on-p1", "main").await;
    propose(&f, web, 4, "p4", "release").await;
    f.open(api, &f.bob, 1).await;
    for number in 1..=4 {
        passed_check(&f, web, number).await;
    }
    let set = async |number| plan(&f, &f.dave, web, number).await;

    // Another target and another project keep the check.
    f.linked(web, 1, "#4", "depends_on").await;
    f.linked(web, 1, "bob/api-checked#1", "depends_on").await;
    assert_eq!(set(1).await["ready"], true);
    // The same target outdates it, also of a proposal that is stacked on the earlier one and
    // lands without a rewrite.
    for number in [2, 3] {
        f.linked(web, number, "#1", "depends_on").await;
        let planned = set(number).await;
        assert_eq!(errors(&planned), ["", "", "", "not_mergeable"], "{planned}");
        let gates = &planned["proposals"][3]["gates"][0];
        assert_eq!(gates["mergeable"], true, "it could merge now: {gates}");
        let why = reason(&planned, 3);
        assert!(
            why.contains("#1 by itself") && why.contains(&format!("check #{number}")),
            "{why}"
        );
        let before = mains(&f).await;
        let refused = merge(&f, &f.dave, web, number, &planned).await;
        assert_refused(refused, StatusCode::CONFLICT, "not_mergeable");
        assert_eq!(mains(&f).await, before);
    }

    // It is as the plan says: without #1's change on main, the checks of both held.
    let order = [
        "alice/web-checked#4",
        "bob/api-checked#1",
        "alice/web-checked#1",
    ];
    assert_all_merged(merge(&f, &f.dave, web, 1, &set(1).await).await, &order);
    assert_eq!(main_of(&f, web).await, p1);
    for number in [2, 3] {
        let (status, body) = merge_alone(&f, web, number).await;
        let checks = &body["details"]["groups"][0]["checks"];
        assert_eq!(checks["status"], "missing", "{body}");
        assert_refused((status, body), StatusCode::CONFLICT, "not_mergeable");
    }
    passed_check(&f, web, 3).await;
    assert_all_merged(
        merge(&f, &f.dave, web, 3, &set(3).await).await,
        &["alice/web-checked#3"],
    );
    assert_eq!(main_of(&f, web).await, stacked);
    hooks::CHECKS.lock().remove(web);
}

/// A commit with the change ID `[seed; 16]` and one file of its own, signed with `key`.
fn signed(objects: &mut Objects, seed: u8, parent: &Bytes, key: &PrivateKey) -> Bytes {
    let file = format!("s{seed}.txt");
    let tree = objects.tree(&[("a.txt", b"a\n"), (&file, b"s\n")]);
    let headers = format!("change-id {}\n", change(seed));
    let body = commit_body(&tree, &[parent], COMMIT_TIME, &headers, "signed\n");
    objects.raw(ObjectKind::Commit, &sign(&body, key, "git"))
}

#[tokio::test]
async fn a_set_with_user_keys_only_takes_what_lands_without_a_rewrite() {
    let (web, api) = ("alice/web-signed", "bob/api-signed");
    let f = Fixture::new(web, api).await;
    let alice_key = key(1, "");
    signing_keys::add(&f.state.db, &f.alice, "", &public_line(&alice_key))
        .await
        .unwrap();
    f.configure(|row| {
        row.trunk_merge_changes_signed = Set(true);
        row.trunk_merge_server_signed = Set(false);
    })
    .await;
    let trunk = main_of(&f, web).await;
    let mut objects = Objects::new();
    let below = signed(&mut objects, 31, &trunk, &alice_key);
    let above = signed(&mut objects, 32, &below, &alice_key);
    let beside = signed(&mut objects, 33, &trunk, &alice_key);
    let updates = [("below", &below), ("above", &above), ("beside", &beside)]
        .map(|(name, commit)| update(name, None, Some(commit)));
    super::push_pack(&f.app, web, objects.finish(), updates.into()).await;
    propose(&f, web, 1, "below", "main").await;
    propose(&f, web, 2, "above", "main").await;
    propose(&f, web, 3, "beside", "main").await;
    f.linked(web, 2, "#1", "depends_on").await;
    f.linked(web, 3, "#2", "depends_on").await;

    // Each of them starts at main, so each could merge now. After #2, #3 would be rewritten.
    let set = plan(&f, &f.dave, web, 3).await;
    assert_eq!(errors(&set), ["", "", "signature_required"], "{set}");
    let why = reason(&set, 2);
    assert!(why.contains("rebase #3 onto #2"), "{why}");
    let refused = merge(&f, &f.dave, web, 3, &set).await;
    assert_refused(refused, StatusCode::CONFLICT, "not_mergeable");
    assert_eq!(main_of(&f, web).await, trunk);

    // #2 is stacked on #1, so both land as they are.
    let set = plan(&f, &f.dave, web, 2).await;
    let order = ["alice/web-signed#1", "alice/web-signed#2"];
    assert_all_merged(merge(&f, &f.dave, web, 2, &set).await, &order);
    assert_eq!(main_of(&f, web).await, above);
    // And #3 fails, as the plan said.
    let refused = merge_alone(&f, web, 3).await;
    assert_refused(refused, StatusCode::CONFLICT, "signature_required");
}

#[tokio::test]
async fn proposals_that_need_each_other_are_an_internal_error() {
    let f = Fixture::new(WEB, API).await;
    for n in 1..=2 {
        f.open(WEB, &f.alice, n).await;
        f.open(API, &f.bob, n).await;
    }
    f.linked(WEB, 2, "#1", "depends_on").await;
    f.linked(WEB, 2, "bob/api#2", "depends_on").await;
    f.linked(WEB, 1, "bob/api#1", "depends_on").await;
    // The server never adds the link that closes the cycle.
    proposal_link::ActiveModel {
        from_proposal_id: Set(id_of(&f, API, 1).await),
        to_proposal_id: Set(id_of(&f, WEB, 1).await),
        kind: Set(ProposalLinkKind::DependsOn),
        created_by_id: Set(None),
        created_at: Set(Utc::now()),
    }
    .insert(&f.state.db)
    .await
    .unwrap();

    let before = mains(&f).await;
    let head = f.detail(API, 2).await["proposal"]["head_commit_id"].clone();
    // web#1 is in the cycle. web#2 only leads to it, and needs api#2 too, which could merge.
    let confirmed = json!([{ "path": API, "number": 2, "head_commit_id": head }]);
    for (number, proposals) in [(1, json!([])), (2, confirmed)] {
        let resource = format!("proposals/{number}/merge-set");
        let query = [("dry_run", "true")];
        let reply = rest(&f.app, &f.dave, "POST", WEB, &resource, &query, None).await;
        let reply = (reply.status, reply.json());
        assert_refused(reply, StatusCode::INTERNAL_SERVER_ERROR, "internal");
        let body = json!({ "proposals": proposals });
        let reply = f.at(WEB, &f.dave, "POST", &resource, Some(body)).await;
        assert_refused(reply, StatusCode::INTERNAL_SERVER_ERROR, "internal");
    }
    assert_eq!(mains(&f).await, before);
    assert_eq!(state(&f, API, 2).await, "open");
}

#[tokio::test]
async fn a_set_closes_the_issues_of_its_proposals() {
    let f = Fixture::new(WEB, API).await;
    f.open(WEB, &f.alice, 1).await;
    f.open(API, &f.bob, 1).await;
    f.linked(WEB, 1, "bob/api#1", "depends_on").await;
    let mut issues = Vec::new();
    for path in [WEB, API] {
        let project = find_by_path(&f.state.db, path).await.unwrap().unwrap();
        for number in [40, 41] {
            let item = work_item::ActiveModel {
                id: Set(WorkItemId::new()),
                project_id: Set(project.id.clone()),
                scoped_id: Set(number),
                kind: Set(WorkItemKind::Issue),
                created_at: Set(Utc::now()),
            };
            let item = item.insert(&f.state.db).await.unwrap();
            let issue = issue::ActiveModel {
                id: Set(IssueId::new()),
                work_item_id: Set(item.id),
                author_id: Set(f.alice.id.clone()),
                issue_type_id: Set(None),
                name: Set("Issue".to_owned()),
                body: Set(String::new()),
                form_values: Set(None),
                answer_comment_id: Set(None),
                state: Set(IssueState::Open),
                created_at: Set(Utc::now()),
                updated_at: Set(Utc::now()),
            };
            issues.push(issue.insert(&f.state.db).await.unwrap().id);
        }
        // Each proposal closes one of the two issues of its project.
        let patch = Some(json!({ "closes": [40] }));
        let (status, body) = f.at(path, &f.dave, "PATCH", "proposals/1", patch).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    let set = plan(&f, &f.dave, WEB, 1).await;
    let order = ["bob/api#1", "alice/web#1"];
    assert_all_merged(merge(&f, &f.dave, WEB, 1, &set).await, &order);
    let mut states = Vec::new();
    for id in issues {
        let issue = issue::Entity::find_by_id(id)
            .one(&f.state.db)
            .await
            .unwrap();
        states.push(issue.unwrap().state);
    }
    use IssueState::{Closed, Open};
    assert_eq!(states, [Closed, Open, Closed, Open]);
}
