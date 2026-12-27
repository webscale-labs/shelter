//! Trees that nest deep, and other nesting that a push or a request can choose: what a push takes
//! works everywhere, and nothing ends the server. A stack that overflows aborts the test process.

use bytes::Bytes;
use prost::Message as _;
use sea_orm::ActiveValue::Set;
use serde_json::json;
use shelter_proto::ObjectKind;
use shelter_proto::pb;
use shelter_proto::pb::RefKind;
use shelter_proto::walk::MAX_TREE_DEPTH;
use treat::axum::http::StatusCode;

use super::fixture::ProjectFixture;
use super::git_http::{git_cmd, run_git, spawn_server};
use super::objects::{Objects, object_id};
use super::wiki::{Fixture as WikiFixture, PARENT};
use super::{call, call_err, project_uri, push_request, router, update};
use crate::server::ingest::ingest_pack;
use crate::server::project::Limits;
use crate::server::prune::prune;
use crate::server::reads;
use crate::server::storage::next_op;
use crate::server::wiki_edit::{self, PageEdit, SaveTo};
use crate::server::wiki_search;

const PATH: &str = "alice/deep";
const LIMIT: usize = MAX_TREE_DEPTH as usize;

/// The path of `file` in `folders` folders `d`.
fn deep_path(folders: usize, file: &str) -> String {
    format!("{}{file}", "d/".repeat(folders))
}

/// Puts `tree` into `folders` folders `d`, each in the next.
fn nest(objects: &mut Objects, mut tree: Bytes, folders: usize) -> Bytes {
    for _ in 0..folders {
        tree = objects.tree_entries(&[("40000", "d", &tree)]);
    }
    tree
}

/// A root tree with a `README` and the file `f.txt` in `folders` folders `d`.
fn deep_tree(objects: &mut Objects, folders: usize, readme: &str, content: &str) -> Bytes {
    let leaf = objects.tree(&[("f.txt", content.as_bytes())]);
    let inner = nest(objects, leaf, folders - 1);
    let readme = objects.raw(ObjectKind::File, readme.as_bytes());
    objects.tree_entries(&[("100644", "README", &readme), ("40000", "d", &inner)])
}

/// The project's operation, stored packs, and refs, which a refused push leaves as they are.
async fn state_of(f: &ProjectFixture) -> (u64, Vec<String>, pb::View) {
    let project = f.project().await;
    let packs = f.store.pack_ids(project.id).await;
    (project.current_op().seq, packs, f.view().await)
}

/// Pushes `objects` with `main` at `commit`; the push must be refused.
async fn refused(f: &ProjectFixture, objects: Objects, commit: &Bytes) -> pb::Error {
    let request = push_request(objects.finish(), vec![super::force("main", commit)]);
    let uri = format!("{}/push", project_uri(PATH));
    let before = state_of(f).await;
    let (status, error) = call_err(&f.app, "POST", &uri, request.encode_to_vec()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{error:?}");
    assert_eq!(state_of(f).await, before);
    error
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tree_at_the_limit_works_everywhere() {
    let f = ProjectFixture::new(PATH).await;
    let path = deep_path(LIMIT, "f.txt");
    let mut objects = Objects::new();
    let tree = deep_tree(&mut objects, LIMIT, "one", "base\n");
    let base = objects.commit(1, &[], &tree, "base");
    let tree = deep_tree(&mut objects, LIMIT, "two", "base\n");
    let trunk = objects.commit(2, &[&base], &tree, "trunk");
    let tree = deep_tree(&mut objects, LIMIT, "one", "feature\n");
    let feature = objects.commit(3, &[&base], &tree, "feature");
    let bookmarks = vec![
        update("main", None, Some(&trunk)),
        update("feature", None, Some(&feature)),
    ];
    f.push(objects, bookmarks).await;

    // Browse, and download the file.
    let rest = async |resource: &str| {
        let (status, body) = f.rest(&f.alice, "GET", resource, &[], None).await;
        assert_eq!(status, StatusCode::OK, "{resource}: {body}");
        body
    };
    let folder = rest(&format!("files/main/{}", deep_path(LIMIT - 1, "d"))).await;
    assert_eq!(folder["entries"][0]["name"], "f.txt");
    let file = rest(&format!("files/feature/{path}")).await;
    assert_eq!(file["file"]["text"], "feature\n");
    let raw = f
        .rest_reply(&f.alice, "GET", &format!("raw/main/{path}"), &[], None)
        .await;
    assert_eq!(
        (raw.status, &raw.body[..]),
        (StatusCode::OK, &b"base\n"[..])
    );
    let project = f.project_path();
    let history = reads::path_log(&f.state, &project, Some("::feature"), &path, 0, None).await;
    assert_eq!(history.unwrap().commits.len(), 2);

    // Diff against the parent, and compare.
    for resource in ["diff/feature", "compare/main/feature"] {
        let diff = rest(resource).await;
        let files = diff["files"].as_array().unwrap();
        let deep = files
            .iter()
            .find(|file| file["path"] == path.as_str())
            .unwrap();
        assert_eq!(
            (&deep["additions"], &deep["deletions"]),
            (&json!(1), &json!(1))
        );
    }

    // Merge both sides.
    f.configure(|row| row.trunk_merge_approvals_required = Set(0))
        .await;
    let body = json!({ "title": "Deep", "source": { "bookmark": "feature" } });
    let (status, detail) = f.rest(&f.alice, "POST", "proposals", &[], Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{detail}");
    let body = json!({ "head_commit_id": hex::encode(&feature), "strategy": "rebase" });
    let (status, merged) = f
        .rest(&f.dave, "POST", "proposals/1/merge", &[], Some(body))
        .await;
    assert_eq!(status, StatusCode::OK, "{merged}");
    let merged = f.target(RefKind::Bookmark, "main").await.unwrap();
    assert_ne!(merged, trunk);
    let file = rest(&format!("files/main/{path}")).await;
    assert_eq!(file["file"]["text"], "feature\n");
    assert_eq!(rest("files/main/README").await["file"]["text"], "two");

    // A conflict of two such trees. Its Git tree has each of them in a folder.
    let mut objects = Objects::new();
    let terms = ["ours\n", "base\n", "theirs\n"]
        .map(|content| deep_tree(&mut objects, LIMIT, "one", content));
    let tree = objects.tree_entries(&[
        ("40000", ".jjconflict-base-0", &terms[1]),
        ("40000", ".jjconflict-side-0", &terms[0]),
        ("40000", ".jjconflict-side-1", &terms[2]),
    ]);
    let headers = format!("jj:trees {}\n", terms.each_ref().map(hex::encode).join(" "));
    let time = super::objects::COMMIT_TIME;
    let conflict = objects.commit_with(4, &[&base], &tree, time, &headers, "conflict");
    f.push(objects, vec![update("conflict", None, Some(&conflict))])
        .await;
    let conflicts = rest("conflicts/conflict").await;
    assert_eq!(conflicts["paths"][0]["path"], path.as_str(), "{conflicts}");
    rest(&format!("conflicts/conflict/{path}")).await;

    // The source archive of a release.
    let body = json!({ "tag": "v1", "revision": "main", "title": "One", "publish": true });
    let (status, release) = f.rest(&f.alice, "POST", "releases", &[], Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{release}");
    let archive = release["downloads"][0]["name"].as_str().unwrap();
    let reply = f
        .rest_reply(
            &f.alice,
            "GET",
            &format!("releases/v1/{archive}"),
            &[],
            None,
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("source.tar.gz"), &reply.body).unwrap();
    let mut listed = std::process::Command::new("tar");
    let listed = listed
        .args(["-tzf", "source.tar.gz"])
        .current_dir(&dir)
        .output()
        .unwrap();
    let listed = String::from_utf8(listed.stdout).unwrap();
    assert!(listed.lines().any(|line| line.ends_with(&path)), "{listed}");

    // Clones of both protocols, also after a prune and a restart.
    prune(f.store.storage.clone(), &f.project_path(), false)
        .await
        .unwrap();
    let app = router(f.store.state(Limits::default()).await);
    let (base_url, server) = spawn_server(app.clone()).await;
    let url = format!("{base_url}/{PATH}.git");
    run_git(dir.path(), &["clone", "-q", "--bare", &url, "copy"]).await;
    let show = ["show", &format!("main:{path}")];
    assert_eq!(run_git(&dir.path().join("copy"), &show).await, "feature\n");
    run_git(&dir.path().join("copy"), &["fsck", "--full"]).await;
    server.abort();
    let uri = format!("{}/fetch", project_uri(PATH));
    let request = pb::FetchRequest::default().encode_to_vec();
    let (status, _) = call(&app, "POST", &uri, request).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn a_wiki_page_at_the_limit_is_searched_and_edited() {
    let mut objects = Objects::new();
    let leaf = objects.tree(&[("page.md", b"# Deep\n\nneedle\n")]);
    let tree = nest(&mut objects, leaf, LIMIT);
    let commit = objects.commit(1, &[], &tree, "deep");
    let f = WikiFixture::with_wiki(objects, vec![update("main", None, Some(&commit))]).await;
    let search = async |text: &str| {
        let found = wiki_search::search(&f.state, &f.bob, PARENT, "trunk", text, 30).await;
        let matches = found.unwrap().matches;
        matches
            .into_iter()
            .map(|found| found.path)
            .collect::<Vec<_>>()
    };
    assert_eq!(search("needle").await, [deep_path(LIMIT, "page")]);

    let edit = PageEdit {
        path: PARENT.into(),
        bookmark: "main".into(),
        file: deep_path(LIMIT, "page.md"),
        commit_id: hex::encode(&commit),
        text: "# Deep\n\nthread\n".into(),
        message: String::new(),
        key: "edit".into(),
    };
    wiki_edit::save(&f.state, &f.alice, edit, SaveTo::Commit)
        .await
        .unwrap();
    assert_eq!(search("thread").await, [deep_path(LIMIT, "page")]);
}

#[tokio::test]
async fn a_push_one_folder_too_deep_is_refused_and_leaves_nothing() {
    let f = ProjectFixture::new(PATH).await;
    let mut objects = Objects::new();
    let deepest = deep_tree(&mut objects, LIMIT, "one", "x\n");
    let base = objects.commit(1, &[], &deepest, "base");
    f.push(objects, vec![update("main", None, Some(&base))])
        .await;

    // Everything is new.
    let mut objects = Objects::new();
    let tree = deep_tree(&mut objects, LIMIT + 1, "one", "y\n");
    let commit = objects.commit(2, &[], &tree, "deep");
    let error = refused(&f, objects, &commit).await;
    assert_eq!(error.code, "tree_too_deep");
    let message = format!("commit {}: the folder d/d/d/", hex::encode(&commit));
    assert!(error.message.starts_with(&message), "{}", error.message);
    assert!(
        error
            .message
            .ends_with("is nested more than 512 folders deep")
    );

    // Only the folder around the tree that the server has is new.
    let mut objects = Objects::new();
    let tree = objects.tree_entries(&[("40000", "around", &deepest)]);
    let commit = objects.commit(3, &[&base], &tree, "around");
    let error = refused(&f, objects, &commit).await;
    assert_eq!(error.code, "tree_too_deep");
    assert!(
        error.message.contains("the folder around/d/d/"),
        "{}",
        error.message
    );

    // Paths have a limit too, whatever the depth.
    let mut objects = Objects::new();
    let name = "n".repeat(200);
    let mut tree = objects.tree(&[("f", b"x")]);
    for _ in 0..21 {
        tree = objects.tree_entries(&[("40000", &name, &tree)]);
    }
    let commit = objects.commit(4, &[&base], &tree, "long");
    let error = refused(&f, objects, &commit).await;
    assert_eq!(error.code, "path_too_long");
    assert!(
        error.message.ends_with("is longer than 4096 bytes"),
        "{}",
        error.message
    );

    // A pack that was uploaded before is gone too, as no push can publish it.
    let mut objects = Objects::new();
    let tree = deep_tree(&mut objects, LIMIT + 1, "one", "z\n");
    let commit = objects.commit(5, &[], &tree, "deep");
    let before = state_of(&f).await;
    let pack = f.upload(objects).await;
    let request = pb::PushRequest {
        packs: vec![pack],
        ..push_request(Bytes::new(), vec![update("other", None, Some(&commit))])
    };
    let uri = format!("{}/push", project_uri(PATH));
    let (_, error) = call_err(&f.app, "POST", &uri, request.encode_to_vec()).await;
    assert_eq!(error.code, "tree_too_deep");
    assert_eq!(state_of(&f).await, before);
    let (_, error) = call_err(&f.app, "POST", &uri, request.encode_to_vec()).await;
    assert_eq!(error.code, "unknown_pack");
}

#[tokio::test]
async fn a_tree_of_tens_of_thousands_of_folders_does_no_harm() {
    const FOLDERS: usize = 50_000;
    let f = ProjectFixture::new(PATH).await;
    let mut objects = Objects::new();
    let base = objects.commit_files(1, &[], "base", &[("a.txt", "a")]);
    f.push(objects, vec![update("main", None, Some(&base))])
        .await;

    let mut objects = Objects::new();
    let tree = deep_tree(&mut objects, FOLDERS, "one", "x\n");
    let commit = objects.commit(2, &[&base], &tree, "deep");
    let error = refused(&f, objects, &commit).await;
    assert_eq!(error.code, "tree_too_deep");

    // Only a folder in a folder that the server has is new.
    let mut objects = Objects::new();
    let leaf = objects.tree(&[("f.txt", b"x")]);
    let outer = nest(&mut objects, leaf, 3);
    let outer = objects.commit(3, &[&base], &outer, "outer");
    f.push(objects, vec![update("main", Some(&base), Some(&outer))])
        .await;
    let mut objects = Objects::new();
    let leaf = objects.tree(&[("g.txt", b"x")]);
    let tree = nest(&mut objects, leaf, FOLDERS);
    let commit = objects.commit(4, &[&outer], &tree, "inner");
    let error = refused(&f, objects, &commit).await;
    assert_eq!(error.code, "tree_too_deep");
}

/// A push refuses such a tree, but storage can have one from before, or from a restored backup.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stored_tree_that_is_too_deep_fails_only_what_reads_it() {
    const FOLDERS: usize = 20_000;
    let f = ProjectFixture::new(PATH).await;
    let mut objects = Objects::new();
    let base = objects.commit_files(1, &[], "base", &[("README", "base")]);
    f.push(objects, vec![update("main", None, Some(&base))])
        .await;
    let mut objects = Objects::new();
    let deep = deep_tree(&mut objects, FOLDERS, "deep", "x\n");
    let commit = objects.commit(2, &[&base], &deep, "deep");
    let project = f.project().await;
    let pack = ingest_pack(&project, objects.finish(), &[])
        .await
        .unwrap()
        .response
        .pack_id;
    let mut op = next_op(&project.current_op(), "restore".into(), "test".into());
    op.packs.push(pack.clone());
    op.added_packs.push(pack);
    op.view.as_mut().unwrap().bookmarks[0].target = Some(pb::RefTarget::normal(commit.clone()));
    assert!(f.store.storage.publish_op(project.id, &op).await.unwrap());

    // A server that starts with it.
    let state = f.store.state(Limits::default()).await;
    let app = router(state.clone());
    let rest = async |resource: &str| {
        let reply = super::rest(&app, &f.alice, "GET", PATH, resource, &[], None).await;
        (reply.status, reply.json())
    };
    let (status, readme) = rest("files/main/README").await;
    assert_eq!(
        (status, &readme["file"]["text"]),
        (StatusCode::OK, &json!("deep"))
    );
    let (status, _) = rest(&format!("files/main/{}", deep_path(100, "d"))).await;
    assert_eq!(status, StatusCode::OK);
    let (status, error) = rest("diff/main").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("more than 512 folders"),
        "{error}"
    );

    // Clones, a prune, and pushes beside it keep working.
    let uri = format!("{}/fetch", project_uri(PATH));
    let (status, _) = call(
        &app,
        "POST",
        &uri,
        pb::FetchRequest::default().encode_to_vec(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let report = prune(f.store.storage.clone(), &f.project_path(), true)
        .await
        .unwrap();
    assert_eq!(report.removed_objects, 0);
    assert!(report.retained_objects > FOLDERS as u64);
    let (base_url, server) = spawn_server(app.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let url = format!("{base_url}/{PATH}.git");
    let clone = git_cmd(dir.path(), &["clone", "-q", "--bare", &url, "copy"]).await;
    server.abort();
    assert!(
        !String::from_utf8_lossy(&clone.stderr).contains("disconnect"),
        "{clone:?}"
    );
    let mut objects = Objects::new();
    let readme = objects.raw(ObjectKind::File, b"next");
    let below = object_of_folder(&f, &deep).await;
    let tree = objects.tree_entries(&[("100644", "README", &readme), ("40000", "d", &below)]);
    let next = objects.commit(3, &[&commit], &tree, "next");
    super::push_pack(
        &app,
        PATH,
        objects.finish(),
        vec![update("main", Some(&commit), Some(&next))],
    )
    .await;
}

/// The tree of the folder `d` of the stored root tree `root`.
async fn object_of_folder(f: &ProjectFixture, root: &Bytes) -> Bytes {
    let project = f.project().await;
    project.refresh().await.unwrap();
    let tree = project.read_tree(None, root).await.unwrap();
    let entry = tree.entries.iter().find(|entry| entry.name == "d").unwrap();
    match entry.value.clone().unwrap() {
        pb::tree_entry::Value::TreeId(id) => id,
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_long_chain_of_deltas_in_one_upload_is_decoded() {
    const DELTAS: u32 = 10_000;
    let limits = Limits {
        ingest_cache_bytes: 64 << 10,
        ..Limits::default()
    };
    let f = ProjectFixture::with_limits(PATH, limits).await;
    let content = |n: u32| {
        // Only a delta makes it smaller.
        let mut content = super::noise(1024, 1);
        content[..4].copy_from_slice(&n.to_le_bytes());
        content
    };
    let mut objects = Objects::new();
    objects.raw(ObjectKind::File, &content(0));
    for n in 1..=DELTAS {
        let base = content(n - 1);
        let base_id = object_id(ObjectKind::File, &base);
        objects.delta(ObjectKind::File, &content(n), (&base_id, &base));
    }
    // By now the cache holds nothing of the chain, whose end is needed again.
    for n in 0..100 {
        objects.raw(ObjectKind::File, &content(u32::MAX - n));
    }
    let base = content(DELTAS);
    let base_id = object_id(ObjectKind::File, &base);
    let last = objects.delta(ObjectKind::File, &content(DELTAS + 1), (&base_id, &base));
    let tree = objects.tree_entries(&[("100644", "f", &last)]);
    let commit = objects.commit(1, &[], &tree, "deltas");
    f.push(objects, vec![update("main", None, Some(&commit))])
        .await;
}

/// With another upload to start from, two objects can each be a delta of the other. The upload is
/// read in order, so that is no loop, also when the cache has neither any more.
#[tokio::test]
async fn deltas_that_name_each_other_are_decoded() {
    let limits = Limits {
        ingest_cache_bytes: 64 << 10,
        ..Limits::default()
    };
    let f = ProjectFixture::with_limits(PATH, limits).await;
    let content = |n: u32| {
        let mut content = super::noise(1024, 1);
        content[..4].copy_from_slice(&n.to_le_bytes());
        content
    };
    let [one, two, three] = [1, 2, 3].map(content);
    let [one_id, two_id] = [&one, &two].map(|content| object_id(ObjectKind::File, content));
    let mut objects = Objects::new();
    objects.raw(ObjectKind::File, &one);
    let base = f.upload(objects).await;

    let mut objects = Objects::new();
    objects.delta(ObjectKind::File, &two, (&one_id, &one));
    objects.delta(ObjectKind::File, &one, (&two_id, &two));
    for n in 0..100 {
        objects.raw(ObjectKind::File, &content(u32::MAX - n));
    }
    let last = objects.delta(ObjectKind::File, &three, (&one_id, &one));
    let files = [
        ("100644", "1", &one_id[..]),
        ("100644", "2", &two_id),
        ("100644", "3", &last),
    ];
    let tree = objects.tree_entries(&files);
    let commit = objects.commit(1, &[], &tree, "deltas");
    let uri = format!("{}/packs?base={base}", super::project_uri(PATH));
    let (status, body) = super::call(&f.app, "POST", &uri, objects.finish()).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let pack = pb::PackUploadResponse::decode(body).unwrap().pack_id;
    // The second upload stands alone.
    let request = pb::PushRequest {
        packs: vec![pack],
        bookmarks: vec![update("main", None, Some(&commit))],
        ..Default::default()
    };
    assert!(super::push(&f.app, PATH, request).await.accepted);
    for (name, content) in [("1", &one), ("2", &two), ("3", &three)] {
        let read = reads::raw(&f.state, &f.project_path(), "main", name)
            .await
            .unwrap();
        assert_eq!(&read.bytes[..], &content[..]);
    }
}

#[tokio::test]
async fn a_path_that_no_commit_can_have_is_refused() {
    let f = ProjectFixture::new(PATH).await;
    let mut objects = Objects::new();
    let commit = objects.commit_files(1, &[], "base", &[("a", "a")]);
    f.push(objects, vec![update("main", None, Some(&commit))])
        .await;
    for path in [
        deep_path(500_000, "f"),
        deep_path(LIMIT + 1, "f"),
        "n".repeat(4097),
    ] {
        let log = reads::path_log(&f.state, &f.project_path(), None, &path, 0, None).await;
        assert_eq!(log.unwrap_err().code, "bad_path");
    }
    let path = deep_path(LIMIT, "f");
    let log = reads::path_log(&f.state, &f.project_path(), None, &path, 0, None).await;
    assert!(log.unwrap().commits.is_empty());
}

/// Commits that merge the same two parents crosswise, over and over: to merge the last two, jj first
/// merges their two common ancestors, and so on down to the root.
#[tokio::test]
async fn a_history_of_crossing_merges_is_read() {
    // Each level adds two terms to the merge of the sides: this is the most that fits.
    const LEVELS: usize = 1_998;
    let f = ProjectFixture::new(PATH).await;
    let mut objects = Objects::new();
    let trees = [["f", "one\n"], ["f", "two\n"]]
        .map(|[name, content]| objects.tree(&[(name, content.as_bytes())]));
    let root = objects.commit(1, &[], &trees[0], "root");
    let mut sides = [0, 1].map(|n| objects.commit(2, &[&root], &trees[n], &format!("{n}")));
    for level in 0..LEVELS {
        let [one, two] = &sides;
        let next = objects.commit(3, &[one, two], &trees[0], &format!("one {level}"));
        let other = objects.commit(3, &[two, one], &trees[1], &format!("two {level}"));
        sides = [next, other];
    }
    let merge = objects.commit(4, &[&sides[0], &sides[1]], &trees[0], "merge");
    f.push(objects, vec![update("main", None, Some(&merge))])
        .await;
    let (status, diff) = f.rest(&f.alice, "GET", "diff/main", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{diff}");
    // One level more has two terms more than the server merges.
    let [one, two] = &sides;
    let mut objects = Objects::new();
    let next = objects.commit(3, &[one, two], &trees[0], "one more");
    let other = objects.commit(3, &[two, one], &trees[1], "two more");
    let over = objects.commit(4, &[&next, &other], &trees[0], "over");
    f.push(objects, vec![update("over", None, Some(&over))])
        .await;
    let (status, diff) = f.rest(&f.alice, "GET", "diff/over", &[], None).await;
    assert_eq!(
        (status, &diff["code"]),
        (StatusCode::UNPROCESSABLE_ENTITY, &"too_complex".into())
    );
}
