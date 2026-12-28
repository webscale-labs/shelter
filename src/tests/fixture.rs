//! A project with users, for the tests of proposals and releases.

use std::sync::Arc;

use bytes::Bytes;
use prost::Message as _;
use sea_orm::ActiveModelTrait as _;
use sea_orm::ActiveValue::Set;
use sea_orm::ActiveValue::Unchanged;
use sea_orm::ColumnTrait as _;
use sea_orm::ConnectionTrait as _;
use sea_orm::EntityTrait as _;
use sea_orm::QueryFilter as _;
use serde_json::{Value, json};
use shelter_proto::pb;
use treat::axum::Router;
use treat::axum::http::StatusCode;

use super::objects::Objects;
use super::{Reply, TestStore, TestUser};
use crate::AppState;
use crate::server::ci_manifest;
use crate::server::entities::{project, proposal_revision, user};
use crate::server::enums::ProjectRole;
use crate::server::project::{Limits, Project};
use crate::server::projects;
use crate::server::proposals::rows;
use crate::server::query::statement;
use crate::server::storage::{ProjectPath, next_op};

/// What a job stores of a flake for which the guest printed `manifest`.
pub(crate) fn stored_manifest(manifest: &Value) -> String {
    let manifest = ci_manifest::parse_manifest(manifest.to_string().as_bytes()).unwrap();
    serde_json::to_string(&manifest).unwrap()
}

/// The project at `path`, owned by alice, so her pushes may move its default bookmark.
pub(crate) struct ProjectFixture {
    pub store: TestStore,
    pub state: AppState,
    pub app: Router,
    pub path: &'static str,
    pub alice: TestUser,
    /// Signed in, without a role.
    pub bob: TestUser,
    /// Signed in, without a role.
    pub carol: TestUser,
    /// A server admin.
    pub dave: TestUser,
}

impl ProjectFixture {
    pub async fn new(path: &'static str) -> Self {
        Self::with_limits(path, Limits::default()).await
    }

    pub async fn with_limits(path: &'static str, limits: Limits) -> Self {
        let store = TestStore::new().await;
        let state = store.state(limits).await;
        let app = super::router(state.clone());
        super::create_project(&app, path).await;
        let alice = super::user_with_token(&state, "alice", false).await;
        let bob = super::user_with_token(&state, "bob", false).await;
        let carol = super::user_with_token(&state, "carol", false).await;
        let dave = super::user_with_token(&state, "dave", true).await;
        super::set_owner(&state, path, &alice).await;
        Self {
            store,
            state,
            app,
            path,
            alice,
            bob,
            carol,
            dave,
        }
    }

    pub fn project_path(&self) -> ProjectPath {
        ProjectPath::parse(self.path).unwrap()
    }

    pub async fn project(&self) -> Arc<Project> {
        self.state.registry.get(&self.project_path()).await.unwrap()
    }

    /// Moves the project to `path`, so the fixture's path is free.
    pub async fn relocate(&self, path: &str) {
        let request = pb::UpdateProjectRequest {
            path: Some(path.into()),
            ..Default::default()
        };
        projects::update(&self.state, &self.project_path(), Ok(None), request)
            .await
            .unwrap();
    }

    /// Makes `bookmark` the default bookmark.
    pub async fn set_trunk(&self, bookmark: &str) {
        let request = pb::UpdateProjectRequest {
            default_bookmark: Some(bookmark.into()),
            ..Default::default()
        };
        projects::update(&self.state, &self.project_path(), Ok(None), request)
            .await
            .unwrap();
    }

    /// Deletes the project, so the fixture's path is free.
    pub async fn delete(&self) {
        super::delete_project(&self.state, self.path).await;
    }

    /// Makes `user` a collaborator with `role` (an invite still pending with `pending`).
    pub async fn collaborate(&self, user: &user::Model, role: ProjectRole, pending: bool) {
        super::collaborator(
            &rows::project_id(&*self.project().await),
            &user.id,
            role,
            pending,
        )
        .insert(&self.state.db)
        .await
        .unwrap();
    }

    pub async fn configure(&self, edit: impl FnOnce(&mut project::ActiveModel)) {
        let mut model = project::ActiveModel {
            id: Unchanged(rows::project_id(&*self.project().await)),
            ..Default::default()
        };
        edit(&mut model);
        model.update(&self.state.db).await.unwrap();
    }

    /// Sets how many approvals a merge into the default bookmark needs.
    pub async fn require_approvals(&self, count: i32) {
        self.configure(|row| row.trunk_merge_approvals_required = Set(count))
            .await;
    }

    /// Records the newest check of `commit`, a tip of `proposal`, against `base`.
    pub async fn add_check(
        &self,
        proposal: &str,
        commit: &str,
        base: Option<&str>,
        status: &str,
        report: Option<&str>,
    ) {
        let sql = "INSERT INTO sandbox_jobs (project_id, kind, job_key, proposal_id, commit_id,
                 before_commit, status, report)
             SELECT w.project_id, 'proposal', hex(randomblob(8)), q.id, ?2, ?3, ?4, ?5
             FROM proposals q JOIN work_items w ON w.id = q.work_item_id WHERE q.id = ?1";
        let values = [
            proposal.into(),
            commit.into(),
            base.into(),
            status.into(),
            report.into(),
        ];
        let added = self.state.db.execute_raw(statement(sql, values)).await;
        assert_eq!(added.unwrap().rows_affected(), 1);
    }

    /// A protocol push by `caller`; it must get a response.
    pub async fn push_as(&self, caller: &TestUser, request: pb::PushRequest) -> pb::PushResponse {
        let body = super::send_as(
            &self.app,
            "POST",
            &format!("{}/push", super::project_uri(self.path)),
            Some(&caller.bearer()),
            request.encode_to_vec(),
        )
        .await
        .expect(StatusCode::OK);
        pb::PushResponse::decode(body).unwrap()
    }

    /// Pushes `objects` and bookmark updates as alice; the push must be accepted.
    pub async fn push(&self, objects: Objects, bookmarks: Vec<pb::RefUpdate>) -> pb::PushResponse {
        let request = super::push_request(objects.finish(), bookmarks);
        let response = self.push_as(&self.alice, request).await;
        assert!(response.accepted, "{response:?}");
        response
    }

    /// Pushes `objects` and the new `bookmarks` as alice.
    pub async fn push_new(&self, objects: Objects, bookmarks: &[(&str, &Bytes)]) {
        let update = |(name, id): &(&str, &Bytes)| super::update(name, None, Some(id));
        self.push(objects, bookmarks.iter().map(update).collect())
            .await;
    }

    /// Pushes `objects` and moves `bookmark` from the commit `from` to `to`, as alice.
    pub async fn push_move(
        &self,
        objects: Objects,
        bookmark: &str,
        from: &Bytes,
        to: &Bytes,
    ) -> pb::PushResponse {
        self.push(objects, vec![super::update(bookmark, Some(from), Some(to))])
            .await
    }

    /// Pushes a commit of `files` on `parent`, the target of `bookmark`, which moves to it.
    pub async fn commit_on(
        &self,
        bookmark: &str,
        parent: &Bytes,
        seed: u8,
        description: &str,
        files: &[(&str, &str)],
    ) -> Bytes {
        let mut objects = Objects::new();
        let commit = objects.commit_files(seed, &[parent], description, files);
        self.push_move(objects, bookmark, parent, &commit).await;
        commit
    }

    /// Makes the first commit of `main`, with `files`.
    pub async fn push_files(&self, files: &[(&str, &str)]) -> Bytes {
        let (objects, commit) = Objects::trunk(files);
        self.push_new(objects, &[("main", &commit)]).await;
        commit
    }

    /// Uploads a pack; gives its ID.
    pub async fn upload(&self, objects: Objects) -> String {
        let uri = format!("{}/packs", super::project_uri(self.path));
        let (status, body) = super::call(&self.app, "POST", &uri, objects.finish()).await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        pb::PackUploadResponse::decode(body).unwrap().pack_id
    }

    /// Uploads `objects`; gives the source of an anonymous proposal of the commit `head`.
    pub async fn anonymous(&self, objects: Objects, head: &Bytes) -> Value {
        let pack = self.upload(objects).await;
        json!({ "anonymous": { "head_commit_id": hex::encode(head), "packs": [pack] } })
    }

    /// The view, as the protocol serves it.
    pub async fn view(&self) -> pb::View {
        super::view(&self.app, self.path).await
    }

    /// The target of the bookmark or tag `name` in the current view.
    pub async fn target(&self, kind: pb::RefKind, name: &str) -> Option<Bytes> {
        let project = self.project().await;
        project.refresh().await.unwrap();
        rows::view_target(&project.current_view(), kind, name)
            .and_then(pb::RefTarget::as_normal)
            .cloned()
    }

    pub async fn bookmark(&self, name: &str) -> Option<Bytes> {
        self.target(pb::RefKind::Bookmark, name).await
    }

    /// Names a tag, which no push may create, after the full ID of `commit`, and points it at
    /// `target`.
    pub async fn decoy_tag(&self, commit: &Bytes, target: &Bytes) {
        let project = self.project().await;
        let latest = project.storage.latest_op(project.id).await.unwrap();
        let mut op = next_op(&latest.unwrap(), "decoy".into(), "test".into());
        let tags = &mut op.view.get_or_insert_default().tags;
        tags.push(pb::Ref {
            name: hex::encode(commit),
            target: Some(pb::RefTarget::normal(target.clone())),
        });
        tags.sort_by(|a, b| a.name.cmp(&b.name));
        assert!(project.storage.publish_op(project.id, &op).await.unwrap());
    }

    /// A REST request by `caller` for `resource` of the project.
    pub async fn rest_reply(
        &self,
        caller: &TestUser,
        method: &str,
        resource: &str,
        query: &[(&str, &str)],
        body: Option<Value>,
    ) -> Reply {
        super::rest(&self.app, caller, method, self.path, resource, query, body).await
    }

    /// A REST request by `caller` for `resource` of the project; gives the status and the JSON
    /// body.
    pub async fn rest(
        &self,
        caller: &TestUser,
        method: &str,
        resource: &str,
        query: &[(&str, &str)],
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let reply = self.rest_reply(caller, method, resource, query, body).await;
        (reply.status, reply.json())
    }

    pub async fn get(&self, caller: &TestUser, resource: &str) -> (StatusCode, Value) {
        self.rest(caller, "GET", resource, &[], None).await
    }

    pub async fn put(&self, caller: &TestUser, resource: &str) -> (StatusCode, Value) {
        self.rest(caller, "PUT", resource, &[], None).await
    }

    pub async fn remove(&self, caller: &TestUser, resource: &str) -> (StatusCode, Value) {
        self.rest(caller, "DELETE", resource, &[], None).await
    }

    pub async fn post(
        &self,
        caller: &TestUser,
        resource: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        self.rest(caller, "POST", resource, &[], Some(body)).await
    }

    pub async fn patch(
        &self,
        caller: &TestUser,
        resource: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        self.rest(caller, "PATCH", resource, &[], Some(body)).await
    }

    /// Opens a proposal as `caller`; gives its details.
    pub async fn propose(&self, caller: &TestUser, proposal: Value) -> Value {
        let (status, detail) = self
            .rest(caller, "POST", "proposals", &[], Some(proposal))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{detail}");
        detail
    }

    /// Opens a proposal from the bookmark `feature` as alice.
    pub async fn propose_feature(&self) -> Value {
        let proposal = json!({ "title": "Feature", "source": { "bookmark": "feature" } });
        self.propose(&self.alice, proposal).await
    }

    pub async fn row(&self, number: i64) -> Option<rows::Row> {
        rows::by_number(
            &self.state.db,
            &rows::project_id(&*self.project().await),
            i32::try_from(number).unwrap(),
        )
        .await
        .unwrap()
    }

    /// The revisions of proposal `#number`, oldest first.
    pub async fn revisions(&self, number: i64) -> Vec<proposal_revision::Model> {
        let row = self.row(number).await.unwrap();
        let mut revisions = proposal_revision::Entity::find()
            .filter(proposal_revision::Column::ProposalId.eq(row.proposal.id))
            .all(&self.state.db)
            .await
            .unwrap();
        revisions.sort_by_key(|revision| revision.version);
        revisions
    }
}
