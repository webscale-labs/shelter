//! Merging a proposal with everything it depends on
//! ([`crate::server::proposals::links::merge_set`]).

use std::sync::Arc;

use bytes::Bytes;
use serde_json::{Value, json};
use shelter_proto::pb;
use treat::axum::http::StatusCode;

use super::objects::{Objects, change};
use super::proposals_links::{API, Fixture, WEB, assert_refused};
use super::proposals_merge::concurrent_pusher;
use super::{TestUser, code, rest, update};
use crate::server::proposals::merge::hooks;
use crate::server::proposals::rows;
use crate::server::push;
use crate::server::storage::ProjectPath;

/// The plan of merging proposal `#number` of the project at `path` as `caller`.
async fn plan(f: &Fixture, caller: &TestUser, path: &str, number: u8) -> Value {
    let resource = format!("proposals/{number}/merge-set");
    let query = [("dry_run", "true")];
    let reply = rest(&f.app, caller, "POST", path, &resource, &query, None).await;
    let plan = reply.json();
    assert_eq!(reply.status, StatusCode::OK, "{plan}");
    let ready = (plan["proposals"].as_array().unwrap().iter())
        .all(|proposal| proposal["error"].is_null());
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
        .map(|proposal| format!("{}#{}", proposal["path"].as_str().unwrap(), proposal["number"]))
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
        json!({ "unmerged": [], "satisfied": true })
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
        assert!(reply.to_string().contains(file), "{file} is not on main: {reply}");
    }

    let (status, body) = f
        .at(WEB, &f.dave, "POST", "proposals/1/merge-set", Some(json!({ "proposals": [] })))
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
    assert_eq!(names(&set["proposals"]), ["alice/web#2", "bob/api#1", "alice/web#1"]);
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
    hooks::BEFORE_PUBLISH
        .lock()
        .insert(api.to_owned(), concurrent_pusher(project, "p1", vec![other]));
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
    assert_eq!(names(&set["proposals"]), ["bob/api#1", "bob/api#2", "alice/web#1"]);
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
    let states = [state(&f, API, 1).await, state(&f, API, 2).await, state(&f, WEB, 1).await];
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
    assert_eq!(names(&set["proposals"]), ["bob/api#1", "alice/web#2", "alice/web#1"]);
    // The last one only depends on web#2, which the plan counts as merged.
    assert_eq!(errors(&set), ["proposal_closed", "not_mergeable", ""], "{set}");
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

    // The request ends while the second merge has its intent stored and is about to publish.
    let (reached, mut second) = tokio::sync::mpsc::unbounded_channel();
    hooks::BEFORE_PUBLISH.lock().insert(
        api.to_owned(),
        Box::new(move || {
            reached.send(()).unwrap();
            Box::pin(std::future::pending())
        }),
    );
    let during = f.clone();
    let running = tokio::spawn(async move { merge(&during, &during.dave, web, 1, &set).await });
    second.recv().await.unwrap();
    running.abort();
    assert!(running.await.unwrap_err().is_cancelled());
    hooks::BEFORE_PUBLISH.lock().remove(api);
    assert_eq!(state(&f, web, 2).await, "merged");

    // It had even published, but not recorded it.
    let path = ProjectPath::parse(api).unwrap();
    let project = f.state.registry.get(&path).await.unwrap();
    let (old, new) = (main_of(&f, api).await, commit(&f, api, 1, "head_commit_id").await);
    let context = push::PushContext::default();
    let response = push::publish(
        &project,
        push::Publish {
            packs: Vec::new(),
            pack: Bytes::new(),
            updates: vec![(pb::RefKind::Bookmark, update("main", Some(&old), Some(&new)))],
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
    for body in [None, Some(json!({ "proposals": [{ "path": WEB, "number": 1 }] }))] {
        let (status, body) = f
            .at(WEB, &f.dave, "POST", "proposals/1/merge-set", body)
            .await;
        assert_eq!((status, code(&body)), (StatusCode::BAD_REQUEST, "bad_json"), "{body}");
    }
    assert_eq!(mains(&f).await, before);
    // Without dependencies the set is the proposal alone.
    let set = plan(&f, &f.dave, WEB, 1).await;
    assert_all_merged(merge(&f, &f.dave, WEB, 1, &set).await, &["alice/web#1"]);
}
