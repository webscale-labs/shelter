//! End-to-end tests of the HTTP API against a temporary store.

use bytes::Bytes;
use http_body_util::BodyExt as _;
use prost::Message;
use sha2::Digest as _;
use shelter_proto::ObjectKind;
use shelter_proto::git::object_id;
use shelter_proto::pack::PackReader;
use shelter_proto::pack::PackWriter;
use shelter_proto::pb;
use shelter_proto::pb::ref_update_result::Outcome;
use tower::ServiceExt as _;
use treat::axum::Router;
use treat::axum::body::Body;
use treat::axum::http::Request;
use treat::axum::http::StatusCode;

use super::TestStore;
use crate::server::project::Limits;
use crate::server::push;
use crate::server::storage::ProjectId;
use crate::server::storage::ProjectPath;

const PROJECT: &str = "/api/shelter/v1/projects/alice/demo";
const ROOT: [u8; 20] = [0; 20];

async fn app(store: &TestStore) -> Router {
    store.app(Limits::default()).await
}

async fn app_with(store: &TestStore, limits: Limits) -> Router {
    store.app(limits).await
}

pub(super) async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    body: Vec<u8>,
) -> (StatusCode, Bytes) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::from(body))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    if status == StatusCode::SEE_OTHER {
        // Follow the (relative) redirect with a GET, like HTTP clients do.
        let location = response.headers()["location"].to_str().unwrap().to_owned();
        let base = &uri[..uri.rfind('/').unwrap() + 1];
        return Box::pin(call(app, "GET", &format!("{base}{location}"), vec![])).await;
    }
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, body)
}

/// Sends a request and decodes the protobuf error it must fail with.
pub(super) async fn call_err(
    app: &Router,
    method: &str,
    uri: &str,
    body: Vec<u8>,
) -> (StatusCode, pb::Error) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::from(body))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    assert!(!status.is_success(), "{uri} unexpectedly succeeded");
    assert_eq!(
        response.headers()["content-type"],
        "application/x-protobuf",
        "{uri}"
    );
    let header_code = response.headers()["shelter-error-code"]
        .to_str()
        .unwrap()
        .to_owned();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let error = pb::Error::decode(body).unwrap();
    assert_eq!(error.code, header_code);
    (status, error)
}

fn git_format() -> pb::ObjectFormat {
    pb::ObjectFormat {
        name: "git".into(),
        object_id_length: 20,
        change_id_length: 16,
        root_commit_id: Bytes::from_static(&ROOT),
        root_change_id: Bytes::from(vec![0; 16]),
        empty_tree_id: Bytes::from(
            hex::decode("4b825dc642cb6eb9a060e54bf8d69288fbee4904").unwrap(),
        ),
    }
}

pub(super) async fn create_project(app: &Router, uri: &str) -> pb::ProjectInfo {
    let create = pb::CreateProjectRequest {
        object_format: Some(git_format()),
        ..Default::default()
    };
    let (status, body) = call(app, "POST", uri, create.encode_to_vec()).await;
    assert_eq!(status, StatusCode::CREATED, "{body:?}");
    pb::ProjectInfo::decode(body).unwrap()
}

/// jj's reverse-hex encoding of change IDs (`z` = 0 … `k` = 15).
fn reverse_hex(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 16] = b"zyxwvutsrqponmlk";
    bytes
        .iter()
        .flat_map(|b| [ALPHABET[(b >> 4) as usize], ALPHABET[(b & 15) as usize]])
        .map(char::from)
        .collect()
}

/// Pseudo-random text: compresses poorly on its own, well as a delta.
fn noise(len: usize, seed: u32) -> Vec<u8> {
    let mut state = seed;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            b"abcdefghijklmnopqrstuvwxyz \n"[(state % 28) as usize]
        })
        .collect()
}

/// A raw Git commit body.
fn commit_body(tree: &[u8], parent: &[u8], headers: &str, message: &str) -> Vec<u8> {
    let mut body = format!("tree {}\n", hex::encode(tree));
    if parent != ROOT {
        body.push_str(&format!("parent {}\n", hex::encode(parent)));
    }
    body.push_str("author Alice <alice@example.com> 1700000000 +0100\n");
    body.push_str("committer Alice <alice@example.com> 1700000000 +0100\n");
    body.push_str(headers);
    body.push('\n');
    body.push_str(message);
    body.into_bytes()
}

/// Builds packs of raw Git objects with their real IDs.
struct Objects {
    writer: PackWriter,
}

impl Objects {
    fn new() -> Self {
        Self {
            writer: PackWriter::new(),
        }
    }

    fn raw(&mut self, kind: ObjectKind, payload: &[u8], base: Option<(&[u8], &[u8])>) -> Bytes {
        let id = Bytes::from(object_id(kind, payload, 20).unwrap());
        self.writer
            .push_object(kind, &id, payload, base, 3)
            .unwrap();
        id
    }

    fn file(&mut self, content: &[u8], base: Option<(&[u8], &[u8])>) -> Bytes {
        self.raw(ObjectKind::File, content, base)
    }

    /// A tree of regular files.
    fn tree(&mut self, entries: Vec<(&str, Bytes)>) -> Bytes {
        let entries = entries
            .into_iter()
            .map(|(name, id)| ("100644", name, id))
            .collect();
        self.tree_with_modes(entries)
    }

    /// A tree with arbitrary modes, written in Git order.
    fn tree_with_modes(&mut self, mut entries: Vec<(&str, &str, Bytes)>) -> Bytes {
        let sort_key = |mode: &str, name: &str| {
            let mut key = name.as_bytes().to_vec();
            if mode == "40000" {
                key.push(b'/');
            }
            key
        };
        entries.sort_by_key(|(mode, name, _)| sort_key(mode, name));
        let mut payload = Vec::new();
        for (mode, name, id) in entries {
            payload.extend_from_slice(format!("{mode} {name}\0").as_bytes());
            payload.extend_from_slice(&id);
        }
        self.raw(ObjectKind::Tree, &payload, None)
    }

    /// A jj-style commit (with a `change-id` header derived from `seed`).
    fn commit(&mut self, seed: u8, parent: &[u8], tree: Bytes, description: &str) -> Bytes {
        let headers = format!("change-id {}\n", reverse_hex(&[seed; 16]));
        let body = commit_body(&tree, parent, &headers, &format!("{description}\n"));
        self.raw(ObjectKind::Commit, &body, None)
    }

    fn finish(self) -> Vec<u8> {
        self.writer.finish_to_vec().0
    }
}

async fn upload_to(
    app: &Router,
    project: &str,
    pack: Vec<u8>,
    bases: &[&str],
) -> pb::PackUploadResponse {
    let query: Vec<String> = bases.iter().map(|base| format!("base={base}")).collect();
    let uri = if query.is_empty() {
        format!("{project}/packs")
    } else {
        format!("{project}/packs?{}", query.join("&"))
    };
    let (status, body) = call(app, "POST", &uri, pack).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    pb::PackUploadResponse::decode(body).unwrap()
}

async fn upload(app: &Router, pack: Vec<u8>) -> pb::PackUploadResponse {
    upload_to(app, PROJECT, pack, &[]).await
}

fn update(name: &str, expected: Option<&Bytes>, new: Option<&Bytes>) -> pb::RefUpdate {
    pb::RefUpdate {
        name: name.into(),
        expected: expected.map(|id| pb::RefTarget::normal(id.clone())),
        new_target: new.map(|id| pb::RefTarget::normal(id.clone())),
        force: false,
    }
}

async fn push_request(app: &Router, request: pb::PushRequest) -> pb::PushResponse {
    let (status, body) = call(
        app,
        "POST",
        &format!("{PROJECT}/push"),
        request.encode_to_vec(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    pb::PushResponse::decode(body).unwrap()
}

async fn push(app: &Router, packs: Vec<String>, bookmarks: Vec<pb::RefUpdate>) -> pb::PushResponse {
    push_request(
        app,
        pb::PushRequest {
            packs,
            bookmarks,
            client: "test".into(),
            ..Default::default()
        },
    )
    .await
}

/// Decodes a fetch response into its header and the frames' (kind, id).
pub(super) fn parse_fetch(body: &[u8]) -> (pb::FetchResponseHeader, Vec<(ObjectKind, Bytes)>) {
    let mut buf = body;
    let header = pb::FetchResponseHeader::decode_length_delimited(&mut buf).unwrap();
    let mut reader = PackReader::new(buf).unwrap();
    let mut objects = Vec::new();
    while let Some(located) = reader.next_frame().unwrap() {
        objects.push((located.frame.kind, Bytes::copy_from_slice(located.frame.id)));
    }
    (header, objects)
}

pub(super) fn commit_count(objects: &[(ObjectKind, Bytes)]) -> usize {
    objects
        .iter()
        .filter(|(kind, _)| *kind == ObjectKind::Commit)
        .count()
}

async fn fetch(
    app: &Router,
    haves: Vec<Bytes>,
) -> (pb::FetchResponseHeader, Vec<(ObjectKind, Bytes)>) {
    let request = pb::FetchRequest {
        haves,
        ..Default::default()
    };
    let (status, body) = call(
        app,
        "POST",
        &format!("{PROJECT}/fetch"),
        request.encode_to_vec(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    parse_fetch(&body)
}

async fn get_object(app: &Router, kind: &str, id: &[u8]) -> (StatusCode, Bytes) {
    call(
        app,
        "GET",
        &format!("{PROJECT}/objects/{kind}/{}", hex::encode(id)),
        vec![],
    )
    .await
}

#[tokio::test]
async fn push_fetch_roundtrip() {
    let store = TestStore::new().await;
    let app = app(&store).await;

    let info = create_project(&app, PROJECT).await;
    assert_eq!(info.path, "alice/demo");
    assert_eq!(info.default_bookmark, "main");
    assert_eq!(info.project_id.len(), 16);
    let create = pb::CreateProjectRequest {
        object_format: Some(git_format()),
        ..Default::default()
    };
    let (status, error) = call_err(&app, "POST", PROJECT, create.encode_to_vec()).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error.code, "project_exists");

    // First commit.
    let v1 = b"line one\nline two\nline three\n".repeat(20);
    let mut objects = Objects::new();
    let file1 = objects.file(&v1, None);
    let tree1 = objects.tree(vec![("README", file1.clone())]);
    let c1 = objects.commit(1, &ROOT, tree1.clone(), "first");
    let pack1 = upload(&app, objects.finish()).await;
    assert_eq!(pack1.objects_stored, 3);
    assert_eq!(pack1.commits_stored, 1);

    // Uploaded but unpublished objects are invisible.
    let (status, _) = get_object(&app, "commit", &c1).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let response = push(
        &app,
        vec![pack1.pack_id.clone()],
        vec![update("main", None, Some(&c1))],
    )
    .await;
    assert!(response.accepted, "{response:?}");
    assert_eq!(response.op_seq, 1);

    // Second commit: the file is sent as a delta against its previous version.
    let mut v2 = v1.clone();
    v2.extend_from_slice(b"line four\n");
    let mut objects = Objects::new();
    let file2 = objects.file(&v2, Some((&file1, &v1)));
    let tree2 = objects.tree(vec![("README", file2.clone())]);
    let c2 = objects.commit(2, &c1, tree2.clone(), "second");
    let pack2 = upload(&app, objects.finish()).await;

    // A push with a stale expectation is rejected atomically, with HTTP 200.
    let response = push(
        &app,
        vec![pack2.pack_id.clone()],
        vec![
            update("main", None, Some(&c2)),
            update("feature", None, Some(&c2)),
        ],
    )
    .await;
    assert!(!response.accepted);
    assert_eq!(response.results[0].outcome(), Outcome::Stale);
    assert_eq!(
        response.results[0].actual.as_ref().unwrap().as_normal(),
        Some(&c1)
    );
    assert_eq!(response.results[1].outcome(), Outcome::NotAttempted);

    let response = push(
        &app,
        vec![pack2.pack_id.clone()],
        vec![update("main", Some(&c1), Some(&c2))],
    )
    .await;
    assert!(response.accepted, "{response:?}");
    assert_eq!(response.op_seq, 2);

    // Full fetch: everything, parents before children.
    let (header, objects) = fetch(&app, vec![]).await;
    assert!(!header.partial);
    let view = header.view.unwrap();
    assert_eq!(view.bookmarks.len(), 1);
    assert_eq!(
        view.bookmarks[0].target.as_ref().unwrap().as_normal(),
        Some(&c2)
    );
    assert_eq!(
        objects,
        vec![
            (ObjectKind::File, file1.clone()),
            (ObjectKind::Tree, tree1.clone()),
            (ObjectKind::Commit, c1.clone()),
            (ObjectKind::File, file2.clone()),
            (ObjectKind::Tree, tree2.clone()),
            (ObjectKind::Commit, c2.clone()),
        ]
    );

    // Incremental fetch.
    let (_, objects) = fetch(&app, vec![c1.clone()]).await;
    assert_eq!(commit_count(&objects), 1);
    assert_eq!(objects.len(), 3);

    // Up-to-date fetch.
    let (_, objects) = fetch(&app, vec![c2.clone()]).await;
    assert!(objects.is_empty());

    // `has`.
    let has = pb::HasRequest {
        commit_ids: vec![c1.clone(), Bytes::from(vec![9; 20]), c2.clone()],
    };
    let (_, body) = call(&app, "POST", &format!("{PROJECT}/has"), has.encode_to_vec()).await;
    assert_eq!(
        pb::HasResponse::decode(body).unwrap().bitmap.as_ref(),
        &[0b101]
    );

    // Objects are served as raw Git object bodies.
    let (status, body) = get_object(&app, "file", &file2).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_ref(), &v2[..]);

    // A push whose closure is incomplete is refused.
    let mut objects = Objects::new();
    let dangling_tree = objects.tree(vec![("missing", Bytes::from(vec![7; 20]))]);
    let c3 = objects.commit(3, &c2, dangling_tree, "broken");
    let pack3 = upload(&app, objects.finish()).await;
    let request = pb::PushRequest {
        packs: vec![pack3.pack_id],
        bookmarks: vec![update("main", Some(&c2), Some(&c3))],
        ..Default::default()
    };
    let (status, error) = call_err(
        &app,
        "POST",
        &format!("{PROJECT}/push"),
        request.encode_to_vec(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error.code, "missing_object");
    assert!(error.message.contains("push is incomplete"), "{error:?}");

    // Content that doesn't match its ID is refused at upload time.
    let mut writer = PackWriter::new();
    writer
        .push_object(ObjectKind::File, &[5; 20], b"not matching", None, 3)
        .unwrap();
    let (status, error) = call_err(
        &app,
        "POST",
        &format!("{PROJECT}/packs"),
        writer.finish_to_vec().0,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error.code, "object_id_mismatch");

    // Server op log.
    let (_, body) = call(&app, "GET", &format!("{PROJECT}/ops"), vec![]).await;
    let log = pb::OperationLog::decode(body).unwrap();
    let seqs: Vec<u64> = log.operations.iter().map(|op| op.seq).collect();
    assert_eq!(seqs, vec![2, 1, 0]);
    assert_eq!(log.operations[1].description, "push: create main");
    let (_, body) = call(
        &app,
        "GET",
        &format!("{PROJECT}/ops?limit=1&before=2"),
        vec![],
    )
    .await;
    let log = pb::OperationLog::decode(body).unwrap();
    assert_eq!(log.operations.len(), 1);
    assert_eq!(log.operations[0].seq, 1);

    // A fresh server process sees the same state.
    let restarted = self::app(&store).await;
    let (header, objects) = fetch(&restarted, vec![c1.clone()]).await;
    assert_eq!(header.view.unwrap().op_seq, 2);
    assert_eq!(objects.len(), 3);
}

#[tokio::test]
async fn push_retry_after_lost_response_is_unchanged() {
    let store = TestStore::new().await;
    let app = app(&store).await;
    create_project(&app, PROJECT).await;
    let mut objects = Objects::new();
    let file = objects.file(b"hello\n", None);
    let tree = objects.tree(vec![("f", file)]);
    let c1 = objects.commit(1, &ROOT, tree, "one");
    let pack = upload(&app, objects.finish()).await;
    let request = vec![update("main", None, Some(&c1))];
    let first = push(&app, vec![pack.pack_id.clone()], request.clone()).await;
    assert!(first.accepted);
    assert_eq!(first.results[0].outcome(), Outcome::Updated);

    // The client never saw the response and sends the same push again: the
    // ref already has the new target, so the push succeeds without a new
    // operation even though `expected` is now stale.
    let retry = push(&app, vec![pack.pack_id], request).await;
    assert!(retry.accepted, "{retry:?}");
    assert_eq!(retry.results[0].outcome(), Outcome::Unchanged);
    assert_eq!(
        retry.results[0].actual.as_ref().unwrap().as_normal(),
        Some(&c1)
    );
    assert_eq!(retry.op_seq, first.op_seq);
}

#[tokio::test]
async fn push_requires_names_that_are_git_refs() {
    let store = TestStore::new().await;
    let app = app(&store).await;
    create_project(&app, PROJECT).await;
    let mut objects = Objects::new();
    let file = objects.file(b"hello\n", None);
    let tree = objects.tree(vec![("f", file)]);
    let c1 = objects.commit(1, &ROOT, tree, "one");
    let pack = upload(&app, objects.finish()).await;
    let packs = vec![pack.pack_id.clone()];

    // Names Git can't store as refs are INVALID and reject the whole push.
    for name in [
        "a..b", "a.lock", "x/.y", "a//b", "a/", "x:y", "a~1", "@", "HEAD", "a@{1}", "end.",
    ] {
        let response = push(
            &app,
            packs.clone(),
            vec![
                update("main", None, Some(&c1)),
                update(name, None, Some(&c1)),
            ],
        )
        .await;
        assert!(!response.accepted, "{name:?}");
        assert_eq!(response.results[0].outcome(), Outcome::NotAttempted);
        assert_eq!(response.results[1].outcome(), Outcome::Invalid, "{name:?}");
    }

    let created = push(&app, packs.clone(), vec![update("a", None, Some(&c1))]).await;
    assert!(created.accepted, "{created:?}");

    // `a/b` can't coexist with `a` as a Git ref, nor `a` with `a/b`, whether
    // the other name exists already or is created by the same push.
    for updates in [
        vec![update("a/b", None, Some(&c1))],
        vec![
            update("x", None, Some(&c1)),
            update("x/y/z", None, Some(&c1)),
        ],
    ] {
        let response = push(&app, packs.clone(), updates).await;
        assert!(!response.accepted);
        let conflicting = response.results.last().unwrap();
        assert_eq!(conflicting.outcome(), Outcome::Invalid);
        assert!(
            conflicting.message.starts_with("conflicts with bookmark "),
            "{conflicting:?}"
        );
    }
    let response = push(&app, packs.clone(), vec![update("a/b", None, Some(&c1))]).await;
    assert_eq!(response.results[0].message, "conflicts with bookmark a");

    // Tags are a separate namespace.
    let tag = push_request(
        &app,
        pb::PushRequest {
            packs: packs.clone(),
            tags: vec![update("a/b", None, Some(&c1))],
            ..Default::default()
        },
    )
    .await;
    assert!(tag.accepted, "{tag:?}");

    // Deleting `a` and creating `a/b` in one push is fine: only the view
    // after the push matters.
    let moved = push(
        &app,
        packs.clone(),
        vec![update("a/b", None, Some(&c1)), update("a", Some(&c1), None)],
    )
    .await;
    assert!(moved.accepted, "{moved:?}");
    assert!(
        moved
            .results
            .iter()
            .all(|r| r.outcome() == Outcome::Updated)
    );

    // Now `a` conflicts with the bookmark `a/b`.
    let response = push(&app, packs, vec![update("a", None, Some(&c1))]).await;
    assert!(!response.accepted);
    assert_eq!(response.results[0].outcome(), Outcome::Invalid);
    assert_eq!(response.results[0].message, "conflicts with bookmark a/b");
}

#[tokio::test]
async fn push_validates_ref_targets_and_commit_ids() {
    let store = TestStore::new().await;
    let app = app(&store).await;
    create_project(&app, PROJECT).await;
    let mut objects = Objects::new();
    let file = objects.file(b"hello\n", None);
    let tree = objects.tree(vec![("f", file)]);
    let c1 = objects.commit(1, &ROOT, tree.clone(), "one");
    let pack = upload(&app, objects.finish()).await;

    // Malformed ref targets are bad requests.
    for terms in [
        vec![],
        vec![Bytes::new()],
        vec![c1.clone(), c1.clone()],
        vec![Bytes::from_static(b"short")],
    ] {
        let request = pb::PushRequest {
            packs: vec![pack.pack_id.clone()],
            bookmarks: vec![pb::RefUpdate {
                name: "main".into(),
                new_target: Some(pb::RefTarget { terms }),
                ..Default::default()
            }],
            ..Default::default()
        };
        let (status, error) = call_err(
            &app,
            "POST",
            &format!("{PROJECT}/push"),
            request.encode_to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error.code, "bad_ref_target");
    }

    // Unknown commits and the root commit are INVALID, which rejects the
    // whole push with HTTP 200.
    let root = Bytes::from_static(&ROOT);
    for target in [Bytes::from(vec![3; 20]), root] {
        let response = push(
            &app,
            vec![pack.pack_id.clone()],
            vec![
                update("main", None, Some(&c1)),
                update("other", None, Some(&target)),
            ],
        )
        .await;
        assert!(!response.accepted);
        assert_eq!(response.results[0].outcome(), Outcome::NotAttempted);
        assert_eq!(response.results[1].outcome(), Outcome::Invalid);
    }

    // A commit whose content doesn't hash to its ID is refused.
    let body = commit_body(&tree, &ROOT, "", "forged\n");
    let mut writer = PackWriter::new();
    writer
        .push_object(ObjectKind::Commit, &[9; 20], &body, None, 3)
        .unwrap();
    let (status, error) = call_err(
        &app,
        "POST",
        &format!("{PROJECT}/packs"),
        writer.finish_to_vec().0,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error.code, "object_id_mismatch");

    // So is a commit jj could not read, even with the right ID.
    let mut objects = Objects::new();
    objects.raw(ObjectKind::Commit, b"not a commit\n", None);
    let (status, error) =
        call_err(&app, "POST", &format!("{PROJECT}/packs"), objects.finish()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error.code, "bad_object");
}

#[tokio::test]
async fn git_origin_commits_round_trip() {
    let store = TestStore::new().await;
    let app = app(&store).await;
    create_project(&app, PROJECT).await;

    let mut objects = Objects::new();
    let readme = objects.file(b"# demo\n", None);
    let script = objects.file(b"#!/bin/sh\necho hi\n", None);
    let link = objects.raw(ObjectKind::Symlink, b"README", None);
    let lib = objects.tree(vec![("lib.rs", readme.clone())]);
    let tree = objects.tree_with_modes(vec![
        ("100644", "README", readme.clone()),
        ("100755", "run.sh", script),
        ("120000", "link", link),
        ("40000", "src", lib),
        ("100644", "src.txt", readme),
    ]);
    // Plain Git commits: no change-id header; the second one is signed with
    // a multi-line header jj doesn't know about.
    let plain = commit_body(&tree, &ROOT, "", "from git\n");
    let c1 = objects.raw(ObjectKind::Commit, &plain, None);
    let signed = commit_body(
        &tree,
        &c1,
        "gpgsig -----BEGIN PGP SIGNATURE-----\n \n abcdef\n -----END PGP SIGNATURE-----\n",
        "signed\n",
    );
    let c2 = objects.raw(ObjectKind::Commit, &signed, None);
    let pack = upload(&app, objects.finish()).await;
    assert_eq!(pack.commits_stored, 2);
    let response = push(
        &app,
        vec![pack.pack_id],
        vec![update("main", None, Some(&c2))],
    )
    .await;
    assert!(response.accepted, "{response:?}");

    // Fetching returns the very same bytes, so the receiver gets the same IDs.
    let (_, objects) = fetch(&app, vec![]).await;
    assert_eq!(commit_count(&objects), 2);
    for (id, payload) in [(&c1, &plain), (&c2, &signed)] {
        let (status, body) = get_object(&app, "commit", id).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.as_ref(), payload.as_slice());
    }
    let (status, body) = get_object(&app, "tree", &tree).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        object_id(ObjectKind::Tree, &body, 20).unwrap(),
        tree.to_vec()
    );
}

#[tokio::test]
async fn project_paths_and_pagination() {
    let store = TestStore::new().await;
    let app = app(&store).await;
    let paths = ["alice/a", "alice/b", "alice/b-x", "alice-x/e", "bob/x"];
    for path in paths.iter().rev() {
        let info = create_project(&app, &format!("/api/shelter/v1/projects/{path}")).await;
        assert_eq!(info.path, *path);
    }

    // Paging through everything, two at a time.
    let mut listed = Vec::new();
    let mut after = String::new();
    loop {
        let (status, body) = call(
            &app,
            "GET",
            &format!("/api/shelter/v1/projects?limit=2&after={after}"),
            vec![],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let page = pb::ProjectList::decode(body).unwrap();
        assert!(page.projects.len() <= 2);
        listed.extend(page.projects.into_iter().map(|project| project.path));
        if page.next_after.is_empty() {
            break;
        }
        after = page.next_after;
    }
    assert_eq!(listed, paths);

    let (_, body) = call(
        &app,
        "GET",
        "/api/shelter/v1/projects?prefix=alice/b",
        vec![],
    )
    .await;
    let page = pb::ProjectList::decode(body).unwrap();
    let names: Vec<&str> = page
        .projects
        .iter()
        .map(|project| project.path.as_str())
        .collect();
    assert_eq!(names, ["alice/b", "alice/b-x"]);
    assert!(page.next_after.is_empty());

    for bad in [
        "alice",
        "alice/",
        "alice/.hidden",
        "alice/b.git",
        "alice/b/",
        "alice//b",
    ] {
        let (status, error) = call_err(
            &app,
            "GET",
            &format!("/api/shelter/v1/projects/{bad}"),
            vec![],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
        assert_eq!(error.code, "bad_project_path", "{bad}");
    }
    // A third segment is an endpoint of the two-segment project path.
    let (status, error) = call_err(&app, "GET", "/api/shelter/v1/projects/alice/b/c", vec![]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error.code, "not_found");
}

#[tokio::test]
async fn inline_pack_push() {
    let store = TestStore::new().await;
    let limits = Limits {
        max_inline_pack_size: 4096,
        ..Limits::default()
    };
    let app = app_with(&store, limits).await;
    create_project(&app, PROJECT).await;

    let mut objects = Objects::new();
    let file = objects.file(b"inline\n", None);
    let tree = objects.tree(vec![("f", file.clone())]);
    let commit = objects.commit(1, &ROOT, tree, "inline");
    let response = push_request(
        &app,
        pb::PushRequest {
            bookmarks: vec![update("main", None, Some(&commit))],
            pack: Bytes::from(objects.finish()),
            ..Default::default()
        },
    )
    .await;
    assert!(response.accepted, "{response:?}");
    let (_, body) = call(&app, "GET", &format!("{PROJECT}/ops?limit=1"), vec![]).await;
    let log = pb::OperationLog::decode(body).unwrap();
    assert_eq!(log.operations[0].added_packs.len(), 1);
    let (_, objects) = fetch(&app, vec![]).await;
    assert_eq!(objects.len(), 3);
    let (status, _) = get_object(&app, "file", &file).await;
    assert_eq!(status, StatusCode::OK);

    // Larger than the inline limit.
    let mut objects = Objects::new();
    let big = objects.file(&noise(20_000, 7), None);
    let tree = objects.tree(vec![("big", big)]);
    let c2 = objects.commit(2, &commit, tree, "big");
    let request = pb::PushRequest {
        bookmarks: vec![update("main", Some(&commit), Some(&c2))],
        pack: Bytes::from(objects.finish()),
        ..Default::default()
    };
    let (status, error) = call_err(
        &app,
        "POST",
        &format!("{PROJECT}/push"),
        request.encode_to_vec(),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(error.code, "too_large");
}

#[tokio::test]
async fn inline_pack_delta_bases_in_named_packs() {
    let store = TestStore::new().await;
    let app = app(&store).await;
    create_project(&app, PROJECT).await;

    let v1 = noise(8000, 0x2545f491);
    let mut v2 = v1.clone();
    v2.extend_from_slice(b"an edit\n");

    // Pack A: the first commit, uploaded but never published.
    let mut objects = Objects::new();
    let f1 = objects.file(&v1, None);
    let t1 = objects.tree(vec![("f", f1.clone())]);
    let c1_body = commit_body(&t1, &ROOT, "", "one\n");
    let c1 = objects.raw(ObjectKind::Commit, &c1_body, None);
    let pack_a = upload(&app, objects.finish()).await;

    // Inline pack: the file and the commit are deltas against pack A.
    let mut objects = Objects::new();
    let f2 = objects.file(&v2, Some((&f1, &v1)));
    let t2 = objects.tree(vec![("f", f2.clone())]);
    let c2_body = commit_body(&t2, &c1, "", "two\n");
    let c2 = objects.raw(ObjectKind::Commit, &c2_body, Some((&c1, &c1_body)));
    let inline = Bytes::from(objects.finish());

    // Without naming pack A, the bases are missing.
    let request = pb::PushRequest {
        bookmarks: vec![update("main", None, Some(&c2))],
        pack: inline.clone(),
        ..Default::default()
    };
    let (status, error) = call_err(
        &app,
        "POST",
        &format!("{PROJECT}/push"),
        request.encode_to_vec(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error.code, "missing_delta_base");

    let response = push_request(
        &app,
        pb::PushRequest {
            packs: vec![pack_a.pack_id],
            bookmarks: vec![update("main", None, Some(&c2))],
            pack: inline,
            ..Default::default()
        },
    )
    .await;
    assert!(response.accepted, "{response:?}");
    let (status, body) = get_object(&app, "file", &f2).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_ref(), &v2[..]);
    let (_, objects) = fetch(&app, vec![]).await;
    assert_eq!(commit_count(&objects), 2);
    assert_eq!(objects.len(), 6);
}

#[tokio::test]
async fn delta_bases_across_packs() {
    let store = TestStore::new().await;
    let app = app(&store).await;
    create_project(&app, PROJECT).await;

    let v1 = noise(8000, 0x2545f491);
    let mut v2 = v1.clone();
    v2.extend_from_slice(b"an edit\n");

    // Pack A: the first version, unpublished.
    let mut objects = Objects::new();
    let f1 = objects.file(&v1, None);
    let t1 = objects.tree(vec![("f", f1.clone())]);
    let c1 = objects.commit(1, &ROOT, t1, "one");
    let pack_a = upload(&app, objects.finish()).await;

    // Pack B: the second version as a delta against an object of pack A.
    let pack_b = || {
        let mut objects = Objects::new();
        let f2 = objects.file(&v2, Some((&f1, &v1)));
        let t2 = objects.tree(vec![("f", f2.clone())]);
        let c2 = objects.commit(2, &c1, t2, "two");
        (objects.finish(), f2, c2)
    };
    let (bytes, f2, c2) = pack_b();
    let (status, error) = call_err(&app, "POST", &format!("{PROJECT}/packs"), bytes.clone()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error.code, "missing_delta_base");
    let (status, error) = call_err(
        &app,
        "POST",
        &format!("{PROJECT}/packs?base={}", "a".repeat(64)),
        bytes.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error.code, "unknown_pack");
    let stored_b = upload_to(&app, PROJECT, bytes, &[&pack_a.pack_id]).await;
    assert_eq!(stored_b.objects_stored, 3);

    let response = push(
        &app,
        vec![pack_a.pack_id, stored_b.pack_id],
        vec![update("main", None, Some(&c2))],
    )
    .await;
    assert!(response.accepted, "{response:?}");
    let (status, body) = get_object(&app, "file", &f2).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_ref(), &v2[..]);

    // The stored pack is self-contained: a fresh process can read it.
    let restarted = self::app(&store).await;
    let (status, body) = get_object(&restarted, "file", &f2).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_ref(), &v2[..]);
}

#[tokio::test]
async fn errors_are_protobuf() {
    let store = TestStore::new().await;
    let limits = Limits {
        max_pack_size: 1024,
        ..Limits::default()
    };
    let app = app_with(&store, limits).await;

    let (status, error) = call_err(&app, "GET", PROJECT, vec![]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error.code, "project_not_found");
    let (status, error) = call_err(
        &app,
        "GET",
        "/api/shelter/v1/projects/alice/bad.git",
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error.code, "bad_project_path");
    let (status, error) = call_err(&app, "GET", "/api/shelter/v0/info", vec![]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error.code, "not_found");
    let (status, error) = call_err(&app, "PUT", PROJECT, vec![]).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(error.code, "method_not_allowed");

    create_project(&app, PROJECT).await;
    let (status, error) = call_err(&app, "GET", &format!("{PROJECT}/bogus"), vec![]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error.code, "not_found");
    let (status, error) = call_err(&app, "POST", &format!("{PROJECT}/push"), vec![0xff]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error.code, "bad_message");
    let (status, error) = call_err(&app, "POST", &format!("{PROJECT}/packs"), vec![0; 4096]).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(error.code, "too_large");
    let (status, error) =
        call_err(&app, "GET", &format!("{PROJECT}/objects/blob/00"), vec![]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error.code, "bad_kind");

    // Server info.
    let (status, body) = call(&app, "GET", "/api/shelter/v1/info", vec![]).await;
    assert_eq!(status, StatusCode::OK);
    let info = pb::ServerInfo::decode(body).unwrap();
    assert_eq!(info.api_versions, [1]);
    assert_eq!(info.capabilities, ["abort-record", "proposals"]);
    assert_eq!(info.max_pack_size, 1024);
    assert_eq!(info.max_inline_pack_size, 8 << 20);
}

#[tokio::test]
async fn browsers_get_protobuf_bodies_as_json_text() {
    let store = TestStore::new().await;
    let app = app(&store).await;
    let browser = |uri: &str| {
        Request::builder()
            .uri(uri)
            .header("accept", "text/html,application/xhtml+xml,*/*;q=0.8")
            .body(Body::empty())
            .unwrap()
    };

    let response = app
        .clone()
        .oneshot(browser("/api/shelter/v1/info"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()["content-type"],
        "text/plain; charset=utf-8"
    );
    assert_eq!(response.headers()["vary"], "accept");
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let info: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(info["api_versions"], serde_json::json!([1]));
    assert_eq!(info["max_inline_pack_size"], 8 << 20);

    let response = app
        .clone()
        .oneshot(browser("/api/shelter/v1/projects/nobody/nothing"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        response.headers()["content-type"],
        "text/plain; charset=utf-8"
    );
    assert_eq!(
        response.headers()["shelter-error-code"],
        "project_not_found"
    );
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let error: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(error["code"], "project_not_found");

    // Other clients still get protobuf.
    let (status, body) = call(&app, "GET", "/api/shelter/v1/info", vec![]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(pb::ServerInfo::decode(body).unwrap().api_versions, [1]);
}

#[tokio::test]
async fn uploads_validate_known_objects_has_is_capped_and_etags_match_loosely() {
    let store = TestStore::new().await;
    let app = app(&store).await;
    create_project(&app, PROJECT).await;
    let mut objects = Objects::new();
    let file = objects.file(b"published content\n", None);
    let tree = objects.tree(vec![("README", file.clone())]);
    let commit = objects.commit(1, &ROOT, tree, "first");
    let pack = upload(&app, objects.finish()).await;
    let response = push(
        &app,
        vec![pack.pack_id],
        vec![update("main", None, Some(&commit))],
    )
    .await;
    assert!(response.accepted);

    // A frame for an object the server already has is still hash-checked.
    let mut writer = PackWriter::new();
    writer
        .push_object(ObjectKind::File, &file, b"other content\n", None, 3)
        .unwrap();
    let (status, error) = call_err(
        &app,
        "POST",
        &format!("{PROJECT}/packs"),
        writer.finish_to_vec().0,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error.code, "object_id_mismatch");

    let too_many = pb::HasRequest {
        commit_ids: vec![commit.clone(); shelter_proto::http::MAX_HAS_IDS + 1],
    };
    let (status, error) = call_err(
        &app,
        "POST",
        &format!("{PROJECT}/has"),
        too_many.encode_to_vec(),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(error.code, "too_large");

    for if_none_match in [r#"W/"op-1""#, r#""op-0", "op-1""#, "*"] {
        let request = Request::builder()
            .uri(format!("{PROJECT}/view"))
            .header("if-none-match", if_none_match)
            .body(Body::empty())
            .unwrap();
        let status = app.clone().oneshot(request).await.unwrap().status();
        assert_eq!(status, StatusCode::NOT_MODIFIED, "{if_none_match}");
    }
    let request = Request::builder()
        .uri(format!("{PROJECT}/view"))
        .header("if-none-match", r#""op-0""#)
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.clone().oneshot(request).await.unwrap().status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn fetch_failures_end_in_an_abort_record_when_the_client_handles_them() {
    let store = TestStore::new().await;
    let app = app(&store).await;
    create_project(&app, PROJECT).await;
    let mut objects = Objects::new();
    let file = objects.file(&noise(4096, 7), None);
    let tree = objects.tree(vec![("README", file)]);
    let commit = objects.commit(1, &ROOT, tree, "first");
    let pack = upload(&app, objects.finish()).await;
    let pack_file = store.asset_file(&pack.pack_id);
    let response = push(
        &app,
        vec![pack.pack_id],
        vec![update("main", None, Some(&commit))],
    )
    .await;
    assert!(response.accepted);

    // Keep the pack file's index but zero its frames, so reading a tree
    // fails mid-stream, and serve the project from a fresh process
    // without caches.
    let mut corrupt = std::fs::read(&pack_file).unwrap();
    let index_len = u64::from_le_bytes(corrupt[8..16].try_into().unwrap()) as usize;
    corrupt[16 + index_len + 8..].fill(0);
    std::fs::write(&pack_file, corrupt).unwrap();
    let app = self::app(&store).await;
    let request = pb::FetchRequest {
        bookmarks: vec!["main".into()],
        capabilities: vec!["abort-record".into()],
        ..Default::default()
    };
    let (status, body) = call(
        &app,
        "POST",
        &format!("{PROJECT}/fetch"),
        request.encode_to_vec(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let mut buf = &body[..];
    pb::FetchResponseHeader::decode_length_delimited(&mut buf).unwrap();
    let mut decoder = shelter_proto::pack::PackDecoder::with_abort_records();
    decoder.push(buf);
    let err = loop {
        match decoder.next_frame() {
            Ok(Some(_)) => continue,
            Ok(None) => panic!("pack ended without an abort record"),
            Err(err) => break err,
        }
    };
    assert!(
        matches!(&err, shelter_proto::pack::PackError::Aborted { code, .. } if code == "internal"),
        "{err:?}"
    );
}

#[tokio::test]
async fn packs_are_compacted_and_other_processes_rebuild() {
    let store = TestStore::new().await;
    let limits = Limits {
        compact_min_packs: 2,
        ..Limits::default()
    };
    let app = app_with(&store, limits.clone()).await;
    // A second server process sharing the store, which doesn't compact and
    // streams every fetch (no clone cache).
    let observer = app_with(
        &store,
        Limits {
            clone_cache_max: 0,
            ..Limits::default()
        },
    )
    .await;
    create_project(&app, PROJECT).await;

    // Five pushes, one pack each.
    let mut parent = Bytes::from_static(&ROOT);
    let mut expected_old: Option<Bytes> = None;
    for i in 1..=5u8 {
        let mut objects = Objects::new();
        let content = format!("version {i}\n").repeat(50);
        let file = objects.file(content.as_bytes(), None);
        let tree = objects.tree(vec![("file.txt", file)]);
        let commit = objects.commit(i, &parent, tree, &format!("commit {i}"));
        let pack = upload(&app, objects.finish()).await;
        let response = push(
            &app,
            vec![pack.pack_id],
            vec![update("main", expected_old.as_ref(), Some(&commit))],
        )
        .await;
        assert!(response.accepted);
        if i == 1 {
            // The observer loads the project before any compaction.
            let (_, objects) = fetch(&observer, vec![]).await;
            assert_eq!(objects.len(), 3);
        }
        parent = commit.clone();
        expected_old = Some(commit);
    }

    // Wait for a compaction operation to show up.
    let mut compacted = false;
    for _ in 0..100 {
        let (_, body) = call(&app, "GET", &format!("{PROJECT}/ops"), vec![]).await;
        let log = pb::OperationLog::decode(body).unwrap();
        if log
            .operations
            .iter()
            .any(|op| op.description.starts_with("compact"))
        {
            compacted = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(compacted, "no compaction happened");

    // Everything is still served: by the compacting process, by the
    // observer (which rebuilds its index from the shrunken pack list), and
    // after a restart.
    for app in [app.clone(), observer, app_with(&store, limits).await] {
        let (header, objects) = fetch(&app, vec![]).await;
        assert_eq!(commit_count(&objects), 5);
        assert_eq!(objects.len(), 15);
        let view = header.view.unwrap();
        assert_eq!(
            view.bookmarks[0].target.as_ref().unwrap().as_normal(),
            Some(&parent)
        );
    }
}

#[tokio::test]
async fn reads_are_copies_deltas_forwarded_and_clones_cached() {
    use shelter_proto::pack::Encoding;
    let store = TestStore::new().await;
    let app = app(&store).await;
    let project = ProjectId::from_bytes(&create_project(&app, PROJECT).await.project_id).unwrap();

    let v1 = noise(8000, 0x2545f491);
    let mut objects = Objects::new();
    let f1 = objects.file(&v1, None);
    let t1 = objects.tree(vec![("f", f1.clone())]);
    let c1 = objects.commit(1, &ROOT, t1, "one");
    let p1 = upload(&app, objects.finish()).await;
    push(
        &app,
        vec![p1.pack_id],
        vec![update("main", None, Some(&c1))],
    )
    .await;

    let mut v2 = v1.clone();
    v2.extend_from_slice(b"another line\n");
    let mut objects = Objects::new();
    let f2 = objects.file(&v2, Some((&f1, &v1)));
    let t2 = objects.tree(vec![("f", f2.clone())]);
    let c2 = objects.commit(2, &c1, t2, "two");
    let p2 = upload(&app, objects.finish()).await;
    push(
        &app,
        vec![p2.pack_id],
        vec![update("main", Some(&c1), Some(&c2))],
    )
    .await;

    let encodings = |body: &Bytes| {
        let mut buf = &body[..];
        pb::FetchResponseHeader::decode_length_delimited(&mut buf).unwrap();
        let mut reader = PackReader::new(buf).unwrap();
        let mut out = Vec::new();
        while let Some(f) = reader.next_frame().unwrap() {
            out.push((Bytes::copy_from_slice(f.frame.id), f.frame.encoding));
        }
        out
    };
    let fetch_body = |haves: Vec<Bytes>| {
        let app = app.clone();
        async move {
            let req = pb::FetchRequest {
                haves,
                ..Default::default()
            };
            call(
                &app,
                "POST",
                &format!("{PROJECT}/fetch"),
                req.encode_to_vec(),
            )
            .await
            .1
        }
    };

    // Incremental fetch forwards the uploaded delta verbatim.
    let incremental = encodings(&fetch_body(vec![c1.clone()]).await);
    assert!(incremental.contains(&(f2.clone(), Encoding::ZstdDelta)));

    // Full clone: identical bytes the second time (served from the cache).
    let clone1 = fetch_body(vec![]).await;
    let clone2 = fetch_body(vec![]).await;
    assert_eq!(clone1, clone2);
    let frames = encodings(&clone1);
    assert_eq!(frames.len(), 6);
    assert!(frames.contains(&(f2.clone(), Encoding::ZstdDelta)));
    assert_eq!(store.clone_count(project).await, 1);

    // A push invalidates it: the next clone has the new commit, old entry gone.
    let mut objects = Objects::new();
    let t3 = objects.tree(vec![("f", f1.clone())]);
    let c3 = objects.commit(3, &c2, t3, "three");
    let p3 = upload(&app, objects.finish()).await;
    push(
        &app,
        vec![p3.pack_id],
        vec![update("main", Some(&c2), Some(&c3))],
    )
    .await;
    let (_, objects) = parse_fetch(&fetch_body(vec![]).await);
    assert_eq!(commit_count(&objects), 3);
    // A new snapshot; the old one stays downloadable for the grace period.
    assert_eq!(store.clone_count(project).await, 2);

    // Objects: zstd passthrough and immutable caching.
    let request = Request::builder()
        .uri(format!("{PROJECT}/objects/file/{}", hex::encode(&f2)))
        .header("accept-encoding", "gzip, zstd")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.headers()["content-encoding"], "zstd");
    assert!(
        response.headers()["cache-control"]
            .to_str()
            .unwrap()
            .contains("immutable")
    );
    let etag = response.headers()["etag"].clone();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(zstd::bulk::decompress(&body, 1 << 20).unwrap(), v2);
    let request = Request::builder()
        .uri(format!("{PROJECT}/objects/file/{}", hex::encode(&f2)))
        .header("if-none-match", etag)
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.clone().oneshot(request).await.unwrap().status(),
        StatusCode::NOT_MODIFIED
    );
}

#[tokio::test]
async fn clones_redirect_to_immutable_snapshots_and_listing_is_cheap() {
    let store = TestStore::new().await;
    let app = app(&store).await;
    let create = pb::CreateProjectRequest {
        object_format: Some(git_format()),
        description: "demo project".into(),
        ..Default::default()
    };
    let (_, body) = call(&app, "POST", PROJECT, create.encode_to_vec()).await;
    let created = pb::ProjectInfo::decode(body).unwrap();
    let mut objects = Objects::new();
    let file = objects.file(b"hello\n", None);
    let tree = objects.tree(vec![("f", file)]);
    let commit = objects.commit(1, &ROOT, tree, "one");
    let pack = upload(&app, objects.finish()).await;
    push(
        &app,
        vec![pack.pack_id],
        vec![update("main", None, Some(&commit))],
    )
    .await;

    // A full clone is a 303 to a content-addressed snapshot.
    let clone_request = || {
        Request::builder()
            .method("POST")
            .uri(format!("{PROJECT}/fetch"))
            .body(Body::from(pb::FetchRequest::default().encode_to_vec()))
            .unwrap()
    };
    let response = app.clone().oneshot(clone_request()).await.unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response.headers()["location"].to_str().unwrap().to_owned();
    assert!(
        location.starts_with("clones/") && location.len() == 7 + 64,
        "{location}"
    );
    let again = app.clone().oneshot(clone_request()).await.unwrap();
    assert_eq!(again.headers()["location"].to_str().unwrap(), location);

    let snapshot = Request::builder()
        .uri(format!("{PROJECT}/{location}"))
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(snapshot).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response.headers()["cache-control"]
            .to_str()
            .unwrap()
            .contains("immutable")
    );
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(hex::encode(sha2::Sha256::digest(&body)), &location[7..]);
    let (_, objects) = parse_fetch(&body);
    assert_eq!(commit_count(&objects), 1);

    let (status, error) = call_err(
        &app,
        "GET",
        &format!("{PROJECT}/clones/{}", "0".repeat(64)),
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error.code, "clone_expired");

    // Listing from a fresh process doesn't load the project.
    let state = store.state(Limits::default()).await;
    let registry = state.registry.clone();
    let fresh = super::router(state);
    let (status, body) = call(&fresh, "GET", "/api/shelter/v1/projects", vec![]).await;
    assert_eq!(status, StatusCode::OK);
    let list = pb::ProjectList::decode(body).unwrap();
    assert_eq!(list.projects.len(), 1);
    assert_eq!(list.projects[0].path, "alice/demo");
    assert_eq!(list.projects[0].project_id, created.project_id);
    assert_eq!(list.projects[0].description, "demo project");
    assert_eq!(list.projects[0].op_seq, 1);
    assert!(list.next_after.is_empty());
    assert_eq!(registry.loaded_count().await, 0);
}

/// A server-side publish of `updates` (no packs, no pins).
async fn publish(
    project: &crate::server::project::Project,
    updates: Vec<(pb::RefKind, pb::RefUpdate)>,
    context: &push::PushContext,
    authority: push::Authority,
) -> pb::PushResponse {
    push::publish(
        project,
        push::Publish {
            packs: vec![],
            pack: Bytes::new(),
            updates,
            pins: vec![],
            description: String::new(),
            client: "test".into(),
            context,
            authority,
        },
    )
    .await
    .unwrap()
}

/// The `(kind, outcome, message)` of every result of a push.
fn outcomes(response: &pb::PushResponse) -> Vec<(pb::RefKind, Outcome, &str)> {
    response
        .results
        .iter()
        .map(|r| (r.kind(), r.outcome(), r.message.as_str()))
        .collect()
}

#[tokio::test]
async fn proposal_refs_are_server_created_hidden_from_clones_and_moved_by_writers() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let registry = state.registry.clone();
    let app = super::router(state);
    create_project(&app, PROJECT).await;
    let mut objects = Objects::new();
    let file = objects.file(b"hello\n", None);
    let tree = objects.tree(vec![("f", file)]);
    let c1 = objects.commit(1, &ROOT, tree.clone(), "one");
    let c2 = objects.commit(2, &c1, tree.clone(), "two");
    let c3 = objects.commit(3, &c2, tree, "three");
    let pack = upload(&app, objects.finish()).await;
    let pushed = push(
        &app,
        vec![pack.pack_id],
        vec![update("main", None, Some(&c1))],
    )
    .await;
    assert!(pushed.accepted, "{pushed:?}");
    let project = registry
        .get(&ProjectPath::parse("alice/demo").unwrap())
        .await
        .unwrap();
    let app_ref = &app;
    let clone_location = move || async move {
        let request = Request::builder()
            .method("POST")
            .uri(format!("{PROJECT}/fetch"))
            .body(Body::from(pb::FetchRequest::default().encode_to_vec()))
            .unwrap();
        let response = app_ref.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        response.headers()["location"].to_str().unwrap().to_owned()
    };
    let clone_before = clone_location().await;

    // A protocol push cannot create a proposal ref or a bookmark named like one, or below one.
    let response = push_request(
        &app,
        pb::PushRequest {
            bookmarks: vec![
                update("pr-2", None, Some(&c1)),
                update("pr-1/x", None, Some(&c1)),
            ],
            proposals: vec![update("pr-1", None, Some(&c2))],
            ..Default::default()
        },
    )
    .await;
    assert!(!response.accepted);
    assert_eq!(
        outcomes(&response),
        [
            (
                pb::RefKind::Bookmark,
                Outcome::Invalid,
                "bookmark name pr-2 is reserved for proposal refs"
            ),
            (
                pb::RefKind::Bookmark,
                Outcome::Invalid,
                "bookmark name pr-1/x is reserved for proposal refs"
            ),
            (
                pb::RefKind::Proposal,
                Outcome::Invalid,
                "proposal pr-1 does not exist; proposals are opened through the REST API"
            ),
        ]
    );

    // The server creates one.
    let created = publish(
        &project,
        vec![(pb::RefKind::Proposal, update("pr-1", None, Some(&c2)))],
        &push::PushContext::default(),
        push::Authority::Server,
    )
    .await;
    assert!(created.accepted, "{created:?}");
    let (status, body) = call(&app, "GET", &format!("{PROJECT}/view"), vec![]).await;
    assert_eq!(status, StatusCode::OK);
    let view = pb::View::decode(body).unwrap();
    assert_eq!(
        view.proposals,
        [pb::Ref {
            name: "pr-1".into(),
            target: Some(pb::RefTarget::normal(c2.clone())),
        }]
    );
    assert_eq!(view.bookmarks.len(), 1);
    let (_, body) = call(&app, "GET", &format!("{PROJECT}/ops?limit=1"), vec![]).await;
    let log = pb::OperationLog::decode(body).unwrap();
    assert_eq!(log.operations[0].description, "push: create proposal pr-1");
    assert_eq!(log.operations[0].changes[0].kind(), pb::RefKind::Proposal);

    // Without write access (the protocol's default), a push can't move it.
    let response = push_request(
        &app,
        pb::PushRequest {
            proposals: vec![update("pr-1", Some(&c2), Some(&c3))],
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        outcomes(&response),
        [(
            pb::RefKind::Proposal,
            Outcome::Invalid,
            "not authorized to update proposal pr-1"
        )]
    );

    // A writer can move it with a compare-and-swap, but not delete it.
    let writer = push::PushContext {
        writable_proposals: ["pr-1".to_owned()].into(),
        ..Default::default()
    };
    let (project_ref, writer_ref): (&crate::server::project::Project, _) = (&project, &writer);
    let as_writer = move |proposals| {
        push::push(
            project_ref,
            pb::PushRequest {
                proposals,
                ..Default::default()
            },
            writer_ref,
        )
    };
    let response = as_writer(vec![update("pr-1", Some(&c2), None)])
        .await
        .unwrap();
    assert_eq!(
        outcomes(&response),
        [(
            pb::RefKind::Proposal,
            Outcome::Invalid,
            "proposal refs cannot be deleted by a push; close the proposal instead"
        )]
    );
    let response = as_writer(vec![update("pr-1", Some(&c1), Some(&c3))])
        .await
        .unwrap();
    assert_eq!(
        outcomes(&response),
        [(
            pb::RefKind::Proposal,
            Outcome::Stale,
            "the ref changed on the server; fetch first"
        )]
    );
    // Never forced, even by a writer: a proposal update is a compare-and-swap.
    let mut forced = update("pr-1", Some(&c1), Some(&c3));
    forced.force = true;
    let response = as_writer(vec![forced]).await.unwrap();
    assert_eq!(
        outcomes(&response),
        [(
            pb::RefKind::Proposal,
            Outcome::Invalid,
            "proposal refs cannot be force-pushed; push with the expected target"
        )]
    );
    let response = as_writer(vec![update("pr-1", Some(&c2), Some(&c3))])
        .await
        .unwrap();
    assert!(response.accepted, "{response:?}");
    assert_eq!(
        outcomes(&response),
        [(pb::RefKind::Proposal, Outcome::Updated, "")]
    );
    // A fast-forward pins nothing: the replaced head stays reachable.
    assert!(project.pinned_commits().is_empty());
    assert!(project.current_op().added_pins.is_empty());

    // Extra pins must be commits the server has.
    let err = push::publish(
        &project,
        push::Publish {
            packs: vec![],
            pack: Bytes::new(),
            updates: vec![],
            pins: vec![Bytes::from(vec![7; 20])],
            description: String::new(),
            client: "test".into(),
            context: &push::PushContext::default(),
            authority: push::Authority::Server,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "unknown_commit");

    // A default fetch (and clone) leaves proposals out; the clone snapshot
    // didn't change.
    assert_eq!(clone_location().await, clone_before);
    let (header, objects) = fetch(&app, vec![]).await;
    let view = header.view.unwrap();
    assert!(view.proposals.is_empty());
    assert_eq!(view.bookmarks.len(), 1);
    assert_eq!(commit_count(&objects), 1);

    // A named fetch returns exactly the requested proposals that exist, with
    // their commits.
    let request = pb::FetchRequest {
        proposals: vec!["pr-1".into(), "pr-9".into()],
        skip_tags: true,
        ..Default::default()
    };
    let (status, body) = call(
        &app,
        "POST",
        &format!("{PROJECT}/fetch"),
        request.encode_to_vec(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (header, objects) = parse_fetch(&body);
    let view = header.view.unwrap();
    assert_eq!(
        view.proposals,
        [pb::Ref {
            name: "pr-1".into(),
            target: Some(pb::RefTarget::normal(c3.clone())),
        }]
    );
    assert!(!header.partial);
    let commits: Vec<&Bytes> = objects
        .iter()
        .filter(|(kind, _)| *kind == ObjectKind::Commit)
        .map(|(_, id)| id)
        .collect();
    assert_eq!(commits, [&c1, &c2, &c3]);

    // A move to a commit that doesn't descend from the head pins the head.
    let response = as_writer(vec![update("pr-1", Some(&c3), Some(&c1))])
        .await
        .unwrap();
    assert!(response.accepted, "{response:?}");
    assert_eq!(project.current_op().added_pins, [c3.clone()]);
    assert_eq!(*project.pinned_commits(), [c3.clone()].into());

    // Extra pins that are pinned already write nothing.
    let seq = project.current_op().seq;
    let unchanged = push::publish(
        &project,
        push::Publish {
            packs: vec![],
            pack: Bytes::new(),
            updates: vec![],
            pins: vec![c3.clone()],
            description: String::new(),
            client: "test".into(),
            context: &push::PushContext::default(),
            authority: push::Authority::Server,
        },
    )
    .await
    .unwrap();
    assert_eq!(unchanged.op_seq, seq);

    // The server deletes it (closing the proposal); a deletion pins the head.
    let closed = publish(
        &project,
        vec![(pb::RefKind::Proposal, update("pr-1", Some(&c1), None))],
        &push::PushContext::default(),
        push::Authority::Server,
    )
    .await;
    assert!(closed.accepted, "{closed:?}");
    assert!(project.current_view().proposals.is_empty());
    assert_eq!(project.current_op().added_pins, [c1.clone()]);
    assert_eq!(*project.pinned_commits(), [c1.clone(), c3.clone()].into());
    assert_eq!(clone_location().await, clone_before);
}

/// Sends a protocol or Git Smart HTTP request with the `Authorization` header `authorization`, or
/// without credentials (`None`), and gives the status, the response headers, and the body.
async fn call_as(
    app: &Router,
    method: &str,
    uri: &str,
    authorization: Option<&str>,
    body: Vec<u8>,
) -> (StatusCode, treat::axum::http::HeaderMap, Bytes) {
    let mut request = Request::builder().method(method).uri(uri);
    request = match authorization {
        Some(value) => request.header("authorization", value),
        None => request.header(super::ANONYMOUS, "1"),
    };
    let response = app
        .clone()
        .oneshot(request.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, headers, body)
}

/// The protocol error code of a response's headers.
fn error_code(headers: &treat::axum::http::HeaderMap) -> &str {
    headers
        .get("shelter-error-code")
        .map_or("", |code| code.to_str().unwrap())
}

/// Every protocol method and the Git Smart HTTP routes need credentials (decision 1): an
/// anonymous request gets 401 `unauthorized` (Git: with `WWW-Authenticate`), and Git accepts an
/// API token as the HTTP Basic password.
#[tokio::test]
async fn protocol_and_git_requests_need_an_api_token() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let app = super::router(state.clone());
    create_project(&app, PROJECT).await;
    let bob = super::user_with_token(&state, "bob", false).await;

    let has = pb::HasRequest::default().encode_to_vec();
    let patch = pb::UpdateProjectRequest {
        description: Some("x".into()),
        ..Default::default()
    }
    .encode_to_vec();
    for (method, uri, body) in [
        ("GET", "/api/shelter/v1/info".to_owned(), vec![]),
        ("GET", "/api/shelter/v1/projects".to_owned(), vec![]),
        ("GET", PROJECT.to_owned(), vec![]),
        ("GET", format!("{PROJECT}/view"), vec![]),
        ("POST", format!("{PROJECT}/has"), has.clone()),
        ("POST", format!("{PROJECT}/push"), vec![]),
        ("POST", "/api/shelter/v1/projects/bob/new".to_owned(), vec![]),
        ("PATCH", PROJECT.to_owned(), patch.clone()),
        ("DELETE", PROJECT.to_owned(), vec![]),
    ] {
        for authorization in [None, Some("Bearer wrong"), Some("Basic Z2l0Ondyb25n")] {
            let (status, headers, _) = call_as(&app, method, &uri, authorization, body.clone()).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri} {authorization:?}");
            assert_eq!(error_code(&headers), "unauthorized", "{method} {uri}");
        }
    }
    // A token passes, as Bearer or as the Basic password.
    for authorization in [bob.bearer(), bob.basic()] {
        let (status, _, body) = call_as(
            &app,
            "POST",
            &format!("{PROJECT}/has"),
            Some(&authorization),
            has.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{authorization}: {body:?}");
    }

    let refs = "/alice/demo.git/info/refs?service=git-upload-pack";
    for authorization in [None, Some("Basic Z2l0Ondyb25n")] {
        let (status, headers, _) = call_as(&app, "GET", refs, authorization, vec![]).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{authorization:?}");
        assert_eq!(headers["www-authenticate"], "Basic realm=\"Shelter\"");
    }
    for authorization in [bob.basic(), bob.bearer()] {
        let (status, headers, _) = call_as(&app, "GET", refs, Some(&authorization), vec![]).await;
        assert_eq!(status, StatusCode::OK, "{authorization}");
        assert_eq!(
            headers["content-type"],
            "application/x-git-upload-pack-advertisement"
        );
    }
}

/// Decision 5: a create needs the caller's own owner segment (or a server admin) and makes the
/// caller the owner; edits, moves, and deletes need a maintainer, and a move to another owner
/// segment follows the create rule.
#[tokio::test]
async fn creates_need_the_callers_owner_segment_and_writes_a_maintainer() {
    use sea_orm::EntityTrait as _;

    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let app = super::router(state.clone());
    let bob = super::user_with_token(&state, "bob", false).await;
    let carol = super::user_with_token(&state, "carol", false).await;
    let create = pb::CreateProjectRequest {
        object_format: Some(git_format()),
        ..Default::default()
    }
    .encode_to_vec();

    let (status, headers, _) = call_as(
        &app,
        "POST",
        "/api/shelter/v1/projects/alice/x",
        Some(&bob.bearer()),
        create.clone(),
    )
    .await;
    assert_eq!(
        (status, error_code(&headers)),
        (StatusCode::FORBIDDEN, "forbidden")
    );
    let (status, _, body) = call_as(
        &app,
        "POST",
        "/api/shelter/v1/projects/bob/x",
        Some(&bob.bearer()),
        create.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body:?}");
    let info = pb::ProjectInfo::decode(body).unwrap();
    let id = ProjectId::from_bytes(&info.project_id).unwrap();
    let row = crate::server::entities::project::Entity::find_by_id(
        crate::server::typeid::ProjectId::from_uuid(id.uuid()),
    )
    .one(&state.db)
    .await
    .unwrap()
    .unwrap();
    assert_eq!(row.owner_id, Some(bob.user.id.clone()));

    // Carol maintains nothing: no edit, no delete.
    let edit = pb::UpdateProjectRequest {
        description: Some("hers".into()),
        ..Default::default()
    }
    .encode_to_vec();
    let uri = "/api/shelter/v1/projects/bob/x";
    for (method, body) in [("PATCH", edit.clone()), ("DELETE", vec![])] {
        let (status, headers, _) = call_as(&app, method, uri, Some(&carol.bearer()), body).await;
        assert_eq!(
            (status, error_code(&headers)),
            (StatusCode::FORBIDDEN, "forbidden"),
            "{method}"
        );
    }
    // Bob may edit his project, but not move it under another owner.
    let (status, _, _) = call_as(&app, "PATCH", uri, Some(&bob.bearer()), edit).await;
    assert_eq!(status, StatusCode::OK);
    let away = pb::UpdateProjectRequest {
        path: Some("alice/x".into()),
        ..Default::default()
    }
    .encode_to_vec();
    let (status, headers, _) = call_as(&app, "PATCH", uri, Some(&bob.bearer()), away).await;
    assert_eq!(
        (status, error_code(&headers)),
        (StatusCode::FORBIDDEN, "forbidden")
    );
    let rename = pb::UpdateProjectRequest {
        path: Some("bob/y".into()),
        ..Default::default()
    }
    .encode_to_vec();
    let (status, _, _) = call_as(&app, "PATCH", uri, Some(&bob.bearer()), rename).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = call_as(
        &app,
        "DELETE",
        "/api/shelter/v1/projects/bob/y",
        Some(&bob.bearer()),
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

/// Changing the default bookmark (trunk) by PATCH needs a project admin: a maintainer
/// collaborator gets 403 `forbidden`, yet may still send the current one with other edits; the
/// owner may change it.
#[tokio::test]
async fn default_bookmark_changes_need_a_project_admin() {
    use sea_orm::{ActiveModelTrait as _, ActiveValue::Set};

    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let app = super::router(state.clone());
    let info = create_project(&app, PROJECT).await;
    let alice = super::user_with_token(&state, "alice", false).await;
    let bob = super::user_with_token(&state, "bob", false).await;
    super::set_owner(&state, "alice/demo", &alice.user).await;
    let project = state
        .registry
        .get(&ProjectPath::parse("alice/demo").unwrap())
        .await
        .unwrap();
    crate::server::entities::project_collaborator::ActiveModel {
        id: Set(crate::server::typeid::ProjectCollaboratorId::new()),
        project_id: Set(crate::server::proposals::rows::project_id(&project)),
        user_id: Set(bob.user.id.clone()),
        role: Set(crate::server::enums::ProjectRole::Maintainer),
        pending_invite: Set(false),
        created_at: Set(chrono::Utc::now()),
    }
    .insert(&state.db)
    .await
    .unwrap();

    let patch = |bookmark: &str| {
        pb::UpdateProjectRequest {
            description: Some("edited".into()),
            default_bookmark: Some(bookmark.into()),
            ..Default::default()
        }
        .encode_to_vec()
    };
    let (status, headers, _) =
        call_as(&app, "PATCH", PROJECT, Some(&bob.bearer()), patch("release")).await;
    assert_eq!(
        (status, error_code(&headers)),
        (StatusCode::FORBIDDEN, "forbidden")
    );
    let (status, _, body) = call_as(
        &app,
        "PATCH",
        PROJECT,
        Some(&bob.bearer()),
        patch(&info.default_bookmark),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let edited = pb::ProjectInfo::decode(body).unwrap();
    assert_eq!(edited.description, "edited");
    assert_eq!(edited.default_bookmark, info.default_bookmark);

    let (status, _, body) =
        call_as(&app, "PATCH", PROJECT, Some(&alice.bearer()), patch("release")).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    assert_eq!(pb::ProjectInfo::decode(body).unwrap().default_bookmark, "release");
}

/// Decision 2: a direct push that creates, moves, or deletes the default bookmark needs
/// `trunk_moved_by_admin_push` and a project admin (403 `trunk_push_forbidden` otherwise), and
/// with `trunk_merge_changes_signed` every commit it lands needs a verified signature (409
/// `unsigned_commits`). Other bookmarks take any caller.
#[tokio::test]
async fn trunk_pushes_need_a_project_admin_and_follow_the_trunk_rules() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let app = super::router(state.clone());
    create_project(&app, PROJECT).await;
    let alice = super::user_with_token(&state, "alice", false).await;
    let bob = super::user_with_token(&state, "bob", false).await;
    super::set_owner(&state, "alice/demo", &alice.user).await;

    let mut objects = Objects::new();
    let file = objects.file(b"one\n", None);
    let tree = objects.tree(vec![("a.txt", file)]);
    let c1 = objects.commit(1, &ROOT, tree.clone(), "one");
    let c2 = objects.commit(2, &c1, tree.clone(), "two");
    let c3 = objects.commit(3, &c2, tree, "three (unsigned)");
    let pack = upload(&app, objects.finish()).await.pack_id;

    let push_as = async |user: &super::TestUser, name: &str, old: Option<&Bytes>, new: Option<&Bytes>| {
        let request = pb::PushRequest {
            packs: vec![pack.clone()],
            bookmarks: vec![update(name, old, new)],
            client: "test".into(),
            ..Default::default()
        };
        call_as(
            &app,
            "POST",
            &format!("{PROJECT}/push"),
            Some(&user.bearer()),
            request.encode_to_vec(),
        )
        .await
    };
    let accepted = |(status, _, body): (StatusCode, treat::axum::http::HeaderMap, Bytes)| {
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let response = pb::PushResponse::decode(body).unwrap();
        assert!(response.accepted, "{response:?}");
    };
    let refused = |(status, headers, body): (StatusCode, treat::axum::http::HeaderMap, Bytes),
                   expected: (StatusCode, &str)| {
        assert_eq!((status, error_code(&headers)), expected, "{body:?}");
        pb::Error::decode(body).unwrap().message
    };

    // Bob is no project admin: no trunk create, but any other bookmark.
    let message = refused(
        push_as(&bob, "main", None, Some(&c1)).await,
        (StatusCode::FORBIDDEN, "trunk_push_forbidden"),
    );
    assert!(message.contains("default bookmark main"), "{message}");
    accepted(push_as(&bob, "feature", None, Some(&c2)).await);

    // Alice owns the project: she creates and moves trunk.
    accepted(push_as(&alice, "main", None, Some(&c1)).await);
    accepted(push_as(&alice, "main", Some(&c1), Some(&c2)).await);

    // Without direct admin pushes, nobody moves or deletes it, not even its owner.
    let rules = |admin_push, signed| super::TrunkRules {
        admin_push,
        signed,
        no_conflicts: true,
    };
    super::set_trunk_rules(&state, "alice/demo", rules(false, false)).await;
    for (old, new) in [(Some(&c2), Some(&c3)), (Some(&c2), None)] {
        refused(
            push_as(&alice, "main", old, new).await,
            (StatusCode::FORBIDDEN, "trunk_push_forbidden"),
        );
    }

    // With signed changes required, the unsigned commit landing on trunk is refused, by name.
    super::set_trunk_rules(&state, "alice/demo", rules(true, true)).await;
    let message = refused(
        push_as(&alice, "main", Some(&c2), Some(&c3)).await,
        (StatusCode::CONFLICT, "unsigned_commits"),
    );
    assert!(message.contains("main"), "{message}");
    assert!(message.contains("verified"), "{message}");
    assert!(message.contains(&hex::encode(&c3)), "{message}");
    // Only the landing commit: c1 and c2 are already on trunk.
    assert!(!message.contains(&hex::encode(&c2)), "{message}");
    // A delete lands nothing.
    accepted(push_as(&alice, "main", Some(&c2), None).await);
}
