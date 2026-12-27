//! Server merges of proposals with auto-rebase ([`crate::server::proposals::merge`]).

use std::ops::{Deref, Range};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use chrono::Utc;
use jj_lib::backend::{ChangeId, CommitId};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use sea_orm::{ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter};
use serde_json::{Value, json};
use shelter_proto::pb;
use tokio::sync::{Notify, mpsc};
use treat::axum::http::StatusCode;

use super::fixture::ProjectFixture;
use super::objects::{Objects, change};
use super::visibility::signed_in_member;
use super::{TestUser, code, force, update};
use crate::server::entities::{
    proposal, proposal_merge_group, proposal_review, proposal_review_commit, user,
};
use crate::server::enums::{
    ProjectRole, ProposalGroupState, ProposalMergeStrategy, ProposalReviewState,
    ProposalRevisionTrigger, ProposalState,
};
use crate::server::error::ApiError;
use crate::server::project::Project;
use crate::server::projects;
use crate::server::proposals::indexer;
use crate::server::proposals::merge::{PendingCommit, PendingGroup, PendingMerge, hooks};
use crate::server::proposals::reviews::{ReviewedCommit, record_verdict};
use crate::server::proposals::stack::MAX_STACK_COMMITS;
use crate::server::proposals::{rows, rpc};
use crate::server::push;
use crate::server::storage::ProjectPath;
use crate::server::typeid::ProposalReviewId;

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

/// A project where bob is an accepted maintainer, so his approvals count, and carol has no
/// role, so hers are shown but do not count.
struct Fixture(ProjectFixture);

impl Deref for Fixture {
    type Target = ProjectFixture;

    fn deref(&self) -> &ProjectFixture {
        &self.0
    }
}

impl Fixture {
    async fn new(path: &'static str) -> Self {
        let f = ProjectFixture::new(path).await;
        f.collaborate(&f.bob, ProjectRole::Maintainer, false).await;
        Self(f)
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
        caller: &TestUser,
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
        let row = self.row(number).await.unwrap();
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
                commit_id: Set(hex::encode(commit)),
            }
            .insert(&self.state.db)
            .await
            .unwrap();
        }
        let commits: Vec<_> = (commits.iter())
            .map(|(seed, commit)| ReviewedCommit {
                change_id: change(*seed),
                commit_id: hex::encode(commit),
            })
            .collect();
        record_verdict(
            &self.state.db,
            &review.proposal_id,
            &user.id,
            &commits,
            true,
        )
        .await
        .unwrap();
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
            .snapshot(&self.project_path())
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
}

const BASE: &[(&str, &str)] = &[("a.txt", "a\n")];

#[tokio::test]
async fn fast_forward_merges_keep_commits_and_delete_the_bookmark() {
    let f = Fixture::new("alice/ff").await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", BASE);
    let a = objects.commit_files(10, &[&t1], "a", &[("a.txt", "a\n"), ("x.txt", "x\n")]);
    let b = objects.commit_files(
        11,
        &[&a],
        "b",
        &[("a.txt", "a\n"), ("x.txt", "x\n"), ("y.txt", "y\n")],
    );
    f.push(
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
    assert_eq!(plan["new_target"], hex::encode(&b));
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
    assert_eq!(result["old_target"], hex::encode(&t1));
    assert_eq!(result["new_target"], hex::encode(&b));
    let group = &result["merged_groups"][0];
    assert_eq!(group["fast_forward"], true);
    assert_eq!(group["change_ids"], json!([change(10), change(11)]));
    assert_eq!(group["commits"][0]["new_commit_id"], hex::encode(&a));
    assert_eq!(
        f.target(pb::RefKind::Bookmark, "main").await,
        Some(b.clone())
    );
    assert_eq!(f.target(pb::RefKind::Bookmark, "feature").await, None);

    let detail = &result["proposal"];
    assert_eq!(detail["proposal"]["state"], "merged");
    assert!(detail["proposal"]["merged_at"].is_string());
    assert_eq!(detail["groups"][0]["state"], "merged");
    assert_eq!(
        detail["groups"][0]["merged_base_commit_id"],
        hex::encode(&t1)
    );
    assert_eq!(
        detail["groups"][0]["merged_head_commit_id"],
        hex::encode(&b)
    );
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
    assert_eq!(commits, [hex::encode(&a), hex::encode(&b)]);
    // The final revision ends where the proposal did: at the new target, an empty stack.
    let last = f.revisions(1).await.pop().unwrap();
    assert_eq!(last.trigger, ProposalRevisionTrigger::GroupMerged);
    assert_eq!(
        (last.head_commit_id.as_str(), last.base_commit_id.as_str()),
        (hex::encode(&b).as_str(), hex::encode(&b).as_str())
    );
    assert_eq!(Some(last.op_seq), result["op_seq"].as_i64());
    assert_eq!(detail["latest_revision"]["version"], last.version);
    let row = f.row(1).await.unwrap();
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
    let t1 = objects.commit_files(1, &[], "trunk", BASE);
    let t2 = objects.commit_files(2, &[&t1], "t2", &[("a.txt", "a\n"), ("z.txt", "z\n")]);
    let a = objects.commit_files(10, &[&t1], "a", &[("a.txt", "a\n"), ("x.txt", "x\n")]);
    f.push(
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
    assert_ne!(new, hex::encode(&a));
    assert_eq!(result["merged_groups"][0]["fast_forward"], false);
    assert_eq!(
        result["merged_groups"][0]["commits"][0]["old_commit_id"],
        hex::encode(&a)
    );
    let facts = f.commit(&new).await;
    assert_eq!(facts.change_id, ChangeId::new(vec![10; 16]));
    assert_eq!(facts.parents, [hex::encode(&t2)]);
    assert_eq!(facts.committer_email, "dave@users.noreply.github.com");
    assert_eq!(facts.author_email, "alice@example.com");
    assert_eq!(
        facts.tree,
        Some(hex::encode(Objects::new().tree(&[
            ("a.txt", b"a\n"),
            ("x.txt", b"x\n"),
            ("z.txt", b"z\n")
        ])))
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
        f.commit(&hex::encode(&a)).await.change_id,
        ChangeId::new(vec![10; 16])
    );
    assert_eq!(
        f.row(1).await.unwrap().proposal.state,
        ProposalState::Merged
    );
}

#[tokio::test]
async fn squash_merges_land_one_commit_with_the_merged_tree() {
    let f = Fixture::new("alice/squash").await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", BASE);
    let t2 = objects.commit_files(2, &[&t1], "t2", &[("a.txt", "a\n"), ("z.txt", "z\n")]);
    let a = objects.commit_files(10, &[&t1], "a", &[("a.txt", "a\n"), ("x.txt", "x\n")]);
    let b = objects.commit_files(
        11,
        &[&a],
        "b",
        &[("a.txt", "a\n"), ("x.txt", "x\n"), ("y.txt", "y\n")],
    );
    f.push(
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
            "commit_id": hex::encode(commit),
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
    assert_eq!(group["base_commit_id"], hex::encode(&t2));
    assert_eq!(group["change_ids"], json!([change(10), change(11)]));
    assert_eq!(group["commits"][0]["new_commit_id"], squashed);
    assert_eq!(group["commits"][1]["new_commit_id"], squashed);
    let facts = f.commit(&squashed).await;
    assert_eq!(facts.parents, [hex::encode(&t2)]);
    assert_ne!(facts.change_id, ChangeId::new(vec![10; 16]));
    assert_ne!(facts.change_id, ChangeId::new(vec![11; 16]));
    assert_eq!(facts.description, "a\nb\n");
    assert_eq!(facts.committer_email, "dave@users.noreply.github.com");
    assert_eq!(facts.author_email, "alice@example.com");
    let expected = Objects::new().tree(&[
        ("a.txt", b"a\n"),
        ("x.txt", b"x\n"),
        ("y.txt", b"y\n"),
        ("z.txt", b"z\n"),
    ]);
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
    let t1 = objects.commit_files(1, &[], "trunk", BASE);
    let t2 = objects.commit_files(2, &[&t1], "t2", &[("a.txt", "a\n"), ("z.txt", "z\n")]);
    f.push(objects, vec![update("main", None, Some(&t1))]).await;
    let mut objects = Objects::new();
    let a = objects.commit_files(10, &[&t1], "a", &[("a.txt", "a\n"), ("x.txt", "x\n")]);
    let b = objects.commit_files(
        11,
        &[&a],
        "b",
        &[("a.txt", "a\n"), ("x.txt", "x\n"), ("y.txt", "y\n")],
    );
    let c = objects.commit_files(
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
    let anonymous = json!({ "anonymous": { "head_commit_id": hex::encode(&c), "packs": [pack] } });
    f.create(anonymous, vec![change(11)]).await;
    f.push(Objects::new(), vec![update("main", Some(&t1), Some(&t2))])
        .await;
    let review = f.approve(1, &[(10, &a), (11, &b), (12, &c)]).await;
    let detail = f.detail(1).await;
    assert_eq!(detail["proposal"]["group_count"], 2);
    assert_eq!(detail["groups"][0]["gates"]["mergeable"], true);
    assert_eq!(detail["groups"][1]["gates"]["mergeable"], true);
    let groups_before = rows::groups(&f.state.db, &f.row(1).await.unwrap().proposal.id)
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
    assert_eq!(remaining["old_commit_id"], hex::encode(&c));
    assert_eq!(remaining["conflicted"], false);
    let new_c = remaining["new_commit_id"].as_str().unwrap().to_owned();
    assert_ne!(new_c, hex::encode(&c));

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
    assert_eq!(f.reviewed(&review, 10).await, hex::encode(&a));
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
        f.commit(&hex::encode(&a)).await.change_id,
        ChangeId::new(vec![10; 16])
    );

    let detail = &result["proposal"];
    assert_eq!(detail["proposal"]["state"], "open");
    assert_eq!(detail["proposal"]["merged_groups"], 1);
    assert_eq!(detail["proposal"]["next_group_mergeable"], true);
    assert_eq!(detail["groups"][0]["state"], "merged");
    assert_eq!(
        detail["groups"][0]["merged_base_commit_id"],
        hex::encode(&t2)
    );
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
    let t1 = objects.commit_files(1, &[], "trunk", BASE);
    let t2 = objects.commit_files(2, &[&t1], "t2", &[("a.txt", "trunk\n")]);
    // #1 changes a.txt as trunk did: landing it conflicts.
    let a = objects.commit_files(10, &[&t1], "a", &[("a.txt", "mine\n")]);
    // #2 lands b cleanly; c conflicts once rebased.
    let b = objects.commit_files(20, &[&t1], "b", &[("a.txt", "a\n"), ("x.txt", "x\n")]);
    let c = objects.commit_files(21, &[&b], "c", &[("a.txt", "mine\n"), ("x.txt", "x\n")]);
    f.push(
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
    assert_eq!(f.row(1).await.unwrap().proposal.pending_merge, None);
    assert_eq!(f.row(1).await.unwrap().proposal.state, ProposalState::Open);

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
    assert_eq!(f.reviewed(&review, 21).await, hex::encode(&c));
    let detail = f.detail(2).await;
    assert_eq!(detail["proposal"]["next_group_mergeable"], false);
    assert_eq!(detail["groups"][1]["gates"]["approvals"]["count"], 0);
}

/// The changes of the test commits (by their seed) from `head` to the root.
async fn history(f: &Fixture, head: &str) -> Vec<u8> {
    let mut seeds = Vec::new();
    let mut next = Some(head.to_owned());
    while let Some(id) = next.filter(|id| *id != hex::encode([0; 20])) {
        let facts = f.commit(&id).await;
        assert_eq!(facts.parents.len(), 1);
        seeds.push(facts.change_id.as_bytes()[0]);
        next = facts.parents.into_iter().next();
    }
    seeds
}

/// Two proposals with a change in common, whose changes edit the same line. The first one has a
/// rebased copy of it.
#[tokio::test]
async fn a_change_that_landed_with_an_earlier_proposal_lands_no_second_time() {
    for strategy in ["rebase", "squash"] {
        let f = Fixture::new("alice/stacked").await;
        f.configure(|row| row.trunk_merge_approvals_required = Set(0))
            .await;
        let mut objects = Objects::new();
        let t1 = objects.commit_files(1, &[], "trunk", BASE);
        let t2 = objects.commit_files(2, &[&t1], "t2", &[("a.txt", "a\n"), ("z.txt", "z\n")]);
        let a = objects.commit_files(10, &[&t1], "a", &[("a.txt", "one\n")]);
        let b = objects.commit_files(11, &[&a], "b", &[("a.txt", "two\n")]);
        let c = objects.commit_files(12, &[&b], "c", &[("a.txt", "two\n"), ("c.txt", "c\n")]);
        // Someone rebased the first change by hand, so no merge knows that it was `a`.
        let moved = objects.commit_files(10, &[&t2], "a", &[("a.txt", "one\n"), ("z.txt", "z\n")]);
        let updates = [("main", &t2), ("one", &moved), ("two", &c)];
        f.push(
            objects,
            updates
                .map(|(name, id)| update(name, None, Some(id)))
                .to_vec(),
        )
        .await;
        f.create(json!({ "bookmark": "one" }), vec![]).await;
        let (status, first) = f.merge(1, false, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        let landed = first["new_target"].as_str().unwrap().to_owned();
        assert_ne!(landed, hex::encode(&a));
        f.create(json!({ "bookmark": "two" }), vec![]).await;

        let (status, plan) = f.merge(2, true, json!({ "strategy": strategy })).await;
        assert_eq!(status, StatusCode::OK, "{plan}");
        let (status, second) = f.merge(2, false, json!({ "strategy": strategy })).await;
        assert_eq!(status, StatusCode::OK, "{second}");
        let group = &second["merged_groups"][0];
        assert_eq!(group["base_commit_id"], landed);
        assert_eq!(group["fast_forward"], false);
        assert_eq!(
            group["change_ids"],
            json!([change(10), change(11), change(12)])
        );
        assert_eq!(group["commits"][0]["old_commit_id"], hex::encode(&a));
        assert_eq!(group["commits"][0]["new_commit_id"], landed);
        let head = second["new_target"].as_str().unwrap();
        let facts = f.commit(head).await;
        assert!(!facts.conflicted);
        let files: &[(&str, &[u8])] = &[("a.txt", b"two\n"), ("c.txt", b"c\n"), ("z.txt", b"z\n")];
        assert_eq!(facts.tree, Some(hex::encode(Objects::new().tree(files))));
        if strategy == "rebase" {
            assert_eq!(history(&f, head).await, [12, 11, 10, 2, 1]);
        } else {
            assert_eq!(facts.parents, [landed]);
            assert_eq!(facts.description, "b\nc\n");
        }
        assert_eq!(
            f.row(2).await.unwrap().proposal.state,
            ProposalState::Merged
        );
    }
}

/// A change that was amended after it landed says something else, so it lands again.
#[tokio::test]
async fn an_amended_change_is_no_landed_one() {
    let f = Fixture::new("alice/amended").await;
    f.configure(|row| row.trunk_merge_approvals_required = Set(0))
        .await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", BASE);
    let t2 = objects.commit_files(2, &[&t1], "t2", &[("a.txt", "a\n"), ("z.txt", "z\n")]);
    let a = objects.commit_files(10, &[&t1], "a", &[("a.txt", "a\n"), ("x.txt", "x\n")]);
    let files = [("a.txt", "a\n"), ("x.txt", "x\n"), ("y.txt", "y\n")];
    let amended = objects.commit_files(10, &[&t1], "a", &files);
    let updates = [("main", &t2), ("one", &a), ("two", &amended)];
    f.push(
        objects,
        updates
            .map(|(name, id)| update(name, None, Some(id)))
            .to_vec(),
    )
    .await;
    for (number, bookmark) in [(1, "one"), (2, "two")] {
        f.create(json!({ "bookmark": bookmark }), vec![]).await;
        let (status, merged) = f.merge(number, false, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{merged}");
    }
    let main = f.target(pb::RefKind::Bookmark, "main").await.unwrap();
    let main = hex::encode(main);
    assert_eq!(history(&f, &main).await, [10, 10, 2, 1]);
    let files: &[(&str, &[u8])] = &[
        ("a.txt", b"a\n"),
        ("x.txt", b"x\n"),
        ("y.txt", b"y\n"),
        ("z.txt", b"z\n"),
    ];
    assert_eq!(
        f.commit(&main).await.tree,
        Some(hex::encode(Objects::new().tree(files)))
    );
}

/// Trunk stays where it is when it is the source, so each of its proposals to `release` has all
/// its changes since the two parted.
#[tokio::test]
async fn trunk_merges_into_a_diverged_bookmark_again_and_again() {
    let path = "alice/release-train";
    let f = Fixture::new(path).await;
    f.configure(|row| row.trunk_merge_approvals_required = Set(0))
        .await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", BASE);
    let fix = objects.commit_files(2, &[&t1], "fix", &[("a.txt", "a\n"), ("fix.txt", "f\n")]);
    let a = objects.commit_files(10, &[&t1], "a", &[("a.txt", "one\n")]);
    let b = objects.commit_files(11, &[&a], "b", &[("a.txt", "two\n")]);
    let updates = [("release", &fix), ("main", &a), ("later", &b)];
    f.push(
        objects,
        updates
            .map(|(name, id)| update(name, None, Some(id)))
            .to_vec(),
    )
    .await;
    let release = async || {
        let release = f.target(pb::RefKind::Bookmark, "release").await.unwrap();
        hex::encode(release)
    };
    let open = async |bookmark: &str| {
        let body = json!({
            "title": "Release",
            "source": { "bookmark": bookmark },
            "to_bookmark": "release",
        });
        f.rest(&f.alice, "POST", "proposals", &[], Some(body)).await
    };
    let land = async |number: i64| {
        let (status, merged) = f.merge(number, false, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{merged}");
        merged
    };
    assert_eq!(open("main").await.0, StatusCode::CREATED);
    land(1).await;
    assert_eq!(history(&f, &release().await).await, [10, 2, 1]);
    let request = super::push_request(Bytes::new(), vec![update("main", Some(&a), Some(&b))]);
    assert!(f.push_as(&f.alice, request).await.accepted);
    let (status, detail) = open("main").await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(detail["proposal"]["change_count"], 1, "{detail}");
    assert_eq!(open("later").await.0, StatusCode::CREATED);
    land(2).await;
    let released = release().await;
    assert_eq!(history(&f, &released).await, [11, 10, 2, 1]);
    assert_eq!(
        f.target(pb::RefKind::Bookmark, "main").await,
        Some(b.clone())
    );

    // Nothing of the third one is new. The merge still has an operation of its own, by which it is
    // found when something fails right after.
    hooks::AFTER_PUBLISH.lock().insert(
        path.to_owned(),
        Box::new(|| Box::pin(async { Err(ApiError::internal("the connection broke")) })),
    );
    let refused = open("main").await;
    assert_eq!(
        (refused.0, code(&refused.1)),
        (StatusCode::BAD_REQUEST, "empty_proposal")
    );
    let seq = f.project().await.current_op().seq;
    let third = land(3).await;
    hooks::AFTER_PUBLISH.lock().remove(path);
    assert_eq!(release().await, released);
    assert_eq!(
        (&third["old_target"], &third["new_target"]),
        (&json!(released), &json!(released))
    );
    assert_eq!(third["op_seq"], seq + 1, "{third}");
    let row = f.row(3).await.unwrap();
    assert_eq!(row.proposal.state, ProposalState::Merged);
    assert_eq!(row.proposal.last_op_seq, third["op_seq"].as_i64());
    let last = f.revisions(3).await.pop().unwrap();
    assert_eq!(
        (&last.head_commit_id, &last.base_commit_id),
        (&released, &released)
    );
}

/// The first proposal of a stack lands as one squashed commit, so no commit of the target has the
/// changes that the second one starts with.
#[tokio::test]
async fn a_stack_on_a_squashed_proposal_has_only_its_own_changes() {
    for strategy in ["rebase", "squash"] {
        let f = Fixture::new("alice/on-squash").await;
        f.configure(|row| row.trunk_merge_approvals_required = Set(0))
            .await;
        let mut objects = Objects::new();
        let t1 = objects.commit_files(1, &[], "trunk", BASE);
        let t2 = objects.commit_files(2, &[&t1], "t2", &[("a.txt", "a\n"), ("z.txt", "z\n")]);
        let a = objects.commit_files(10, &[&t1], "a", &[("a.txt", "one\n")]);
        let b = objects.commit_files(11, &[&a], "b", &[("a.txt", "two\n")]);
        let c = objects.commit_files(12, &[&b], "c", &[("a.txt", "three\n")]);
        let updates = [
            ("main", &t2),
            ("one", &b),
            ("two", &c),
            ("again", &c),
            ("half", &a),
        ];
        f.push(
            objects,
            updates
                .map(|(name, id)| update(name, None, Some(id)))
                .to_vec(),
        )
        .await;
        f.create(json!({ "bookmark": "one" }), vec![]).await;
        f.create(json!({ "bookmark": "two" }), vec![change(10), change(11)])
            .await;
        f.create(json!({ "bookmark": "half" }), vec![]).await;
        let (status, first) = f.merge(1, false, json!({ "strategy": "squash" })).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        let squashed = first["new_target"].as_str().unwrap().to_owned();

        let changes = async |number: i64| {
            let detail = f.detail(number).await;
            let commits = detail["commits"].as_array().unwrap();
            let ids = commits.iter().map(|commit| commit["change_id"].clone());
            (ids.collect::<Vec<_>>(), detail)
        };
        let (ids, detail) = changes(2).await;
        assert_eq!(ids, [change(12)]);
        assert_eq!(detail["fork_commit_id"], hex::encode(&b));
        let (state, _, context) = signed_in_member(&f.store).await;
        let viewer = super::guard(&context, &state).await;
        let preview = rpc::proposal_preview(&state, viewer, f.path.into(), "again".into(), None);
        let preview = preview.await.unwrap();
        assert!(!preview.conflicted);
        assert_eq!((preview.commits.len(), &*preview.title), (1, "c"));

        // The record counts only while the target has what landed.
        let landed = Bytes::from(hex::decode(&squashed).unwrap());
        f.push(Objects::new(), vec![force("main", &t2)]).await;
        assert_eq!(changes(2).await.0, [change(10), change(11), change(12)]);
        f.push(Objects::new(), vec![force("main", &landed)]).await;

        // A change on top of the old commits is all there is to an anonymous proposal too.
        let mut objects = Objects::new();
        let d = objects.commit_files(13, &[&c], "d", &[("a.txt", "four\n")]);
        let pack = f.upload(objects).await;
        let source = json!({ "head_commit_id": hex::encode(&d), "packs": [pack] });
        let detail = f
            .create(json!({ "anonymous": source }), vec![change(12)])
            .await;
        assert_eq!(detail["proposal"]["change_count"], 2, "{detail}");

        let whole = json!({ "strategy": strategy });
        let (status, plan) = f.merge(2, true, whole.clone()).await;
        assert_eq!(status, StatusCode::OK, "{plan}");
        let (status, second) = f.merge(2, false, whole).await;
        assert_eq!(status, StatusCode::OK, "{second}");
        assert_eq!(
            second["merged_groups"][0]["change_ids"],
            json!([change(12)])
        );
        assert_eq!(second["proposal"]["proposal"]["state"], "merged");
        let head = second["new_target"].as_str().unwrap();
        let facts = f.commit(head).await;
        assert_eq!(facts.parents, [squashed]);
        assert_eq!(facts.description, "c\n");
        let files: &[(&str, &[u8])] = &[("a.txt", b"three\n"), ("z.txt", b"z\n")];
        assert_eq!(facts.tree, Some(hex::encode(Objects::new().tree(files))));

        // All of the third one landed with the first.
        let (status, third) = f.merge(3, false, json!({ "strategy": strategy })).await;
        assert_eq!(status, StatusCode::OK, "{third}");
        assert_eq!(third["new_target"], head);
        assert_eq!(third["proposal"]["proposal"]["state"], "merged");

        // The last one starts with the third change, which is a new commit now.
        let (ids, _) = changes(4).await;
        assert_eq!(ids, [change(13)]);
    }
}

/// The second group of a proposal is rebased when the first one lands, and squashed later. A proposal
/// on its original commits, which edit the same line, has only its own change then.
#[tokio::test]
async fn a_stack_follows_what_a_partial_merge_rebased() {
    let f = Fixture::new("alice/on-parts").await;
    f.configure(|row| row.trunk_merge_approvals_required = Set(0))
        .await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", BASE);
    let t2 = objects.commit_files(2, &[&t1], "t2", &[("a.txt", "a\n"), ("z.txt", "z\n")]);
    let a = objects.commit_files(10, &[&t1], "a", &[("a.txt", "one\n")]);
    let b = objects.commit_files(11, &[&a], "b", &[("a.txt", "two\n")]);
    let d = objects.commit_files(12, &[&b], "d", &[("a.txt", "three\n")]);
    let own = objects.commit_files(13, &[&d], "own", &[("a.txt", "four\n")]);
    let updates =
        [("main", &t2), ("one", &d), ("two", &own)].map(|(name, id)| update(name, None, Some(id)));
    f.push(objects, updates.to_vec()).await;
    f.create(json!({ "bookmark": "one" }), vec![change(10), change(11)])
        .await;
    f.create(json!({ "bookmark": "two" }), vec![]).await;
    let count = async || f.detail(2).await["proposal"]["change_count"].clone();
    for (strategy, left) in [("rebase", 3), ("rebase", 2), ("squash", 1)] {
        let (status, merged) = f.merge(1, false, json!({ "strategy": strategy })).await;
        assert_eq!(status, StatusCode::OK, "{merged}");
        assert_eq!(count().await, left);
    }
    let main = f.target(pb::RefKind::Bookmark, "main").await.unwrap();
    let (status, merged) = f.merge(2, false, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{merged}");
    let facts = f.commit(merged["new_target"].as_str().unwrap()).await;
    assert_eq!(facts.parents, [hex::encode(main)]);
    assert!(!facts.conflicted);
    let files: &[(&str, &[u8])] = &[("a.txt", b"four\n"), ("z.txt", b"z\n")];
    assert_eq!(facts.tree, Some(hex::encode(Objects::new().tree(files))));
}

/// The target has the last groups already, as other commits of the same changes, when the first one
/// lands by itself.
#[tokio::test]
async fn a_partial_merge_that_leaves_nothing_finishes_the_proposal() {
    for delete in [false, true] {
        let f = Fixture::new("alice/nothing-left").await;
        f.configure(|row| row.trunk_merge_approvals_required = Set(0))
            .await;
        let mut objects = Objects::new();
        let t1 = objects.commit_files(1, &[], "trunk", BASE);
        let w = objects.commit_files(11, &[&t1], "w", &[("a.txt", "a\n"), ("w.txt", "w\n")]);
        let files = [("a.txt", "a\n"), ("w.txt", "w\n"), ("x.txt", "x\n")];
        let x = objects.commit_files(10, &[&w], "x", &files);
        let files = [
            ("a.txt", "a\n"),
            ("w.txt", "w\n"),
            ("x.txt", "x\n"),
            ("y.txt", "y\n"),
        ];
        let y = objects.commit_files(12, &[&x], "y", &files);
        // Copies of `x` and `y` without `w`.
        let x2 = objects.commit_files(10, &[&t1], "x", &[("a.txt", "a\n"), ("x.txt", "x\n")]);
        let files = [("a.txt", "a\n"), ("x.txt", "x\n"), ("y.txt", "y\n")];
        let y2 = objects.commit_files(12, &[&x2], "y", &files);
        let updates = [("main", &t1), ("one", &y), ("two", &y2)]
            .map(|(name, id)| update(name, None, Some(id)));
        f.push(objects, updates.to_vec()).await;
        f.create(json!({ "bookmark": "one" }), vec![change(11), change(10)])
            .await;
        f.create(json!({ "bookmark": "two" }), vec![]).await;
        let (status, merged) = f.merge(2, false, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{merged}");

        let body = json!({ "groups": 1, "delete_bookmark": delete });
        let (status, merged) = f.merge(1, false, body).await;
        assert_eq!(status, StatusCode::OK, "{merged}");
        assert_eq!(merged["remaining"], json!([]));
        let landed: Vec<_> = (merged["merged_groups"].as_array().unwrap().iter())
            .map(|group| group["change_ids"].clone())
            .collect();
        assert_eq!(landed, [11, 10, 12].map(|seed| json!([change(seed)])));
        assert_eq!(
            merged["merged_groups"][2]["commits"][0]["new_commit_id"],
            hex::encode(&y2)
        );
        let main = merged["new_target"].as_str().unwrap();
        assert_eq!(history(&f, main).await, [11, 12, 10, 1]);
        let detail = f.detail(1).await;
        assert_eq!(detail["proposal"]["state"], "merged");
        let groups = detail["groups"].as_array().unwrap();
        assert_eq!(groups.len(), 3, "{detail}");
        assert!(groups.iter().all(|group| group["state"] == "merged"));
        let source = f.target(pb::RefKind::Bookmark, "one").await;
        assert_eq!(source.map(hex::encode), (!delete).then(|| main.to_owned()));
    }
}

/// A source that stays and merges its target in: neither the squash nor the merge commit brings
/// back what landed before.
#[tokio::test]
async fn a_merge_of_the_target_into_a_landed_source_brings_nothing_back() {
    for strategy in ["rebase", "squash"] {
        let f = Fixture::new("alice/merged-back").await;
        f.configure(|row| row.trunk_merge_approvals_required = Set(0))
            .await;
        let mut objects = Objects::new();
        let t1 = objects.commit_files(1, &[], "trunk", BASE);
        let t2 = objects.commit_files(2, &[&t1], "t2", &[("a.txt", "a\n"), ("z.txt", "z\n")]);
        let a = objects.commit_files(10, &[&t1], "a", &[("a.txt", "one\n")]);
        let b = objects.commit_files(11, &[&a], "b", &[("a.txt", "two\n")]);
        let updates = [("main", &t2), ("dev", &b)];
        f.push(
            objects,
            updates
                .map(|(name, id)| update(name, None, Some(id)))
                .to_vec(),
        )
        .await;
        f.create(json!({ "bookmark": "dev" }), vec![]).await;
        let (status, first) = f.merge(1, false, json!({ "strategy": "squash" })).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        let squashed = first["new_target"].as_str().unwrap().to_owned();
        let landed = Bytes::from(hex::decode(&squashed).unwrap());

        let mut objects = Objects::new();
        let files = [("a.txt", "two\n"), ("z.txt", "z\n")];
        let merge = objects.commit_files(12, &[&b, &landed], "merge main", &files);
        let files = [("a.txt", "three\n"), ("z.txt", "z\n")];
        let next = objects.commit_files(13, &[&merge], "next", &files);
        f.push(objects, vec![force("dev", &next)]).await;
        let detail = f.create(json!({ "bookmark": "dev" }), vec![]).await;
        assert_eq!(detail["proposal"]["change_count"], 2, "{detail}");
        let (status, second) = f.merge(2, false, json!({ "strategy": strategy })).await;
        assert_eq!(status, StatusCode::OK, "{second}");
        let mut head = second["new_target"].as_str().unwrap().to_owned();
        if strategy == "rebase" {
            let facts = f.commit(&head).await;
            assert_eq!(facts.change_id, ChangeId::new(vec![13; 16]));
            head = facts.parents[0].clone();
        }
        assert_eq!(f.commit(&head).await.parents, [squashed]);
    }
}

/// A source that stays keeps every commit that ever landed from it.
#[tokio::test]
async fn what_landed_before_does_not_count_for_the_size_of_a_stack() {
    let f = Fixture::new("alice/long-lived").await;
    f.configure(|row| row.trunk_merge_approvals_required = Set(0))
        .await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", BASE);
    let fix = objects.commit_files(2, &[&t1], "fix", &[("a.txt", "a\n"), ("fix.txt", "f\n")]);
    let grow = |objects: &mut Objects, from: &Bytes, range: Range<usize>| {
        range.fold(from.clone(), |last, n| {
            let seed = u8::try_from(10 + n % 200).unwrap();
            let text = format!("{n}\n");
            objects.commit_files(seed, &[&last], &text, &[("a.txt", &text)])
        })
    };
    let first = grow(&mut objects, &t1, 0..MAX_STACK_COMMITS);
    let second = grow(
        &mut objects,
        &first,
        MAX_STACK_COMMITS..MAX_STACK_COMMITS + 3,
    );
    let updates = [("release", &fix), ("main", &first), ("later", &second)];
    f.push(
        objects,
        updates
            .map(|(name, id)| update(name, None, Some(id)))
            .to_vec(),
    )
    .await;
    let open = async |bookmark: &str| {
        let body = json!({
            "title": "Release",
            "source": { "bookmark": bookmark },
            "to_bookmark": "release",
        });
        f.rest(&f.alice, "POST", "proposals", &[], Some(body)).await
    };
    let (status, body) = open("later").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(code(&body), "stack_too_large");
    assert_eq!(open("main").await.0, StatusCode::CREATED);
    let (status, merged) = f.merge(1, false, json!({ "strategy": "squash" })).await;
    assert_eq!(status, StatusCode::OK, "{}", merged["message"]);

    let request = super::push_request(
        Bytes::new(),
        vec![update("main", Some(&first), Some(&second))],
    );
    assert!(f.push_as(&f.alice, request).await.accepted);
    let (status, detail) = open("main").await;
    assert_eq!(status, StatusCode::CREATED, "{detail}");
    assert_eq!(detail["proposal"]["change_count"], 3, "{detail}");
    let (status, merged) = f.merge(2, false, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{merged}");
    assert_eq!(
        merged["merged_groups"][0]["commits"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}

/// The rest of a proposal leaves out what landed too.
#[tokio::test]
async fn the_rest_of_a_stack_is_rebased_without_what_landed() {
    let f = Fixture::new("alice/stacked-rest").await;
    f.configure(|row| row.trunk_merge_approvals_required = Set(0))
        .await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", BASE);
    let t2 = objects.commit_files(2, &[&t1], "t2", &[("a.txt", "a\n"), ("z.txt", "z\n")]);
    // `x` lands alone from a copy of it on `t1`, though the stack has it in the middle.
    let x = objects.commit_files(10, &[&t1], "x", &[("a.txt", "a\n"), ("x.txt", "x\n")]);
    let w = objects.commit_files(11, &[&t1], "w", &[("a.txt", "a\n"), ("w.txt", "w\n")]);
    let files = [("a.txt", "a\n"), ("w.txt", "w\n"), ("x.txt", "x\n")];
    let on_w = objects.commit_files(10, &[&w], "x", &files);
    let files = [
        ("a.txt", "a\n"),
        ("w.txt", "w\n"),
        ("x.txt", "x\n"),
        ("y.txt", "y\n"),
    ];
    let y = objects.commit_files(12, &[&on_w], "y", &files);
    let updates = [("main", &t2), ("one", &x), ("two", &y)];
    f.push(
        objects,
        updates
            .map(|(name, id)| update(name, None, Some(id)))
            .to_vec(),
    )
    .await;
    f.create(json!({ "bookmark": "two" }), vec![change(11)])
        .await;
    f.create(json!({ "bookmark": "one" }), vec![]).await;
    let (status, merged) = f.merge(2, false, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{merged}");

    let (status, merged) = f.merge(1, false, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{merged}");
    let remaining = merged["remaining"].as_array().unwrap();
    assert_eq!(remaining.len(), 1, "{merged}");
    assert_eq!(remaining[0]["change_id"], change(12));
    let (status, merged) = f.merge(1, false, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{merged}");
    let main = merged["new_target"].as_str().unwrap();
    assert_eq!(history(&f, main).await, [12, 11, 10, 2, 1]);
}

/// Moves `bookmark` through `targets`, one per call, by a protocol publish that bypasses the
/// indexer (the merge holds its lock).
pub(super) fn concurrent_pusher(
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

/// A merge that waits at a hook of its project, from [`wait_at`].
pub(super) struct Waiting {
    reached: mpsc::UnboundedReceiver<()>,
    go_on: Arc<Notify>,
}

/// Makes the next merge of the project at `path` wait at the point of `hooks`, which then gives
/// `outcome`.
pub(super) fn wait_at<T: Send + 'static>(
    hooks: &hooks::Hooks<T>,
    path: &str,
    outcome: fn() -> T,
) -> Waiting {
    let (reached, receiver) = mpsc::unbounded_channel();
    let go_on = Arc::new(Notify::new());
    let mut waits = Some(go_on.clone());
    let hook: hooks::Hook<T> = Box::new(move || {
        let (waits, reached) = (waits.take(), reached.clone());
        Box::pin(async move {
            if let Some(go_on) = waits {
                reached.send(()).unwrap();
                go_on.notified().await;
            }
            outcome()
        })
    });
    hooks.lock().insert(path.to_owned(), hook);
    Waiting {
        reached: receiver,
        go_on,
    }
}

impl Waiting {
    /// Drops `request` once its merge waits, as the server does when the client goes away, then
    /// lets the merge go on.
    pub(super) async fn cut<T>(mut self, request: impl Future<Output = T>) {
        tokio::select! {
            _ = request => panic!("the request ended before its merge got there"),
            reached = self.reached.recv() => reached.unwrap(),
        }
        self.go_on.notify_one();
    }
}

/// Waits for `done` to hold, for work that no request waits for.
pub(super) async fn eventually(done: impl AsyncFn() -> bool) {
    let waiting = async {
        while !done().await {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let waited = tokio::time::timeout(Duration::from_secs(10), waiting).await;
    assert!(waited.is_ok(), "it never happened");
}

/// A project that merges without approvals, whose proposal `#1` from `feature` a merge rewrites.
async fn proposed(path: &'static str) -> Fixture {
    let f = Fixture::new(path).await;
    f.configure(|row| row.trunk_merge_approvals_required = Set(0))
        .await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", BASE);
    let t2 = objects.commit_files(2, &[&t1], "t2", &[("a.txt", "a\n"), ("z.txt", "z\n")]);
    let a = objects.commit_files(10, &[&t1], "a", &[("a.txt", "a\n"), ("x.txt", "x\n")]);
    let updates = vec![
        update("main", None, Some(&t2)),
        update("feature", None, Some(&a)),
    ];
    f.push(objects, updates).await;
    f.create(json!({ "bookmark": "feature" }), vec![]).await;
    f
}

#[tokio::test]
async fn a_dropped_request_does_not_stop_its_merge() {
    for (path, published) in [("alice/cut-before", false), ("alice/cut-after", true)] {
        let f = proposed(path).await;
        let trunk = f.target(pb::RefKind::Bookmark, "main").await;
        let waiting = if published {
            wait_at(&hooks::AFTER_PUBLISH, path, || Ok(()))
        } else {
            wait_at(&hooks::BEFORE_PUBLISH, path, || ())
        };
        waiting.cut(f.merge(1, false, json!({}))).await;

        // The operation, the rows, and the last revision, which comes after both.
        eventually(async || {
            let revisions = f.revisions(1).await;
            revisions.last().unwrap().trigger == ProposalRevisionTrigger::GroupMerged
        })
        .await;
        let row = f.row(1).await.unwrap();
        assert_eq!(row.proposal.state, ProposalState::Merged, "{path}");
        assert_eq!(row.proposal.pending_merge, None);
        assert_ne!(f.target(pb::RefKind::Bookmark, "main").await, trunk);
        hooks::BEFORE_PUBLISH.lock().remove(path);
        hooks::AFTER_PUBLISH.lock().remove(path);
    }
}

#[tokio::test]
async fn a_merge_that_fails_after_its_operation_is_finished_and_succeeds() {
    let path = "alice/late-failure";
    let f = proposed(path).await;
    let fail = || Err(ApiError::internal("the answer of the storage was lost"));
    hooks::AFTER_PUBLISH.lock().insert(
        path.to_owned(),
        Box::new(move || Box::pin(async move { fail() })),
    );
    let (status, result) = f.merge(1, false, json!({})).await;
    hooks::AFTER_PUBLISH.lock().remove(path);
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["proposal"]["proposal"]["state"], "merged");
    let main = f.target(pb::RefKind::Bookmark, "main").await.unwrap();
    assert_eq!(result["new_target"], hex::encode(main));
    let row = f.row(1).await.unwrap();
    assert_eq!(row.proposal.pending_merge, None);
    assert_eq!(row.proposal.last_op_seq, result["op_seq"].as_i64());

    // It is recorded once.
    let (_, timeline) = f
        .rest(&f.dave, "GET", "proposals/1/timeline", &[], None)
        .await;
    let merges = (timeline["items"].as_array().unwrap().iter())
        .filter(|item| item["event"]["kind"] == "group_merged");
    assert_eq!(merges.count(), 1, "{timeline}");
}

#[tokio::test]
async fn a_concurrent_push_retries_the_merge_or_makes_it_stale() {
    for (path, pushes) in [("alice/race-once", 1), ("alice/race-always", 3)] {
        let f = Fixture::new(path).await;
        let mut objects = Objects::new();
        let t1 = objects.commit_files(1, &[], "trunk", BASE);
        let a = objects.commit_files(10, &[&t1], "a", &[("a.txt", "a\n"), ("x.txt", "x\n")]);
        let t3 = objects.commit_files(3, &[&t1], "t3", &[("a.txt", "a\n"), ("z3.txt", "3\n")]);
        let t4 = objects.commit_files(4, &[&t3], "t4", &[("a.txt", "a\n"), ("z4.txt", "4\n")]);
        let t5 = objects.commit_files(5, &[&t4], "t5", &[("a.txt", "a\n"), ("z5.txt", "5\n")]);
        f.push(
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
            assert_eq!(result["old_target"], hex::encode(&t3));
            let new = result["new_target"].as_str().unwrap().to_owned();
            assert_eq!(f.commit(&new).await.parents, [hex::encode(&t3)]);
            assert_eq!(
                f.row(1).await.unwrap().proposal.state,
                ProposalState::Merged
            );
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
            let row = f.row(1).await.unwrap();
            assert_eq!(row.proposal.pending_merge, None);
            assert_eq!(row.proposal.state, ProposalState::Open);
        }
    }
}

#[tokio::test]
async fn reconcile_finishes_a_published_intent_and_drops_an_unpublished_one() {
    let f = Fixture::new("alice/recover").await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", BASE);
    let a = objects.commit_files(10, &[&t1], "a", &[("a.txt", "a\n"), ("x.txt", "x\n")]);
    let b = objects.commit_files(20, &[&t1], "b", &[("a.txt", "a\n"), ("y.txt", "y\n")]);
    f.push(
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
        old_target: hex::encode(old),
        new_target: hex::encode(new),
        groups: vec![PendingGroup {
            group_id,
            merge_order: 1,
            base_commit_id: hex::encode(old),
            head_commit_id: hex::encode(new),
            change_ids: vec![change(seed)],
            commits: vec![PendingCommit {
                change_id: change(seed),
                old_commit_id: hex::encode(new),
                new_commit_id: hex::encode(new),
                conflicted: false,
            }],
            fast_forward: true,
        }],
        remaining: Vec::new(),
        left_out: Vec::new(),
        final_merge: true,
        close_issues: false,
        source_ref: source.into(),
        source_is_proposal: false,
        old_head: hex::encode(new),
        new_head: Some(hex::encode(new)),
    };
    // #1 was closed after its merge published (its intent is still recovered); #2's target
    // move is a plain push, not the server's merge.
    for (number, old, new, seed, source, closed) in
        [(1, &t1, &a, 10, "one", true), (2, &a, &b, 20, "two", false)]
    {
        let row = f.row(number).await.unwrap();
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
    let one = f.row(1).await.unwrap();
    assert_eq!(one.proposal.state, ProposalState::Merged);
    assert_eq!(one.proposal.pending_merge, None);
    assert_eq!(one.proposal.closed_at, None);
    assert_eq!(one.proposal.last_op_seq, Some(published.op_seq as i64));
    let group = &rows::groups(&f.state.db, &one.proposal.id).await.unwrap()[0];
    assert_eq!(group.state, ProposalGroupState::Merged);
    assert_eq!(group.merged_op_seq, Some(published.op_seq as i64));
    assert_eq!(group.merged_by_id, Some(f.dave.id.clone()));
    let two = f.row(2).await.unwrap();
    assert_eq!(two.proposal.state, ProposalState::Open);
    assert_eq!(two.proposal.pending_merge, None);
    let group = &rows::groups(&f.state.db, &two.proposal.id).await.unwrap()[0];
    assert_eq!(group.state, ProposalGroupState::Open);
}

#[tokio::test]
async fn only_maintainer_approvals_count_and_the_role_gate_checks_collaborators() {
    let f = Fixture::new("alice/roles").await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", BASE);
    let a = objects.commit_files(10, &[&t1], "a", &[("a.txt", "a\n"), ("x.txt", "x\n")]);
    f.push(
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
    let erin = super::user_with_token(&f.state, "erin", false).await;
    f.collaborate(&erin, ProjectRole::Contributor, false).await;
    let frank = super::user_with_token(&f.state, "frank", false).await;
    f.collaborate(&frank, ProjectRole::Maintainer, true).await;
    let olga = super::user_with_token(&f.state, "olga", false).await;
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
    let t1 = objects.commit_files(1, &[], "trunk", BASE);
    let a = objects.commit_files(10, &[&t1], "a", &[("a.txt", "a\n"), ("x.txt", "x\n")]);
    let a2 = objects.commit_files(11, &[&a], "a2", &[("a.txt", "a\n"), ("x.txt", "x2\n")]);
    f.push(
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
        .merge(1, false, json!({ "head_commit_id": hex::encode(&a2) }))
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
        .merge(1, false, json!({ "head_commit_id": hex::encode(&a) }))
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
    let row = f.row(1).await.unwrap();
    assert_eq!(row.proposal.state, ProposalState::Open);
    assert_eq!(row.proposal.pending_merge, None);
}

#[tokio::test]
async fn delete_bookmark_spares_the_default_and_bookmarks_in_use() {
    let f = Fixture::new("alice/delete-guard").await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", BASE);
    let a = objects.commit_files(10, &[&t1], "a", &[("a.txt", "a\n"), ("x.txt", "x\n")]);
    let b = objects.commit_files(
        11,
        &[&a],
        "b",
        &[("a.txt", "a\n"), ("x.txt", "x\n"), ("y.txt", "y\n")],
    );
    f.push(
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

/// Trunk has two changes, and `release` one of its own beside them. A merge of `main` into
/// `release` rewrites the changes, but never `main`.
#[tokio::test]
async fn a_merge_leaves_the_default_bookmark_where_it_is() {
    let f = Fixture::new("alice/trunk-source").await;
    f.configure(|row| row.trunk_merge_approvals_required = Set(0))
        .await;
    let mut objects = Objects::new();
    let base = objects.commit_files(1, &[], "base", BASE);
    let one = objects.commit_files(2, &[&base], "one", &[("a.txt", "a\n"), ("1.txt", "1\n")]);
    let files = [("a.txt", "a\n"), ("1.txt", "1\n"), ("2.txt", "2\n")];
    let two = objects.commit_files(3, &[&one], "two", &files);
    let fix = objects.commit_files(4, &[&base], "fix", &[("a.txt", "a\n"), ("f.txt", "f\n")]);
    let updates = vec![
        update("main", None, Some(&two)),
        update("release", None, Some(&fix)),
    ];
    f.push(objects, updates).await;
    let body = json!({
        "title": "Release",
        "source": { "bookmark": "main" },
        "to_bookmark": "release",
        "cuts": [change(2)],
    });
    let (status, detail) = f.rest(&f.alice, "POST", "proposals", &[], Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{detail}");
    let at = async |name: &str| f.target(pb::RefKind::Bookmark, name).await;

    for (options, why) in [
        (
            json!({ "groups": 1 }),
            "merging only a part would rewrite it",
        ),
        (
            json!({ "groups": 1, "strategy": "squash" }),
            "merging only a part would rewrite it",
        ),
        (
            json!({ "groups": 2, "delete_bookmark": true }),
            "merging can't delete it",
        ),
    ] {
        for dry_run in [true, false] {
            let (status, body) = f.merge(1, dry_run, options.clone()).await;
            let refused = (StatusCode::CONFLICT, "bookmark_in_use");
            assert_eq!((status, code(&body)), refused, "{options}: {body}");
            let message = body["message"].as_str().unwrap();
            assert!(
                message.contains("main is the project's default bookmark"),
                "{message}"
            );
            assert!(message.contains(why), "{message}");
        }
    }
    assert_eq!(
        (at("main").await, at("release").await),
        (Some(two.clone()), Some(fix.clone()))
    );

    let (status, body) = f.merge(1, false, json!({ "groups": 2 })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["proposal"]["proposal"]["state"], "merged");
    assert_eq!(at("main").await, Some(two));
    let release = f.commit(body["new_target"].as_str().unwrap()).await;
    assert_eq!(release.description, "two\n");
    assert_ne!(at("release").await, Some(fix));
}

/// `production` deploys the project. Its hotfix goes back to `main`, which moved on, with a merge
/// that rewrites it. That deploys nothing of `main`, since `production` stays, whenever it became a
/// deploy bookmark.
#[tokio::test]
async fn a_merge_leaves_a_deploy_bookmark_where_it_is() {
    let path = "alice/hotfix";
    let f = Fixture::new(path).await;
    f.configure(|row| row.trunk_merge_approvals_required = Set(0))
        .await;
    let id = projects::find_by_path(&f.state.db, path)
        .await
        .unwrap()
        .unwrap()
        .id;
    let mut objects = Objects::new();
    let base = objects.commit_files(1, &[], "base", BASE);
    let main = objects.commit_files(2, &[&base], "main", &[("a.txt", "a\n"), ("1.txt", "1\n")]);
    let one = objects.commit_files(3, &[&base], "one", &[("a.txt", "a\n"), ("f.txt", "f\n")]);
    let files = [("a.txt", "a\n"), ("f.txt", "f\n"), ("g.txt", "g\n")];
    let two = objects.commit_files(4, &[&one], "two", &files);
    let updates = vec![
        update("main", None, Some(&main)),
        update("production", None, Some(&two)),
    ];
    f.push(objects, updates).await;
    let body = json!({
        "title": "Hotfix",
        "source": { "bookmark": "production" },
        "to_bookmark": "main",
        "cuts": [change(3)],
    });
    let (status, detail) = f.rest(&f.alice, "POST", "proposals", &[], Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{detail}");
    let at = async |name: &str| f.target(pb::RefKind::Bookmark, name).await;
    let refused = (StatusCode::CONFLICT, "bookmark_in_use");

    // It becomes one while the merge is about to publish.
    let state = f.state.clone();
    let project = id.clone();
    let hook: hooks::BeforePublish = Box::new(move || {
        let (state, project) = (state.clone(), project.clone());
        Box::pin(async move {
            let sql = "INSERT INTO project_deploy_settings
                           (project_id, deploy_bookmarks, ssh_principals, known_hosts,
                            allowed_deploy_hosts, effect_timeout_secs, dry_run_ssh_enabled,
                            dry_run_ssh_principals, updated_at)
                       SELECT id, '[\"main\",\"production\"]', '[]', '', '[]', 600, 0, '[]',
                              created_at
                       FROM projects WHERE id = ?";
            let row = crate::server::query::statement(sql, [project.as_str().into()]);
            sea_orm::ConnectionTrait::execute_raw(&state.db, row)
                .await
                .unwrap();
        })
    });
    hooks::BEFORE_PUBLISH.lock().insert(path.to_owned(), hook);
    let (status, body) = f.merge(1, false, json!({ "groups": 2 })).await;
    hooks::BEFORE_PUBLISH.lock().remove(path);
    assert_eq!((status, code(&body)), refused, "{body}");
    assert_eq!(
        (at("main").await, at("production").await),
        (Some(main.clone()), Some(two.clone()))
    );

    for options in [
        json!({ "groups": 1 }),
        json!({ "groups": 2, "delete_bookmark": true }),
    ] {
        let (status, body) = f.merge(1, false, options).await;
        assert_eq!((status, code(&body)), refused, "{body}");
        assert!(
            body["message"]
                .as_str()
                .unwrap()
                .contains("production deploys"),
            "{body}"
        );
    }
    let (status, body) = f.merge(1, false, json!({ "groups": 2 })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_ne!(at("main").await, Some(main));
    assert_eq!(at("production").await, Some(two));
}

/// A project admin makes the source the default bookmark while its merge is about to publish.
#[tokio::test]
async fn a_source_that_becomes_the_default_bookmark_during_a_merge_stays() {
    let path = "alice/new-trunk";
    let f = proposed(path).await;
    let feature = f.target(pb::RefKind::Bookmark, "feature").await;
    let trunk = f.target(pb::RefKind::Bookmark, "main").await;
    let state = f.state.clone();
    let hook: hooks::BeforePublish = Box::new(move || {
        let state = state.clone();
        Box::pin(async move {
            let request = pb::UpdateProjectRequest {
                default_bookmark: Some("feature".into()),
                ..Default::default()
            };
            let path = ProjectPath::parse("alice/new-trunk").unwrap();
            projects::update(&state, &path, Ok(None), request)
                .await
                .unwrap();
        })
    });
    hooks::BEFORE_PUBLISH.lock().insert(path.to_owned(), hook);
    let (status, body) = f.merge(1, false, json!({})).await;
    hooks::BEFORE_PUBLISH.lock().remove(path);
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "bookmark_in_use"),
        "{body}"
    );
    assert_eq!(f.target(pb::RefKind::Bookmark, "main").await, trunk);
    assert_eq!(f.target(pb::RefKind::Bookmark, "feature").await, feature);

    // The next try sees it, and leaves the bookmark.
    let (status, body) = f.merge(1, false, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_ne!(f.target(pb::RefKind::Bookmark, "main").await, trunk);
    assert_eq!(f.target(pb::RefKind::Bookmark, "feature").await, feature);
}

#[tokio::test]
async fn a_root_already_on_the_target_fast_forwards() {
    let f = Fixture::new("alice/merge-root").await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", BASE);
    let t2 = objects.commit_files(2, &[&t1], "t2", &[("a.txt", "a\n"), ("z.txt", "z\n")]);
    // A merge of the target with one of its ancestors.
    let a = objects.commit_files(
        10,
        &[&t2, &t1],
        "a",
        &[("a.txt", "a\n"), ("x.txt", "x\n"), ("z.txt", "z\n")],
    );
    f.push(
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
    assert_eq!(result["new_target"], hex::encode(&a));
    assert_eq!(
        f.target(pb::RefKind::Bookmark, "main").await,
        Some(a.clone())
    );
}

#[tokio::test]
async fn compare_changes_group_merged_and_pushed_changes() {
    let f = Fixture::new("alice/compare").await;
    let mut objects = Objects::new();
    let t0 = objects.commit_files(3, &[], "base", BASE);
    let t1 = objects.commit_files(1, &[&t0], "pushed", &[("a.txt", "a\n"), ("t.txt", "t\n")]);
    let a = objects.commit_files(
        10,
        &[&t1],
        "a",
        &[("a.txt", "a\n"), ("t.txt", "t\n"), ("x.txt", "x\n")],
    );
    let b = objects.commit_files(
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
    f.push(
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
    assert_eq!(result["new_target"], hex::encode(&b));
    // A change pushed straight onto the target after the merge.
    let mut objects = Objects::new();
    let d = objects.commit_files(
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
    f.push(objects, vec![update("main", Some(&b), Some(&d))])
        .await;

    let resource = format!("compare/commit_id({})/main/changes", hex::encode(&t0));
    let (status, body) = f.rest(&f.alice, "GET", &resource, &[], None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["revset"],
        format!(
            "commit_id({})..commit_id({})",
            hex::encode(&t0),
            hex::encode(&d)
        )
    );
    assert_eq!(body["from"]["commitId"], hex::encode(&t0));
    assert_eq!(body["to"]["commitId"], hex::encode(&d));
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
            (Value::Null, vec![(hex::encode(&d), 1, 0)]),
            (
                json!({
                    "proposalNumber": 1,
                    "proposalTitle": "Feature",
                    "sourceRef": "feature",
                    "mergeOrder": 1,
                    "mergedBy": "dave",
                    "mergedAt": merged_at,
                }),
                vec![(hex::encode(&b), 3, 1), (hex::encode(&a), 1, 0)],
            ),
            (Value::Null, vec![(hex::encode(&t1), 1, 0)]),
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

/// Another proposal lands the commits of this one as they are. A merge then records that, which
/// closes its issues and frees what depends on it.
#[tokio::test]
async fn a_proposal_whose_commits_landed_unchanged_can_be_recorded_as_merged() {
    for anonymous in [false, true] {
        let f = Fixture::new("alice/same").await;
        let mut objects = Objects::new();
        let t1 = objects.commit_files(1, &[], "trunk", BASE);
        let a = objects.commit_files(10, &[&t1], "a", &[("a.txt", "a1\n")]);
        let b = objects.commit_files(11, &[&a], "b", &[("a.txt", "a2\n")]);
        let bookmarks = [("main", &t1), ("one", &a), ("two", &b)];
        let bookmarks = bookmarks.map(|(name, id)| update(name, None, Some(id)));
        f.push(objects, bookmarks.to_vec()).await;
        let source = if anonymous {
            json!({ "anonymous": { "head_commit_id": hex::encode(&a) } })
        } else {
            json!({ "bookmark": "one" })
        };
        f.create(source, vec![]).await;
        f.create(json!({ "bookmark": "two" }), vec![]).await;
        f.approve(1, &[(10, &a)]).await;
        f.approve(2, &[(10, &a), (11, &b)]).await;
        let (status, body) = f.merge(2, false, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["new_target"], hex::encode(&b));

        let detail = f.detail(1).await;
        assert_eq!(detail["proposal"]["next_group_mergeable"], true, "{detail}");
        let (status, body) = f.merge(1, false, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["new_target"], hex::encode(&b));
        assert_eq!(body["proposal"]["proposal"]["state"], "merged");
        assert_eq!(f.target(pb::RefKind::Bookmark, "main").await, Some(b));
    }
}

/// A source that was moved back to trunk proposes nothing.
#[tokio::test]
async fn a_source_moved_back_to_trunk_has_nothing_to_merge() {
    let f = Fixture::new("alice/back").await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", BASE);
    let a = objects.commit_files(10, &[&t1], "a", &[("a.txt", "a1\n")]);
    let bookmarks = [("main", &t1), ("one", &a)].map(|(name, id)| update(name, None, Some(id)));
    f.push(objects, bookmarks.to_vec()).await;
    f.configure(|row| row.trunk_merge_approvals_required = Set(0))
        .await;
    f.create(json!({ "bookmark": "one" }), vec![]).await;
    let back = super::push_request(Bytes::new(), vec![force("one", &t1)]);
    assert!(f.push_as(&f.alice, back).await.accepted);
    let detail = f.detail(1).await;
    assert_eq!(detail["proposal"]["next_group_mergeable"], false);
    assert_eq!(detail["proposal"]["change_count"], 0);
}

/// Proposal #2 is stacked on #1, whose merge rewrote their common change.
#[tokio::test]
async fn a_change_that_landed_through_another_proposal_takes_comments_and_shows_as_merged() {
    let f = Fixture::new("alice/stacked").await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", BASE);
    let t2 = objects.commit_files(2, &[&t1], "trunk 2", &[("a.txt", "a\n"), ("t.txt", "t\n")]);
    let a = objects.commit_files(10, &[&t1], "a", &[("a.txt", "a\n"), ("f.txt", "1\n")]);
    let b = objects.commit_files(11, &[&a], "b", &[("a.txt", "a\n"), ("f.txt", "1\n2\n")]);
    let c = objects.commit_files(12, &[&b], "c", &[("a.txt", "a\n"), ("f.txt", "1\n2\n3\n")]);
    let bookmarks = [("main", &t2), ("one", &a), ("two", &b)];
    let bookmarks = bookmarks.map(|(name, id)| update(name, None, Some(id)));
    f.push(objects, bookmarks.to_vec()).await;
    for source in ["one", "two"] {
        f.create(json!({ "bookmark": source }), vec![]).await;
    }
    f.approve(1, &[(10, &a)]).await;
    let (status, body) = f.merge(1, false, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_ne!(body["new_target"], hex::encode(&a));
    f.push(Objects::new(), vec![update("two", Some(&b), Some(&c))])
        .await;

    // The landed change added the first line.
    let thread = json!({
        "change_id": change(12), "commit_id": hex::encode(&c), "file_path": "f.txt",
        "side": "new", "line": 1, "body": "Why?",
    });
    let (status, thread) = f
        .rest(&f.bob, "POST", "proposals/2/threads", &[], Some(thread))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{thread}");
    assert_eq!(thread["change_id"], change(12));
    assert_eq!(thread["position"]["line"], 1);

    let (status, evolution) = f
        .rest(&f.bob, "GET", "proposals/2/evolution", &[], None)
        .await;
    assert_eq!(status, StatusCode::OK, "{evolution}");
    let rows = evolution["changes"].as_array().unwrap();
    let row = rows.iter().find(|row| row["change_id"] == change(10));
    let last = row.unwrap()["cells"].as_array().unwrap().last().unwrap();
    assert_eq!(last["transition"], "merged", "{evolution}");

    // The index page offers neither the source that merged nor one that trunk has.
    let mut objects = Objects::new();
    let new = objects.commit_files(13, &[&t1], "new", &[("a.txt", "new\n")]);
    let bookmarks = [("new", &new), ("old", &t1)].map(|(name, id)| update(name, None, Some(id)));
    f.push(objects, bookmarks.to_vec()).await;
    assert!(f.target(pb::RefKind::Bookmark, "one").await.is_some());
    let (state, _, context) = signed_in_member(&f.store).await;
    let viewer = super::guard(&context, &state).await;
    let index = rpc::proposal_index(&state, viewer, f.path.into(), None).await;
    let offered: Vec<String> = (index.unwrap().bookmarks.into_iter())
        .map(|bookmark| bookmark.name)
        .collect();
    assert_eq!(offered, ["new"]);
}

/// The rules of trunk change while a merge waits for its turn.
#[tokio::test]
async fn a_merge_that_waited_follows_the_rules_of_its_turn() {
    let f = Fixture::new("alice/waits").await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", BASE);
    let a = objects.commit_files(10, &[&t1], "a", &[("a.txt", "a1\n")]);
    let bookmarks = [("main", &t1), ("one", &a)].map(|(name, id)| update(name, None, Some(id)));
    f.push(objects, bookmarks.to_vec()).await;
    f.configure(|row| row.trunk_merge_approvals_required = Set(0))
        .await;
    f.create(json!({ "bookmark": "one" }), vec![]).await;
    let guard = indexer::lock(&rows::project_id(&*f.project().await)).await;
    let body = json!({ "head_commit_id": hex::encode(&a) });
    let change = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        f.configure(|row| row.trunk_merge_approvals_required = Set(1))
            .await;
        drop(guard);
    };
    let ((status, body), ()) = tokio::join!(f.merge(1, false, body), change);
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "not_mergeable"),
        "{body}"
    );
}
