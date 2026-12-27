//! What a proposal's combined diff covers ([`crate::server::proposals::ranges`]): the Files tab, its
//! file count, and the `Viewed` marks.

use bytes::Bytes;
use sea_orm::ActiveValue::Set;
use serde_json::{Value, json};
use treat::axum::http::StatusCode;
use treat::extract::Extract;

use super::fixture::ProjectFixture;
use super::objects::{Objects, change};
use super::update;
use super::visibility::set_visibility;
use crate::server::auth::Visitor;
use crate::server::enums::ProjectVisibility;
use crate::server::proposals::rpc;
use crate::server::reads::DiffView;

/// A public project that merges without approvals, so a visitor reads its diffs.
async fn project(path: &'static str) -> ProjectFixture {
    let f = ProjectFixture::new(path).await;
    set_visibility(&f.state, path, ProjectVisibility::Public).await;
    f.configure(|row| row.trunk_merge_approvals_required = Set(0))
        .await;
    f
}

async fn propose(f: &ProjectFixture, cuts: &[String]) {
    let body = json!({ "title": "P", "source": { "bookmark": "feature" }, "cuts": cuts });
    let (status, detail) = f.rest(&f.alice, "POST", "proposals", &[], Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{detail}");
}

async fn get(f: &ProjectFixture, resource: &str) -> Value {
    let (status, body) = f.rest(&f.bob, "GET", resource, &[], None).await;
    assert_eq!(status, StatusCode::OK, "{resource}: {body}");
    body
}

async fn visitor(f: &ProjectFixture) -> Extract<Visitor> {
    let request = treat::axum::http::Request::builder()
        .uri("/")
        .body(())
        .unwrap();
    let (parts, ()) = request.into_parts();
    Extract::for_test(super::extract::<Visitor>(&f.state, &parts).await.unwrap())
}

/// The combined diff of the commits that two IDs of a detail name.
async fn diff(f: &ProjectFixture, from: &Value, to: &Value) -> DiffView {
    let [from, to] = [from, to].map(|id| id.as_str().unwrap().to_owned());
    rpc::proposal_diff(&f.state, visitor(f).await, f.path.into(), 1, from, to)
        .await
        .unwrap()
}

fn paths(diff: &DiffView) -> Vec<&str> {
    diff.files.iter().map(|file| &*file.path).collect()
}

fn start(diff: &DiffView) -> Option<&str> {
    diff.from.as_ref().map(|commit| &*commit.commit_id)
}

/// The diff of the whole stack, from the target as it is now, and the proposal's detail.
async fn stack_diff(f: &ProjectFixture) -> (DiffView, Value) {
    let detail = get(f, "proposals/1").await;
    let proposal = &detail["proposal"];
    (
        diff(f, &proposal["base_commit_id"], &proposal["head_commit_id"]).await,
        detail,
    )
}

/// The proposal builds on another one, which landed as a squash.
#[tokio::test]
async fn what_landed_with_another_proposal_adds_no_files() {
    let f = project("alice/on-squash-files").await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", &[("t.txt", "t\n")]);
    let a = objects.commit_files(10, &[&t1], "a", &[("a.txt", "1\n"), ("t.txt", "t\n")]);
    let b = objects.commit_files(11, &[&a], "b", &[("a.txt", "2\n"), ("t.txt", "t\n")]);
    let files = [("a.txt", "2\n"), ("c.txt", "c\n"), ("t.txt", "t\n")];
    let c = objects.commit_files(12, &[&b], "c", &files);
    let updates = [("main", &t1), ("feature", &c), ("first", &b)]
        .map(|(name, commit)| update(name, None, Some(commit)));
    f.push(objects, updates.into()).await;
    propose(&f, &[]).await;
    assert_eq!(paths(&stack_diff(&f).await.0), ["a.txt", "c.txt"]);
    let body = json!({ "title": "First", "source": { "bookmark": "first" } });
    let (status, _) = f.rest(&f.alice, "POST", "proposals", &[], Some(body)).await;
    assert_eq!(status, StatusCode::CREATED);
    let body = json!({ "head_commit_id": hex::encode(&b), "strategy": "squash" });
    let merge = f.rest(&f.dave, "POST", "proposals/2/merge", &[], Some(body));
    assert_eq!(merge.await.0, StatusCode::OK);

    let (diff, detail) = stack_diff(&f).await;
    assert_eq!(
        (paths(&diff), start(&diff)),
        (vec!["c.txt"], Some(&*hex::encode(&b)))
    );
    assert_eq!(detail["fork_commit_id"], hex::encode(&b));
    let progress = get(&f, "proposals/1/progress").await;
    assert_eq!(progress["file_count"], 1);
}

#[tokio::test]
async fn a_target_that_moves_on_adds_no_files_and_keeps_viewed_marks() {
    let f = project("alice/behind").await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", &[("a.txt", "1\n2\n3\n4\n5\n6\n")]);
    let a = objects.commit_files(10, &[&t1], "a", &[("a.txt", "1\n2\n3\n4\n5\nmine\n")]);
    let b = objects.commit_files(
        11,
        &[&a],
        "b",
        &[("a.txt", "1\n2\n3\n4\n5\nmine\n"), ("b.txt", "b\n")],
    );
    // Trunk changes a file of the proposal too, above the line that it changes.
    let t2 = objects.commit_files(
        2,
        &[&t1],
        "trunk moves on",
        &[
            ("a.txt", "0\n1\n2\n3\n4\n5\n6\n"),
            ("x.txt", "x\n"),
            ("y.txt", "y\n"),
        ],
    );
    let refs = [("main", &t1), ("feature", &b), ("later", &t2)];
    let refs = refs.map(|(name, id)| update(name, None, Some(id)));
    f.push(objects, refs.to_vec()).await;
    propose(&f, &[change(10)]).await;
    let (status, body) = f
        .rest(&f.bob, "PUT", "proposals/1/files/viewed/a.txt", &[], None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let thread = json!({ "change_id": change(10), "commit_id": hex::encode(&a), "file_path": "a.txt",
        "side": "old", "line": 6, "body": "Why?" });
    let (status, thread) = f
        .rest(&f.bob, "POST", "proposals/1/threads", &[], Some(thread))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{thread}");
    let (before, _) = stack_diff(&f).await;

    f.push(Objects::new(), vec![update("main", Some(&t1), Some(&t2))])
        .await;
    let (after, detail) = stack_diff(&f).await;
    assert_eq!(detail["proposal"]["base_commit_id"], hex::encode(&t2));
    assert_eq!(detail["fork_commit_id"], hex::encode(&t1));
    assert_eq!(paths(&after), ["a.txt", "b.txt"]);
    assert_eq!(start(&after), Some(&*hex::encode(&t1)));
    assert_eq!(
        (&after.files, after.additions, after.deletions),
        (&before.files, 2, 1)
    );
    let progress = get(&f, "proposals/1/progress").await;
    assert_eq!(progress["file_count"], 2);
    assert_eq!(progress["viewed_files"], json!(["a.txt"]));

    // A thread on the old side is on the line that the diff shows, not on trunk's.
    let lines = rpc::proposal_range_threads(
        &f.state,
        visitor(&f).await,
        f.path.into(),
        1,
        hex::encode(&t2),
        hex::encode(&b),
    );
    let lines = lines.await.unwrap().lines;
    assert_eq!(lines.iter().map(|line| line.line).collect::<Vec<_>>(), [6]);

    // The first group starts there too, and the second after the first.
    let [first, second] = [0, 1].map(|at| &detail["groups"][at]["tip_commit_id"]);
    assert_eq!(
        paths(&diff(&f, &detail["proposal"]["base_commit_id"], first).await),
        ["a.txt"]
    );
    assert_eq!(paths(&diff(&f, first, second).await), ["b.txt"]);
}

#[tokio::test]
async fn merging_the_target_into_a_proposal_adds_no_files() {
    let f = project("alice/updated").await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", &[("a.txt", "a\n")]);
    let x = objects.commit_files(2, &[&t1], "x", &[("a.txt", "a\n"), ("x.txt", "x\n")]);
    let y = objects.commit_files(3, &[&t1], "y", &[("a.txt", "a\n"), ("y.txt", "y\n")]);
    let both = [("a.txt", "a\n"), ("x.txt", "x\n"), ("y.txt", "y\n")];
    let t2 = objects.commit_files(4, &[&x, &y], "both", &both);
    // The proposal merges one side of trunk, then also the other: two merge bases with trunk.
    let a = objects.commit_files(10, &[&t1], "a", &[("a.txt", "mine\n")]);
    let ax = objects.commit_files(
        11,
        &[&a, &x],
        "merge x",
        &[("a.txt", "mine\n"), ("x.txt", "x\n")],
    );
    let all = [("a.txt", "mine\n"), ("x.txt", "x\n"), ("y.txt", "y\n")];
    let axy = objects.commit_files(12, &[&ax, &y], "merge y", &all);
    let refs = [("main", &t2), ("feature", &ax), ("later", &axy)];
    let refs = refs.map(|(name, id)| update(name, None, Some(id)));
    f.push(objects, refs.to_vec()).await;
    propose(&f, &[]).await;

    let (merged, detail) = stack_diff(&f).await;
    assert_eq!(
        (paths(&merged), start(&merged)),
        (vec!["a.txt"], Some(&*hex::encode(&x)))
    );
    assert_eq!(detail["fork_commit_id"], hex::encode(&x));

    f.push(
        Objects::new(),
        vec![update("feature", Some(&ax), Some(&axy))],
    )
    .await;
    let (merged, detail) = stack_diff(&f).await;
    assert_eq!((paths(&merged), start(&merged)), (vec!["a.txt"], None));
    assert_eq!(detail["fork_commit_id"], Value::Null);
    assert_eq!(get(&f, "proposals/1/progress").await["file_count"], 1);
}

#[tokio::test]
async fn merged_groups_leave_out_what_landed_between_them() {
    let f = project("alice/between").await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", &[("t.txt", "t\n")]);
    let a = objects.commit_files(10, &[&t1], "a", &[("a.txt", "a\n"), ("t.txt", "t\n")]);
    let b = objects.commit_files(
        11,
        &[&a],
        "b",
        &[("a.txt", "a2\n"), ("b.txt", "b\n"), ("t.txt", "t\n")],
    );
    f.push(
        objects,
        vec![
            update("main", None, Some(&t1)),
            update("feature", None, Some(&b)),
        ],
    )
    .await;
    propose(&f, &[change(10)]).await;
    let merge = async |groups: Value| {
        let mut body = groups;
        body["head_commit_id"] = get(&f, "proposals/1").await["proposal"]["head_commit_id"].clone();
        let (status, result) = f
            .rest(&f.dave, "POST", "proposals/1/merge", &[], Some(body))
            .await;
        assert_eq!(status, StatusCode::OK, "{result}");
        result["new_target"].as_str().unwrap().to_owned()
    };
    let landed: Bytes = hex::decode(merge(json!({ "groups": 1 })).await)
        .unwrap()
        .into();

    // The rest of the stack, once other work landed on top of the first group.
    let mut objects = Objects::new();
    let files = [("a.txt", "a\n"), ("other.txt", "o\n"), ("t.txt", "t\n")];
    let other = objects.commit_files(2, &[&landed], "other work", &files);
    f.push(objects, vec![update("main", Some(&landed), Some(&other))])
        .await;
    let (rest, detail) = stack_diff(&f).await;
    assert_eq!(
        (paths(&rest), start(&rest)),
        (vec!["a.txt", "b.txt"], Some(&*hex::encode(&landed)))
    );
    assert_eq!(detail["fork_commit_id"], hex::encode(&landed));
    merge(json!({})).await;

    let detail = get(&f, "proposals/1").await;
    assert_eq!(detail["proposal"]["state"], "merged");
    assert_eq!(detail["fork_commit_id"], hex::encode(&t1));
    let [first, last] = [0, 1].map(|at| &detail["groups"][at]);
    let all = diff(
        &f,
        &first["merged_base_commit_id"],
        &last["merged_head_commit_id"],
    )
    .await;
    assert_eq!((paths(&all), start(&all)), (vec!["a.txt", "b.txt"], None));
    assert!(
        all.files[0].patch.as_ref().unwrap().contains("new file"),
        "{:?}",
        all.files[0]
    );
    let own = diff(
        &f,
        &last["merged_base_commit_id"],
        &last["merged_head_commit_id"],
    )
    .await;
    assert_eq!(
        (paths(&own), start(&own)),
        (vec!["a.txt", "b.txt"], Some(&*hex::encode(&other)))
    );
}
