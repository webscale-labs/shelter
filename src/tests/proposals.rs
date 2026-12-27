//! The proposal lifecycle, its REST API, push access, and the operation-log indexer
//! ([`crate::server::proposals`]).

use std::ops::Deref;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use chrono::Utc;

use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter,
};
use serde_json::{Value, json};
use shelter_proto::pb;
use shelter_proto::pb::ref_update_result::Outcome;
use treat::assets::sqlx;
use treat::axum::http::StatusCode;

use super::fixture::ProjectFixture;
use super::objects::{Objects, change};
use super::{code, update};
use crate::AppState;
use crate::server::ci_runners;
use crate::server::entities::{
    issue, project, proposal, proposal_event, proposal_merge_group, proposal_revision, work_item,
};
use crate::server::enums::{
    IssueState, ProposalEventKind, ProposalGroupState, ProposalSourceKind, ProposalState,
    WorkItemKind,
};
use crate::server::project::{Limits, Project};
use crate::server::projects;
use crate::server::proposals::access;
use crate::server::proposals::indexer;
use crate::server::proposals::rows;
use crate::server::proposals::service::{self, ProposalFilter};
use crate::server::push;
use crate::server::storage::ProjectPath;
use crate::server::typeid::{IssueId, ProposalId, ProposalMergeGroupId, WorkItemId};

const PATH: &str = "alice/props";

/// The tree of every commit of these tests.
const A_TXT: &[(&str, &str)] = &[("a.txt", "a\n")];

struct Fixture(ProjectFixture);

impl Deref for Fixture {
    type Target = ProjectFixture;

    fn deref(&self) -> &ProjectFixture {
        &self.0
    }
}

impl Fixture {
    async fn new() -> Self {
        Self(ProjectFixture::new(PATH).await)
    }

    async fn detail(&self, number: i64) -> Value {
        let (status, detail) = self
            .rest(
                &self.alice,
                "GET",
                &format!("proposals/{number}"),
                &[],
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        detail
    }
}

#[tokio::test]
async fn bookmark_and_anonymous_proposals_record_revisions_and_guard_pushes() {
    let f = Fixture::new().await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", A_TXT);
    let a = objects.commit_files(10, &[&t1], "a\n\nbody", A_TXT);
    let b = objects.commit_files(11, &[&a], "b", A_TXT);
    let c = objects.commit_files(12, &[&b], "c", A_TXT);
    f.push(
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
            &[],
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
            &[],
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
            &[],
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
            &[],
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
            &[],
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
    let d = objects.commit_files(13, &[&c], "d", A_TXT);
    let pushed = f
        .push(objects, vec![update("feature", Some(&c), Some(&d))])
        .await;
    let detail = f.detail(1).await;
    assert_eq!(detail["proposal"]["revision"], 2);
    assert_eq!(detail["proposal"]["change_count"], 4);
    assert_eq!(detail["latest_revision"]["trigger"], "pushed");
    assert_eq!(detail["latest_revision"]["actor"], "alice");
    assert_eq!(detail["latest_revision"]["op_seq"], pushed.op_seq);
    assert_eq!(detail["latest_revision"]["head_commit_id"], hex::encode(&d));
    assert!(f.project().await.current_op().added_pins.is_empty());

    // Its packs have nothing but its own commits.
    let mut objects = Objects::new();
    let e = objects.commit_files(20, &[&t1], "e", A_TXT);
    objects.commit_files(22, &[&t1], "other", A_TXT);
    let pack = f.upload(objects).await;
    let source = json!({ "anonymous": { "head_commit_id": hex::encode(&e), "packs": [pack] } });
    let body = Some(create(source, vec![]));
    let (status, refused) = f.rest(&f.alice, "POST", "proposals", &[], body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(refused["code"], "unrelated_commits");

    // An anonymous proposal from an uploaded pack.
    let mut objects = Objects::new();
    let e = objects.commit_files(20, &[&t1], "e", A_TXT);
    let g = objects.commit_files(21, &[&e], "g", A_TXT);
    let pack = f.upload(objects).await;
    let anonymous = json!({ "anonymous": { "head_commit_id": hex::encode(&g), "packs": [pack] } });
    let (status, detail) = f
        .rest(
            &f.alice,
            "POST",
            "proposals",
            &[],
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
    let h = objects.commit_files(22, &[&g], "h", A_TXT);
    let h_pack = objects.finish();
    let to_h = || pb::PushRequest {
        pack: h_pack.clone(),
        proposals: vec![update("pr-2", Some(&g), Some(&h))],
        client: "test".into(),
        ..Default::default()
    };
    {
        let response = f.push_as(&f.bob, to_h()).await;
        assert!(!response.accepted);
        assert_eq!(
            response.results[0].outcome(),
            Outcome::Invalid,
            "{response:?}"
        );
    }
    let response = f.push_as(&f.alice, to_h()).await;
    assert!(response.accepted, "{response:?}");
    let detail = f.detail(2).await;
    assert_eq!(detail["proposal"]["revision"], 2);
    assert_eq!(detail["latest_revision"]["actor"], "alice");
    assert_eq!(detail["proposal"]["head_commit_id"], hex::encode(&h));

    // Deleting the source bookmark closes its proposal.
    f.push(Objects::new(), vec![update("feature", Some(&d), None)])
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
        .rest(&f.bob, "GET", "proposals", &[("state", "open")], None)
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(numbers(&page), [2]);
    assert_eq!(page["more"], false);
    let (_, page) = f
        .rest(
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
        .rest(
            &f.bob,
            "GET",
            "proposals",
            &[("source_ref", "feature")],
            None,
        )
        .await;
    assert_eq!(numbers(&page), [1]);
    let (_, page) = f
        .rest(&f.bob, "GET", "proposals", &[("author", "bob")], None)
        .await;
    assert_eq!(numbers(&page), Vec::<i64>::new());
    // `@me` names the caller.
    let (_, by_name) = f
        .rest(&f.bob, "GET", "proposals", &[("author", "alice")], None)
        .await;
    let (status, mine) = f
        .rest(&f.alice, "GET", "proposals", &[("author", "@me")], None)
        .await;
    assert_eq!(status, StatusCode::OK, "{mine}");
    assert_eq!(numbers(&mine), numbers(&by_name));
    assert!(!numbers(&mine).is_empty());
    let (_, page) = f
        .rest(&f.bob, "GET", "proposals", &[("author", "@me")], None)
        .await;
    assert_eq!(numbers(&page), Vec::<i64>::new());
    let (status, body) = f.rest(&f.bob, "GET", "proposals/9", &[], None).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::NOT_FOUND, "proposal_not_found")
    );

    let (status, updated) = f
        .rest(
            &f.alice,
            "PATCH",
            "proposals/2",
            &[],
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
        .palette(std::slice::from_ref(&project_id), "feat")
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
    let t1 = objects.commit_files(1, &[], "trunk", A_TXT);
    // a → (b ∥ c) → m → d: only a and m are choke points.
    let a = objects.commit_files(10, &[&t1], "a", A_TXT);
    let b = objects.commit_files(11, &[&a], "b", A_TXT);
    let c = objects.commit_files(12, &[&a], "c", A_TXT);
    let m = objects.commit_files(13, &[&b, &c], "m", A_TXT);
    let d = objects.commit_files(14, &[&m], "d", A_TXT);
    // p → q → r → s.
    let p = objects.commit_files(30, &[&t1], "p", A_TXT);
    let q = objects.commit_files(31, &[&p], "q", A_TXT);
    let r = objects.commit_files(32, &[&q], "r", A_TXT);
    let s = objects.commit_files(33, &[&r], "s", A_TXT);
    f.push(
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
            &[],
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
                &[],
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
            &[],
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
            &[],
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
            &[],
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
            &[],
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
            &[],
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
    let (status, _) = f.rest(&f.alice, "POST", "proposals", &[], Some(json!({ "title": "Linear", "source": { "bookmark": "linear" }, "cuts": [change(31)] })))
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let mut objects = Objects::new();
    let r2 = objects.commit_files(32, &[&p], "q and r", A_TXT);
    let s2 = objects.commit_files(33, &[&r2], "s", A_TXT);
    f.push(objects, vec![update("linear", Some(&s), Some(&s2))])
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
    let t1 = objects.commit_files(1, &[], "trunk", A_TXT);
    f.push(objects, vec![update("main", None, Some(&t1))]).await;
    let mut objects = Objects::new();
    let e = objects.commit_files(20, &[&t1], "e", A_TXT);
    let pack = f.upload(objects).await;
    let source = json!({ "anonymous": { "head_commit_id": hex::encode(&e), "packs": [pack] } });
    let (status, detail) = f
        .rest(
            &f.alice,
            "POST",
            "proposals",
            &[],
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
            &[],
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
            &[],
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
            &[],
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
            &[],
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
            &[],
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
    let t1 = objects.commit_files(1, &[], "trunk", A_TXT);
    let a = objects.commit_files(10, &[&t1], "a", A_TXT);
    f.push(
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
            &[],
            Some(json!({ "title": "Feature", "source": { "bookmark": "feature" } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let mut objects = Objects::new();
    let b = objects.commit_files(11, &[&a], "b", A_TXT);
    f.push(objects, vec![update("feature", Some(&a), Some(&b))])
        .await;
    let mut objects = Objects::new();
    let c = objects.commit_files(12, &[&b], "c", A_TXT);
    f.push(objects, vec![update("feature", Some(&b), Some(&c))])
        .await;
    let ids = |revisions: Vec<proposal_revision::Model>| -> Vec<(i32, i64, String)> {
        revisions
            .into_iter()
            .map(|revision| (revision.version, revision.op_seq, revision.head_commit_id))
            .collect()
    };
    let before = ids(f.revisions(1).await);
    assert_eq!(before.len(), 3);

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

/// An index run that has to write while someone else does waits for its turn, although it reads the
/// queue first.
#[tokio::test]
async fn the_indexer_waits_for_another_writer() {
    let f = Fixture::new().await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", A_TXT);
    f.push(objects, vec![update("main", None, Some(&t1))]).await;
    let project = f.project().await;
    project::Entity::update_many()
        .col_expr(project::Column::ProposalsOpSeq, Expr::value(0))
        .exec(&f.state.db)
        .await
        .unwrap();
    let other = projects::write_txn(&f.state).await.unwrap();
    let state = f.state.clone();
    let run = tokio::spawn(async move {
        indexer::index_project_with_automation(&state, &project, None, true).await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!run.is_finished());
    other.commit().await.unwrap();
    run.await.unwrap().unwrap();
    assert_eq!(sandbox_jobs(&f).await.len(), 1);
}

/// The database refuses the index of an accepted push for a while. Nobody pushes again.
#[tokio::test]
async fn a_failed_index_run_is_tried_again() {
    let f = Fixture::new().await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", A_TXT);
    let a = objects.commit_files(10, &[&t1], "a", A_TXT);
    let bookmarks = [("main", &t1), ("feature", &a)].map(|(name, id)| update(name, None, Some(id)));
    f.push(objects, bookmarks.to_vec()).await;
    let create = json!({ "title": "Feature", "source": { "bookmark": "feature" } });
    let (status, _) = f
        .rest(&f.alice, "POST", "proposals", &[], Some(create))
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let pool = f.store.storage.pool();
    sqlx::query(
        "CREATE TRIGGER broken BEFORE INSERT ON proposal_revisions
         BEGIN SELECT RAISE(ABORT, 'broken'); END",
    )
    .execute(pool)
    .await
    .unwrap();
    let mut objects = Objects::new();
    let b = objects.commit_files(11, &[&a], "b", A_TXT);
    f.push(objects, vec![update("feature", Some(&a), Some(&b))])
        .await;
    assert_eq!(f.revisions(1).await.len(), 1);
    sqlx::query("DROP TRIGGER broken")
        .execute(pool)
        .await
        .unwrap();
    let recorded = async {
        while f.revisions(1).await.len() < 2 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), recorded)
        .await
        .unwrap();
    let revision = f.revisions(1).await.pop().unwrap();
    assert_eq!(revision.head_commit_id, hex::encode(&b));
    assert_eq!(revision.actor_id.as_ref(), Some(&f.alice.id));
}

/// The sandbox jobs of the store, oldest first, as
/// `kind|job_key|commit|before|proposal_number`.
async fn sandbox_jobs(f: &Fixture) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT kind || '|' || job_key || '|' || commit_id || '|' ||
                coalesce(before_commit, '') || '|' || coalesce(proposal_number, '')
         FROM sandbox_jobs ORDER BY id",
    )
    .fetch_all(f.store.storage.pool())
    .await
    .unwrap()
}

/// Indexes the whole operation log again through `project`, with sandbox CI on.
async fn index_again(state: &AppState, project: &Arc<Project>) {
    project::Entity::update_many()
        .col_expr(project::Column::ProposalsOpSeq, Expr::value(0))
        .exec(&state.db)
        .await
        .unwrap();
    indexer::index_project_with_automation(state, project, None, true)
        .await
        .unwrap();
}

/// The server stops between a push to trunk and its index. No proposal needs a look, and only remote
/// runners take jobs.
#[tokio::test]
async fn a_start_queues_the_trunk_job_that_a_stop_lost_for_a_remote_runner() {
    let f = Fixture::new().await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", A_TXT);
    f.push(objects, vec![update("main", None, Some(&t1))]).await;
    assert_eq!(sandbox_jobs(&f).await, Vec::<String>::new());
    // As if nothing had been indexed yet.
    project::Entity::update_many()
        .col_expr(project::Column::ProposalsOpSeq, Expr::value(0))
        .exec(&f.state.db)
        .await
        .unwrap();
    let systems = ["x86_64-linux".to_owned()];
    // A shared runner takes jobs because a server admin added it.
    let user = f.dave.user.id.as_str();
    ci_runners::create_runner(&f.state.db, None, "ci", &systems, &[], 1, user)
        .await
        .unwrap();
    indexer::reconcile(&f.state).await.unwrap();
    let jobs = sandbox_jobs(&f).await;
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    assert!(
        jobs[0].starts_with("trunk|") && jobs[0].contains(&hex::encode(&t1)),
        "{jobs:?}"
    );
}

/// The project was loaded before another bookmark became trunk: by a request that waited, or by
/// another server process on the same data.
#[tokio::test]
async fn a_push_to_the_former_trunk_through_a_stale_project_is_no_trunk_job() {
    for other_process in [false, true] {
        let f = Fixture::new().await;
        let mut objects = Objects::new();
        let t1 = objects.commit_files(1, &[], "trunk", A_TXT);
        let bookmarks = ["main", "stable"].map(|name| update(name, None, Some(&t1)));
        f.push(objects, bookmarks.to_vec()).await;
        let state = if other_process {
            f.store.state(Limits::default()).await
        } else {
            f.state.clone()
        };
        let stale = state.registry.get(&f.project_path()).await.unwrap();
        f.set_trunk("stable").await;
        assert_eq!(stale.config.default_bookmark, "main");

        // Anyone may push to `main` now.
        let mut objects = Objects::new();
        let evil = objects.commit_files(2, &[&t1], "evil", A_TXT);
        let context = access::push_context(&state.db, &rows::project_id(&stale), &f.bob.user)
            .await
            .unwrap();
        let request = |objects: Objects, name: &str, new: &Bytes| {
            super::push_request(objects.finish(), vec![update(name, Some(&t1), Some(new))])
        };
        let pushed = push::push(&stale, request(objects, "main", &evil), &context)
            .await
            .unwrap();
        assert!(pushed.accepted, "{pushed:?}");
        let error = push::push(&stale, request(Objects::new(), "stable", &evil), &context)
            .await
            .unwrap_err();
        assert_eq!(error.code, "trunk_push_forbidden");

        index_again(&state, &stale).await;
        let first = format!("trunk|1|{}||", hex::encode(&t1));
        assert_eq!(sandbox_jobs(&f).await, [first], "{other_process}");
    }
}

/// The push is indexed late: an earlier attempt failed, or the server stopped before it.
#[tokio::test]
async fn a_push_to_a_later_trunk_is_no_trunk_job() {
    let f = Fixture::new().await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", A_TXT);
    f.push(objects, vec![update("main", None, Some(&t1))]).await;
    let mut objects = Objects::new();
    let docs = objects.commit_files(2, &[&t1], "docs", A_TXT);
    let request = super::push_request(objects.finish(), vec![update("docs", None, Some(&docs))]);
    let pushed = f.push_as(&f.bob, request).await;
    assert!(pushed.accepted, "{pushed:?}");
    f.set_trunk("docs").await;
    let mut objects = Objects::new();
    let next = objects.commit_files(3, &[&docs], "next", A_TXT);
    let next_op = f
        .push(objects, vec![update("docs", Some(&docs), Some(&next))])
        .await
        .op_seq;

    index_again(&f.state, &f.project().await).await;
    let [t1, docs, next] = [&t1, &docs, &next].map(hex::encode);
    assert_eq!(
        sandbox_jobs(&f).await,
        [
            format!("trunk|1|{t1}||"),
            format!("trunk|{next_op}|{next}|{docs}|"),
        ]
    );
}

#[tokio::test]
async fn the_indexer_queues_sandbox_jobs_for_accepted_moves() {
    let f = Fixture::new().await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", A_TXT);
    let c = objects.commit_files(10, &[&t1], "c", A_TXT);
    f.push(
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
    let e = objects.commit_files(20, &[&t1], "e", A_TXT);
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
            format!("eval|fetch-v1:{0}|{0}||2", hex::encode(&e)),
        ]
    );

    // A pushed head queues the next version; a head that returns to an earlier commit (A→B→A)
    // still queues a fresh check, because the key is the revision version, not the commit. Its
    // evaluation would not differ, so it is not queued again.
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
    let g = objects.commit_files(31, &[&e], "g", A_TXT);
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
            format!("eval|fetch-v1:{0}|{0}||2", hex::encode(&e)),
            format!("proposal|{pid}:2|{}|{t1_hex}|2", hex::encode(&g)),
            format!("eval|fetch-v1:{0}|{0}||2", hex::encode(&g)),
            format!("proposal|{pid}:3|{}|{t1_hex}|2", hex::encode(&e)),
        ]
    );

    // A rejected push writes no operation; an unchanged one writes none either, so neither
    // queues a job.
    let rejected = f
        .push_as(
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
        .push_as(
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
    assert_eq!(sandbox_jobs(&f).await.len(), 6);

    // A later trunk move queues the exact old and new commit IDs.
    let mut objects = Objects::new();
    let t2 = objects.commit_files(30, &[&t1], "trunk 2", A_TXT);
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
    assert_eq!(jobs.len(), 6);

    // Without sandbox CI (the test harness default) no job is queued, though the revision is
    // still recorded.
    let mut objects = Objects::new();
    let h = objects.commit_files(32, &[&e], "h", A_TXT);
    assert!(push_proposal(&project, objects, &e, &h).await.accepted);
    indexer::index_project(&f.state, &project, None)
        .await
        .unwrap();
    assert_eq!(f.revisions(2).await.last().unwrap().version, 4);
    assert_eq!(sandbox_jobs(&f).await.len(), 7);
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
    let t1 = objects.commit_files(1, &[], "trunk", A_TXT);
    let a = objects.commit_files(10, &[&t1], "a", A_TXT);
    let a2 = objects.commit_files(11, &[&t1], "a2", A_TXT);
    f.push(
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
            &[],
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
            &[],
            Some(json!({ "state": "closed" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    f.push(Objects::new(), vec![update("feature", Some(&a), Some(&a2))])
        .await;
    assert!(pinned(&project, &a) && pinned(&project, &t1));

    // An anonymous proposal whose `pr-N` was deleted by a close that never committed its rows
    // closes when the indexer next runs.
    let mut objects = Objects::new();
    let e = objects.commit_files(20, &[&t1], "e", A_TXT);
    let pack = f.upload(objects).await;
    let source = json!({ "anonymous": { "head_commit_id": hex::encode(&e), "packs": [pack] } });
    let (status, detail) = f
        .rest(
            &f.alice,
            "POST",
            "proposals",
            &[],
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
            &[],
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
    let t1 = objects.commit_files(1, &[], "trunk", A_TXT);
    f.push(objects, vec![update("main", None, Some(&t1))]).await;
    let project = f.project().await;
    // `pr-1` without a proposal: a create whose rows were deleted after its ref published.
    let mut objects = Objects::new();
    let orphan = objects.commit_files(20, &[&t1], "orphan", A_TXT);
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
            &[],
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
    let t1 = objects.commit_files(1, &[], "trunk", A_TXT);
    let a = objects.commit_files(10, &[&t1], "a", A_TXT);
    f.push(
        objects,
        vec![
            update("main", None, Some(&t1)),
            update("feature", None, Some(&a)),
        ],
    )
    .await;
    let body = json!({ "title": "Feature", "source": { "bookmark": "feature" } });
    let (one, two) = tokio::join!(
        f.rest(&f.alice, "POST", "proposals", &[], Some(body.clone())),
        f.rest(&f.bob, "POST", "proposals", &[], Some(body)),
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
            &[],
            Some(json!({ "replaces": change(10) })),
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::NOT_FOUND, "cut_not_found"),
        "{body}"
    );
}

/// Inserts open issue `#scoped_id` of the project.
async fn insert_issue(f: &Fixture, scoped_id: i32) {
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
    issue::ActiveModel {
        id: Set(IssueId::new()),
        work_item_id: Set(work_item_id),
        author_id: Set(f.alice.id.clone()),
        issue_type_id: Set(None),
        name: Set(format!("Issue {scoped_id}")),
        body: Set(String::new()),
        form_values: Set(None),
        answer_comment_id: Set(None),
        state: Set(IssueState::Open),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(&f.state.db)
    .await
    .unwrap();
}

/// The numbers of the issues a proposal detail lists.
fn issue_numbers(detail: &Value) -> Vec<i64> {
    detail["issues"]
        .as_array()
        .unwrap()
        .iter()
        .map(|issue| issue["number"].as_i64().unwrap())
        .collect()
}

#[tokio::test]
async fn patch_edits_the_issues_a_proposal_closes() {
    let f = Fixture::new().await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", A_TXT);
    let a = objects.commit_files(10, &[&t1], "a", A_TXT);
    f.push(
        objects,
        vec![
            update("main", None, Some(&t1)),
            update("feature", None, Some(&a)),
        ],
    )
    .await;
    insert_issue(&f, 1).await;
    insert_issue(&f, 2).await;

    let create = json!({ "title": "Feature", "source": { "bookmark": "feature" } });
    let (status, detail) = f
        .rest(&f.alice, "POST", "proposals", &[], Some(create))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{detail}");
    assert_eq!(issue_numbers(&detail), [0; 0]);
    let resource = format!("proposals/{}", detail["proposal"]["number"]);
    let patch = |body: Value| f.rest(&f.alice, "PATCH", &resource, &[], Some(body));

    for (closes, expected) in [
        (json!([1, 2]), vec![1, 2]),
        (json!([2]), vec![2]),
        (json!([]), vec![]),
    ] {
        let (status, detail) = patch(json!({ "closes": closes })).await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        assert_eq!(issue_numbers(&detail), expected);
    }

    // Omitting `closes` keeps the links; an unknown number is `issue_not_found`.
    patch(json!({ "closes": [2] })).await;
    let (status, detail) = patch(json!({ "title": "Renamed" })).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(issue_numbers(&detail), [2]);
    let (status, body) = patch(json!({ "closes": [9] })).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::BAD_REQUEST, "issue_not_found"),
        "{body}"
    );
}

#[tokio::test]
async fn a_new_title_is_one_line_and_an_old_one_stays() {
    let f = Fixture::new().await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", A_TXT);
    let a = objects.commit_files(10, &[&t1], "a", A_TXT);
    f.push(
        objects,
        vec![
            update("main", None, Some(&t1)),
            update("feature", None, Some(&a)),
        ],
    )
    .await;
    let bad = [
        "a\nb",
        "a\r\nb",
        "a\tb",
        "a\u{1b}[2Kb",
        "a\u{85}b",
        "a\u{2028}b",
        "a\u{2029}b",
    ];
    let create = |title: &str| {
        let body = json!({ "title": title, "source": { "bookmark": "feature" } });
        f.rest(&f.alice, "POST", "proposals", &[], Some(body))
    };
    let patch = |body: Value| f.rest(&f.alice, "PATCH", "proposals/1", &[], Some(body));
    for title in bad {
        let (status, body) = create(title).await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::BAD_REQUEST, "bad_title"),
            "{title:?}"
        );
        assert!(
            body["message"].as_str().unwrap().contains("line breaks"),
            "{body}"
        );
    }
    // Whitespace around the title doesn't matter.
    let (status, detail) = create(" שלום 🎉\n").await;
    assert_eq!(status, StatusCode::CREATED, "{detail}");
    assert_eq!(detail["proposal"]["title"], "שלום 🎉");
    for title in bad {
        let (status, body) = patch(json!({ "title": title })).await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::BAD_REQUEST, "bad_title"),
            "{title:?}"
        );
    }

    // A title from before this rule shows, and an edit that sends it back keeps it.
    let row = f.row(1).await.unwrap();
    proposal::ActiveModel {
        id: Set(row.proposal.id),
        name: Set("Old\ntitle".to_owned()),
        ..Default::default()
    }
    .update(&f.state.db)
    .await
    .unwrap();
    assert_eq!(f.detail(1).await["proposal"]["title"], "Old\ntitle");
    let (status, detail) = patch(json!({ "title": "Old\ntitle", "body": "New" })).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["proposal"]["title"], "Old\ntitle");
    assert_eq!(detail["body"], "New");
}

/// Whoever creates a proposal may leave at any moment: it is there with its ref and revision, or not
/// at all.
#[tokio::test]
async fn a_create_whose_client_leaves_is_finished_or_never_started() {
    let f = Fixture::new().await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", A_TXT);
    let a = objects.commit_files(10, &[&t1], "a", &[("a.txt", "b\n")]);
    let bookmarks = [("main", &t1), ("a", &a)].map(|(name, id)| update(name, None, Some(id)));
    f.push(objects, bookmarks.to_vec()).await;
    let project_id = rows::project_id(&*f.project().await);
    let path = f.project_path();
    for wait in 0..12 {
        let input = service::CreateProposal {
            title: format!("after {wait}"),
            body: String::new(),
            to_bookmark: None,
            draft: false,
            cuts: Vec::new(),
            closes: Vec::new(),
            source: service::ProposalSource::Anonymous(service::AnonymousSource {
                head_commit_id: hex::encode(&a),
                packs: Vec::new(),
            }),
        };
        let create = service::create(&f.state, &f.alice.user, &path, input);
        let _ = tokio::time::timeout(Duration::from_millis(4 * wait), create).await;
    }
    // Every one that started has the lock before this does.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let _guard = indexer::lock(&project_id).await;
    let active = rows::active(&f.state.db, &project_id).await.unwrap();
    assert!(!active.is_empty());
    let refs = f.view().await.proposals;
    assert_eq!(refs.len(), active.len());
    for row in active {
        assert_eq!(f.revisions(row.number.into()).await.len(), 1);
    }
}

/// What is left of a create that stopped before its ref goes with the next index run.
#[tokio::test]
async fn the_indexer_deletes_a_proposal_that_never_got_its_ref() {
    let f = Fixture::new().await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", A_TXT);
    f.push(objects, vec![update("main", None, Some(&t1))]).await;
    insert_anonymous(&f, 5).await;
    let mut objects = Objects::new();
    let t2 = objects.commit_files(2, &[&t1], "trunk 2", A_TXT);
    f.push(objects, vec![update("main", Some(&t1), Some(&t2))])
        .await;
    assert!(f.row(5).await.is_none());
}

#[tokio::test]
async fn limits_of_titles_descriptions_and_offsets() {
    let f = Fixture::new().await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", A_TXT);
    let a = objects.commit_files(10, &[&t1], "a", &[("a.txt", "b\n")]);
    let bookmarks = [("main", &t1), ("a", &a)].map(|(name, id)| update(name, None, Some(id)));
    f.push(objects, bookmarks.to_vec()).await;
    let create = async |title: usize, body: usize| {
        let source = json!({ "bookmark": "a" });
        let input =
            json!({ "title": "é".repeat(title), "body": "b".repeat(body), "source": source });
        let (status, body) = f
            .rest(&f.alice, "POST", "proposals", &[], Some(input))
            .await;
        (status, body["code"].as_str().map(str::to_owned))
    };
    let refused = |code: &str| (StatusCode::BAD_REQUEST, Some(code.to_owned()));
    assert_eq!(create(201, 0).await, refused("bad_title"));
    assert_eq!(create(1, 65_537).await, refused("bad_body"));
    assert_eq!(create(200, 65_536).await.0, StatusCode::CREATED);
    for offset in ["9223372036854775808", "18446744073709551615"] {
        let query = [("offset", offset)];
        let (status, body) = f.rest(&f.alice, "GET", "proposals", &query, None).await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::BAD_REQUEST, "bad_parameter")
        );
    }
}

/// Two users edit a proposal in forms that they opened at the same time.
#[tokio::test]
async fn an_edit_form_changes_only_what_its_user_changed() {
    let f = Fixture::new().await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", A_TXT);
    let a = objects.commit_files(10, &[&t1], "a", &[("a.txt", "b\n")]);
    let bookmarks = [("main", &t1), ("a", &a)].map(|(name, id)| update(name, None, Some(id)));
    f.push(objects, bookmarks.to_vec()).await;
    let input = json!({ "title": "Old", "body": "one\ntwo", "source": { "bookmark": "a" } });
    let created = f.rest(&f.alice, "POST", "proposals", &[], Some(input));
    assert_eq!(created.await.0, StatusCode::CREATED);
    let path = f.project_path();
    let save = async |by: &super::TestUser, title: &str, body: &str| {
        let patch = service::ProposalPatch {
            title: Some(title.into()),
            body: Some(body.into()),
            state: None,
            reopen: false,
            closes: Some(Vec::new()),
            opened: Some(service::OpenedProposal {
                title: "Old".into(),
                body: "one\ntwo".into(),
                closes: Vec::new(),
            }),
        };
        service::update(&f.state, &by.user, &path, 1, patch).await
    };
    let (title, body) = tokio::join!(
        save(&f.alice, "New", "one\r\ntwo"),
        save(&f.dave, "Old", "three")
    );
    title.unwrap();
    body.unwrap();
    let detail = f.detail(1).await;
    assert_eq!(detail["proposal"]["title"], "New");
    assert_eq!(detail["body"], "three");
    assert_eq!(
        save(&f.dave, "Newer", "one\ntwo").await.unwrap_err().code,
        "stale_state"
    );
}
