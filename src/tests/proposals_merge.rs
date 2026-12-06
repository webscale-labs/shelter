//! Server merges of proposals with auto-rebase ([`crate::server::proposals::merge`]).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use bytes::Bytes;
use chrono::Utc;
use jj_lib::backend::{ChangeId, CommitId};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use prost::Message as _;
use sea_orm::{ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter};
use serde_json::{Value, json};
use shelter_proto::ObjectKind;
use shelter_proto::git;
use shelter_proto::pack::PackWriter;
use shelter_proto::pb;
use treat::axum::Router;
use treat::axum::body::Body;
use treat::axum::http::StatusCode;
use treat::axum::response::Response;

use super::TestStore;
use super::api::call;
use super::api::create_project;
use crate::AppState;
use crate::server::api;
use crate::server::entities::{
    project, project_collaborator, proposal, proposal_merge_group, proposal_review,
    proposal_review_commit, proposal_revision, user,
};
use crate::server::enums::{
    ProjectRole, ProposalGroupState, ProposalMergeStrategy, ProposalReviewState,
    ProposalRevisionTrigger, ProposalState,
};
use crate::server::project::{Limits, Project};
use crate::server::proposals::indexer;
use crate::server::proposals::merge::{PendingCommit, PendingGroup, PendingMerge, hooks};
use crate::server::proposals::rows;
use crate::server::push;
use crate::server::rest;
use crate::server::storage::ProjectPath;
use crate::server::typeid::{ProjectCollaboratorId, ProposalReviewId, UserId};

/// A flat tree of `files` (name, content), as Git encodes it.
fn tree_objects(files: &[(&str, &str)]) -> (Vec<(ObjectKind, Bytes, Vec<u8>)>, Bytes) {
    let mut files = files.to_vec();
    files.sort_by_key(|(name, _)| *name);
    let mut objects = Vec::new();
    let mut payload = Vec::new();
    for (name, content) in files {
        let blob = Bytes::from(git::object_id(ObjectKind::File, content.as_bytes(), 20).unwrap());
        objects.push((ObjectKind::File, blob.clone(), content.as_bytes().to_vec()));
        payload.extend_from_slice(format!("100644 {name}\0").as_bytes());
        payload.extend_from_slice(&blob);
    }
    let tree = Bytes::from(git::object_id(ObjectKind::Tree, &payload, 20).unwrap());
    objects.push((ObjectKind::Tree, tree.clone(), payload));
    (objects, tree)
}

/// Raw Git objects of one pack.
pub(super) struct Objects {
    writer: PackWriter,
}

impl Objects {
    pub(super) fn new() -> Self {
        Self {
            writer: PackWriter::new(),
        }
    }

    fn raw(&mut self, kind: ObjectKind, id: &Bytes, payload: &[u8]) {
        self.writer.push_object(kind, id, payload, None, 3).unwrap();
    }

    /// A commit by alice with the change ID `[seed; 16]`, the tree of `files`, and
    /// `description`.
    pub(super) fn commit(
        &mut self,
        seed: u8,
        parents: &[&Bytes],
        description: &str,
        files: &[(&str, &str)],
    ) -> Bytes {
        let (objects, tree) = tree_objects(files);
        for (kind, id, payload) in objects {
            self.raw(kind, &id, &payload);
        }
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
        body.push_str(&format!("\n{description}\n"));
        let id = Bytes::from(git::object_id(ObjectKind::Commit, body.as_bytes(), 20).unwrap());
        self.raw(ObjectKind::Commit, &id, body.as_bytes());
        id
    }

    fn finish(self) -> Bytes {
        Bytes::from(self.writer.finish_to_vec().0)
    }
}

/// The reverse-hex change ID `[seed; 16]`.
fn change(seed: u8) -> String {
    ChangeId::new(vec![seed; 16]).reverse_hex()
}

pub(super) fn update(name: &str, expected: Option<&Bytes>, new: Option<&Bytes>) -> pb::RefUpdate {
    pb::RefUpdate {
        name: name.into(),
        expected: expected.map(|id| pb::RefTarget::normal(id.clone())),
        new_target: new.map(|id| pb::RefTarget::normal(id.clone())),
        force: false,
    }
}

fn code(body: &Value) -> &str {
    body["code"].as_str().unwrap()
}

pub(super) fn hex_of(id: &Bytes) -> String {
    hex::encode(id)
}

pub(super) async fn body_bytes(response: Response) -> Bytes {
    http_body_util::BodyExt::collect(response.into_body())
        .await
        .unwrap()
        .to_bytes()
}

async fn insert_user(state: &AppState, name: &str, is_admin: bool) -> user::Model {
    user::ActiveModel {
        id: Set(UserId::new()),
        display_name: Set(format!("{name} display")),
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

/// What a commit of the project is, as jj reads it.
struct CommitFacts {
    change_id: ChangeId,
    parents: Vec<String>,
    committer_email: String,
    author_email: String,
    description: String,
    tree: Option<String>,
    conflicted: bool,
}

pub(super) struct Fixture {
    _store: TestStore,
    pub(super) state: AppState,
    app: Router,
    path: &'static str,
    pub(super) alice: user::Model,
    /// An accepted maintainer: his approvals count.
    bob: user::Model,
    /// Signed in, without a role: her approvals are shown but do not count.
    pub(super) carol: user::Model,
    /// A server admin.
    dave: user::Model,
}

impl Fixture {
    pub(super) async fn new(path: &'static str) -> Self {
        let store = TestStore::new().await;
        let state = store.state(Limits::default()).await;
        let app = super::router(state.clone());
        create_project(&app, &format!("/api/shelter/v1/projects/{path}")).await;
        let alice = insert_user(&state, "alice", false).await;
        let bob = insert_user(&state, "bob", false).await;
        let carol = insert_user(&state, "carol", false).await;
        let dave = insert_user(&state, "dave", true).await;
        // Alice owns the project, so her pushes may move its default bookmark.
        super::set_owner(&state, path, &alice).await;
        let fixture = Self {
            _store: store,
            state,
            app,
            path,
            alice,
            bob,
            carol,
            dave,
        };
        fixture
            .collaborate(&fixture.bob, ProjectRole::Maintainer, false)
            .await;
        fixture
    }

    /// Makes `user` a collaborator with `role` (an invite still pending with `pending`).
    async fn collaborate(&self, user: &user::Model, role: ProjectRole, pending: bool) {
        project_collaborator::ActiveModel {
            id: Set(ProjectCollaboratorId::new()),
            project_id: Set(rows::project_id(&*self.project().await)),
            user_id: Set(user.id.clone()),
            role: Set(role),
            pending_invite: Set(pending),
            created_at: Set(Utc::now()),
        }
        .insert(&self.state.db)
        .await
        .unwrap();
    }

    /// Edits the project row.
    async fn configure(&self, edit: impl FnOnce(&mut project::ActiveModel)) {
        let mut model = project::ActiveModel {
            id: sea_orm::ActiveValue::Unchanged(rows::project_id(&*self.project().await)),
            ..Default::default()
        };
        edit(&mut model);
        model.update(&self.state.db).await.unwrap();
    }

    fn project_path(&self) -> ProjectPath {
        ProjectPath::parse(self.path).unwrap()
    }

    async fn project(&self) -> Arc<Project> {
        self.state.registry.get(&self.project_path()).await.unwrap()
    }

    /// Pushes `objects` and bookmark updates as alice; the push must be accepted.
    pub(super) async fn push_bookmarks(&self, objects: Objects, bookmarks: Vec<pb::RefUpdate>) {
        let request = pb::PushRequest {
            pack: objects.finish(),
            bookmarks,
            client: "test".into(),
            ..Default::default()
        };
        let response = api::project_post(
            &self.state,
            &format!("{}/push", self.path),
            Vec::new(),
            Body::from(request.encode_to_vec()),
            &self.alice,
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response = pb::PushResponse::decode(body_bytes(response).await).unwrap();
        assert!(response.accepted, "{response:?}");
    }

    /// Uploads a pack; gives its ID.
    async fn upload(&self, objects: Objects) -> String {
        let (status, body) = call(
            &self.app,
            "POST",
            &format!("/api/shelter/v1/projects/{}/packs", self.path),
            objects.finish().to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        pb::PackUploadResponse::decode(body).unwrap().pack_id
    }

    fn view(project: &Project) -> pb::View {
        project.current_view()
    }

    pub(super) async fn target(&self, kind: pb::RefKind, name: &str) -> Option<Bytes> {
        let project = self.project().await;
        project.refresh().await.unwrap();
        rows::view_target(&Self::view(&project), kind, name)
            .and_then(pb::RefTarget::as_normal)
            .cloned()
    }

    async fn rest(
        &self,
        caller: &user::Model,
        method: &str,
        resource: &str,
        query: &[(&str, &str)],
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let segments: Vec<String> = self
            .path
            .split('/')
            .chain(resource.split('/'))
            .map(str::to_owned)
            .collect();
        let query: Vec<(String, String)> = query
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        let body = Body::from(body.map(|body| body.to_string()).unwrap_or_default());
        let state = &self.state;
        let response = match method {
            "GET" => rest::project_get(state, caller, &segments, &query).await,
            "POST" => rest::project_post(state, caller, &segments, &query, body).await,
            _ => unreachable!("{method}"),
        };
        let status = response.status();
        let bytes = body_bytes(response).await;
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    async fn create(&self, source: Value, cuts: Vec<String>) -> Value {
        let body = json!({ "title": "Feature", "source": source, "cuts": cuts });
        let (status, detail) = self
            .rest(&self.alice, "POST", "proposals", &[], Some(body))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{detail}");
        detail
    }

    async fn detail(&self, number: i64) -> Value {
        let (status, detail) = self
            .rest(&self.dave, "GET", &format!("proposals/{number}"), &[], None)
            .await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        detail
    }

    /// A merge of proposal `#number` by dave (a server admin).
    async fn merge(&self, number: i64, dry_run: bool, body: Value) -> (StatusCode, Value) {
        self.merge_as(&self.dave, number, dry_run, body).await
    }

    /// A merge of proposal `#number` by `caller`; without a `head_commit_id` in `body`, the head
    /// the detail shows now.
    async fn merge_as(
        &self,
        caller: &user::Model,
        number: i64,
        dry_run: bool,
        mut body: Value,
    ) -> (StatusCode, Value) {
        if body.get("head_commit_id").is_none() {
            let head = self.detail(number).await["proposal"]["head_commit_id"].clone();
            body["head_commit_id"] = head;
        }
        let dry_run = if dry_run { "true" } else { "false" };
        self.rest(
            caller,
            "POST",
            &format!("proposals/{number}/merge"),
            &[("dry_run", dry_run)],
            Some(body),
        )
        .await
    }

    async fn row(&self, number: i64) -> rows::Row {
        let project = self.project().await;
        rows::by_number(
            &self.state.db,
            &rows::project_id(&project),
            i32::try_from(number).unwrap(),
        )
        .await
        .unwrap()
        .unwrap()
    }

    /// An approving review by bob (a maintainer) of exactly `commits` (change seed, commit).
    async fn approve(&self, number: i64, commits: &[(u8, &Bytes)]) -> ProposalReviewId {
        self.approve_as(&self.bob, number, commits).await
    }

    /// An approving review by `user` of exactly `commits` (change seed, commit).
    async fn approve_as(
        &self,
        user: &user::Model,
        number: i64,
        commits: &[(u8, &Bytes)],
    ) -> ProposalReviewId {
        let row = self.row(number).await;
        let review = proposal_review::ActiveModel {
            id: Set(ProposalReviewId::new()),
            proposal_id: Set(row.proposal.id),
            user_id: Set(user.id.clone()),
            state: Set(ProposalReviewState::Approved),
            content: Set(None),
            op_seq: Set(1),
            target_group_id: Set(None),
            created_at: Set(Utc::now()),
        }
        .insert(&self.state.db)
        .await
        .unwrap();
        for (seed, commit) in commits {
            proposal_review_commit::ActiveModel {
                review_id: Set(review.id.clone()),
                change_id: Set(change(*seed)),
                commit_id: Set(hex_of(commit)),
            }
            .insert(&self.state.db)
            .await
            .unwrap();
        }
        review.id
    }

    /// The commit each change of a review points at.
    async fn reviewed(&self, review: &ProposalReviewId, seed: u8) -> String {
        proposal_review_commit::Entity::find()
            .filter(proposal_review_commit::Column::ReviewId.eq(review.clone()))
            .filter(proposal_review_commit::Column::ChangeId.eq(change(seed)))
            .one(&self.state.db)
            .await
            .unwrap()
            .unwrap()
            .commit_id
    }

    async fn commit(&self, hex: &str) -> CommitFacts {
        let snapshot = self
            .state
            .registry
            .snapshot(&self.project_path(), None)
            .await
            .unwrap();
        let id = CommitId::try_from_hex(hex).unwrap();
        snapshot
            .with_repo(move |repo| {
                let commit = futures::executor::block_on(repo.store().get_commit_async(&id))
                    .expect("the commit is readable");
                CommitFacts {
                    change_id: commit.change_id().clone(),
                    parents: commit.parent_ids().iter().map(|id| id.hex()).collect(),
                    committer_email: commit.committer().email.clone(),
                    author_email: commit.author().email.clone(),
                    description: commit.description().to_owned(),
                    tree: commit.tree_ids().as_resolved().map(|id| id.hex()),
                    conflicted: commit.has_conflict(),
                }
            })
            .await
            .unwrap()
    }

    async fn revisions(&self, number: i64) -> Vec<proposal_revision::Model> {
        let row = self.row(number).await;
        let mut revisions = proposal_revision::Entity::find()
            .filter(proposal_revision::Column::ProposalId.eq(row.proposal.id))
            .all(&self.state.db)
            .await
            .unwrap();
        revisions.sort_by_key(|revision| revision.version);
        revisions
    }
}

const BASE: &[(&str, &str)] = &[("a.txt", "a\n")];

#[tokio::test]
async fn fast_forward_merges_keep_commits_and_delete_the_bookmark() {
    let f = Fixture::new("alice/ff").await;
    let mut objects = Objects::new();
    let t1 = objects.commit(1, &[], "trunk", BASE);
    let a = objects.commit(10, &[&t1], "a", &[("a.txt", "a\n"), ("x.txt", "x\n")]);
    let b = objects.commit(
        11,
        &[&a],
        "b",
        &[("a.txt", "a\n"), ("x.txt", "x\n"), ("y.txt", "y\n")],
    );
    f.push_bookmarks(
        objects,
        vec![
            update("main", None, Some(&t1)),
            update("feature", None, Some(&b)),
        ],
    )
    .await;
    f.create(json!({ "bookmark": "feature" }), vec![]).await;

    // Without approvals the group is not mergeable.
    let (status, body) = f.merge(1, false, json!({})).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "not_mergeable"),
        "{body}"
    );
    assert_eq!(body["details"]["groups"][0]["approvals"]["count"], 0);
    assert_eq!(body["details"]["groups"][0]["approvals"]["required"], 1);
    f.approve(1, &[(10, &a), (11, &b)]).await;

    // A dry run plans the fast-forward and publishes nothing.
    let seq = f.project().await.current_op().seq;
    let (status, plan) = f.merge(1, true, json!({ "delete_bookmark": true })).await;
    assert_eq!(status, StatusCode::OK, "{plan}");
    assert_eq!(plan["dry_run"], true);
    assert_eq!(plan["op_seq"], Value::Null);
    assert_eq!(plan["new_target"], hex_of(&b));
    assert_eq!(plan["merged_groups"][0]["fast_forward"], true);
    assert_eq!(plan["proposal"]["proposal"]["state"], "open");
    assert_eq!(f.project().await.current_op().seq, seq);
    assert_eq!(
        f.target(pb::RefKind::Bookmark, "main").await,
        Some(t1.clone())
    );

    let (status, result) = f.merge(1, false, json!({ "delete_bookmark": true })).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["dry_run"], false);
    assert_eq!(result["op_seq"], seq + 1);
    assert_eq!(result["old_target"], hex_of(&t1));
    assert_eq!(result["new_target"], hex_of(&b));
    let group = &result["merged_groups"][0];
    assert_eq!(group["fast_forward"], true);
    assert_eq!(group["change_ids"], json!([change(10), change(11)]));
    assert_eq!(group["commits"][0]["new_commit_id"], hex_of(&a));
    assert_eq!(
        f.target(pb::RefKind::Bookmark, "main").await,
        Some(b.clone())
    );
    assert_eq!(f.target(pb::RefKind::Bookmark, "feature").await, None);

    let detail = &result["proposal"];
    assert_eq!(detail["proposal"]["state"], "merged");
    assert!(detail["proposal"]["merged_at"].is_string());
    assert_eq!(detail["groups"][0]["state"], "merged");
    assert_eq!(detail["groups"][0]["merged_base_commit_id"], hex_of(&t1));
    assert_eq!(detail["groups"][0]["merged_head_commit_id"], hex_of(&b));
    assert_eq!(detail["groups"][0]["merged_by"], "dave");
    assert_eq!(detail["groups"][0]["merge_strategy"], "rebase");
    // A merged proposal has no phantom unmerged group, and shows what landed.
    assert_eq!(detail["proposal"]["group_count"], 1);
    assert_eq!(detail["proposal"]["merged_groups"], 1);
    assert_eq!(detail["groups"].as_array().unwrap().len(), 1);
    assert_eq!(detail["proposal"]["change_count"], 2);
    assert_eq!(detail["proposal"]["head_change_id"], change(11));
    let commits: Vec<&str> = detail["commits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|commit| commit["commit_id"].as_str().unwrap())
        .collect();
    assert_eq!(commits, [hex_of(&a), hex_of(&b)]);
    // The final revision ends where the proposal did: at the new target, an empty stack.
    let last = f.revisions(1).await.pop().unwrap();
    assert_eq!(last.trigger, ProposalRevisionTrigger::GroupMerged);
    assert_eq!(
        (last.head_commit_id.as_str(), last.base_commit_id.as_str()),
        (hex_of(&b).as_str(), hex_of(&b).as_str())
    );
    assert_eq!(Some(last.op_seq), result["op_seq"].as_i64());
    assert_eq!(detail["latest_revision"]["version"], last.version);
    let row = f.row(1).await;
    assert_eq!(row.proposal.state, ProposalState::Merged);
    assert_eq!(row.proposal.pending_merge, None);
    assert_eq!(row.proposal.last_op_seq, Some(seq as i64 + 1));

    // A merged proposal merges no more.
    let (status, body) = f.merge(1, false, json!({})).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "proposal_merged")
    );
}

#[tokio::test]
async fn rebase_merges_keep_change_ids_with_the_merger_as_committer() {
    let f = Fixture::new("alice/rebase").await;
    let mut objects = Objects::new();
    let t1 = objects.commit(1, &[], "trunk", BASE);
    let t2 = objects.commit(2, &[&t1], "t2", &[("a.txt", "a\n"), ("z.txt", "z\n")]);
    let a = objects.commit(10, &[&t1], "a", &[("a.txt", "a\n"), ("x.txt", "x\n")]);
    f.push_bookmarks(
        objects,
        vec![
            update("main", None, Some(&t2)),
            update("feature", None, Some(&a)),
        ],
    )
    .await;
    f.create(json!({ "bookmark": "feature" }), vec![]).await;
    f.approve(1, &[(10, &a)]).await;

    let (status, result) = f
        .merge(
            1,
            false,
            json!({ "strategy": "rebase", "close_issues": false }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let new = result["new_target"].as_str().unwrap().to_owned();
    assert_ne!(new, hex_of(&a));
    assert_eq!(result["merged_groups"][0]["fast_forward"], false);
    assert_eq!(
        result["merged_groups"][0]["commits"][0]["old_commit_id"],
        hex_of(&a)
    );
    let facts = f.commit(&new).await;
    assert_eq!(facts.change_id, ChangeId::new(vec![10; 16]));
    assert_eq!(facts.parents, [hex_of(&t2)]);
    assert_eq!(facts.committer_email, "dave@example.test");
    assert_eq!(facts.author_email, "alice@example.com");
    assert_eq!(
        facts.tree,
        Some(hex::encode(
            tree_objects(&[("a.txt", "a\n"), ("x.txt", "x\n"), ("z.txt", "z\n")]).1
        ))
    );
    // The bookmark follows the rebased head; the original stays readable (pinned).
    let new_bytes = Bytes::from(hex::decode(&new).unwrap());
    assert_eq!(
        f.target(pb::RefKind::Bookmark, "main").await,
        Some(new_bytes.clone())
    );
    assert_eq!(
        f.target(pb::RefKind::Bookmark, "feature").await,
        Some(new_bytes)
    );
    assert!(f.project().await.pinned_commits().contains(&a));
    assert_eq!(
        f.commit(&hex_of(&a)).await.change_id,
        ChangeId::new(vec![10; 16])
    );
    assert_eq!(f.row(1).await.proposal.state, ProposalState::Merged);
}

#[tokio::test]
async fn squash_merges_land_one_commit_with_the_merged_tree() {
    let f = Fixture::new("alice/squash").await;
    let mut objects = Objects::new();
    let t1 = objects.commit(1, &[], "trunk", BASE);
    let t2 = objects.commit(2, &[&t1], "t2", &[("a.txt", "a\n"), ("z.txt", "z\n")]);
    let a = objects.commit(10, &[&t1], "a", &[("a.txt", "a\n"), ("x.txt", "x\n")]);
    let b = objects.commit(
        11,
        &[&a],
        "b",
        &[("a.txt", "a\n"), ("x.txt", "x\n"), ("y.txt", "y\n")],
    );
    f.push_bookmarks(
        objects,
        vec![
            update("main", None, Some(&t2)),
            update("feature", None, Some(&b)),
        ],
    )
    .await;
    f.create(json!({ "bookmark": "feature" }), vec![]).await;
    f.approve(1, &[(10, &a), (11, &b)]).await;
    // Threads on lines of `a` and `b` follow them into the squash commit.
    for (seed, commit, file) in [(10, &a, "x.txt"), (11, &b, "y.txt")] {
        let body = json!({
            "change_id": change(seed),
            "commit_id": hex_of(commit),
            "file_path": file,
            "side": "new",
            "line": 1,
            "body": "Why?",
        });
        let (status, thread) = f
            .rest(&f.dave, "POST", "proposals/1/threads", &[], Some(body))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{thread}");
    }

    // A message needs the squash strategy.
    let (status, body) = f.merge(1, false, json!({ "message": "Feature" })).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::BAD_REQUEST, "bad_message")
    );

    let (status, result) = f.merge(1, false, json!({ "strategy": "squash" })).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let squashed = result["new_target"].as_str().unwrap().to_owned();
    let group = &result["merged_groups"][0];
    assert_eq!(group["strategy"], "squash");
    assert_eq!(group["head_commit_id"], squashed);
    assert_eq!(group["base_commit_id"], hex_of(&t2));
    assert_eq!(group["change_ids"], json!([change(10), change(11)]));
    assert_eq!(group["commits"][0]["new_commit_id"], squashed);
    assert_eq!(group["commits"][1]["new_commit_id"], squashed);
    let facts = f.commit(&squashed).await;
    assert_eq!(facts.parents, [hex_of(&t2)]);
    assert_ne!(facts.change_id, ChangeId::new(vec![10; 16]));
    assert_ne!(facts.change_id, ChangeId::new(vec![11; 16]));
    assert_eq!(facts.description, "a\nb\n");
    assert_eq!(facts.committer_email, "dave@example.test");
    assert_eq!(facts.author_email, "alice@example.com");
    let expected = tree_objects(&[
        ("a.txt", "a\n"),
        ("x.txt", "x\n"),
        ("y.txt", "y\n"),
        ("z.txt", "z\n"),
    ])
    .1;
    assert_eq!(facts.tree, Some(hex::encode(expected)));
    let detail = &result["proposal"];
    assert_eq!(detail["groups"][0]["merge_strategy"], "squash");
    assert_eq!(detail["groups"][0]["merged_head_commit_id"], squashed);
    assert_eq!(
        detail["groups"][0]["change_ids"],
        json!([change(10), change(11)])
    );
    let (status, threads) = f
        .rest(&f.dave, "GET", "proposals/1/threads", &[], None)
        .await;
    assert_eq!(status, StatusCode::OK, "{threads}");
    let threads = threads["threads"].as_array().unwrap();
    assert_eq!(threads.len(), 2);
    for thread in threads {
        assert_eq!(thread["outdated"], Value::Null, "{thread}");
        assert_eq!(
            thread["position"],
            json!({ "commit_id": squashed, "line": 1 })
        );
    }
}

#[tokio::test]
async fn partial_merges_rebase_the_rest_and_keep_clean_approvals() {
    let f = Fixture::new("alice/partial").await;
    let mut objects = Objects::new();
    let t1 = objects.commit(1, &[], "trunk", BASE);
    let t2 = objects.commit(2, &[&t1], "t2", &[("a.txt", "a\n"), ("z.txt", "z\n")]);
    f.push_bookmarks(objects, vec![update("main", None, Some(&t1))])
        .await;
    let mut objects = Objects::new();
    let a = objects.commit(10, &[&t1], "a", &[("a.txt", "a\n"), ("x.txt", "x\n")]);
    let b = objects.commit(
        11,
        &[&a],
        "b",
        &[("a.txt", "a\n"), ("x.txt", "x\n"), ("y.txt", "y\n")],
    );
    let c = objects.commit(
        12,
        &[&b],
        "c",
        &[
            ("a.txt", "a\n"),
            ("w.txt", "w\n"),
            ("x.txt", "x\n"),
            ("y.txt", "y\n"),
        ],
    );
    let pack = f.upload(objects).await;
    let anonymous = json!({ "anonymous": { "head_commit_id": hex_of(&c), "packs": [pack] } });
    f.create(anonymous, vec![change(11)]).await;
    f.push_bookmarks(Objects::new(), vec![update("main", Some(&t1), Some(&t2))])
        .await;
    let review = f.approve(1, &[(10, &a), (11, &b), (12, &c)]).await;
    let detail = f.detail(1).await;
    assert_eq!(detail["proposal"]["group_count"], 2);
    assert_eq!(detail["groups"][0]["gates"]["mergeable"], true);
    assert_eq!(detail["groups"][1]["gates"]["mergeable"], true);
    let groups_before = rows::groups(&f.state.db, &f.row(1).await.proposal.id)
        .await
        .unwrap();
    let cut_group = groups_before
        .iter()
        .find(|group| group.boundary_change_id.as_deref() == Some(change(11).as_str()))
        .unwrap()
        .id
        .clone();

    let (status, result) = f.merge(1, false, json!({ "groups": 1 })).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let new_trunk = result["new_target"].as_str().unwrap().to_owned();
    assert_eq!(result["merged_groups"].as_array().unwrap().len(), 1);
    assert_eq!(
        result["merged_groups"][0]["group_id"],
        cut_group.to_string()
    );
    assert_eq!(
        result["merged_groups"][0]["change_ids"],
        json!([change(10), change(11)])
    );
    let remaining = &result["remaining"][0];
    assert_eq!(remaining["change_id"], change(12));
    assert_eq!(remaining["old_commit_id"], hex_of(&c));
    assert_eq!(remaining["conflicted"], false);
    let new_c = remaining["new_commit_id"].as_str().unwrap().to_owned();
    assert_ne!(new_c, hex_of(&c));

    // Trunk advanced to the rebased G1; pr-1 moved to the rebased rest.
    let b_new = f.commit(&new_trunk).await;
    assert_eq!(b_new.change_id, ChangeId::new(vec![11; 16]));
    assert_eq!(f.commit(&new_c).await.parents, [new_trunk.clone()]);
    assert_eq!(
        f.target(pb::RefKind::Bookmark, "main").await,
        Some(Bytes::from(hex::decode(&new_trunk).unwrap()))
    );
    assert_eq!(
        f.target(pb::RefKind::Proposal, "pr-1").await,
        Some(Bytes::from(hex::decode(&new_c).unwrap()))
    );
    // The clean approval of G2 follows its new commit; the merged ones stay as reviewed.
    assert_eq!(f.reviewed(&review, 12).await, new_c);
    assert_eq!(f.reviewed(&review, 10).await, hex_of(&a));
    // The operation recorded a group_merged revision; the old commits stay readable.
    let revisions = f.revisions(1).await;
    let last = revisions.last().unwrap();
    assert_eq!(revisions.len(), 2);
    assert_eq!(last.trigger, ProposalRevisionTrigger::GroupMerged);
    assert_eq!(last.head_commit_id, new_c);
    assert_eq!(last.base_commit_id, new_trunk);
    assert_eq!(last.actor_id, Some(f.dave.id.clone()));
    assert_eq!(Some(last.op_seq), result["op_seq"].as_i64());
    let pinned = f.project().await.pinned_commits();
    assert!(pinned.contains(&c) && pinned.contains(&b));
    assert_eq!(
        f.commit(&hex_of(&a)).await.change_id,
        ChangeId::new(vec![10; 16])
    );

    let detail = &result["proposal"];
    assert_eq!(detail["proposal"]["state"], "open");
    assert_eq!(detail["proposal"]["merged_groups"], 1);
    assert_eq!(detail["proposal"]["next_group_mergeable"], true);
    assert_eq!(detail["groups"][0]["state"], "merged");
    assert_eq!(detail["groups"][0]["merged_base_commit_id"], hex_of(&t2));
    assert_eq!(detail["groups"][0]["merged_head_commit_id"], new_trunk);
    assert_eq!(detail["groups"][1]["change_ids"], json!([change(12)]));
    let merged = proposal_merge_group::Entity::find_by_id(cut_group)
        .one(&f.state.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(merged.state, ProposalGroupState::Merged);
    assert_eq!(merged.merge_order, Some(1));
    assert_eq!(merged.merged_op_seq, result["op_seq"].as_i64());

    // The final group fast-forwards and deletes pr-1.
    let (status, result) = f.merge(1, false, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["new_target"], new_c);
    assert_eq!(result["merged_groups"][0]["fast_forward"], true);
    assert_eq!(result["merged_groups"][0]["merge_order"], 2);
    assert_eq!(f.target(pb::RefKind::Proposal, "pr-1").await, None);
    assert_eq!(result["proposal"]["proposal"]["state"], "merged");
    assert_eq!(result["proposal"]["proposal"]["merged_groups"], 2);
    let detail = &result["proposal"];
    assert_eq!(detail["proposal"]["group_count"], 2);
    assert_eq!(detail["groups"].as_array().unwrap().len(), 2);
    assert_eq!(detail["proposal"]["change_count"], 3);
    assert_eq!(detail["proposal"]["head_change_id"], change(12));
    assert_eq!(detail["commits"].as_array().unwrap().len(), 3);
    let last = f.revisions(1).await.pop().unwrap();
    assert_eq!(last.trigger, ProposalRevisionTrigger::GroupMerged);
    assert_eq!(last.head_commit_id, new_c);
    assert_eq!(last.base_commit_id, new_c);
}

#[tokio::test]
async fn conflicts_block_landing_but_not_the_auto_rebase() {
    let f = Fixture::new("alice/conflicts").await;
    let mut objects = Objects::new();
    let t1 = objects.commit(1, &[], "trunk", BASE);
    let t2 = objects.commit(2, &[&t1], "t2", &[("a.txt", "trunk\n")]);
    // #1 changes a.txt as trunk did: landing it conflicts.
    let a = objects.commit(10, &[&t1], "a", &[("a.txt", "mine\n")]);
    // #2 lands b cleanly; c conflicts once rebased.
    let b = objects.commit(20, &[&t1], "b", &[("a.txt", "a\n"), ("x.txt", "x\n")]);
    let c = objects.commit(21, &[&b], "c", &[("a.txt", "mine\n"), ("x.txt", "x\n")]);
    f.push_bookmarks(
        objects,
        vec![
            update("main", None, Some(&t2)),
            update("one", None, Some(&a)),
            update("two", None, Some(&c)),
        ],
    )
    .await;
    f.create(json!({ "bookmark": "one" }), vec![]).await;
    f.create(json!({ "bookmark": "two" }), vec![change(20)])
        .await;
    f.approve(1, &[(10, &a)]).await;
    let review = f.approve(2, &[(20, &b), (21, &c)]).await;

    let seq = f.project().await.current_op().seq;
    let (status, body) = f.merge(1, false, json!({})).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "merge_conflict"),
        "{body}"
    );
    assert_eq!(body["details"]["paths"], json!(["a.txt"]));
    assert_eq!(f.project().await.current_op().seq, seq);
    assert_eq!(
        f.target(pb::RefKind::Bookmark, "main").await,
        Some(t2.clone())
    );
    assert_eq!(f.row(1).await.proposal.pending_merge, None);
    assert_eq!(f.row(1).await.proposal.state, ProposalState::Open);

    let (status, result) = f.merge(2, false, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let remaining = &result["remaining"][0];
    assert_eq!(remaining["change_id"], change(21));
    assert_eq!(remaining["conflicted"], true);
    let new_c = remaining["new_commit_id"].as_str().unwrap().to_owned();
    assert!(f.commit(&new_c).await.conflicted);
    assert_eq!(
        f.target(pb::RefKind::Bookmark, "two").await,
        Some(Bytes::from(hex::decode(&new_c).unwrap()))
    );
    // The conflicted commit keeps its old approval, which no longer approves the group.
    assert_eq!(f.reviewed(&review, 21).await, hex_of(&c));
    let detail = f.detail(2).await;
    assert_eq!(detail["proposal"]["next_group_mergeable"], false);
    assert_eq!(detail["groups"][1]["gates"]["approvals"]["count"], 0);
}

/// Moves `bookmark` through `targets`, one per call, by a protocol publish that bypasses the
/// indexer (the merge holds its lock).
fn concurrent_pusher(
    project: Arc<Project>,
    bookmark: &'static str,
    targets: Vec<Bytes>,
) -> hooks::BeforePublish {
    let next = Arc::new(AtomicUsize::new(0));
    Box::new(move || {
        let project = project.clone();
        let targets = targets.clone();
        let next = next.clone();
        Box::pin(async move {
            let index = next.fetch_add(1, Ordering::SeqCst);
            let Some(target) = targets.get(index) else {
                return;
            };
            let current =
                rows::view_target(&project.current_view(), pb::RefKind::Bookmark, bookmark)
                    .and_then(pb::RefTarget::as_normal)
                    .cloned();
            let context = push::PushContext::default();
            let response = push::publish(
                &project,
                push::Publish {
                    packs: Vec::new(),
                    pack: Bytes::new(),
                    updates: vec![(
                        pb::RefKind::Bookmark,
                        update(bookmark, current.as_ref(), Some(target)),
                    )],
                    pins: Vec::new(),
                    description: String::new(),
                    client: "test".into(),
                    context: &context,
                    authority: push::Authority::Protocol,
                },
            )
            .await
            .unwrap();
            assert!(response.accepted, "{response:?}");
        })
    })
}

#[tokio::test]
async fn a_concurrent_push_retries_the_merge_or_makes_it_stale() {
    for (path, pushes) in [("alice/race-once", 1), ("alice/race-always", 3)] {
        let f = Fixture::new(path).await;
        let mut objects = Objects::new();
        let t1 = objects.commit(1, &[], "trunk", BASE);
        let a = objects.commit(10, &[&t1], "a", &[("a.txt", "a\n"), ("x.txt", "x\n")]);
        let t3 = objects.commit(3, &[&t1], "t3", &[("a.txt", "a\n"), ("z3.txt", "3\n")]);
        let t4 = objects.commit(4, &[&t3], "t4", &[("a.txt", "a\n"), ("z4.txt", "4\n")]);
        let t5 = objects.commit(5, &[&t4], "t5", &[("a.txt", "a\n"), ("z5.txt", "5\n")]);
        f.push_bookmarks(
            objects,
            vec![
                update("main", None, Some(&t1)),
                update("feature", None, Some(&a)),
                update("spare", None, Some(&t5)),
            ],
        )
        .await;
        f.create(json!({ "bookmark": "feature" }), vec![]).await;
        f.approve(1, &[(10, &a)]).await;
        let targets = [t3.clone(), t4.clone(), t5.clone()][..pushes].to_vec();
        hooks::BEFORE_PUBLISH.lock().insert(
            path.to_owned(),
            concurrent_pusher(f.project().await, "main", targets),
        );

        let (status, result) = f.merge(1, false, json!({})).await;
        hooks::BEFORE_PUBLISH.lock().remove(path);
        if pushes == 1 {
            // The first plan went stale; the retry rebases onto the pushed trunk.
            assert_eq!(status, StatusCode::OK, "{result}");
            assert_eq!(result["old_target"], hex_of(&t3));
            let new = result["new_target"].as_str().unwrap().to_owned();
            assert_eq!(f.commit(&new).await.parents, [hex_of(&t3)]);
            assert_eq!(f.row(1).await.proposal.state, ProposalState::Merged);
        } else {
            assert_eq!(
                (status, code(&result)),
                (StatusCode::CONFLICT, "stale_state"),
                "{result}"
            );
            assert_eq!(
                f.target(pb::RefKind::Bookmark, "main").await,
                Some(t5.clone())
            );
            assert_eq!(
                f.target(pb::RefKind::Bookmark, "feature").await,
                Some(a.clone())
            );
            let row = f.row(1).await;
            assert_eq!(row.proposal.pending_merge, None);
            assert_eq!(row.proposal.state, ProposalState::Open);
        }
    }
}

#[tokio::test]
async fn reconcile_finishes_a_published_intent_and_drops_an_unpublished_one() {
    let f = Fixture::new("alice/recover").await;
    let mut objects = Objects::new();
    let t1 = objects.commit(1, &[], "trunk", BASE);
    let a = objects.commit(10, &[&t1], "a", &[("a.txt", "a\n"), ("x.txt", "x\n")]);
    let b = objects.commit(20, &[&t1], "b", &[("a.txt", "a\n"), ("y.txt", "y\n")]);
    f.push_bookmarks(
        objects,
        vec![
            update("main", None, Some(&t1)),
            update("one", None, Some(&a)),
            update("two", None, Some(&b)),
        ],
    )
    .await;
    f.create(json!({ "bookmark": "one" }), vec![]).await;
    f.create(json!({ "bookmark": "two" }), vec![]).await;
    let project = f.project().await;

    // An intent whose operation was published before the crash, and one that never published.
    let intent = |group_id, old: &Bytes, new: &Bytes, seed: u8, source: &str| PendingMerge {
        actor: f.dave.id.clone(),
        strategy: ProposalMergeStrategy::Rebase,
        base_seq: project.current_op().seq,
        op_seq: None,
        to_bookmark: "main".into(),
        old_target: hex_of(old),
        new_target: hex_of(new),
        groups: vec![PendingGroup {
            group_id,
            merge_order: 1,
            base_commit_id: hex_of(old),
            head_commit_id: hex_of(new),
            change_ids: vec![change(seed)],
            commits: vec![PendingCommit {
                change_id: change(seed),
                old_commit_id: hex_of(new),
                new_commit_id: hex_of(new),
                conflicted: false,
            }],
            fast_forward: true,
        }],
        remaining: Vec::new(),
        final_merge: true,
        close_issues: false,
        source_ref: source.into(),
        source_is_proposal: false,
        old_head: hex_of(new),
        new_head: Some(hex_of(new)),
    };
    // #1 was closed after its merge published (its intent is still recovered); #2's target
    // move is a plain push, not the server's merge.
    for (number, old, new, seed, source, closed) in
        [(1, &t1, &a, 10, "one", true), (2, &a, &b, 20, "two", false)]
    {
        let row = f.row(number).await;
        let group = rows::groups(&f.state.db, &row.proposal.id).await.unwrap()[0]
            .id
            .clone();
        let pending = intent(group, old, new, seed, source);
        proposal::ActiveModel {
            id: sea_orm::ActiveValue::Unchanged(row.proposal.id.clone()),
            pending_merge: Set(Some(serde_json::to_value(&pending).unwrap())),
            state: if closed {
                Set(ProposalState::Closed)
            } else {
                sea_orm::ActiveValue::NotSet
            },
            ..Default::default()
        }
        .update(&f.state.db)
        .await
        .unwrap();
    }
    let context = push::PushContext::default();
    let publish = |old: &Bytes, new: &Bytes, client: &str| {
        push::publish(
            &project,
            push::Publish {
                packs: Vec::new(),
                pack: Bytes::new(),
                updates: vec![(pb::RefKind::Bookmark, update("main", Some(old), Some(new)))],
                pins: Vec::new(),
                description: "move main".into(),
                client: client.into(),
                context: &context,
                authority: push::Authority::Server,
            },
        )
    };
    let published = publish(&t1, &a, "shelter-server").await.unwrap();
    assert!(published.accepted);
    assert!(publish(&a, &b, "test").await.unwrap().accepted);

    indexer::reconcile(&f.state).await.unwrap();
    let one = f.row(1).await;
    assert_eq!(one.proposal.state, ProposalState::Merged);
    assert_eq!(one.proposal.pending_merge, None);
    assert_eq!(one.proposal.closed_at, None);
    assert_eq!(one.proposal.last_op_seq, Some(published.op_seq as i64));
    let group = &rows::groups(&f.state.db, &one.proposal.id).await.unwrap()[0];
    assert_eq!(group.state, ProposalGroupState::Merged);
    assert_eq!(group.merged_op_seq, Some(published.op_seq as i64));
    assert_eq!(group.merged_by_id, Some(f.dave.id.clone()));
    let two = f.row(2).await;
    assert_eq!(two.proposal.state, ProposalState::Open);
    assert_eq!(two.proposal.pending_merge, None);
    let group = &rows::groups(&f.state.db, &two.proposal.id).await.unwrap()[0];
    assert_eq!(group.state, ProposalGroupState::Open);
}

#[tokio::test]
async fn only_maintainer_approvals_count_and_the_role_gate_checks_collaborators() {
    let f = Fixture::new("alice/roles").await;
    let mut objects = Objects::new();
    let t1 = objects.commit(1, &[], "trunk", BASE);
    let a = objects.commit(10, &[&t1], "a", &[("a.txt", "a\n"), ("x.txt", "x\n")]);
    f.push_bookmarks(
        objects,
        vec![
            update("main", None, Some(&t1)),
            update("feature", None, Some(&a)),
        ],
    )
    .await;
    f.create(json!({ "bookmark": "feature" }), vec![]).await;

    // Carol has no role: her approval is shown but does not count.
    f.approve_as(&f.carol, 1, &[(10, &a)]).await;
    let detail = f.detail(1).await;
    let gate = &detail["groups"][0]["gates"]["approvals"];
    assert_eq!(
        (gate["count"].as_i64(), gate["total"].as_i64()),
        (Some(0), Some(1))
    );
    assert_eq!(gate["satisfied"], false);
    assert_eq!(detail["groups"][0]["approved_by"], json!(["carol"]));
    let (status, body) = f.merge(1, true, json!({})).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "not_mergeable"),
        "{body}"
    );
    assert_eq!(body["details"]["groups"][0]["approvals"]["total"], 1);

    // Bob maintains the project: his does.
    f.approve(1, &[(10, &a)]).await;
    let gate = f.detail(1).await["groups"][0]["gates"]["approvals"].clone();
    assert_eq!(
        (gate["count"].as_i64(), gate["total"].as_i64()),
        (Some(1), Some(2))
    );
    assert_eq!(gate["satisfied"], true);

    // The merge role: a contributor and a maintainer whose invite is pending are refused, an
    // accepted maintainer and the owner (an admin) may merge.
    f.configure(|row| row.trunk_merge_role = Set(ProjectRole::Maintainer))
        .await;
    let erin = insert_user(&f.state, "erin", false).await;
    f.collaborate(&erin, ProjectRole::Contributor, false).await;
    let frank = insert_user(&f.state, "frank", false).await;
    f.collaborate(&frank, ProjectRole::Maintainer, true).await;
    let olga = insert_user(&f.state, "olga", false).await;
    let owner = olga.id.clone();
    f.configure(move |row| row.owner_id = Set(Some(owner)))
        .await;
    for (caller, allowed) in [
        (&erin, false),
        (&frank, false),
        (&f.carol, false),
        (&f.bob, true),
        (&olga, true),
    ] {
        let (status, body) = f.merge_as(caller, 1, true, json!({})).await;
        if allowed {
            assert_eq!(status, StatusCode::OK, "{}: {body}", caller.username);
        } else {
            assert_eq!(
                (status, code(&body)),
                (StatusCode::CONFLICT, "not_mergeable"),
                "{}: {body}",
                caller.username
            );
            assert_eq!(body["details"]["groups"][0]["role"]["satisfied"], false);
        }
    }
    f.configure(|row| row.trunk_merge_role = Set(ProjectRole::Admin))
        .await;
    let (status, body) = f.merge_as(&f.bob, 1, true, json!({})).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "not_mergeable"),
        "{body}"
    );
    let (status, body) = f.merge_as(&olga, 1, false, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["proposal"]["proposal"]["state"], "merged");
}

#[tokio::test]
async fn a_merge_lands_only_the_head_the_caller_saw() {
    let f = Fixture::new("alice/expected-head").await;
    let mut objects = Objects::new();
    let t1 = objects.commit(1, &[], "trunk", BASE);
    let a = objects.commit(10, &[&t1], "a", &[("a.txt", "a\n"), ("x.txt", "x\n")]);
    let a2 = objects.commit(11, &[&a], "a2", &[("a.txt", "a\n"), ("x.txt", "x2\n")]);
    f.push_bookmarks(
        objects,
        vec![
            update("main", None, Some(&t1)),
            update("feature", None, Some(&a)),
            update("spare", None, Some(&a2)),
        ],
    )
    .await;
    f.create(json!({ "bookmark": "feature" }), vec![]).await;
    f.approve(1, &[(10, &a)]).await;

    // The head is required, and must be the current one.
    let (status, body) = f
        .rest(&f.dave, "POST", "proposals/1/merge", &[], Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body) = f
        .merge(1, false, json!({ "head_commit_id": hex_of(&a2) }))
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "stale_state"),
        "{body}"
    );
    assert_eq!(
        f.target(pb::RefKind::Bookmark, "main").await,
        Some(t1.clone())
    );

    // A push to the source after the plan makes the merge stale, although a fast-forward
    // leaves the source where it was: the source is compare-and-swapped all the same.
    let path = f.path;
    hooks::BEFORE_PUBLISH.lock().insert(
        path.to_owned(),
        concurrent_pusher(f.project().await, "feature", vec![a2.clone()]),
    );
    let (status, body) = f
        .merge(1, false, json!({ "head_commit_id": hex_of(&a) }))
        .await;
    hooks::BEFORE_PUBLISH.lock().remove(path);
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "stale_state"),
        "{body}"
    );
    assert_eq!(
        f.target(pb::RefKind::Bookmark, "main").await,
        Some(t1.clone())
    );
    assert_eq!(
        f.target(pb::RefKind::Bookmark, "feature").await,
        Some(a2.clone())
    );
    let row = f.row(1).await;
    assert_eq!(row.proposal.state, ProposalState::Open);
    assert_eq!(row.proposal.pending_merge, None);
}

#[tokio::test]
async fn delete_bookmark_spares_the_default_and_bookmarks_in_use() {
    let f = Fixture::new("alice/delete-guard").await;
    let mut objects = Objects::new();
    let t1 = objects.commit(1, &[], "trunk", BASE);
    let a = objects.commit(10, &[&t1], "a", &[("a.txt", "a\n"), ("x.txt", "x\n")]);
    let b = objects.commit(
        11,
        &[&a],
        "b",
        &[("a.txt", "a\n"), ("x.txt", "x\n"), ("y.txt", "y\n")],
    );
    f.push_bookmarks(
        objects,
        vec![
            update("main", None, Some(&t1)),
            update("release", None, Some(&t1)),
            update("feature", None, Some(&a)),
            update("follow-up", None, Some(&b)),
        ],
    )
    .await;
    f.create(json!({ "bookmark": "feature" }), vec![]).await;
    // #2 targets #1's source bookmark.
    let body = json!({
        "title": "Follow-up",
        "source": { "bookmark": "follow-up" },
        "to_bookmark": "feature",
    });
    let (status, detail) = f.rest(&f.alice, "POST", "proposals", &[], Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{detail}");
    f.approve(1, &[(10, &a)]).await;
    let (status, body) = f.merge(1, false, json!({ "delete_bookmark": true })).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "bookmark_in_use"),
        "{body}"
    );
    assert_eq!(
        f.target(pb::RefKind::Bookmark, "main").await,
        Some(t1.clone())
    );
    let (status, body) = f.merge(1, false, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        f.target(pb::RefKind::Bookmark, "feature").await,
        Some(a.clone())
    );

    // The default bookmark is never deleted.
    let body = json!({
        "title": "Release",
        "source": { "bookmark": "main" },
        "to_bookmark": "release",
    });
    let (status, detail) = f.rest(&f.alice, "POST", "proposals", &[], Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{detail}");
    let number = detail["proposal"]["number"].as_i64().unwrap();
    f.approve(number, &[(10, &a)]).await;
    let (status, body) = f
        .merge(number, false, json!({ "delete_bookmark": true }))
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "bookmark_in_use"),
        "{body}"
    );
    assert_eq!(
        f.target(pb::RefKind::Bookmark, "main").await,
        Some(a.clone())
    );
}

#[tokio::test]
async fn a_root_already_on_the_target_fast_forwards() {
    let f = Fixture::new("alice/merge-root").await;
    let mut objects = Objects::new();
    let t1 = objects.commit(1, &[], "trunk", BASE);
    let t2 = objects.commit(2, &[&t1], "t2", &[("a.txt", "a\n"), ("z.txt", "z\n")]);
    // A merge of the target with one of its ancestors.
    let a = objects.commit(
        10,
        &[&t2, &t1],
        "a",
        &[("a.txt", "a\n"), ("x.txt", "x\n"), ("z.txt", "z\n")],
    );
    f.push_bookmarks(
        objects,
        vec![
            update("main", None, Some(&t2)),
            update("feature", None, Some(&a)),
        ],
    )
    .await;
    f.create(json!({ "bookmark": "feature" }), vec![]).await;
    f.approve(1, &[(10, &a)]).await;
    let (status, result) = f.merge(1, false, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["merged_groups"][0]["fast_forward"], true);
    assert_eq!(result["new_target"], hex_of(&a));
    assert_eq!(
        f.target(pb::RefKind::Bookmark, "main").await,
        Some(a.clone())
    );
}

#[tokio::test]
async fn compare_changes_group_merged_and_pushed_changes() {
    let f = Fixture::new("alice/compare").await;
    let mut objects = Objects::new();
    let t0 = objects.commit(3, &[], "base", BASE);
    let t1 = objects.commit(1, &[&t0], "pushed", &[("a.txt", "a\n"), ("t.txt", "t\n")]);
    let a = objects.commit(
        10,
        &[&t1],
        "a",
        &[("a.txt", "a\n"), ("t.txt", "t\n"), ("x.txt", "x\n")],
    );
    let b = objects.commit(
        11,
        &[&a],
        "b",
        &[
            ("a.txt", "A\n"),
            ("t.txt", "t\n"),
            ("x.txt", "x\n"),
            ("y.txt", "y\ny2\n"),
        ],
    );
    f.push_bookmarks(
        objects,
        vec![
            update("main", None, Some(&t1)),
            update("feature", None, Some(&b)),
        ],
    )
    .await;
    f.create(json!({ "bookmark": "feature" }), vec![]).await;
    f.approve(1, &[(10, &a), (11, &b)]).await;
    let (status, result) = f.merge(1, false, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["new_target"], hex_of(&b));
    // A change pushed straight onto the target after the merge.
    let mut objects = Objects::new();
    let d = objects.commit(
        20,
        &[&b],
        "direct",
        &[
            ("a.txt", "A\n"),
            ("t.txt", "t\n"),
            ("x.txt", "x\nmore\n"),
            ("y.txt", "y\ny2\n"),
        ],
    );
    f.push_bookmarks(objects, vec![update("main", Some(&b), Some(&d))])
        .await;

    let resource = format!("compare/commit_id({})/main/changes", hex_of(&t0));
    let (status, body) = f.rest(&f.alice, "GET", &resource, &[], None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["revset"],
        format!("commit_id({})..commit_id({})", hex_of(&t0), hex_of(&d))
    );
    assert_eq!(body["from"]["commitId"], hex_of(&t0));
    assert_eq!(body["to"]["commitId"], hex_of(&d));
    // Sections in jj order: the pushed change on top, the merged group, then the change pushed
    // before it, apart from the first since they are not adjacent.
    let sections: Vec<(Value, Vec<(String, i64, i64)>)> = body["sections"]
        .as_array()
        .unwrap()
        .iter()
        .map(|section| {
            let changes = section["changes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|change| {
                    (
                        change["commit"]["commitId"].as_str().unwrap().to_owned(),
                        change["additions"].as_i64().unwrap(),
                        change["deletions"].as_i64().unwrap(),
                    )
                })
                .collect();
            (section["group"].clone(), changes)
        })
        .collect();
    let merged_at = sections[1].0["mergedAt"].clone();
    assert!(merged_at.is_string(), "{merged_at}");
    assert_eq!(
        sections,
        [
            (Value::Null, vec![(hex_of(&d), 1, 0)]),
            (
                json!({
                    "proposalNumber": 1,
                    "proposalTitle": "Feature",
                    "sourceRef": "feature",
                    "mergeOrder": 1,
                    "mergedBy": "dave",
                    "mergedAt": merged_at,
                }),
                vec![(hex_of(&b), 3, 1), (hex_of(&a), 1, 0)],
            ),
            (Value::Null, vec![(hex_of(&t1), 1, 0)]),
        ]
    );
    assert_eq!(body["changeCount"], 4);
    assert_eq!(body["more"], false);
    // t0→d: a.txt (+1 −1), t.txt (+1), x.txt (+2), y.txt (+2).
    assert_eq!(body["filesChanged"], 4);
    assert_eq!(body["additions"], 6);
    assert_eq!(body["deletions"], 1);
    assert_eq!(body["statsTruncated"], false);
    assert_eq!(body["proposalsMerged"], 1);
    assert_eq!(body["issuesClosed"], 0);
    assert_eq!(body["contributors"], json!(["Alice"]));
    assert_eq!(body["fromSigner"], Value::Null);
    assert_eq!(body["toSigner"], Value::Null);
}
