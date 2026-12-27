//! Merges of very many parents, and conflicts of very many sides: what a push takes works
//! everywhere, and one more is refused before anything reads it.

use bytes::Bytes;
use prost::Message as _;
use sea_orm::ActiveValue::Set;
use serde_json::{Value, json};
use shelter_proto::ObjectKind;
use shelter_proto::git;
use shelter_proto::pb;
use shelter_proto::pb::RefKind;
use shelter_proto::walk::{MAX_CONFLICT_SIDES, MAX_PARENTS};
use treat::axum::http::StatusCode;

use super::fixture::ProjectFixture;
use super::git_http::{run_git, spawn_server};
use super::objects::{COMMIT_TIME, Objects, commit_body};
use super::{TestUser, call, call_err, project_uri, push_request, router, update};
use crate::server::ingest::ingest_pack;
use crate::server::project::Limits;
use crate::server::prune::prune;
use crate::server::storage::next_op;

const PATH: &str = "alice/wide";

/// A commit of `tree` on `parents` whose change ID ends in `change`.
fn commit(objects: &mut Objects, change: u32, parents: &[&Bytes], tree: &[u8]) -> Bytes {
    let mut id = [7; 16];
    id[12..].copy_from_slice(&change.to_be_bytes());
    let headers = format!("change-id {}\n", git::encode_reverse_hex(&id));
    let message = format!("change {change}\n");
    objects.raw(
        ObjectKind::Commit,
        &commit_body(tree, parents, COMMIT_TIME, &headers, &message),
    )
}

/// The tree of `README`, which has the content `readme`, and the files `0000` to `count` - 1.
fn tree(objects: &mut Objects, readme: &str, files: std::ops::Range<usize>) -> Bytes {
    let readme = objects.raw(ObjectKind::File, readme.as_bytes());
    let file = objects.raw(ObjectKind::File, b"side\n");
    let names: Vec<String> = files.map(|n| format!("{n:04}")).collect();
    let mut entries: Vec<(&str, &str, &[u8])> = vec![("100644", "README", &readme)];
    entries.extend(
        names
            .iter()
            .map(|name| ("100644", name.as_str(), &file[..])),
    );
    objects.tree_entries(&entries)
}

/// The commit at the start of each project, with the `README` `base`.
fn base(objects: &mut Objects) -> Bytes {
    let tree = tree(objects, "base\n", 0..0);
    commit(objects, 0, &[], &tree)
}

/// A merge of `parents` parents: `base`, and commits on it that each add a file. The merge changes
/// the `README` itself.
fn merge_of(objects: &mut Objects, base: &Bytes, parents: usize) -> Bytes {
    let mut sides = vec![base.clone()];
    for n in 0..parents - 1 {
        let tree = tree(objects, "base\n", n..n + 1);
        sides.push(commit(objects, 1 + n as u32, &[base], &tree));
    }
    let tree = tree(objects, "merge\n", 0..parents - 1);
    commit(objects, 1_000_000, &sides.iter().collect::<Vec<_>>(), &tree)
}

/// The project's operation, stored packs, and refs, which a refused push leaves as they are.
async fn state_of(f: &ProjectFixture) -> (u64, Vec<String>, pb::View) {
    let project = f.project().await;
    let packs = f.store.pack_ids(project.id).await;
    (project.current_op().seq, packs, f.view().await)
}

/// A project whose bookmark `main` is at the first commit.
async fn project() -> (ProjectFixture, Bytes) {
    let f = ProjectFixture::new(PATH).await;
    let mut objects = Objects::new();
    let base = base(&mut objects);
    f.push(objects, vec![update("main", None, Some(&base))])
        .await;
    (f, base)
}

async fn read(app: &treat::axum::Router, caller: &TestUser, resource: &str) -> Value {
    let reply = super::rest(app, caller, "GET", PATH, resource, &[("limit", "1")], None).await;
    assert_eq!(reply.status, StatusCode::OK, "{resource}: {:?}", reply.body);
    reply.json()
}

/// How many parents the server shows for `commit`.
async fn parents_of(app: &treat::axum::Router, caller: &TestUser, commit: &Bytes) -> usize {
    let view = read(app, caller, &format!("commits/{}", hex::encode(commit))).await;
    view["commit"]["parents"].as_array().unwrap().len()
}

/// Reads the merge `commit` with `parents` parents in every view.
async fn read_merge(app: &treat::axum::Router, caller: &TestUser, commit: &Bytes, parents: usize) {
    let id = hex::encode(commit);
    let listed = &read(app, caller, "log").await["commits"][0];
    assert_eq!(listed["commitId"], id.as_str(), "{listed}");
    assert_eq!(listed["parents"].as_array().unwrap().len(), parents);
    assert_eq!(parents_of(app, caller, commit).await, parents);
    let diff = read(app, caller, &format!("diff/{id}")).await;
    assert_eq!(diff["files"].as_array().unwrap().len(), 1, "{diff}");
    assert_eq!(diff["files"][0]["path"], "README");
    let conflicts = read(app, caller, &format!("conflicts/{id}")).await;
    assert_eq!(conflicts["paths"], json!([]));
    let file = read(app, caller, &format!("files/{id}/README")).await;
    assert_eq!(file["file"]["text"], "merge\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_merge_at_the_limit_works_everywhere() {
    let (f, base) = project().await;
    let mut objects = Objects::new();
    let merge = merge_of(&mut objects, &base, MAX_PARENTS);
    f.push(objects, vec![update("wide", None, Some(&merge))])
        .await;
    read_merge(&f.app, &f.alice, &merge, MAX_PARENTS).await;
    let mut objects = Objects::new();
    let tree = objects.tree(&[("README", b"base\n"), ("trunk", b"trunk\n")]);
    let trunk = commit(&mut objects, 2_000_000, &[&base], &tree);
    f.push(objects, vec![update("main", Some(&base), Some(&trunk))])
        .await;

    // A proposal of it, which a merge rebases with all its parents.
    f.configure(|row| row.trunk_merge_approvals_required = Set(0))
        .await;
    let body = json!({ "title": "Wide", "source": { "bookmark": "wide" } });
    let (status, detail) = f.rest(&f.alice, "POST", "proposals", &[], Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{detail}");
    let body = json!({ "head_commit_id": hex::encode(&merge), "strategy": "rebase" });
    let (status, merged) = f
        .rest(&f.dave, "POST", "proposals/1/merge", &[], Some(body))
        .await;
    assert_eq!(status, StatusCode::OK, "{merged}");
    let merged = f.target(RefKind::Bookmark, "main").await.unwrap();
    assert_ne!(merged, trunk);
    assert_eq!(parents_of(&f.app, &f.alice, &merged).await, MAX_PARENTS - 1);
    let folder = read(&f.app, &f.alice, "files/main").await;
    // Every side's file, `README`, and `trunk`.
    assert_eq!(folder["entries"].as_array().unwrap().len(), MAX_PARENTS + 1);

    // Clones of both protocols, also after a prune and a restart.
    prune(f.store.storage.clone(), &f.project_path(), false)
        .await
        .unwrap();
    let app = router(f.store.state(Limits::default()).await);
    let (base_url, server) = spawn_server(app.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let url = format!("{base_url}/{PATH}.git");
    run_git(dir.path(), &["clone", "-q", "--bare", &url, "copy"]).await;
    let copy = dir.path().join("copy");
    assert_eq!(run_git(&copy, &["show", "main:README"]).await, "merge\n");
    run_git(&copy, &["fsck", "--full"]).await;
    server.abort();
    let uri = format!("{}/fetch", project_uri(PATH));
    let (status, _) = call(
        &app,
        "POST",
        &uri,
        pb::FetchRequest::default().encode_to_vec(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn a_push_with_one_parent_too_many_is_refused_and_leaves_nothing() {
    let (f, base) = project().await;
    let refusal = |commit: &Bytes| {
        let commit = hex::encode(commit);
        format!("commit {commit}: 1001 parents are more than the 1000 allowed")
    };
    let uri = format!("{}/push", project_uri(PATH));
    let before = state_of(&f).await;

    // In the push itself, below its head. The expected target of the ref is wrong too, but the
    // refusal comes before the refs are looked at.
    let mut objects = Objects::new();
    let merge = merge_of(&mut objects, &base, MAX_PARENTS + 1);
    let tree = tree(&mut objects, "head\n", 0..0);
    let head = commit(&mut objects, 2_000_000, &[&merge], &tree);
    let request = push_request(objects.finish(), vec![update("main", None, Some(&head))]);
    let (status, error) = call_err(&f.app, "POST", &uri, request.encode_to_vec()).await;
    assert_eq!(
        (status, &error.code[..]),
        (StatusCode::BAD_REQUEST, "too_many_parents")
    );
    assert_eq!(error.message, refusal(&merge));
    assert_eq!(state_of(&f).await, before);

    // In a pack that was uploaded before, which is gone then: no push can publish it.
    let mut objects = Objects::new();
    let merge = merge_of(&mut objects, &base, MAX_PARENTS + 1);
    let pack = f.upload(objects).await;
    let request = pb::PushRequest {
        packs: vec![pack.clone()],
        ..push_request(Bytes::new(), vec![update("wide", None, Some(&merge))])
    };
    let (_, error) = call_err(&f.app, "POST", &uri, request.encode_to_vec()).await;
    assert_eq!(
        (&error.code[..], error.message),
        ("too_many_parents", refusal(&merge))
    );
    assert_eq!(state_of(&f).await, before);
    let (_, error) = call_err(&f.app, "POST", &uri, request.encode_to_vec()).await;
    assert_eq!(error.code, "unknown_pack");
}

#[tokio::test]
async fn a_proposal_with_one_parent_too_many_is_refused_and_leaves_nothing() {
    let (f, base) = project().await;
    let before = state_of(&f).await;
    let propose = async |objects: Objects, head: &Bytes| {
        let source =
            json!({ "head_commit_id": hex::encode(head), "packs": [f.upload(objects).await] });
        let body = json!({ "title": "Wide", "source": { "anonymous": source } });
        f.rest(&f.alice, "POST", "proposals", &[], Some(body)).await
    };
    // The stack has too many commits as well, which would be found by following the parents.
    let mut objects = Objects::new();
    let merge = merge_of(&mut objects, &base, MAX_PARENTS + 1);
    let (status, error) = propose(objects, &merge).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
    assert_eq!(error["code"], "too_many_parents", "{error}");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains(&hex::encode(&merge)),
        "{error}"
    );
    assert_eq!(state_of(&f).await, before);
    assert!(f.row(1).await.is_none());

    // At the limit it opens, as the first proposal.
    let mut objects = Objects::new();
    let merge = merge_of(&mut objects, &base, MAX_PARENTS);
    let (status, detail) = propose(objects, &merge).await;
    assert_eq!(status, StatusCode::CREATED, "{detail}");
    assert_eq!(f.target(RefKind::Proposal, "pr-1").await, Some(merge));
}

/// A push refuses such a merge, but storage can have one from before, or from a restored backup.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stored_merge_of_more_parents_stays_readable() {
    const PARENTS: usize = MAX_PARENTS + 200;
    let (f, base) = project().await;
    let mut objects = Objects::new();
    let merge = merge_of(&mut objects, &base, PARENTS);
    let project = f.project().await;
    let pack = ingest_pack(&project, objects.finish(), &[])
        .await
        .unwrap()
        .response
        .pack_id;
    // The same commit again, in another pack that is uploaded before the first is published.
    let mut again = Objects::new();
    let same = merge_of(&mut again, &base, PARENTS);
    assert_eq!(same, merge);
    let on_top = tree(&mut again, "next\n", 0..1);
    let next = commit(&mut again, 2_000_000, &[&merge], &on_top);
    let again = f.upload(again).await;
    let mut op = next_op(&project.current_op(), "restore".into(), "test".into());
    op.packs.push(pack.clone());
    op.added_packs.push(pack);
    op.view.as_mut().unwrap().bookmarks[0].target = Some(pb::RefTarget::normal(merge.clone()));
    assert!(f.store.storage.publish_op(project.id, &op).await.unwrap());

    // A server that starts with it.
    let app = router(f.store.state(Limits::default()).await);
    read_merge(&app, &f.alice, &merge, PARENTS).await;
    let report = prune(f.store.storage.clone(), &f.project_path(), true)
        .await
        .unwrap();
    assert_eq!(report.removed_objects, 0);

    // Pushes on top of it work, also with its own objects among those sent.
    let request = pb::PushRequest {
        packs: vec![again],
        ..push_request(
            Bytes::new(),
            vec![update("main", Some(&merge), Some(&next))],
        )
    };
    let response = super::push(&app, PATH, request).await;
    assert!(response.accepted, "{response:?}");
    let mut objects = Objects::new();
    let tree = tree(&mut objects, "last\n", 0..2);
    let last = commit(&mut objects, 2_000_001, &[&next, &merge], &tree);
    super::push_pack(
        &app,
        PATH,
        objects.finish(),
        vec![update("main", Some(&next), Some(&last))],
    )
    .await;
    // Its own `README` and a second file.
    let diff = read(&app, &f.alice, "diff/main").await;
    assert_eq!(diff["changed"], 2, "{diff}");
}

/// Git writes no such commits, but reads them, and each mention costs what a parent costs.
#[tokio::test]
async fn a_parent_that_is_named_again_counts_again() {
    let (f, base) = project().await;
    let mut objects = Objects::new();
    let tree_id = tree(&mut objects, "merge\n", 0..0);
    let merge = commit(&mut objects, 1, &[&base; MAX_PARENTS], &tree_id);
    f.push(objects, vec![update("main", Some(&base), Some(&merge))])
        .await;
    read_merge(&f.app, &f.alice, &merge, MAX_PARENTS).await;

    let mut objects = Objects::new();
    let tree_id = tree(&mut objects, "merge\n", 0..0);
    let merge = commit(&mut objects, 2, &[&base; MAX_PARENTS + 1], &tree_id);
    let request = push_request(objects.finish(), vec![super::force("main", &merge)]);
    let uri = format!("{}/push", project_uri(PATH));
    let before = state_of(&f).await;
    let (_, error) = call_err(&f.app, "POST", &uri, request.encode_to_vec()).await;
    assert_eq!(error.code, "too_many_parents");
    assert_eq!(state_of(&f).await, before);
}

/// A commit on `base` whose `README` is a conflict of `sides` sides.
fn conflict_of(objects: &mut Objects, base: &Bytes, sides: usize) -> Bytes {
    let terms: Vec<Bytes> = (0..2 * sides - 1)
        .map(|n| tree(objects, &format!("term {n}\n"), 0..0))
        .collect();
    let ids: Vec<String> = terms.iter().map(hex::encode).collect();
    let labels: Vec<String> = (0..terms.len()).map(|n| format!("label {n}\n")).collect();
    let headers = format!(
        "jj:trees {}\njj:conflict-labels {}",
        ids.join(" "),
        labels.join(" ")
    );
    let body = commit_body(&terms[0], &[base], COMMIT_TIME, &headers, "conflict\n");
    objects.raw(ObjectKind::Commit, &body)
}

#[tokio::test]
async fn a_conflict_has_a_limit_of_sides() {
    let (f, base) = project().await;
    let mut objects = Objects::new();
    let conflict = conflict_of(&mut objects, &base, MAX_CONFLICT_SIDES);
    f.push(objects, vec![update("conflict", None, Some(&conflict))])
        .await;
    let conflicts = read(&f.app, &f.alice, "conflicts/conflict").await;
    assert_eq!(conflicts["paths"][0]["path"], "README", "{conflicts}");
    read(&f.app, &f.alice, "conflicts/conflict/README").await;
    let diff = read(&f.app, &f.alice, "diff/conflict").await;
    assert_eq!(diff["files"][0]["conflicted"], true, "{diff}");
    // A commit on top keeps the conflict, and one after it resolves it.
    let mut objects = Objects::new();
    let next = conflict_of(&mut objects, &conflict, MAX_CONFLICT_SIDES);
    let resolved = tree(&mut objects, "resolved\n", 0..0);
    let last = commit(&mut objects, 1, &[&next], &resolved);
    f.push(
        objects,
        vec![update("conflict", Some(&conflict), Some(&last))],
    )
    .await;

    let before = state_of(&f).await;
    let mut objects = Objects::new();
    let conflict = conflict_of(&mut objects, &base, MAX_CONFLICT_SIDES + 1);
    let request = push_request(objects.finish(), vec![super::force("conflict", &conflict)]);
    let uri = format!("{}/push", project_uri(PATH));
    let (status, error) = call_err(&f.app, "POST", &uri, request.encode_to_vec()).await;
    assert_eq!(
        (status, &error.code[..]),
        (StatusCode::BAD_REQUEST, "too_many_sides")
    );
    let reason = "a conflict of 1001 sides has more than the 1000 allowed";
    assert_eq!(
        error.message,
        format!("commit {}: {reason}", hex::encode(&conflict))
    );
    assert_eq!(state_of(&f).await, before);
}
