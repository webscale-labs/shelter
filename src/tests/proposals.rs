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
    QueryOrder,
};
use serde_json::{Value, json};
use shelter_proto::pb;
use shelter_proto::pb::ref_update_result::Outcome;
use shelter_testing::assert_contains;
use treat::assets::sqlx;
use treat::axum::http::StatusCode;
use treat::search::SnippetPart;

use super::Answer as _;
use super::fixture::ProjectFixture;
use super::objects::{Objects, change};
use super::visibility::insert_issue;
use super::{TestUser, code, server_publish, update};
use crate::AppState;
use crate::server::ci_runners;
use crate::server::db::write_txn;
use crate::server::entities::{
    project, proposal, proposal_event, proposal_merge_group, proposal_revision, work_item,
};
use crate::server::enums::{
    ProposalEventKind, ProposalGroupState, ProposalSourceKind, ProposalState, WorkItemKind,
};
use crate::server::project::{Limits, Project};
use crate::server::proposals::access;
use crate::server::proposals::indexer;
use crate::server::proposals::rows;
use crate::server::proposals::service::{self, ProposalFilter};
use crate::server::push;
use crate::server::storage::ProjectPath;
use crate::server::typeid::{ProposalId, ProposalMergeGroupId, WorkItemId};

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
        let resource = format!("proposals/{number}");
        self.get(&self.alice, &resource).await.ok()
    }

    /// The events of `kind` of proposal `#number`, oldest first.
    async fn events(&self, number: i64, kind: ProposalEventKind) -> Vec<proposal_event::Model> {
        let row = self.row(number).await.unwrap();
        proposal_event::Entity::find()
            .filter(proposal_event::Column::ProposalId.eq(row.proposal.id))
            .filter(proposal_event::Column::Kind.eq(kind))
            .order_by_asc(proposal_event::Column::CreatedAt)
            .all(&self.state.db)
            .await
            .unwrap()
    }

    /// The first commit on `main`, and one more on `feature`.
    async fn push_feature(&self) -> (Bytes, Bytes) {
        let (mut objects, t1) = Objects::trunk(A_TXT);
        let a = objects.commit_files(10, &[&t1], "a", A_TXT);
        self.push_new(objects, &[("main", &t1), ("feature", &a)])
            .await;
        (t1, a)
    }
}

/// Indexes the operation log up to now, with sandbox CI on.
async fn index(state: &AppState, project: &Arc<Project>) {
    indexer::index_project_with_automation(state, project, None, true)
        .await
        .unwrap();
}

/// Lets the next index run start with the first operation.
async fn forget_index(state: &AppState) {
    project::Entity::update_many()
        .col_expr(project::Column::ProposalsOpSeq, Expr::value(0))
        .exec(&state.db)
        .await
        .unwrap();
}

/// Publishes `request`, which must be accepted.
async fn publish(project: &Project, request: push::Publish<'_>) -> pb::PushResponse {
    let published = push::publish(project, request).await.unwrap();
    assert!(published.accepted, "{published:?}");
    published
}

/// The resource of the cut after the change of `seed` in proposal `#1`.
fn cut(seed: u8) -> String {
    format!("proposals/1/cuts/{}", change(seed))
}

#[tokio::test]
async fn bookmark_and_anonymous_proposals_record_revisions_and_guard_pushes() {
    let f = Fixture::new().await;
    let (mut objects, t1) = Objects::trunk(A_TXT);
    let a = objects.commit_files(10, &[&t1], "a\n\nbody", A_TXT);
    let b = objects.commit_files(11, &[&a], "b", A_TXT);
    let c = objects.commit_files(12, &[&b], "c", A_TXT);
    f.push_new(objects, &[("main", &t1), ("feature", &c), ("landed", &t1)])
        .await;

    // Nothing is written for an invalid create.
    let create = |source: Value, cuts: Vec<String>| json!({ "title": " Feature ", "body": "Adds it", "source": source, "cuts": cuts });
    for (bookmark, cuts, status, code) in [
        (
            "feature",
            vec![change(12)],
            StatusCode::BAD_REQUEST,
            "bad_cut",
        ),
        ("landed", vec![], StatusCode::BAD_REQUEST, "empty_proposal"),
        (
            "missing",
            vec![],
            StatusCode::NOT_FOUND,
            "bookmark_not_found",
        ),
    ] {
        let body = create(json!({ "bookmark": bookmark }), cuts);
        f.post(&f.alice, "proposals", body)
            .await
            .refused(status, code);
    }
    assert!(f.row(1).await.is_none());

    // A bookmark proposal: revision 1 from the current view.
    let detail = f
        .propose(
            &f.alice,
            create(json!({ "bookmark": "feature" }), vec![change(11)]),
        )
        .await;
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
    f.post(
        &f.bob,
        "proposals",
        create(json!({ "bookmark": "feature" }), vec![]),
    )
    .await
    .refused(StatusCode::CONFLICT, "proposal_exists");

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
    let source = f.anonymous(objects, &e).await;
    f.post(&f.alice, "proposals", create(source, vec![]))
        .await
        .refused(StatusCode::BAD_REQUEST, "unrelated_commits");

    // An anonymous proposal from an uploaded pack.
    let mut objects = Objects::new();
    let e = objects.commit_files(20, &[&t1], "e", A_TXT);
    let g = objects.commit_files(21, &[&e], "g", A_TXT);
    let anonymous = f.anonymous(objects, &g).await;
    let cuts = vec![change(20)];
    let detail = f.propose(&f.alice, create(anonymous, cuts)).await;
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
    let response = f.push_as(&f.bob, to_h()).await;
    assert!(!response.accepted);
    let outcome = response.results[0].outcome();
    assert_eq!(outcome, Outcome::Invalid, "{response:?}");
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
    let closed = f.events(1, ProposalEventKind::StateChanged).await;
    assert_eq!(closed.len(), 1);

    // Lists filter by state, author, and source ref.
    let list = async |caller: &TestUser, filter: &str| {
        let page = f.get(caller, &format!("proposals?{filter}")).await.ok();
        (numbers(&page["proposals"]), page["more"].clone())
    };
    assert_eq!(list(&f.bob, "state=open").await, (vec![2], json!(false)));
    let (first, more) = list(&f.bob, "author=alice&limit=1").await;
    assert_eq!((first.len(), more), (1, json!(true)));
    assert_eq!(list(&f.bob, "source_ref=feature").await.0, [1]);
    assert_eq!(list(&f.bob, "author=bob").await.0, [0; 0]);
    // `@me` names the caller.
    let (mine, _) = list(&f.alice, "author=%40me").await;
    assert_eq!(mine, list(&f.bob, "author=alice").await.0);
    assert!(!mine.is_empty());
    assert_eq!(list(&f.bob, "author=%40me").await.0, [0; 0]);
    f.get(&f.bob, "proposals/9")
        .await
        .refused(StatusCode::NOT_FOUND, "proposal_not_found");

    f.patch(
        &f.alice,
        "proposals/2",
        json!({"title": "Anonymous proposal", "body": "The feature rollout"}),
    )
    .await
    .ok();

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
    let search = async |edit: fn(&mut ProposalFilter)| {
        let mut filter = ProposalFilter {
            search: Some("feat".into()),
            limit: Some(1),
            ..Default::default()
        };
        edit(&mut filter);
        let page = service::list(&f.state, &f.bob, &path, filter).await;
        page.unwrap()
    };
    let page = search(|_| {}).await;
    assert_eq!(page.proposals[0].number, 1);
    assert!(page.more);
    let hit = |parts: &[SnippetPart], text: &str| {
        let mut matched = parts.iter().filter(|part| part.matched);
        matched.any(|part| part.text == text)
    };
    let snippet = page.proposals[0].snippet.as_ref().unwrap();
    assert!(hit(&snippet.title, "Feature"));
    let page = search(|filter| filter.offset = 1).await;
    assert_eq!(page.proposals[0].number, 2);
    assert!(!page.more);
    let snippet = page.proposals[0].snippet.as_ref().unwrap();
    assert!(hit(&snippet.body, "feature"));

    let page = search(|filter| {
        filter.search = Some("\"feature rollout\"".into());
        filter.state = Some(ProposalState::Open);
        filter.source_ref = Some("pr-2".into());
        filter.author = Some("alice".into());
    })
    .await;
    assert_eq!(page.proposals[0].number, 2);
    assert!(!page.more);
    let page = search(|filter| filter.state = Some(ProposalState::Open)).await;
    assert_eq!(page.proposals[0].number, 2);
    let page = search(|filter| filter.search = Some("#2".into())).await;
    assert_eq!(page.proposals[0].number, 2);
    assert!(page.proposals[0].snippet.is_none());
    let page = search(|filter| filter.ready_only = true).await;
    assert!(page.proposals.is_empty());
    assert!(!page.more);
}

#[tokio::test]
async fn cut_points_validate_and_reconcile_after_a_squash() {
    let f = Fixture::new().await;
    let (mut objects, t1) = Objects::trunk(A_TXT);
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
    f.push_new(objects, &[("main", &t1), ("diamond", &d), ("linear", &s)])
        .await;
    f.propose(
        &f.alice,
        json!({ "title": "Diamond", "source": { "bookmark": "diamond" } }),
    )
    .await;

    for (seed, problem) in [(11, "a parallel branch"), (14, "head"), (40, "not in")] {
        let body = f
            .put(&f.alice, &cut(seed))
            .await
            .refused(StatusCode::BAD_REQUEST, "bad_cut");
        assert_contains(body["message"].as_str().unwrap(), problem);
    }
    f.put(&f.bob, &cut(10))
        .await
        .refused(StatusCode::FORBIDDEN, "not_allowed");
    let detail = f.put(&f.alice, &cut(10)).await.ok();
    assert_eq!(detail["groups"][0]["change_ids"], json!([change(10)]));
    assert_eq!(detail["groups"].as_array().unwrap().len(), 2);
    let replaces = Some(json!({ "replaces": change(10) }));
    let moved = f.rest(&f.alice, "PUT", &cut(13), &[], replaces).await;
    let group = &moved.ok()["groups"][0];
    assert_eq!(group["boundary_change_id"], change(13));
    assert_eq!(group["change_ids"].as_array().unwrap().len(), 4);
    let detail = f.remove(&f.alice, &cut(13)).await.ok();
    assert_eq!(detail["groups"].as_array().unwrap().len(), 1);
    f.remove(&f.alice, &cut(13))
        .await
        .refused(StatusCode::NOT_FOUND, "cut_not_found");
    let row = f.row(1).await.unwrap();
    let events = proposal_event::Entity::find()
        .filter(proposal_event::Column::ProposalId.eq(row.proposal.id))
        .count(&f.state.db);
    assert_eq!(events.await.unwrap(), 3);
    for kind in [
        ProposalEventKind::CutAdded,
        ProposalEventKind::CutMoved,
        ProposalEventKind::CutRemoved,
    ] {
        assert_eq!(f.events(1, kind).await.len(), 1, "{kind:?}");
    }

    // Squashing q into r breaks the cut at q, which snaps to p.
    f.propose(
        &f.alice,
        json!({ "title": "Linear", "source": { "bookmark": "linear" }, "cuts": [change(31)] }),
    )
    .await;
    let mut objects = Objects::new();
    let r2 = objects.commit_files(32, &[&p], "q and r", A_TXT);
    let s2 = objects.commit_files(33, &[&r2], "s", A_TXT);
    f.push_move(objects, "linear", &s, &s2).await;
    let detail = f.detail(2).await;
    assert_eq!(detail["proposal"]["revision"], 2);
    assert_eq!(detail["groups"][0]["boundary_change_id"], change(30));
    assert_eq!(detail["groups"][0]["change_ids"], json!([change(30)]));
    let reconciled = f.events(2, ProposalEventKind::CutReconciled).await;
    assert_eq!(reconciled.len(), 1);
    assert_eq!(
        reconciled[0].payload,
        Some(json!({ "from": change(31), "to": change(30), "version": 2 }))
    );
}

#[tokio::test]
async fn closing_deletes_the_anonymous_ref_and_reopening_recreates_it() {
    let f = Fixture::new().await;
    let t1 = f.push_files(A_TXT).await;
    let mut objects = Objects::new();
    let e = objects.commit_files(20, &[&t1], "e", A_TXT);
    let source = f.anonymous(objects, &e).await;
    let create = json!({ "title": "Anon", "source": source, "draft": true });
    let detail = f.propose(&f.alice, create).await;
    assert_eq!(detail["proposal"]["state"], "draft");
    assert_eq!(detail["groups"][0]["gates"]["draft"], true);

    f.patch(&f.bob, "proposals/1", json!({ "state": "closed" }))
        .await
        .refused(StatusCode::FORBIDDEN, "not_allowed");
    let detail = f
        .patch(
            &f.alice,
            "proposals/1",
            json!({ "state": "closed", "title": "Closed" }),
        )
        .await
        .ok();
    assert_eq!(detail["proposal"]["state"], "closed");
    assert_eq!(detail["proposal"]["title"], "Closed");
    assert!(f.view().await.proposals.is_empty());
    assert!(f.project().await.pinned_commits().contains(&e));
    f.put(&f.alice, &cut(20))
        .await
        .refused(StatusCode::CONFLICT, "proposal_closed");

    let detail = f
        .patch(&f.alice, "proposals/1", json!({ "state": "open" }))
        .await
        .ok();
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
    f.patch(&f.alice, "proposals/1", json!({ "state": "merged" }))
        .await
        .refused(StatusCode::BAD_REQUEST, "bad_state");
    let changes = f.events(1, ProposalEventKind::StateChanged).await;
    assert_eq!(changes.len(), 2);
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
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&f.state.db)
    .await
    .unwrap();
    proposal_merge_group::ActiveModel {
        id: Set(ProposalMergeGroupId::new()),
        proposal_id: Set(proposal.id.clone()),
        state: Set(ProposalGroupState::Open),
        created_at: Set(now),
        ..Default::default()
    }
    .insert(&f.state.db)
    .await
    .unwrap();
    proposal
}

#[tokio::test]
async fn the_indexer_is_idempotent_and_recovers_crashed_creates() {
    let f = Fixture::new().await;
    let (t1, a) = f.push_feature().await;
    f.propose_feature().await;
    let b = f.commit_on("feature", &a, 11, "b", A_TXT).await;
    f.commit_on("feature", &b, 12, "c", A_TXT).await;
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
    let index = async || {
        let indexed = indexer::index_project(&f.state, &project, None).await;
        indexed.unwrap();
    };
    index().await;
    index().await;
    forget_index(&f.state).await;
    index().await;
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
    let request = server_publish(pb::RefKind::Proposal, update("pr-6", None, Some(&b)));
    let published = publish(&project, request).await;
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
    f.push_files(A_TXT).await;
    let project = f.project().await;
    forget_index(&f.state).await;
    let other = write_txn(&f.state.db).await.unwrap();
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
    let (_, a) = f.push_feature().await;
    f.propose_feature().await;
    super::refuse(&f.state.db, "INSERT ON proposal_revisions").await;
    let b = f.commit_on("feature", &a, 11, "b", A_TXT).await;
    assert_eq!(f.revisions(1).await.len(), 1);
    super::accept(&f.state.db).await;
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

/// The server stops between a push to trunk and its index. No proposal needs a look, and only remote
/// runners take jobs.
#[tokio::test]
async fn a_start_queues_the_trunk_job_that_a_stop_lost_for_a_remote_runner() {
    let f = Fixture::new().await;
    let t1 = f.push_files(A_TXT).await;
    assert_eq!(sandbox_jobs(&f).await, Vec::<String>::new());
    // As if nothing had been indexed yet.
    forget_index(&f.state).await;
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
        let (objects, t1) = Objects::trunk(A_TXT);
        f.push_new(objects, &[("main", &t1), ("stable", &t1)]).await;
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

        forget_index(&state).await;
        index(&state, &stale).await;
        let first = format!("trunk|1|{}||", hex::encode(&t1));
        assert_eq!(sandbox_jobs(&f).await, [first], "{other_process}");
    }
}

/// The push is indexed late: an earlier attempt failed, or the server stopped before it.
#[tokio::test]
async fn a_push_to_a_later_trunk_is_no_trunk_job() {
    let f = Fixture::new().await;
    let t1 = f.push_files(A_TXT).await;
    let mut objects = Objects::new();
    let docs = objects.commit_files(2, &[&t1], "docs", A_TXT);
    let request = super::push_request(objects.finish(), vec![update("docs", None, Some(&docs))]);
    let pushed = f.push_as(&f.bob, request).await;
    assert!(pushed.accepted, "{pushed:?}");
    f.set_trunk("docs").await;
    let mut objects = Objects::new();
    let next = objects.commit_files(3, &[&docs], "next", A_TXT);
    let next_op = f.push_move(objects, "docs", &docs, &next).await.op_seq;

    forget_index(&f.state).await;
    index(&f.state, &f.project().await).await;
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
    let (mut objects, t1) = Objects::trunk(A_TXT);
    let c = objects.commit_files(10, &[&t1], "c", A_TXT);
    f.push_new(objects, &[("main", &t1), ("feature", &c)]).await;
    let project = f.project().await;
    let t1_hex = hex::encode(&t1);

    // A project without proposals still walks its backlog when sandbox CI is configured, so the
    // default bookmark's move queues one trunk job with the exact old (none: created) and new
    // commit IDs.
    forget_index(&f.state).await;
    index(&f.state, &project).await;
    assert_eq!(sandbox_jobs(&f).await, [format!("trunk|1|{t1_hex}||")]);

    // An anonymous proposal's first indexed revision is `opened`, so it queues a proposal job
    // keyed by its version.
    let proposal = insert_anonymous(&f, 2).await;
    let pid = proposal.id.as_str().to_owned();
    let mut objects = Objects::new();
    let e = objects.commit_files(20, &[&t1], "e", A_TXT);
    let opened = push::Publish {
        pack: objects.finish(),
        description: "open proposal #2".into(),
        ..server_publish(pb::RefKind::Proposal, update("pr-2", None, Some(&e)))
    };
    publish(&project, opened).await;
    index(&f.state, &project).await;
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
    let push_proposal = async |objects: Objects, from: &Bytes, to: &Bytes| {
        let request = push::Publish {
            pack: objects.finish(),
            ..server_publish(pb::RefKind::Proposal, update("pr-2", Some(from), Some(to)))
        };
        publish(&project, request).await;
    };
    let mut objects = Objects::new();
    let g = objects.commit_files(31, &[&e], "g", A_TXT);
    push_proposal(objects, &e, &g).await;
    index(&f.state, &project).await;
    push_proposal(Objects::new(), &g, &e).await;
    index(&f.state, &project).await;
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
    for (from, to, accepted) in [(&c, &g, false), (&t1, &t1, true)] {
        let request = super::push_request(Bytes::new(), vec![update("main", Some(from), Some(to))]);
        let response = f.push_as(&f.alice, request).await;
        assert_eq!(response.accepted, accepted, "{response:?}");
    }
    index(&f.state, &project).await;
    assert_eq!(sandbox_jobs(&f).await.len(), 6);

    // A later trunk move queues the exact old and new commit IDs.
    let mut objects = Objects::new();
    let t2 = objects.commit_files(30, &[&t1], "trunk 2", A_TXT);
    let request = push::Publish {
        pack: objects.finish(),
        ..server_publish(pb::RefKind::Bookmark, update("main", Some(&t1), Some(&t2)))
    };
    let moved = publish(&project, request).await;
    index(&f.state, &project).await;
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
    push_proposal(objects, &e, &h).await;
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
    let events = f.events(number, ProposalEventKind::StateChanged).await;
    events
        .into_iter()
        .map(|event| event.payload.unwrap_or_default()["reason"].clone())
        .collect()
}

#[tokio::test]
async fn creates_and_closes_pin_and_crashed_closes_and_reopens_converge() {
    let f = Fixture::new().await;
    let (mut objects, t1) = Objects::trunk(A_TXT);
    let a = objects.commit_files(10, &[&t1], "a", A_TXT);
    let a2 = objects.commit_files(11, &[&t1], "a2", A_TXT);
    f.push_new(objects, &[("main", &t1), ("feature", &a), ("spare", &a2)])
        .await;
    let project = f.project().await;
    let index = async || {
        let indexed = indexer::index_project(&f.state, &project, None).await;
        indexed.unwrap();
    };
    let state = async || f.row(2).await.unwrap().proposal.state;

    // A create pins the head and base it recorded; closing a bookmark proposal keeps them
    // pinned, so rewriting the bookmark afterwards loses nothing.
    f.propose_feature().await;
    assert!(pinned(&project, &a) && pinned(&project, &t1));
    f.patch(&f.alice, "proposals/1", json!({ "state": "closed" }))
        .await
        .ok();
    f.push_move(Objects::new(), "feature", &a, &a2).await;
    assert!(pinned(&project, &a) && pinned(&project, &t1));

    // An anonymous proposal whose `pr-N` was deleted by a close that never committed its rows
    // closes when the indexer next runs.
    let mut objects = Objects::new();
    let e = objects.commit_files(20, &[&t1], "e", A_TXT);
    let source = f.anonymous(objects, &e).await;
    let detail = f
        .propose(&f.alice, json!({ "title": "Anon", "source": source }))
        .await;
    assert_eq!(detail["proposal"]["source_ref"], "pr-2");
    let deleted = push::Publish {
        description: "close proposal #2".into(),
        client: "shelter-server".into(),
        ..server_publish(pb::RefKind::Proposal, update("pr-2", Some(&e), None))
    };
    publish(&project, deleted).await;
    assert_eq!(state().await, ProposalState::Open);
    index().await;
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
    index().await;
    assert_eq!(state().await, ProposalState::Closed);

    // A real reopen brings `pr-2` back at the recorded head, and stays open.
    let detail = f
        .patch(&f.alice, "proposals/2", json!({ "state": "open" }))
        .await
        .ok();
    assert_eq!(detail["proposal"]["state"], "open");
    index().await;
    assert_eq!(state().await, ProposalState::Open);
    let view = f.view().await;
    assert_eq!(
        rows::view_target(&view, pb::RefKind::Proposal, "pr-2").and_then(pb::RefTarget::as_normal),
        Some(&e)
    );
}

#[tokio::test]
async fn creates_skip_orphaned_proposal_refs_and_startup_deletes_them() {
    let f = Fixture::new().await;
    let t1 = f.push_files(A_TXT).await;
    let project = f.project().await;
    // `pr-1` without a proposal: a create whose rows were deleted after its ref published.
    let mut objects = Objects::new();
    let orphan = objects.commit_files(20, &[&t1], "orphan", A_TXT);
    let request = push::Publish {
        packs: vec![f.upload(objects).await],
        description: "open proposal #1".into(),
        client: "shelter-server".into(),
        ..server_publish(pb::RefKind::Proposal, update("pr-1", None, Some(&orphan)))
    };
    publish(&project, request).await;

    // A new anonymous proposal with the same head does not inherit `pr-1`.
    let source = json!({ "anonymous": { "head_commit_id": hex::encode(&orphan), "packs": [] } });
    let detail = f
        .propose(&f.alice, json!({ "title": "Anon", "source": source }))
        .await;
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
    f.push_feature().await;
    let body = json!({ "title": "Feature", "source": { "bookmark": "feature" } });
    let (one, two) = tokio::join!(
        f.post(&f.alice, "proposals", body.clone()),
        f.post(&f.bob, "proposals", body),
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
    let replaces = Some(json!({ "replaces": change(10) }));
    f.rest(author, "PUT", &cut(10), &[], replaces)
        .await
        .refused(StatusCode::NOT_FOUND, "cut_not_found");
}

/// The numbers of the issues or proposals in a list.
fn numbers(items: &Value) -> Vec<i64> {
    let items = items.as_array().unwrap().iter();
    items.map(|item| item["number"].as_i64().unwrap()).collect()
}

#[tokio::test]
async fn patch_edits_the_issues_a_proposal_closes() {
    let f = Fixture::new().await;
    f.push_feature().await;
    let project = rows::project_id(&*f.project().await);
    // They are #50 and #51.
    for name in ["One", "Two"] {
        insert_issue(&f.state, &project, &f.alice.id, name).await;
    }

    let detail = f.propose_feature().await;
    assert_eq!(numbers(&detail["issues"]), [0; 0]);
    let resource = format!("proposals/{}", detail["proposal"]["number"]);
    let patch = |body: Value| f.patch(&f.alice, &resource, body);

    for (closes, expected) in [
        (json!([50, 51]), vec![50, 51]),
        (json!([51]), vec![51]),
        (json!([]), vec![]),
    ] {
        let detail = patch(json!({ "closes": closes })).await.ok();
        assert_eq!(numbers(&detail["issues"]), expected);
    }

    // Omitting `closes` keeps the links; an unknown number is `issue_not_found`.
    patch(json!({ "closes": [51] })).await;
    let detail = patch(json!({ "title": "Renamed" })).await.ok();
    assert_eq!(numbers(&detail["issues"]), [51]);
    patch(json!({ "closes": [9] }))
        .await
        .refused(StatusCode::BAD_REQUEST, "issue_not_found");
}

#[tokio::test]
async fn a_new_title_is_one_line_and_an_old_one_stays() {
    let f = Fixture::new().await;
    f.push_feature().await;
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
        f.post(&f.alice, "proposals", body)
    };
    let patch = |body: Value| f.patch(&f.alice, "proposals/1", body);
    for title in bad {
        let (status, body) = create(title).await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::BAD_REQUEST, "bad_title"),
            "{title:?}"
        );
        assert_contains(body["message"].as_str().unwrap(), "line breaks");
    }
    // Whitespace around the title doesn't matter.
    let detail = create(" שלום 🎉\n").await.expect(StatusCode::CREATED);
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
    let detail = patch(json!({ "title": "Old\ntitle", "body": "New" }))
        .await
        .ok();
    assert_eq!(detail["proposal"]["title"], "Old\ntitle");
    assert_eq!(detail["body"], "New");
}

/// Whoever creates a proposal may leave at any moment: it is there with its ref and revision, or not
/// at all.
#[tokio::test]
async fn a_create_whose_client_leaves_is_finished_or_never_started() {
    let f = Fixture::new().await;
    let (mut objects, t1) = Objects::trunk(A_TXT);
    let a = objects.commit_files(10, &[&t1], "a", &[("a.txt", "b\n")]);
    f.push_new(objects, &[("main", &t1), ("a", &a)]).await;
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
    let t1 = f.push_files(A_TXT).await;
    insert_anonymous(&f, 5).await;
    f.commit_on("main", &t1, 2, "trunk 2", A_TXT).await;
    assert!(f.row(5).await.is_none());
}

#[tokio::test]
async fn limits_of_titles_descriptions_and_offsets() {
    let f = Fixture::new().await;
    let (mut objects, t1) = Objects::trunk(A_TXT);
    let a = objects.commit_files(10, &[&t1], "a", &[("a.txt", "b\n")]);
    f.push_new(objects, &[("main", &t1), ("a", &a)]).await;
    let create = async |title: usize, body: usize| {
        let source = json!({ "bookmark": "a" });
        let input =
            json!({ "title": "é".repeat(title), "body": "b".repeat(body), "source": source });
        let (status, body) = f.post(&f.alice, "proposals", input).await;
        (status, body["code"].as_str().map(str::to_owned))
    };
    let refused = |code: &str| (StatusCode::BAD_REQUEST, Some(code.to_owned()));
    assert_eq!(create(201, 0).await, refused("bad_title"));
    assert_eq!(create(1, 65_537).await, refused("bad_body"));
    assert_eq!(create(200, 65_536).await.0, StatusCode::CREATED);
    for offset in ["9223372036854775808", "18446744073709551615"] {
        f.get(&f.alice, &format!("proposals?offset={offset}"))
            .await
            .refused(StatusCode::BAD_REQUEST, "bad_parameter");
    }
}

/// Two users edit a proposal in forms that they opened at the same time.
#[tokio::test]
async fn an_edit_form_changes_only_what_its_user_changed() {
    let f = Fixture::new().await;
    let (mut objects, t1) = Objects::trunk(A_TXT);
    let a = objects.commit_files(10, &[&t1], "a", &[("a.txt", "b\n")]);
    f.push_new(objects, &[("main", &t1), ("a", &a)]).await;
    let input = json!({ "title": "Old", "body": "one\ntwo", "source": { "bookmark": "a" } });
    f.propose(&f.alice, input).await;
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
