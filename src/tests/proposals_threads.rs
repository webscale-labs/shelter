//! Inline diff comment threads of proposals ([`crate::server::proposals::threads`]): anchoring
//! by blame, positioning across revisions, pending comments, and resolve permissions.

use bytes::Bytes;
use chrono::Utc;
use jj_lib::backend::ChangeId;
use prost::Message as _;
use sea_orm::{ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter};
use serde_json::{Value, json};
use shelter_proto::ObjectKind;
use shelter_proto::git;
use shelter_proto::pack::PackWriter;
use shelter_proto::pb;
use treat::axum::body::Body;
use treat::axum::http::StatusCode;

use super::TestStore;
use super::api::create_project;
use crate::AppState;
use crate::server::api;
use crate::server::entities::{proposal_revision, user};
use crate::server::project::Limits;
use crate::server::rest;
use crate::server::typeid::UserId;

const PATH: &str = "alice/threads";
const PROJECT: &str = "/api/shelter/v1/projects/alice/threads";
/// The fixture's [`Limits::max_diff_side_bytes`].
const MAX_SIDE: u64 = 256;

/// Raw Git objects of one pack.
struct Objects {
    writer: PackWriter,
}

impl Objects {
    fn new() -> Self {
        Self {
            writer: PackWriter::new(),
        }
    }

    fn raw(&mut self, kind: ObjectKind, payload: &[u8]) -> Bytes {
        let id = Bytes::from(git::object_id(kind, payload, 20).unwrap());
        self.writer
            .push_object(kind, &id, payload, None, 3)
            .unwrap();
        id
    }

    /// A commit with the change ID `[seed; 16]` whose tree holds `files`.
    fn commit(&mut self, seed: u8, parents: &[&Bytes], files: &[(&str, &str)]) -> Bytes {
        let entries: Vec<(&str, &str, &str)> = files
            .iter()
            .map(|(name, content)| (*name, *content, "100644"))
            .collect();
        self.commit_modes(seed, parents, &entries)
    }

    /// A commit with the change ID `[seed; 16]` whose tree holds `(name, content, mode)`
    /// entries (`120000` for a symlink to `content`).
    fn commit_modes(
        &mut self,
        seed: u8,
        parents: &[&Bytes],
        files: &[(&str, &str, &str)],
    ) -> Bytes {
        let mut files = files.to_vec();
        files.sort();
        let mut tree = Vec::new();
        for (name, content, mode) in files {
            let kind = match mode {
                "120000" => ObjectKind::Symlink,
                _ => ObjectKind::File,
            };
            let blob = self.raw(kind, content.as_bytes());
            tree.extend_from_slice(format!("{mode} {name}\0").as_bytes());
            tree.extend_from_slice(&blob);
        }
        let tree = self.raw(ObjectKind::Tree, &tree);
        let mut body = format!("tree {}\n", hex::encode(&tree));
        for parent in parents {
            body.push_str(&format!("parent {}\n", hex::encode(parent)));
        }
        body.push_str("author Alice <alice@example.com> 1700000000 +0100\n");
        body.push_str("committer Alice <alice@example.com> 1700000000 +0100\n");
        body.push_str(&format!(
            "change-id {}\n",
            git::encode_reverse_hex(&[seed; 16])
        ));
        body.push_str(&format!("\nchange {seed}\n"));
        self.raw(ObjectKind::Commit, body.as_bytes())
    }

    fn finish(self) -> Bytes {
        Bytes::from(self.writer.finish_to_vec().0)
    }
}

/// The reverse-hex change ID `[seed; 16]`.
fn change(seed: u8) -> String {
    ChangeId::new(vec![seed; 16]).reverse_hex()
}

fn update(name: &str, expected: Option<&Bytes>, new: Option<&Bytes>) -> pb::RefUpdate {
    pb::RefUpdate {
        name: name.into(),
        expected: expected.map(|id| pb::RefTarget::normal(id.clone())),
        new_target: new.map(|id| pb::RefTarget::normal(id.clone())),
        force: false,
    }
}

async fn insert_user(state: &AppState, name: &str, is_admin: bool) -> user::Model {
    user::ActiveModel {
        id: Set(UserId::new()),
        display_name: Set(name.to_owned()),
        username: Set(name.to_owned()),
        email: Set(format!("{name}@example.test")),
        bio: Set(String::new()),
        avatar_url: Set(None),
        is_admin: Set(is_admin),
        created_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(&state.db)
    .await
    .unwrap()
}

struct Fixture {
    _store: TestStore,
    state: AppState,
    /// The proposal's author.
    alice: user::Model,
    /// A reviewer.
    bob: user::Model,
    /// Neither author nor maintainer.
    carol: user::Model,
    /// A server admin, so a maintainer.
    dave: user::Model,
}

impl Fixture {
    async fn new() -> Self {
        let store = TestStore::new().await;
        let limits = Limits {
            max_diff_side_bytes: MAX_SIDE,
            ..Limits::default()
        };
        let state = store.state(limits).await;
        let app = super::router(state.clone());
        create_project(&app, PROJECT).await;
        let alice = insert_user(&state, "alice", false).await;
        let bob = insert_user(&state, "bob", false).await;
        let carol = insert_user(&state, "carol", false).await;
        let dave = insert_user(&state, "dave", true).await;
        // Alice owns the project, so her pushes may move its default bookmark.
        super::set_owner(&state, PATH, &alice).await;
        Self {
            _store: store,
            state,
            alice,
            bob,
            carol,
            dave,
        }
    }

    /// Pushes `objects` and bookmark updates as alice; the push must be accepted.
    async fn push(&self, objects: Objects, bookmarks: Vec<pb::RefUpdate>) {
        let request = pb::PushRequest {
            pack: objects.finish(),
            bookmarks,
            client: "test".into(),
            ..Default::default()
        };
        let response = api::project_post(
            &self.state,
            &format!("{PATH}/push"),
            Vec::new(),
            Body::from(request.encode_to_vec()),
            &self.alice,
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = http_body_util::BodyExt::collect(response.into_body())
            .await
            .unwrap()
            .to_bytes();
        let response = pb::PushResponse::decode(bytes).unwrap();
        assert!(response.accepted, "{response:?}");
    }

    /// A REST request by `caller` for `resource` of the project.
    async fn rest(
        &self,
        caller: &user::Model,
        method: &str,
        resource: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let (resource, query) = resource.split_once('?').unwrap_or((resource, ""));
        let segments: Vec<String> = PATH
            .split('/')
            .chain(resource.split('/'))
            .map(str::to_owned)
            .collect();
        let query: Vec<(String, String)> = query
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect();
        let body = Body::from(body.map(|body| body.to_string()).unwrap_or_default());
        let state = &self.state;
        let response = match method {
            "GET" => rest::project_get(state, caller, &segments, &query).await,
            "POST" => rest::project_post(state, caller, &segments, &query, body).await,
            "PATCH" => rest::project_patch(state, caller, &segments, body).await,
            "PUT" => rest::project_put(state, caller, &segments, body).await,
            "DELETE" => rest::project_delete(state, caller, &segments).await,
            _ => unreachable!("{method}"),
        };
        let status = response.status();
        let bytes = http_body_util::BodyExt::collect(response.into_body())
            .await
            .unwrap()
            .to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    /// Opens a thread as `caller`; it must succeed.
    async fn open(&self, caller: &user::Model, thread: Value) -> Value {
        let (status, body) = self
            .rest(caller, "POST", "proposals/1/threads", Some(thread))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body
    }

    /// The threads `caller` sees at `revision` (latest for `None`).
    async fn threads(&self, caller: &user::Model, revision: Option<i64>) -> Value {
        let resource = match revision {
            Some(version) => format!("proposals/1/threads?revision={version}"),
            None => "proposals/1/threads".to_owned(),
        };
        let (status, body) = self.rest(caller, "GET", &resource, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }
}

fn code(body: &Value) -> &str {
    body["code"].as_str().unwrap()
}

/// The thread `id` of a thread list.
fn thread<'a>(list: &'a Value, id: &Value) -> &'a Value {
    list["threads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|thread| thread["id"] == *id)
        .unwrap_or_else(|| panic!("no thread {id} in {list}"))
}

fn new_thread(commit: &Bytes, change: &str, side: &str, line: i64, body: &str) -> Value {
    json!({
        "change_id": change,
        "commit_id": hex::encode(commit),
        "file_path": "f.txt",
        "side": side,
        "line": line,
        "body": body,
    })
}

#[tokio::test]
async fn threads_anchor_to_the_change_that_touched_the_line_and_follow_it() {
    let f = Fixture::new().await;
    let big = "x".repeat(MAX_SIDE as usize + 1);
    let mut objects = Objects::new();
    let t1 = objects.commit(1, &[], &[("f.txt", "1\n2\n3\n4\n5\n")]);
    let a = objects.commit(10, &[&t1], &[("f.txt", "1\n2\nA\n3\n4\n5\n")]);
    let b = objects.commit(
        11,
        &[&a],
        &[("f.txt", "1\n2\nA\n3\n4\nB\n5\n"), ("big.txt", &big)],
    );
    f.push(
        objects,
        vec![
            update("main", None, Some(&t1)),
            update("feature", None, Some(&b)),
        ],
    )
    .await;
    let (status, detail) = f
        .rest(
            &f.alice,
            "POST",
            "proposals",
            Some(json!({ "title": "Feature", "source": { "bookmark": "feature" } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{detail}");

    // On B's diff, the line A added anchors to A; a line no change touched anchors to B.
    let on_a = f
        .open(&f.bob, new_thread(&b, &change(11), "new", 3, "Why A?"))
        .await;
    assert_eq!(on_a["change_id"], change(10));
    assert_eq!(on_a["original_commit_id"], hex::encode(&a));
    assert_eq!(on_a["line"], 3);
    assert_eq!(on_a["original_revision"], 1);
    assert_eq!(
        on_a["position"],
        json!({ "commit_id": hex::encode(&a), "line": 3 })
    );
    assert_eq!(on_a["outdated"], Value::Null);
    assert_eq!(on_a["starter"], "bob");
    assert_eq!(on_a["comments"][0]["body"], "Why A?");
    assert_eq!(on_a["comments"][0]["pending"], false);
    let on_one = f
        .open(&f.bob, new_thread(&b, &change(11), "new", 1, "One"))
        .await;
    assert_eq!(on_one["change_id"], change(11));
    assert_eq!(on_one["original_commit_id"], hex::encode(&b));
    let on_b = f
        .open(&f.bob, new_thread(&b, &change(11), "new", 6, "B here"))
        .await;
    assert_eq!(on_b["change_id"], change(11));
    assert_eq!(on_b["line"], 6);
    // The old side anchors to the commented change at the old line.
    let old = f
        .open(&f.alice, new_thread(&b, &change(11), "old", 3, "Old A"))
        .await;
    assert_eq!(old["change_id"], change(11));
    assert_eq!(old["side"], "old");
    assert_eq!(old["position"]["line"], 3);

    // Invalid threads.
    for (thread, status, expected) in [
        (
            new_thread(&b, &change(11), "new", 8, "past the end"),
            StatusCode::BAD_REQUEST,
            "bad_line",
        ),
        (
            new_thread(&b, &change(11), "new", 0, "zero"),
            StatusCode::BAD_REQUEST,
            "bad_line",
        ),
        (
            new_thread(&b, &change(10), "new", 1, "wrong change"),
            StatusCode::BAD_REQUEST,
            "bad_change_id",
        ),
        (
            new_thread(&t1, &change(1), "new", 1, "trunk"),
            StatusCode::BAD_REQUEST,
            "unknown_commit",
        ),
        (
            new_thread(&b, &change(11), "new", 1, "  "),
            StatusCode::BAD_REQUEST,
            "bad_body",
        ),
    ] {
        let (got, body) = f
            .rest(&f.bob, "POST", "proposals/1/threads", Some(thread))
            .await;
        assert_eq!((got, code(&body)), (status, expected), "{body}");
    }
    let mut too_large = new_thread(&b, &change(11), "new", 1, "big");
    too_large["file_path"] = json!("big.txt");
    let (status, body) = f
        .rest(&f.bob, "POST", "proposals/1/threads", Some(too_large))
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::UNPROCESSABLE_ENTITY, "file_too_large")
    );

    // Revision 2 amends A elsewhere in the file: the thread on A moves down a line.
    let mut objects = Objects::new();
    let a2 = objects.commit(10, &[&t1], &[("f.txt", "0\n1\n2\nA\n3\n4\n5\n")]);
    let b2 = objects.commit(11, &[&a2], &[("f.txt", "0\n1\n2\nA\n3\n4\nB\n5\n")]);
    f.push(objects, vec![update("feature", Some(&b), Some(&b2))])
        .await;
    let list = f.threads(&f.bob, None).await;
    assert_eq!(list["revision"], 2);
    let moved = thread(&list, &on_a["id"]);
    assert_eq!(
        moved["position"],
        json!({ "commit_id": hex::encode(&a2), "line": 4 })
    );
    assert_eq!(moved["addressed_in"], Value::Null);
    assert_eq!(thread(&list, &on_one["id"])["position"]["line"], 2);
    assert_eq!(
        thread(&list, &on_b["id"])["position"],
        json!({ "commit_id": hex::encode(&b2), "line": 7 })
    );
    // Revision 1 still shows the original lines.
    let first = f.threads(&f.bob, Some(1)).await;
    assert_eq!(thread(&first, &on_a["id"])["position"]["line"], 3);
    let (status, body) = f
        .rest(&f.bob, "GET", "proposals/1/threads?revision=9", None)
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::NOT_FOUND, "revision_not_found")
    );

    // Revision 3 only rebases onto a new trunk that changed another file: still current.
    let mut objects = Objects::new();
    let t2 = objects.commit(2, &[&t1], &[("f.txt", "1\n2\n3\n4\n5\n"), ("g.txt", "g\n")]);
    let a3 = objects.commit(
        10,
        &[&t2],
        &[("f.txt", "0\n1\n2\nA\n3\n4\n5\n"), ("g.txt", "g\n")],
    );
    let b3 = objects.commit(
        11,
        &[&a3],
        &[("f.txt", "0\n1\n2\nA\n3\n4\nB\n5\n"), ("g.txt", "g\n")],
    );
    f.push(
        objects,
        vec![
            update("main", Some(&t1), Some(&t2)),
            update("feature", Some(&b2), Some(&b3)),
        ],
    )
    .await;
    let list = f.threads(&f.bob, None).await;
    assert_eq!(list["revision"], 3);
    let rebased = thread(&list, &on_a["id"]);
    assert_eq!(
        rebased["position"],
        json!({ "commit_id": hex::encode(&a3), "line": 4 })
    );
    assert_eq!(rebased["outdated"], Value::Null);

    // Revision 4 rewrites the commented line: outdated, addressed in revision 4.
    let mut objects = Objects::new();
    let a4 = objects.commit(
        10,
        &[&t2],
        &[("f.txt", "0\n1\n2\nA2\n3\n4\n5\n"), ("g.txt", "g\n")],
    );
    let b4 = objects.commit(
        11,
        &[&a4],
        &[("f.txt", "0\n1\n2\nA2\n3\n4\nB\n5\n"), ("g.txt", "g\n")],
    );
    f.push(objects, vec![update("feature", Some(&b3), Some(&b4))])
        .await;
    let list = f.threads(&f.bob, None).await;
    let rewritten = thread(&list, &on_a["id"]);
    assert_eq!(rewritten["position"], Value::Null);
    assert_eq!(rewritten["outdated"], "rewritten");
    assert_eq!(rewritten["addressed_in"], 4);
    assert_eq!(thread(&list, &on_b["id"])["position"]["line"], 7);
    let third = f.threads(&f.bob, Some(3)).await;
    assert_eq!(thread(&third, &on_a["id"])["position"]["line"], 4);

    // Revision 5 abandons B: its threads lose their anchor; the one on A stays addressed in 4.
    f.push(
        Objects::new(),
        vec![update("feature", Some(&b4), Some(&a4))],
    )
    .await;
    let list = f.threads(&f.bob, None).await;
    assert_eq!(list["revision"], 5);
    let lost = thread(&list, &on_b["id"]);
    assert_eq!(lost["outdated"], "anchor_lost");
    assert_eq!(lost["addressed_in"], 5);
    assert_eq!(thread(&list, &on_a["id"])["addressed_in"], 4);
}

#[tokio::test]
async fn pending_comments_stay_private_and_resolving_is_restricted() {
    let f = Fixture::new().await;
    let mut objects = Objects::new();
    let t1 = objects.commit(1, &[], &[("f.txt", "1\n2\n")]);
    let a = objects.commit(10, &[&t1], &[("f.txt", "1\n2\nA\n")]);
    f.push(
        objects,
        vec![
            update("main", None, Some(&t1)),
            update("feature", None, Some(&a)),
        ],
    )
    .await;
    let (status, detail) = f
        .rest(
            &f.alice,
            "POST",
            "proposals",
            Some(json!({ "title": "Feature", "source": { "bookmark": "feature" } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{detail}");

    // A pending thread exists only for its author.
    let mut pending = new_thread(&a, &change(10), "new", 3, "Draft note");
    pending["pending"] = json!(true);
    let draft = f.open(&f.bob, pending).await;
    assert_eq!(draft["comments"][0]["pending"], true);
    assert_eq!(draft["comments"][0]["review_id"], Value::Null);
    let id = draft["id"].as_str().unwrap();
    assert_eq!(f.threads(&f.alice, None).await["threads"], json!([]));
    let mine = f.threads(&f.bob, None).await;
    assert_eq!(mine["threads"].as_array().unwrap().len(), 1);
    assert_eq!(
        mine["files"],
        json!([{ "file_path": "f.txt", "threads": 1, "unresolved": 1 }])
    );
    let (status, body) = f
        .rest(
            &f.alice,
            "POST",
            &format!("proposals/1/threads/{id}/comments"),
            Some(json!({ "body": "Hi" })),
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::NOT_FOUND, "thread_not_found")
    );

    // A published thread: others see it, but not the starter's pending replies.
    let open = f
        .open(&f.bob, new_thread(&a, &change(10), "new", 1, "Public"))
        .await;
    let id = open["id"].as_str().unwrap();
    let comments = format!("proposals/1/threads/{id}/comments");
    let (status, reply) = f
        .rest(
            &f.bob,
            "POST",
            &comments,
            Some(json!({ "body": "Pending reply", "pending": true })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{reply}");
    let (status, answer) = f
        .rest(
            &f.alice,
            "POST",
            &comments,
            Some(json!({ "body": "Answer" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    assert_eq!(answer["author"], "alice");
    let seen = f.threads(&f.alice, None).await;
    let bodies: Vec<&str> = thread(&seen, &open["id"])["comments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|comment| comment["body"].as_str().unwrap())
        .collect();
    assert_eq!(bodies, ["Public", "Answer"]);
    let seen = f.threads(&f.bob, None).await;
    assert_eq!(
        thread(&seen, &open["id"])["comments"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(seen["files"][0]["threads"], 2);

    // Only a comment's author edits or deletes it.
    let own = format!("{comments}/{}", answer["id"].as_str().unwrap());
    let (status, body) = f
        .rest(&f.bob, "PATCH", &own, Some(json!({ "body": "Mine now" })))
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "not_allowed")
    );
    let hidden = format!("{comments}/{}", reply["id"].as_str().unwrap());
    let (status, body) = f.rest(&f.alice, "DELETE", &hidden, None).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::NOT_FOUND, "comment_not_found")
    );
    let (status, edited) = f
        .rest(&f.alice, "PATCH", &own, Some(json!({ "body": "Edited" })))
        .await;
    assert_eq!(status, StatusCode::OK, "{edited}");
    assert_eq!(edited["body"], "Edited");
    let (status, deleted) = f.rest(&f.alice, "DELETE", &own, None).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["thread_deleted"], false);

    // The proposal's author, the thread's starter, or a maintainer resolves.
    let resolved = format!("proposals/1/threads/{id}/resolved");
    let (status, body) = f.rest(&f.carol, "PUT", &resolved, None).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "not_allowed")
    );
    let (status, thread_view) = f.rest(&f.alice, "PUT", &resolved, None).await;
    assert_eq!(status, StatusCode::OK, "{thread_view}");
    assert_eq!(thread_view["resolved"], true);
    assert_eq!(thread_view["resolved_by"], "alice");
    let counts = f.threads(&f.bob, None).await;
    assert_eq!(
        counts["files"],
        json!([{ "file_path": "f.txt", "threads": 2, "unresolved": 1 }])
    );
    let (status, thread_view) = f.rest(&f.bob, "DELETE", &resolved, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(thread_view["resolved"], false);
    let (status, thread_view) = f.rest(&f.dave, "PUT", &resolved, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(thread_view["resolved_by"], "dave");

    // Deleting a thread's last comment deletes the thread.
    let draft_comment = format!(
        "proposals/1/threads/{}/comments/{}",
        draft["id"].as_str().unwrap(),
        draft["comments"][0]["id"].as_str().unwrap()
    );
    let (status, deleted) = f.rest(&f.bob, "DELETE", &draft_comment, None).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["thread_deleted"], true);
    let (status, body) = f
        .rest(
            &f.bob,
            "PUT",
            &format!(
                "proposals/1/threads/{}/resolved",
                draft["id"].as_str().unwrap()
            ),
            None,
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::NOT_FOUND, "thread_not_found")
    );
}

/// Pushes trunk `t1` and bookmark `feature` at `head`, and opens proposal #1 from it.
async fn propose(f: &Fixture, objects: Objects, t1: &Bytes, head: &Bytes) {
    f.push(
        objects,
        vec![
            update("main", None, Some(t1)),
            update("feature", None, Some(head)),
        ],
    )
    .await;
    let (status, detail) = f
        .rest(
            &f.alice,
            "POST",
            "proposals",
            Some(json!({ "title": "Feature", "source": { "bookmark": "feature" } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{detail}");
}

/// A reply racing the deletion of a thread's only comment either lands, keeping the thread, or
/// finds the thread gone: a deletion never takes an acknowledged reply with it.
#[tokio::test]
async fn replies_racing_the_deletion_of_the_last_comment_are_never_lost() {
    let f = Fixture::new().await;
    let mut objects = Objects::new();
    let t1 = objects.commit(1, &[], &[("f.txt", "1\n2\n")]);
    let a = objects.commit(10, &[&t1], &[("f.txt", "1\n2\nA\n")]);
    propose(&f, objects, &t1, &a).await;
    for round in 0..10 {
        let opened = f
            .open(
                &f.bob,
                new_thread(&a, &change(10), "new", 1, &format!("round {round}")),
            )
            .await;
        let id = opened["id"].as_str().unwrap();
        let comment = opened["comments"][0]["id"].as_str().unwrap();
        let comments = format!("proposals/1/threads/{id}/comments");
        let reply = f.rest(
            &f.alice,
            "POST",
            &comments,
            Some(json!({ "body": "Reply" })),
        );
        let own = format!("{comments}/{comment}");
        let delete = f.rest(&f.bob, "DELETE", &own, None);
        let ((replied, reply_body), (deleted, delete_body)) = tokio::join!(reply, delete);
        assert_eq!(deleted, StatusCode::OK, "{delete_body}");
        let list = f.threads(&f.alice, None).await;
        let found = list["threads"]
            .as_array()
            .unwrap()
            .iter()
            .find(|thread| thread["id"] == opened["id"]);
        match replied {
            StatusCode::CREATED => {
                assert_eq!(delete_body["thread_deleted"], false, "round {round}");
                let found = found.unwrap_or_else(|| panic!("round {round}: the reply is gone"));
                assert_eq!(found["comments"].as_array().unwrap().len(), 1);
                assert_eq!(found["comments"][0]["id"], reply_body["id"]);
            }
            StatusCode::NOT_FOUND => {
                assert_eq!(code(&reply_body), "thread_not_found");
                assert_eq!(delete_body["thread_deleted"], true, "round {round}");
                assert!(found.is_none(), "round {round}");
            }
            other => panic!("round {round}: {other} {reply_body}"),
        }
    }
}

/// Blame never reads a version of the file over the side limit: the line anchors to the
/// commented change instead.
#[tokio::test]
async fn blame_skips_files_with_a_too_large_version() {
    let f = Fixture::new().await;
    let big = format!("1\n{}\n", "x".repeat(MAX_SIDE as usize + 1));
    let mut objects = Objects::new();
    let t1 = objects.commit(1, &[], &[("f.txt", "0\n")]);
    let a = objects.commit(10, &[&t1], &[("f.txt", &big)]);
    let b = objects.commit(11, &[&a], &[("f.txt", "1\n2\n")]);
    propose(&f, objects, &t1, &b).await;
    // Line 1 came from A, whose version is too large to read.
    let thread = f
        .open(&f.bob, new_thread(&b, &change(11), "new", 1, "One"))
        .await;
    assert_eq!(thread["change_id"], change(11));
    assert_eq!(thread["original_commit_id"], hex::encode(&b));
    assert_eq!(thread["line"], 1);
}

/// A symlink's target is attributed to the change that last set it, and follows that change.
#[tokio::test]
async fn symlink_threads_anchor_to_the_change_that_set_the_target() {
    let f = Fixture::new().await;
    let mut objects = Objects::new();
    let t1 = objects.commit_modes(
        1,
        &[],
        &[("f.txt", "f\n", "100644"), ("link", "a", "120000")],
    );
    let a = objects.commit_modes(
        10,
        &[&t1],
        &[("f.txt", "f\n", "100644"), ("link", "b", "120000")],
    );
    let b = objects.commit_modes(
        11,
        &[&a],
        &[("f.txt", "g\n", "100644"), ("link", "b", "120000")],
    );
    propose(&f, objects, &t1, &b).await;
    let mut on_link = new_thread(&b, &change(11), "new", 1, "Why b?");
    on_link["file_path"] = json!("link");
    let opened = f.open(&f.bob, on_link).await;
    assert_eq!(opened["change_id"], change(10));
    assert_eq!(opened["original_commit_id"], hex::encode(&a));
    assert_eq!(
        opened["position"],
        json!({ "commit_id": hex::encode(&a), "line": 1 })
    );

    // Revision 2 drops B: the thread stays on A.
    f.push(Objects::new(), vec![update("feature", Some(&b), Some(&a))])
        .await;
    let list = f.threads(&f.bob, None).await;
    assert_eq!(list["revision"], 2);
    let kept = thread(&list, &opened["id"]);
    assert_eq!(kept["outdated"], Value::Null);
    assert_eq!(
        kept["position"],
        json!({ "commit_id": hex::encode(&a), "line": 1 })
    );
}

/// A revision whose stack cannot be read any more leaves threads `anchor_lost` there instead of
/// failing the list, and opening a thread skips it.
#[tokio::test]
async fn unreadable_revision_stacks_do_not_fail_threads() {
    let f = Fixture::new().await;
    let mut objects = Objects::new();
    let t1 = objects.commit(1, &[], &[("f.txt", "1\n2\n3\n")]);
    let a = objects.commit(10, &[&t1], &[("f.txt", "1\nA\n2\n3\n")]);
    propose(&f, objects, &t1, &a).await;
    let on_a = f
        .open(&f.bob, new_thread(&a, &change(10), "new", 2, "Why A?"))
        .await;
    assert_eq!(on_a["change_id"], change(10));
    // Revision 2 keeps the line; revision 3 rewrites it.
    let mut objects = Objects::new();
    let a2 = objects.commit(10, &[&t1], &[("f.txt", "1\nA\n2\n3\n4\n")]);
    f.push(objects, vec![update("feature", Some(&a), Some(&a2))])
        .await;
    let mut objects = Objects::new();
    let a3 = objects.commit(10, &[&t1], &[("f.txt", "1\nA2\n2\n3\n4\n")]);
    f.push(objects, vec![update("feature", Some(&a2), Some(&a3))])
        .await;
    // Revision 2's head is gone from the store.
    let revision = proposal_revision::Entity::find()
        .filter(proposal_revision::Column::Version.eq(2))
        .one(&f.state.db)
        .await
        .unwrap()
        .unwrap();
    let mut gone: proposal_revision::ActiveModel = revision.into();
    gone.head_commit_id = Set("f".repeat(40));
    gone.update(&f.state.db).await.unwrap();

    let list = f.threads(&f.bob, None).await;
    assert_eq!(list["revision"], 3);
    let latest = thread(&list, &on_a["id"]);
    assert_eq!(latest["outdated"], "rewritten");
    assert_eq!(latest["addressed_in"], 2);
    let second = f.threads(&f.bob, Some(2)).await;
    assert_eq!(thread(&second, &on_a["id"])["outdated"], "anchor_lost");
    // A thread on revision 1's commit is still found past revision 2.
    let again = f
        .open(&f.bob, new_thread(&a, &change(10), "new", 1, "One"))
        .await;
    assert_eq!(again["original_revision"], 1);
}
