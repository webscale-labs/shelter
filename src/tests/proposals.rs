//! The proposal lifecycle, its REST API, push access, and the operation-log indexer
//! ([`crate::server::proposals`]).

use std::sync::Arc;

use bytes::Bytes;
use chrono::Utc;
use jj_lib::backend::ChangeId;
use prost::Message as _;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter,
};
use serde_json::{Value, json};
use shelter_proto::ObjectKind;
use shelter_proto::git;
use shelter_proto::pack::PackWriter;
use shelter_proto::pb;
use shelter_proto::pb::ref_update_result::Outcome;
use treat::assets::sqlx;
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
    project, proposal, proposal_event, proposal_merge_group, proposal_revision, user, work_item,
};
use crate::server::enums::{
    ProposalEventKind, ProposalGroupState, ProposalSourceKind, ProposalState, WorkItemKind,
};
use crate::server::project::Limits;
use crate::server::project::Project;
use crate::server::proposals::indexer;
use crate::server::proposals::rows;
use crate::server::proposals::service::{self, ProposalFilter};
use crate::server::push;
use crate::server::rest;
use crate::server::storage::ProjectPath;
use crate::server::typeid::{ProposalId, ProposalMergeGroupId, UserId, WorkItemId};

const PATH: &str = "alice/props";
const PROJECT: &str = "/api/shelter/v1/projects/alice/props";

/// Raw Git objects of one pack.
struct Objects {
    writer: PackWriter,
    tree: Bytes,
}

impl Objects {
    fn new() -> Self {
        let mut objects = Self {
            writer: PackWriter::new(),
            tree: Bytes::new(),
        };
        let file = objects.raw(ObjectKind::File, b"a\n");
        let mut payload = b"100644 a.txt\0".to_vec();
        payload.extend_from_slice(&file);
        objects.tree = objects.raw(ObjectKind::Tree, &payload);
        objects
    }

    fn raw(&mut self, kind: ObjectKind, payload: &[u8]) -> Bytes {
        let id = Bytes::from(git::object_id(kind, payload, 20).unwrap());
        self.writer
            .push_object(kind, &id, payload, None, 3)
            .unwrap();
        id
    }

    /// A commit with the change ID `[seed; 16]` and the description `description`.
    fn commit(&mut self, seed: u8, parents: &[&Bytes], description: &str) -> Bytes {
        let mut body = format!("tree {}\n", hex::encode(&self.tree));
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

async fn body_bytes(response: Response) -> Bytes {
    http_body_util::BodyExt::collect(response.into_body())
        .await
        .unwrap()
        .to_bytes()
}

async fn insert_user(state: &AppState, name: &str) -> user::Model {
    user::ActiveModel {
        id: Set(UserId::new()),
        display_name: Set(name.to_owned()),
        username: Set(name.to_owned()),
        email: Set(format!("{name}@example.test")),
        bio: Set(String::new()),
        avatar_url: Set(None),
        is_admin: Set(false),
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
    app: Router,
    alice: user::Model,
    bob: user::Model,
}

impl Fixture {
    async fn new() -> Self {
        let store = TestStore::new().await;
        let state = store.state(Limits::default()).await;
        let app = super::router(state.clone());
        create_project(&app, PROJECT).await;
        let alice = insert_user(&state, "alice").await;
        let bob = insert_user(&state, "bob").await;
        // Alice owns `alice/props`, so her pushes may move its default bookmark.
        super::set_owner(&state, PATH, &alice).await;
        Self {
            _store: store,
            state,
            app,
            alice,
            bob,
        }
    }

    async fn project(&self) -> Arc<Project> {
        self.state
            .registry
            .get(&ProjectPath::parse(PATH).unwrap())
            .await
            .unwrap()
    }

    /// A protocol push by `caller`, as the route hands it to the API.
    async fn push(&self, caller: &user::Model, request: pb::PushRequest) -> pb::PushResponse {
        let response = api::project_post(
            &self.state,
            &format!("{PATH}/push"),
            Vec::new(),
            Body::from(request.encode_to_vec()),
            caller,
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        pb::PushResponse::decode(body_bytes(response).await).unwrap()
    }

    /// Pushes `objects` and bookmark updates as alice; the push must be accepted.
    async fn push_bookmarks(
        &self,
        objects: Objects,
        bookmarks: Vec<pb::RefUpdate>,
    ) -> pb::PushResponse {
        let response = self
            .push(
                &self.alice,
                pb::PushRequest {
                    pack: objects.finish(),
                    bookmarks,
                    client: "test".into(),
                    ..Default::default()
                },
            )
            .await;
        assert!(response.accepted, "{response:?}");
        response
    }

    /// Uploads a pack; gives its ID.
    async fn upload(&self, objects: Objects) -> String {
        let (status, body) = call(
            &self.app,
            "POST",
            &format!("{PROJECT}/packs"),
            objects.finish().to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        pb::PackUploadResponse::decode(body).unwrap().pack_id
    }

    async fn view(&self) -> pb::View {
        let (status, body) = call(&self.app, "GET", &format!("{PROJECT}/view"), vec![]).await;
        assert_eq!(status, StatusCode::OK);
        pb::View::decode(body).unwrap()
    }

    /// A REST request by `caller` for `resource` of the project.
    async fn rest(
        &self,
        caller: &user::Model,
        method: &str,
        resource: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        self.rest_query(caller, method, resource, &[], body).await
    }

    async fn rest_query(
        &self,
        caller: &user::Model,
        method: &str,
        resource: &str,
        query: &[(&str, &str)],
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let segments: Vec<String> = PATH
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
            "PATCH" => rest::project_patch(state, caller, &segments, body).await,
            "PUT" => rest::project_put(state, caller, &segments, body).await,
            "DELETE" => rest::project_delete(state, caller, &segments).await,
            _ => unreachable!("{method}"),
        };
        let status = response.status();
        let bytes = body_bytes(response).await;
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    async fn detail(&self, number: i64) -> Value {
        let (status, detail) = self
            .rest(&self.alice, "GET", &format!("proposals/{number}"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        detail
    }

    async fn revisions(&self, number: i64) -> Vec<proposal_revision::Model> {
        let row = self.row(number).await.unwrap();
        let mut revisions = proposal_revision::Entity::find()
            .filter(proposal_revision::Column::ProposalId.eq(row.proposal.id))
            .all(&self.state.db)
            .await
            .unwrap();
        revisions.sort_by_key(|revision| revision.version);
        revisions
    }

    async fn row(&self, number: i64) -> Option<rows::Row> {
        let project = self.project().await;
        rows::by_number(
            &self.state.db,
            &rows::project_id(&project),
            i32::try_from(number).unwrap(),
        )
        .await
        .unwrap()
    }
}

fn code(body: &Value) -> &str {
    body["code"].as_str().unwrap()
}

#[tokio::test]
async fn bookmark_and_anonymous_proposals_record_revisions_and_guard_pushes() {
    let f = Fixture::new().await;
    let mut objects = Objects::new();
    let t1 = objects.commit(1, &[], "trunk");
    let a = objects.commit(10, &[&t1], "a\n\nbody");
    let b = objects.commit(11, &[&a], "b");
    let c = objects.commit(12, &[&b], "c");
    f.push_bookmarks(
        objects,
        vec![
            update("main", None, Some(&t1)),
            update("feature", None, Some(&c)),
            update("landed", None, Some(&t1)),
        ],
    )
    .await;

    // Nothing is written for an invalid create.
    let create = |source: Value, cuts: Vec<String>| json!({ "title": " Feature ", "body": "Adds it", "source": source, "cuts": cuts });
    let (status, body) = f
        .rest(
            &f.alice,
            "POST",
            "proposals",
            Some(create(json!({ "bookmark": "feature" }), vec![change(12)])),
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::BAD_REQUEST, "bad_cut"),
        "{body}"
    );
    let (status, body) = f
        .rest(
            &f.alice,
            "POST",
            "proposals",
            Some(create(json!({ "bookmark": "landed" }), vec![])),
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::BAD_REQUEST, "empty_proposal")
    );
    let (status, body) = f
        .rest(
            &f.alice,
            "POST",
            "proposals",
            Some(create(json!({ "bookmark": "missing" }), vec![])),
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::NOT_FOUND, "bookmark_not_found")
    );
    assert!(f.row(1).await.is_none());

    // A bookmark proposal: revision 1 from the current view.
    let (status, detail) = f
        .rest(
            &f.alice,
            "POST",
            "proposals",
            Some(create(json!({ "bookmark": "feature" }), vec![change(11)])),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{detail}");
    let summary = &detail["proposal"];
    assert_eq!(summary["number"], 1);
    assert_eq!(summary["title"], "Feature");
    assert_eq!(summary["state"], "open");
    assert_eq!(summary["source_kind"], "bookmark");
    assert_eq!(summary["source_ref"], "feature");
    assert_eq!(summary["to_bookmark"], "main");
    assert_eq!(summary["author"], "alice");
    assert_eq!(summary["head_commit_id"], hex::encode(&c));
    assert_eq!(summary["base_commit_id"], hex::encode(&t1));
    assert_eq!(summary["revision"], 1);
    assert_eq!(summary["change_count"], 3);
    assert_eq!(summary["group_count"], 2);
    assert_eq!(detail["latest_revision"]["trigger"], "opened");
    assert_eq!(detail["latest_revision"]["actor"], "alice");
    assert_eq!(detail["commits"][0]["description"], "a");
    assert_eq!(detail["commits"][0]["change_id"], change(10));
    assert_eq!(detail["groups"][0]["boundary_change_id"], change(11));
    assert_eq!(
        detail["groups"][0]["change_ids"],
        json!([change(10), change(11)])
    );
    assert_eq!(detail["groups"][1]["boundary_change_id"], Value::Null);
    let gates = &detail["groups"][0]["gates"];
    assert_eq!(gates["checks"]["status"], "not_required");
    assert_eq!(gates["approvals"]["count"], 0);
    assert_eq!(gates["is_next"], true);
    assert_eq!(gates["mergeable"], false);
    assert_eq!(detail["can_edit"], true);
    let (status, body) = f
        .rest(
            &f.bob,
            "POST",
            "proposals",
            Some(create(json!({ "bookmark": "feature" }), vec![])),
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "proposal_exists")
    );

    // A push moving the bookmark records revision 2; a fast-forward keeps the old head
    // reachable, so it pins nothing.
    let mut objects = Objects::new();
    let d = objects.commit(13, &[&c], "d");
    let pushed = f
        .push_bookmarks(objects, vec![update("feature", Some(&c), Some(&d))])
        .await;
    let detail = f.detail(1).await;
    assert_eq!(detail["proposal"]["revision"], 2);
    assert_eq!(detail["proposal"]["change_count"], 4);
    assert_eq!(detail["latest_revision"]["trigger"], "pushed");
    assert_eq!(detail["latest_revision"]["actor"], "alice");
    assert_eq!(detail["latest_revision"]["op_seq"], pushed.op_seq);
    assert_eq!(detail["latest_revision"]["head_commit_id"], hex::encode(&d));
    assert!(f.project().await.current_op().added_pins.is_empty());

    // An anonymous proposal from an uploaded pack.
    let mut objects = Objects::new();
    let e = objects.commit(20, &[&t1], "e");
    let g = objects.commit(21, &[&e], "g");
    let pack = f.upload(objects).await;
    let anonymous = json!({ "anonymous": { "head_commit_id": hex::encode(&g), "packs": [pack] } });
    let (status, detail) = f
        .rest(
            &f.alice,
            "POST",
            "proposals",
            Some(create(anonymous, vec![change(20)])),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{detail}");
    assert_eq!(detail["proposal"]["number"], 2);
    assert_eq!(detail["proposal"]["source_ref"], "pr-2");
    assert_eq!(detail["proposal"]["source_kind"], "anonymous");
    assert_eq!(detail["proposal"]["revision"], 1);
    assert_eq!(detail["latest_revision"]["trigger"], "opened");
    assert_eq!(detail["groups"][0]["change_ids"], json!([change(20)]));
    assert_eq!(
        f.view().await.proposals,
        [pb::Ref {
            name: "pr-2".into(),
            target: Some(pb::RefTarget::normal(g.clone())),
        }]
    );

    // Only its author (or a maintainer) may push to pr-2.
    let mut objects = Objects::new();
    let h = objects.commit(22, &[&g], "h");
    let h_pack = objects.finish();
    let to_h = || pb::PushRequest {
        pack: h_pack.clone(),
        proposals: vec![update("pr-2", Some(&g), Some(&h))],
        client: "test".into(),
        ..Default::default()
    };
    {
        let response = f.push(&f.bob, to_h()).await;
        assert!(!response.accepted);
        assert_eq!(
            response.results[0].outcome(),
            Outcome::Invalid,
            "{response:?}"
        );
    }
    let response = f.push(&f.alice, to_h()).await;
    assert!(response.accepted, "{response:?}");
    let detail = f.detail(2).await;
    assert_eq!(detail["proposal"]["revision"], 2);
    assert_eq!(detail["latest_revision"]["actor"], "alice");
    assert_eq!(detail["proposal"]["head_commit_id"], hex::encode(&h));

    // Deleting the source bookmark closes its proposal.
    f.push_bookmarks(Objects::new(), vec![update("feature", Some(&d), None)])
        .await;
    let detail = f.detail(1).await;
    assert_eq!(detail["proposal"]["state"], "closed");
    assert!(detail["proposal"]["closed_at"].is_string());
    assert_eq!(detail["proposal"]["head_commit_id"], hex::encode(&d));
    let row = f.row(1).await.unwrap();
    let closed = proposal_event::Entity::find()
        .filter(proposal_event::Column::ProposalId.eq(row.proposal.id.clone()))
        .filter(proposal_event::Column::Kind.eq(ProposalEventKind::StateChanged))
        .count(&f.state.db)
        .await
        .unwrap();
    assert_eq!(closed, 1);

    // Lists filter by state, author, and source ref.
    let numbers = |page: &Value| -> Vec<i64> {
        page["proposals"]
            .as_array()
            .unwrap()
            .iter()
            .map(|summary| summary["number"].as_i64().unwrap())
            .collect()
    };
    let (status, page) = f
        .rest_query(&f.bob, "GET", "proposals", &[("state", "open")], None)
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(numbers(&page), [2]);
    assert_eq!(page["more"], false);
    let (_, page) = f
        .rest_query(
            &f.bob,
            "GET",
            "proposals",
            &[("author", "alice"), ("limit", "1")],
            None,
        )
        .await;
    assert_eq!(page["proposals"].as_array().unwrap().len(), 1);
    assert_eq!(page["more"], true);
    let (_, page) = f
        .rest_query(
            &f.bob,
            "GET",
            "proposals",
            &[("source_ref", "feature")],
            None,
        )
        .await;
    assert_eq!(numbers(&page), [1]);
    let (_, page) = f
        .rest_query(&f.bob, "GET", "proposals", &[("author", "bob")], None)
        .await;
    assert_eq!(numbers(&page), Vec::<i64>::new());
    // `@me` names the caller.
    let (_, by_name) = f
        .rest_query(&f.bob, "GET", "proposals", &[("author", "alice")], None)
        .await;
    let (status, mine) = f
        .rest_query(&f.alice, "GET", "proposals", &[("author", "@me")], None)
        .await;
    assert_eq!(status, StatusCode::OK, "{mine}");
    assert_eq!(numbers(&mine), numbers(&by_name));
    assert!(!numbers(&mine).is_empty());
    let (_, page) = f
        .rest_query(&f.bob, "GET", "proposals", &[("author", "@me")], None)
        .await;
    assert_eq!(numbers(&page), Vec::<i64>::new());
    let (status, body) = f.rest(&f.bob, "GET", "proposals/9", None).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::NOT_FOUND, "proposal_not_found")
    );

    let (status, updated) = f
        .rest(
            &f.alice,
            "PATCH",
            "proposals/2",
            Some(json!({"title": "Anonymous proposal", "body": "The feature rollout"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");

    let path = ProjectPath::parse(PATH).unwrap();
    let project = f.project().await;
    let project_id = rows::project_id(&project);
    let matches = f
        .state
        .work_item_search
        .palette(&project_id, "feat")
        .await
        .unwrap();
    assert_eq!(
        matches
            .iter()
            .map(|hit| (hit.kind, hit.number))
            .collect::<Vec<_>>(),
        [(WorkItemKind::Proposal, 1), (WorkItemKind::Proposal, 2)],
    );
    let search = ProposalFilter {
        search: Some("feat".into()),
        limit: Some(1),
        ..Default::default()
    };
    let page = service::list(&f.state, &f.bob, &path, search.clone())
        .await
        .unwrap();
    assert_eq!(page.proposals[0].number, 1);
    assert!(page.more);
    assert!(
        page.proposals[0]
            .snippet
            .as_ref()
            .unwrap()
            .title
            .iter()
            .any(|part| part.matched && part.text == "Feature")
    );
    let page = service::list(
        &f.state,
        &f.bob,
        &path,
        ProposalFilter {
            offset: 1,
            ..search.clone()
        },
    )
    .await
    .unwrap();
    assert_eq!(page.proposals[0].number, 2);
    assert!(!page.more);
    assert!(
        page.proposals[0]
            .snippet
            .as_ref()
            .unwrap()
            .body
            .iter()
            .any(|part| part.matched && part.text == "feature")
    );

    let page = service::list(
        &f.state,
        &f.bob,
        &path,
        ProposalFilter {
            search: Some("\"feature rollout\"".into()),
            state: Some(ProposalState::Open),
            source_ref: Some("pr-2".into()),
            author: Some("alice".into()),
            ..search.clone()
        },
    )
    .await
    .unwrap();
    assert_eq!(page.proposals[0].number, 2);
    assert!(!page.more);
    let page = service::list(
        &f.state,
        &f.bob,
        &path,
        ProposalFilter {
            state: Some(ProposalState::Open),
            ..search.clone()
        },
    )
    .await
    .unwrap();
    assert_eq!(page.proposals[0].number, 2);
    let page = service::list(
        &f.state,
        &f.bob,
        &path,
        ProposalFilter {
            search: Some("#2".into()),
            ..search.clone()
        },
    )
    .await
    .unwrap();
    assert_eq!(page.proposals[0].number, 2);
    assert!(page.proposals[0].snippet.is_none());
    let page = service::list(
        &f.state,
        &f.bob,
        &path,
        ProposalFilter {
            ready_only: true,
            ..search
        },
    )
    .await
    .unwrap();
    assert!(page.proposals.is_empty());
    assert!(!page.more);
}

#[tokio::test]
async fn cut_points_validate_and_reconcile_after_a_squash() {
    let f = Fixture::new().await;
    let mut objects = Objects::new();
    let t1 = objects.commit(1, &[], "trunk");
    // a → (b ∥ c) → m → d: only a and m are choke points.
    let a = objects.commit(10, &[&t1], "a");
    let b = objects.commit(11, &[&a], "b");
    let c = objects.commit(12, &[&a], "c");
    let m = objects.commit(13, &[&b, &c], "m");
    let d = objects.commit(14, &[&m], "d");
    // p → q → r → s.
    let p = objects.commit(30, &[&t1], "p");
    let q = objects.commit(31, &[&p], "q");
    let r = objects.commit(32, &[&q], "r");
    let s = objects.commit(33, &[&r], "s");
    f.push_bookmarks(
        objects,
        vec![
            update("main", None, Some(&t1)),
            update("diamond", None, Some(&d)),
            update("linear", None, Some(&s)),
        ],
    )
    .await;
    let (status, _) = f
        .rest(
            &f.alice,
            "POST",
            "proposals",
            Some(json!({ "title": "Diamond", "source": { "bookmark": "diamond" } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);

    for (cut, problem) in [(11, "a parallel branch"), (14, "head"), (40, "not in")] {
        let (status, body) = f
            .rest(
                &f.alice,
                "PUT",
                &format!("proposals/1/cuts/{}", change(cut)),
                None,
            )
            .await;
        assert_eq!((status, code(&body)), (StatusCode::BAD_REQUEST, "bad_cut"));
        assert!(
            body["message"].as_str().unwrap().contains(problem),
            "{body}"
        );
    }
    let (status, body) = f
        .rest(
            &f.bob,
            "PUT",
            &format!("proposals/1/cuts/{}", change(10)),
            None,
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "not_allowed")
    );
    let (status, detail) = f
        .rest(
            &f.alice,
            "PUT",
            &format!("proposals/1/cuts/{}", change(10)),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["groups"][0]["change_ids"], json!([change(10)]));
    assert_eq!(detail["groups"].as_array().unwrap().len(), 2);
    let (_, detail) = f
        .rest(
            &f.alice,
            "PUT",
            &format!("proposals/1/cuts/{}", change(13)),
            Some(json!({ "replaces": change(10) })),
        )
        .await;
    assert_eq!(detail["groups"][0]["boundary_change_id"], change(13));
    assert_eq!(
        detail["groups"][0]["change_ids"].as_array().unwrap().len(),
        4
    );
    let (status, detail) = f
        .rest(
            &f.alice,
            "DELETE",
            &format!("proposals/1/cuts/{}", change(13)),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["groups"].as_array().unwrap().len(), 1);
    let (status, body) = f
        .rest(
            &f.alice,
            "DELETE",
            &format!("proposals/1/cuts/{}", change(13)),
            None,
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::NOT_FOUND, "cut_not_found")
    );
    let row = f.row(1).await.unwrap();
    let kinds: Vec<ProposalEventKind> = proposal_event::Entity::find()
        .filter(proposal_event::Column::ProposalId.eq(row.proposal.id))
        .all(&f.state.db)
        .await
        .unwrap()
        .into_iter()
        .map(|event| event.kind)
        .collect();
    assert_eq!(kinds.len(), 3);
    for kind in [
        ProposalEventKind::CutAdded,
        ProposalEventKind::CutMoved,
        ProposalEventKind::CutRemoved,
    ] {
        assert!(kinds.contains(&kind), "{kinds:?}");
    }

    // Squashing q into r breaks the cut at q, which snaps to p.
    let (status, _) = f
        .rest(
            &f.alice,
            "POST",
            "proposals",
            Some(json!({ "title": "Linear", "source": { "bookmark": "linear" }, "cuts": [change(31)] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let mut objects = Objects::new();
    let r2 = objects.commit(32, &[&p], "q and r");
    let s2 = objects.commit(33, &[&r2], "s");
    f.push_bookmarks(objects, vec![update("linear", Some(&s), Some(&s2))])
        .await;
    let detail = f.detail(2).await;
    assert_eq!(detail["proposal"]["revision"], 2);
    assert_eq!(detail["groups"][0]["boundary_change_id"], change(30));
    assert_eq!(detail["groups"][0]["change_ids"], json!([change(30)]));
    let row = f.row(2).await.unwrap();
    let reconciled = proposal_event::Entity::find()
        .filter(proposal_event::Column::ProposalId.eq(row.proposal.id))
        .filter(proposal_event::Column::Kind.eq(ProposalEventKind::CutReconciled))
        .all(&f.state.db)
        .await
        .unwrap();
    assert_eq!(reconciled.len(), 1);
    assert_eq!(
        reconciled[0].payload,
        Some(json!({ "from": change(31), "to": change(30), "version": 2 }))
    );
}

#[tokio::test]
async fn closing_deletes_the_anonymous_ref_and_reopening_recreates_it() {
    let f = Fixture::new().await;
    let mut objects = Objects::new();
    let t1 = objects.commit(1, &[], "trunk");
    f.push_bookmarks(objects, vec![update("main", None, Some(&t1))])
        .await;
    let mut objects = Objects::new();
    let e = objects.commit(20, &[&t1], "e");
    let pack = f.upload(objects).await;
    let source = json!({ "anonymous": { "head_commit_id": hex::encode(&e), "packs": [pack] } });
    let (status, detail) = f
        .rest(
            &f.alice,
            "POST",
            "proposals",
            Some(json!({ "title": "Anon", "source": source, "draft": true })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{detail}");
    assert_eq!(detail["proposal"]["state"], "draft");
    assert_eq!(detail["groups"][0]["gates"]["draft"], true);

    let (status, body) = f
        .rest(
            &f.bob,
            "PATCH",
            "proposals/1",
            Some(json!({ "state": "closed" })),
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "not_allowed")
    );
    let (status, detail) = f
        .rest(
            &f.alice,
            "PATCH",
            "proposals/1",
            Some(json!({ "state": "closed", "title": "Closed" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["proposal"]["state"], "closed");
    assert_eq!(detail["proposal"]["title"], "Closed");
    assert!(f.view().await.proposals.is_empty());
    assert!(f.project().await.pinned_commits().contains(&e));
    let (status, body) = f
        .rest(
            &f.alice,
            "PUT",
            &format!("proposals/1/cuts/{}", change(20)),
            None,
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "proposal_closed")
    );

    let (status, detail) = f
        .rest(
            &f.alice,
            "PATCH",
            "proposals/1",
            Some(json!({ "state": "open" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["proposal"]["state"], "open");
    assert_eq!(detail["proposal"]["closed_at"], Value::Null);
    assert_eq!(detail["proposal"]["revision"], 1);
    assert_eq!(
        f.view().await.proposals,
        [pb::Ref {
            name: "pr-1".into(),
            target: Some(pb::RefTarget::normal(e.clone())),
        }]
    );
    let (status, body) = f
        .rest(
            &f.alice,
            "PATCH",
            "proposals/1",
            Some(json!({ "state": "merged" })),
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::BAD_REQUEST, "bad_state")
    );
    let row = f.row(1).await.unwrap();
    let changes = proposal_event::Entity::find()
        .filter(proposal_event::Column::ProposalId.eq(row.proposal.id))
        .filter(proposal_event::Column::Kind.eq(ProposalEventKind::StateChanged))
        .count(&f.state.db)
        .await
        .unwrap();
    assert_eq!(changes, 2);
}

/// Inserts the rows of anonymous proposal `#number` (`pr-N`) as a create does before it
/// publishes.
async fn insert_anonymous(f: &Fixture, number: i32) -> proposal::Model {
    let project = f.project().await;
    let now = Utc::now();
    let work_item_id = WorkItemId::new();
    work_item::ActiveModel {
        id: Set(work_item_id.clone()),
        project_id: Set(rows::project_id(&project)),
        scoped_id: Set(number),
        kind: Set(WorkItemKind::Proposal),
        created_at: Set(now),
    }
    .insert(&f.state.db)
    .await
    .unwrap();
    let proposal = proposal::ActiveModel {
        id: Set(ProposalId::new()),
        work_item_id: Set(work_item_id),
        author_id: Set(f.alice.id.clone()),
        name: Set(format!("#{number}")),
        body: Set(String::new()),
        state: Set(ProposalState::Open),
        source_kind: Set(ProposalSourceKind::Anonymous),
        source_ref: Set(format!("pr-{number}")),
        to_bookmark: Set("main".to_owned()),
        last_op_seq: Set(None),
        pending_merge: Set(None),
        merged_at: Set(None),
        closed_at: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(&f.state.db)
    .await
    .unwrap();
    proposal_merge_group::ActiveModel {
        id: Set(ProposalMergeGroupId::new()),
        proposal_id: Set(proposal.id.clone()),
        title: Set(None),
        state: Set(ProposalGroupState::Open),
        boundary_change_id: Set(None),
        merge_order: Set(None),
        merge_strategy: Set(None),
        merged_by_id: Set(None),
        merged_op_seq: Set(None),
        merged_base_commit_id: Set(None),
        merged_head_commit_id: Set(None),
        merged_change_ids: Set(None),
        merged_at: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(&f.state.db)
    .await
    .unwrap();
    proposal
}

#[tokio::test]
async fn the_indexer_is_idempotent_and_recovers_crashed_creates() {
    let f = Fixture::new().await;
    let mut objects = Objects::new();
    let t1 = objects.commit(1, &[], "trunk");
    let a = objects.commit(10, &[&t1], "a");
    f.push_bookmarks(
        objects,
        vec![
            update("main", None, Some(&t1)),
            update("feature", None, Some(&a)),
        ],
    )
    .await;
    let (status, _) = f
        .rest(
            &f.alice,
            "POST",
            "proposals",
            Some(json!({ "title": "Feature", "source": { "bookmark": "feature" } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let mut objects = Objects::new();
    let b = objects.commit(11, &[&a], "b");
    f.push_bookmarks(objects, vec![update("feature", Some(&a), Some(&b))])
        .await;
    let ids = |revisions: Vec<proposal_revision::Model>| -> Vec<(i32, i64, String)> {
        revisions
            .into_iter()
            .map(|revision| (revision.version, revision.op_seq, revision.head_commit_id))
            .collect()
    };
    let before = ids(f.revisions(1).await);
    assert_eq!(before.len(), 2);

    // Reruns record nothing again, even from the start of the log.
    let project = f.project().await;
    indexer::index_project(&f.state, &project, None)
        .await
        .unwrap();
    indexer::index_project(&f.state, &project, None)
        .await
        .unwrap();
    project::Entity::update_many()
        .col_expr(project::Column::ProposalsOpSeq, Expr::value(0))
        .exec(&f.state.db)
        .await
        .unwrap();
    indexer::index_project(&f.state, &project, None)
        .await
        .unwrap();
    assert_eq!(ids(f.revisions(1).await), before);
    let cursor = project::Entity::find()
        .one(&f.state.db)
        .await
        .unwrap()
        .unwrap()
        .proposals_op_seq;
    assert_eq!(cursor, i64::try_from(project.current_op().seq).unwrap());

    // A create that crashed before publishing (rows, no operation), and one that crashed after
    // publishing (an operation, no revision).
    insert_anonymous(&f, 5).await;
    insert_anonymous(&f, 6).await;
    let published = push::publish(
        &project,
        push::Publish {
            packs: Vec::new(),
            pack: Bytes::new(),
            updates: vec![(pb::RefKind::Proposal, update("pr-6", None, Some(&b)))],
            pins: Vec::new(),
            description: String::new(),
            client: "test".into(),
            context: &push::PushContext::default(),
            authority: push::Authority::Server,
        },
    )
    .await
    .unwrap();
    assert!(published.accepted, "{published:?}");
    assert!(f.revisions(6).await.is_empty());

    // Startup reconciliation.
    indexer::reconcile(&f.state).await.unwrap();
    assert!(f.row(5).await.is_none());
    let revisions = f.revisions(6).await;
    assert_eq!(revisions.len(), 1);
    assert_eq!(
        revisions[0].op_seq,
        i64::try_from(published.op_seq).unwrap()
    );
    assert_eq!(revisions[0].head_commit_id, hex::encode(&b));
    assert_eq!(revisions[0].base_commit_id, hex::encode(&t1));
    assert_eq!(revisions[0].actor_id, None);
    assert_eq!(
        revisions[0].trigger,
        crate::server::enums::ProposalRevisionTrigger::Opened
    );
    assert_eq!(ids(f.revisions(1).await), before);
}

/// The sandbox jobs of the store, oldest first, as
/// `kind|job_key|commit|before|proposal_number`.
async fn sandbox_jobs(f: &Fixture) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT kind || '|' || job_key || '|' || commit_id || '|' ||
                coalesce(before_commit, '') || '|' || coalesce(proposal_number, '')
         FROM sandbox_jobs ORDER BY id",
    )
    .fetch_all(f._store.storage.pool())
    .await
    .unwrap()
}

#[tokio::test]
async fn the_indexer_queues_sandbox_jobs_for_accepted_moves() {
    let f = Fixture::new().await;
    let mut objects = Objects::new();
    let t1 = objects.commit(1, &[], "trunk");
    let c = objects.commit(10, &[&t1], "c");
    f.push_bookmarks(
        objects,
        vec![
            update("main", None, Some(&t1)),
            update("feature", None, Some(&c)),
        ],
    )
    .await;
    let project = f.project().await;
    let t1_hex = hex::encode(&t1);

    // A project without proposals still walks its backlog when sandbox CI is configured, so the
    // default bookmark's move queues one trunk job with the exact old (none: created) and new
    // commit IDs.
    project::Entity::update_many()
        .col_expr(project::Column::ProposalsOpSeq, Expr::value(0))
        .exec(&f.state.db)
        .await
        .unwrap();
    indexer::index_project_with_automation(&f.state, &project, None, true)
        .await
        .unwrap();
    assert_eq!(sandbox_jobs(&f).await, [format!("trunk|1|{t1_hex}||")]);

    // An anonymous proposal's first indexed revision is `opened`, so it queues a proposal job
    // keyed by its version.
    let proposal = insert_anonymous(&f, 2).await;
    let pid = proposal.id.as_str().to_owned();
    let mut objects = Objects::new();
    let e = objects.commit(20, &[&t1], "e");
    let opened = push::publish(
        &project,
        push::Publish {
            packs: Vec::new(),
            pack: objects.finish(),
            updates: vec![(pb::RefKind::Proposal, update("pr-2", None, Some(&e)))],
            pins: Vec::new(),
            description: "open proposal #2".into(),
            client: "test".into(),
            context: &push::PushContext::default(),
            authority: push::Authority::Server,
        },
    )
    .await
    .unwrap();
    assert!(opened.accepted, "{opened:?}");
    indexer::index_project_with_automation(&f.state, &project, None, true)
        .await
        .unwrap();
    assert_eq!(
        sandbox_jobs(&f).await,
        [
            format!("trunk|1|{t1_hex}||"),
            format!("proposal|{pid}:1|{}|{t1_hex}|2", hex::encode(&e)),
        ]
    );

    // A pushed head queues the next version; a head that returns to an earlier commit (A→B→A)
    // still queues a fresh job, because the key is the revision version, not the commit.
    async fn push_proposal(
        project: &Project,
        objects: Objects,
        from: &Bytes,
        to: &Bytes,
    ) -> pb::PushResponse {
        push::publish(
            project,
            push::Publish {
                packs: Vec::new(),
                pack: objects.finish(),
                updates: vec![(pb::RefKind::Proposal, update("pr-2", Some(from), Some(to)))],
                pins: Vec::new(),
                description: String::new(),
                client: "test".into(),
                context: &push::PushContext::default(),
                authority: push::Authority::Server,
            },
        )
        .await
        .unwrap()
    }
    let mut objects = Objects::new();
    let g = objects.commit(31, &[&e], "g");
    assert!(push_proposal(&project, objects, &e, &g).await.accepted);
    indexer::index_project_with_automation(&f.state, &project, None, true)
        .await
        .unwrap();
    assert!(
        push_proposal(&project, Objects::new(), &g, &e)
            .await
            .accepted
    );
    indexer::index_project_with_automation(&f.state, &project, None, true)
        .await
        .unwrap();
    assert_eq!(
        sandbox_jobs(&f).await,
        [
            format!("trunk|1|{t1_hex}||"),
            format!("proposal|{pid}:1|{}|{t1_hex}|2", hex::encode(&e)),
            format!("proposal|{pid}:2|{}|{t1_hex}|2", hex::encode(&g)),
            format!("proposal|{pid}:3|{}|{t1_hex}|2", hex::encode(&e)),
        ]
    );

    // A rejected push writes no operation; an unchanged one writes none either, so neither
    // queues a job.
    let rejected = f
        .push(
            &f.alice,
            pb::PushRequest {
                bookmarks: vec![update("main", Some(&c), Some(&g))],
                client: "test".into(),
                ..Default::default()
            },
        )
        .await;
    assert!(!rejected.accepted, "{rejected:?}");
    let unchanged = f
        .push(
            &f.alice,
            pb::PushRequest {
                bookmarks: vec![update("main", Some(&t1), Some(&t1))],
                client: "test".into(),
                ..Default::default()
            },
        )
        .await;
    assert!(unchanged.accepted, "{unchanged:?}");
    indexer::index_project_with_automation(&f.state, &project, None, true)
        .await
        .unwrap();
    assert_eq!(sandbox_jobs(&f).await.len(), 4);

    // A later trunk move queues the exact old and new commit IDs.
    let mut objects = Objects::new();
    let t2 = objects.commit(30, &[&t1], "trunk 2");
    let moved = push::publish(
        &project,
        push::Publish {
            packs: Vec::new(),
            pack: objects.finish(),
            updates: vec![(pb::RefKind::Bookmark, update("main", Some(&t1), Some(&t2)))],
            pins: Vec::new(),
            description: String::new(),
            client: "test".into(),
            context: &push::PushContext::default(),
            authority: push::Authority::Server,
        },
    )
    .await
    .unwrap();
    assert!(moved.accepted, "{moved:?}");
    indexer::index_project_with_automation(&f.state, &project, None, true)
        .await
        .unwrap();
    let mut jobs = sandbox_jobs(&f).await;
    assert_eq!(
        jobs.pop(),
        Some(format!(
            "trunk|{}|{}|{t1_hex}|",
            moved.op_seq,
            hex::encode(&t2)
        ))
    );
    assert_eq!(jobs.len(), 4);

    // Without sandbox CI (the test harness default) no job is queued, though the revision is
    // still recorded.
    let mut objects = Objects::new();
    let h = objects.commit(32, &[&e], "h");
    assert!(push_proposal(&project, objects, &e, &h).await.accepted);
    indexer::index_project(&f.state, &project, None)
        .await
        .unwrap();
    assert_eq!(f.revisions(2).await.last().unwrap().version, 4);
    assert_eq!(sandbox_jobs(&f).await.len(), 5);
}

/// Whether the project pins `id`.
fn pinned(project: &Project, id: &Bytes) -> bool {
    project.pinned_commits().contains(id)
}

/// The `reason`s of the `state_changed` events of proposal `#number`, oldest first.
async fn close_reasons(f: &Fixture, number: i64) -> Vec<Value> {
    let row = f.row(number).await.unwrap();
    let mut events = proposal_event::Entity::find()
        .filter(proposal_event::Column::ProposalId.eq(row.proposal.id))
        .filter(proposal_event::Column::Kind.eq(ProposalEventKind::StateChanged))
        .all(&f.state.db)
        .await
        .unwrap();
    events.sort_by_key(|event| event.created_at);
    events
        .into_iter()
        .map(|event| event.payload.unwrap_or_default()["reason"].clone())
        .collect()
}

#[tokio::test]
async fn creates_and_closes_pin_and_crashed_closes_and_reopens_converge() {
    let f = Fixture::new().await;
    let mut objects = Objects::new();
    let t1 = objects.commit(1, &[], "trunk");
    let a = objects.commit(10, &[&t1], "a");
    let a2 = objects.commit(11, &[&t1], "a2");
    f.push_bookmarks(
        objects,
        vec![
            update("main", None, Some(&t1)),
            update("feature", None, Some(&a)),
            update("spare", None, Some(&a2)),
        ],
    )
    .await;
    let project = f.project().await;

    // A create pins the head and base it recorded; closing a bookmark proposal keeps them
    // pinned, so rewriting the bookmark afterwards loses nothing.
    let (status, detail) = f
        .rest(
            &f.alice,
            "POST",
            "proposals",
            Some(json!({ "title": "Feature", "source": { "bookmark": "feature" } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{detail}");
    assert!(pinned(&project, &a) && pinned(&project, &t1));
    let (status, detail) = f
        .rest(
            &f.alice,
            "PATCH",
            "proposals/1",
            Some(json!({ "state": "closed" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    f.push_bookmarks(Objects::new(), vec![update("feature", Some(&a), Some(&a2))])
        .await;
    assert!(pinned(&project, &a) && pinned(&project, &t1));

    // An anonymous proposal whose `pr-N` was deleted by a close that never committed its rows
    // closes when the indexer next runs.
    let mut objects = Objects::new();
    let e = objects.commit(20, &[&t1], "e");
    let pack = f.upload(objects).await;
    let source = json!({ "anonymous": { "head_commit_id": hex::encode(&e), "packs": [pack] } });
    let (status, detail) = f
        .rest(
            &f.alice,
            "POST",
            "proposals",
            Some(json!({ "title": "Anon", "source": source })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{detail}");
    assert_eq!(detail["proposal"]["source_ref"], "pr-2");
    let deleted = push::publish(
        &project,
        push::Publish {
            packs: Vec::new(),
            pack: Bytes::new(),
            updates: vec![(pb::RefKind::Proposal, update("pr-2", Some(&e), None))],
            pins: Vec::new(),
            description: "close proposal #2".into(),
            client: "shelter-server".into(),
            context: &push::PushContext::default(),
            authority: push::Authority::Server,
        },
    )
    .await
    .unwrap();
    assert!(deleted.accepted, "{deleted:?}");
    assert_eq!(f.row(2).await.unwrap().proposal.state, ProposalState::Open);
    indexer::index_project(&f.state, &project, None)
        .await
        .unwrap();
    let row = f.row(2).await.unwrap();
    assert_eq!(row.proposal.state, ProposalState::Closed);
    assert_eq!(close_reasons(&f, 2).await, [json!("ref_deleted")]);

    // A reopen whose row committed but whose `pr-N` never published closes again.
    proposal::ActiveModel {
        id: sea_orm::ActiveValue::Unchanged(row.proposal.id.clone()),
        state: Set(ProposalState::Open),
        closed_at: Set(None),
        ..Default::default()
    }
    .update(&f.state.db)
    .await
    .unwrap();
    indexer::index_project(&f.state, &project, None)
        .await
        .unwrap();
    assert_eq!(
        f.row(2).await.unwrap().proposal.state,
        ProposalState::Closed
    );

    // A real reopen brings `pr-2` back at the recorded head, and stays open.
    let (status, detail) = f
        .rest(
            &f.alice,
            "PATCH",
            "proposals/2",
            Some(json!({ "state": "open" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["proposal"]["state"], "open");
    indexer::index_project(&f.state, &project, None)
        .await
        .unwrap();
    assert_eq!(f.row(2).await.unwrap().proposal.state, ProposalState::Open);
    let view = f.view().await;
    assert_eq!(
        rows::view_target(&view, pb::RefKind::Proposal, "pr-2").and_then(pb::RefTarget::as_normal),
        Some(&e)
    );
}

#[tokio::test]
async fn creates_skip_orphaned_proposal_refs_and_startup_deletes_them() {
    let f = Fixture::new().await;
    let mut objects = Objects::new();
    let t1 = objects.commit(1, &[], "trunk");
    f.push_bookmarks(objects, vec![update("main", None, Some(&t1))])
        .await;
    let project = f.project().await;
    // `pr-1` without a proposal: a create whose rows were deleted after its ref published.
    let mut objects = Objects::new();
    let orphan = objects.commit(20, &[&t1], "orphan");
    let pack = f.upload(objects).await;
    let published = push::publish(
        &project,
        push::Publish {
            packs: vec![pack],
            pack: Bytes::new(),
            updates: vec![(pb::RefKind::Proposal, update("pr-1", None, Some(&orphan)))],
            pins: Vec::new(),
            description: "open proposal #1".into(),
            client: "shelter-server".into(),
            context: &push::PushContext::default(),
            authority: push::Authority::Server,
        },
    )
    .await
    .unwrap();
    assert!(published.accepted, "{published:?}");

    // A new anonymous proposal with the same head does not inherit `pr-1`.
    let source = json!({ "anonymous": { "head_commit_id": hex::encode(&orphan), "packs": [] } });
    let (status, detail) = f
        .rest(
            &f.alice,
            "POST",
            "proposals",
            Some(json!({ "title": "Anon", "source": source })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{detail}");
    assert_eq!(detail["proposal"]["number"], 2);
    assert_eq!(detail["proposal"]["source_ref"], "pr-2");

    indexer::reconcile(&f.state).await.unwrap();
    let view = f.view().await;
    let names: Vec<&str> = view
        .proposals
        .iter()
        .map(|found| found.name.as_str())
        .collect();
    assert_eq!(names, ["pr-2"]);
    assert!(pinned(&project, &orphan));
    assert_eq!(f.row(2).await.unwrap().proposal.state, ProposalState::Open);
}

#[tokio::test]
async fn concurrent_creates_from_one_bookmark_open_one_proposal() {
    let f = Fixture::new().await;
    let mut objects = Objects::new();
    let t1 = objects.commit(1, &[], "trunk");
    let a = objects.commit(10, &[&t1], "a");
    f.push_bookmarks(
        objects,
        vec![
            update("main", None, Some(&t1)),
            update("feature", None, Some(&a)),
        ],
    )
    .await;
    let body = json!({ "title": "Feature", "source": { "bookmark": "feature" } });
    let (one, two) = tokio::join!(
        f.rest(&f.alice, "POST", "proposals", Some(body.clone())),
        f.rest(&f.bob, "POST", "proposals", Some(body)),
    );
    let mut statuses = [one.0, two.0];
    statuses.sort();
    assert_eq!(
        statuses,
        [StatusCode::CREATED, StatusCode::CONFLICT],
        "{} {}",
        one.1,
        two.1
    );

    // Moving a cut that is not one is refused, also onto itself.
    let author = if one.0 == StatusCode::CREATED {
        &f.alice
    } else {
        &f.bob
    };
    let resource = format!("proposals/1/cuts/{}", change(10));
    let (status, body) = f
        .rest(
            author,
            "PUT",
            &resource,
            Some(json!({ "replaces": change(10) })),
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::NOT_FOUND, "cut_not_found"),
        "{body}"
    );
}

/// Inserts a plain open issue with the project's next number, and gives the issue's row.
async fn insert_plain_issue(f: &Fixture, scoped_id: i32) -> crate::server::typeid::IssueId {
    let project = f.project().await;
    let now = Utc::now();
    let work_item_id = WorkItemId::new();
    work_item::ActiveModel {
        id: Set(work_item_id.clone()),
        project_id: Set(rows::project_id(&project)),
        scoped_id: Set(scoped_id),
        kind: Set(WorkItemKind::Issue),
        created_at: Set(now),
    }
    .insert(&f.state.db)
    .await
    .unwrap();
    crate::server::entities::issue::ActiveModel {
        id: Set(crate::server::typeid::IssueId::new()),
        work_item_id: Set(work_item_id),
        author_id: Set(f.alice.id.clone()),
        issue_type_id: Set(None),
        name: Set(format!("Issue {scoped_id}")),
        body: Set(String::new()),
        form_values: Set(None),
        answer_comment_id: Set(None),
        state: Set(crate::server::enums::IssueState::Open),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(&f.state.db)
    .await
    .unwrap()
    .id
}

#[tokio::test]
async fn patch_edits_the_issues_a_proposal_closes() {
    let f = Fixture::new().await;
    let mut objects = Objects::new();
    let t1 = objects.commit(1, &[], "trunk");
    let a = objects.commit(10, &[&t1], "a");
    f.push_bookmarks(
        objects,
        vec![
            update("main", None, Some(&t1)),
            update("feature", None, Some(&a)),
        ],
    )
    .await;
    let one = insert_plain_issue(&f, 1).await;
    let two = insert_plain_issue(&f, 2).await;

    let (status, detail) = f
        .rest(
            &f.alice,
            "POST",
            "proposals",
            Some(json!({ "title": "Feature", "source": { "bookmark": "feature" } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{detail}");
    assert_eq!(detail["issues"], json!([]));
    let number = detail["proposal"]["number"].as_i64().unwrap();

    let resource = format!("proposals/{number}");

    let (status, detail) = f
        .rest(
            &f.alice,
            "PATCH",
            &resource,
            Some(json!({ "closes": [1, 2] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(
        detail["issues"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["number"].clone())
            .collect::<Vec<_>>(),
        [json!(1), json!(2)]
    );
    let (status, detail) = f
        .rest(&f.alice, "PATCH", &resource, Some(json!({ "closes": [2] })))
        .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["issues"].as_array().unwrap().len(), 1);
    assert_eq!(detail["issues"][0]["number"], 2);
    let (status, detail) = f
        .rest(&f.alice, "PATCH", &resource, Some(json!({ "closes": [] })))
        .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["issues"], json!([]));

    // Omitting `closes` keeps the links; an unknown number is `issue_not_found`.
    let (status, detail) = f
        .rest(&f.alice, "PATCH", &resource, Some(json!({ "closes": [2] })))
        .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    let (status, detail) = f
        .rest(
            &f.alice,
            "PATCH",
            &resource,
            Some(json!({ "title": "Renamed" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["issues"].as_array().unwrap().len(), 1);
    let (status, body) = f
        .rest(&f.alice, "PATCH", &resource, Some(json!({ "closes": [9] })))
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::BAD_REQUEST, "issue_not_found"),
        "{body}"
    );
    let _ = (one, two);
}
