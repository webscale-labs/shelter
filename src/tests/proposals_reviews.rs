//! Review data of proposals ([`crate::server::proposals::reviews`],
//! [`crate::server::proposals::evolution`]): reviews and approvals, `Viewed` and reviewed marks,
//! the timeline, the Evolution matrix, and interdiffs.

use std::ops::Deref;

use bytes::Bytes;
use chrono::Utc;
use sea_orm::{ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter};
use serde_json::{Value, json};
use treat::axum::http::StatusCode;

use super::fixture::ProjectFixture;
use super::objects::{Objects, change};
use super::{TestUser, code, force, update};
use crate::server::accounts::{self, AccountChange};
use crate::server::entities::{
    proposal_diff_comment, proposal_diff_thread, proposal_merge_group, proposal_review,
    proposal_revision, thread_comment,
};
use crate::server::enums::{
    DiffSide, ProjectRole, ProposalGroupState, ProposalMergeStrategy, ProposalReviewState,
    ProposalState,
};
use crate::server::proposals::{reviews, service, threads};
use crate::server::typeid::{
    ProposalDiffCommentId, ProposalDiffThreadId, ProposalMergeGroupId, ProposalReviewId,
    ThreadCommentId,
};

const PATH: &str = "alice/reviews";

/// A project that bob and carol maintain.
struct Fixture {
    project: ProjectFixture,
    /// Neither author nor maintainer.
    erin: TestUser,
}

impl Deref for Fixture {
    type Target = ProjectFixture;

    fn deref(&self) -> &ProjectFixture {
        &self.project
    }
}

impl Fixture {
    async fn new() -> Self {
        let project = ProjectFixture::new(PATH).await;
        for maintainer in [&project.bob, &project.carol] {
            project
                .collaborate(maintainer, ProjectRole::Maintainer, false)
                .await;
        }
        let erin = super::user_with_token(&project.state, "erin", false).await;
        Self { project, erin }
    }

    /// A successful GET of `resource` by `caller`.
    async fn get(&self, caller: &TestUser, resource: &str, query: &[(&str, &str)]) -> Value {
        let (status, body) = self.rest(caller, "GET", resource, query, None).await;
        assert_eq!(status, StatusCode::OK, "{resource}: {body}");
        body
    }

    /// A review by `caller`; gives the status and body.
    async fn review(&self, caller: &TestUser, body: Value) -> (StatusCode, Value) {
        self.rest(caller, "POST", "proposals/1/reviews", &[], Some(body))
            .await
    }

    /// A mark by `caller`; must succeed and gives the progress.
    async fn mark(&self, caller: &TestUser, method: &str, resource: &str) -> Value {
        let (status, body) = self.rest(caller, method, resource, &[], None).await;
        assert_eq!(status, StatusCode::OK, "{method} {resource}: {body}");
        body
    }
}

/// The approval counts of the groups of a detail.
fn approvals(detail: &Value) -> Vec<i64> {
    detail["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|group| group["gates"]["approvals"]["count"].as_i64().unwrap())
        .collect()
}

/// The transitions of a row of the Evolution matrix.
fn transitions(row: &Value) -> Vec<Value> {
    row["cells"]
        .as_array()
        .unwrap()
        .iter()
        .map(|cell| cell["transition"].clone())
        .collect()
}

#[tokio::test]
async fn reviews_marks_timeline_evolution_and_interdiffs() {
    let f = Fixture::new().await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", &[("a.txt", "a\n"), ("b.txt", "b\n")]);
    let c1 = objects.commit_files(10, &[&t1], "edit a", &[("a.txt", "a1\n"), ("b.txt", "b\n")]);
    let c2 = objects.commit_files(
        11,
        &[&c1],
        "edit b",
        &[("a.txt", "a1\n"), ("b.txt", "b1\n")],
    );
    f.push(
        objects,
        vec![
            update("main", None, Some(&t1)),
            update("feature", None, Some(&c2)),
        ],
    )
    .await;
    let create = json!({
        "title": "Feature",
        "source": { "bookmark": "feature" },
        "cuts": [change(10)],
    });
    let (status, detail) = f
        .rest(&f.alice, "POST", "proposals", &[], Some(create))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{detail}");
    let group1 = detail["groups"][0]["id"].as_str().unwrap().to_owned();
    assert_eq!(approvals(&detail), [0, 0]);

    // The author may only comment, and a comment needs something to say.
    let (status, body) = f.review(&f.alice, json!({ "state": "approved" })).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "not_allowed")
    );
    let (status, body) = f.review(&f.alice, json!({ "state": "commented" })).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::BAD_REQUEST, "empty_review")
    );
    let (status, own) = f
        .review(
            &f.alice,
            json!({ "state": "commented", "body": "Ready for review" }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{own}");
    assert_eq!(own["author"], "alice");
    assert_eq!(own["revision"], 1);
    assert_eq!(own["counts"], false);

    // Bob approves group 1, carol the whole stack.
    let (status, body) = f
        .review(
            &f.bob,
            json!({
                "state": "approved",
                "head_commit_id": hex::encode(&c2),
                "scope": { "group_id": "nope", "commit_ids": [] },
            }),
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::NOT_FOUND, "group_not_found")
    );
    let (status, bob_review) = f
        .review(
            &f.bob,
            json!({
                "state": "approved",
                "head_commit_id": hex::encode(&c2),
                "scope": { "group_id": group1, "commit_ids": [hex::encode(&c1)] },
            }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{bob_review}");
    assert_eq!(bob_review["group_id"], group1.as_str());
    assert_eq!(bob_review["counts"], true);
    assert_eq!(
        bob_review["commits"],
        json!([{ "change_id": change(10), "commit_id": hex::encode(&c1) }])
    );
    let detail = f.get(&f.alice, "proposals/1", &[]).await;
    assert_eq!(approvals(&detail), [1, 0]);
    assert_eq!(detail["groups"][0]["approved_by"], json!(["bob"]));

    let (status, carol_review) = f
        .review(
            &f.carol,
            json!({ "state": "approved", "head_commit_id": hex::encode(&c2) }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{carol_review}");
    assert_eq!(carol_review["group_id"], Value::Null);
    assert_eq!(carol_review["commits"].as_array().unwrap().len(), 2);
    let detail = f.get(&f.alice, "proposals/1", &[]).await;
    assert_eq!(approvals(&detail), [2, 1]);

    // A conversation comment just before carol's review.
    let row = f.row(1).await.unwrap();
    let carol_reviewed = proposal_review::Entity::find()
        .filter(proposal_review::Column::ProposalId.eq(row.proposal.id.clone()))
        .filter(proposal_review::Column::UserId.eq(f.carol.id.clone()))
        .one(&f.state.db)
        .await
        .unwrap()
        .unwrap()
        .created_at;
    let commented = carol_reviewed - chrono::TimeDelta::microseconds(1);
    thread_comment::ActiveModel {
        id: Set(ThreadCommentId::new()),
        work_item_id: Set(row.proposal.work_item_id.clone()),
        author_id: Set(f.carol.id.clone()),
        content: Set("Looks good so far".into()),
        created_at: Set(commented),
        updated_at: Set(commented),
    }
    .insert(&f.state.db)
    .await
    .unwrap();

    // A pending diff comment of bob's is submitted with his next review.
    let thread = proposal_diff_thread::ActiveModel {
        id: Set(ProposalDiffThreadId::new()),
        proposal_id: Set(row.proposal.id.clone()),
        change_id: Set(change(11)),
        file_path: Set("b.txt".into()),
        side: Set(DiffSide::New),
        line: Set(1),
        original_commit_id: Set(hex::encode(&c2)),
        original_revision_version: Set(1),
        resolved_at: Set(None),
        resolved_by_id: Set(None),
        created_at: Set(Utc::now()),
    }
    .insert(&f.state.db)
    .await
    .unwrap();
    let comment_id = ProposalDiffCommentId::new();
    proposal_diff_comment::ActiveModel {
        id: Set(comment_id.clone()),
        thread_id: Set(thread.id.clone()),
        author_id: Set(f.bob.id.clone()),
        review_id: Set(None),
        is_pending: Set(true),
        body: Set("Why b1?".into()),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
    }
    .insert(&f.state.db)
    .await
    .unwrap();
    let (status, commented) = f.review(&f.bob, json!({ "state": "commented" })).await;
    assert_eq!(status, StatusCode::CREATED, "{commented}");
    assert_eq!(commented["comment_count"], 1);
    let comment = proposal_diff_comment::Entity::find_by_id(comment_id)
        .one(&f.state.db)
        .await
        .unwrap()
        .unwrap();
    assert!(!comment.is_pending);
    assert_eq!(
        comment.review_id.unwrap().to_string(),
        commented["id"].as_str().unwrap()
    );
    // A comment review leaves bob's approval in place.
    let detail = f.get(&f.alice, "proposals/1", &[]).await;
    assert_eq!(approvals(&detail), [2, 1]);
    let reviews = f.get(&f.bob, "proposals/1/reviews", &[]).await;
    let states: Vec<&str> = reviews
        .as_array()
        .unwrap()
        .iter()
        .map(|review| review["state"].as_str().unwrap())
        .collect();
    assert_eq!(states, ["commented", "approved", "approved", "commented"]);

    let (status, body) = f
        .rest(&f.bob, "PUT", "proposals/1/files/viewed/z.txt", &[], None)
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::NOT_FOUND, "file_not_changed")
    );
    f.mark(&f.bob, "PUT", "proposals/1/files/viewed/a.txt")
        .await;
    f.mark(&f.bob, "PUT", "proposals/1/files/viewed/b.txt")
        .await;
    f.mark(
        &f.bob,
        "PUT",
        &format!("proposals/1/changes/{}/reviewed", change(10)),
    )
    .await;
    let progress = f
        .mark(
            &f.bob,
            "PUT",
            &format!("proposals/1/changes/{}/reviewed", change(11)),
        )
        .await;
    assert_eq!(progress["viewed_files"], json!(["a.txt", "b.txt"]));
    assert_eq!(
        (
            progress["files_viewed"].as_i64(),
            progress["file_count"].as_i64()
        ),
        (Some(2), Some(2))
    );
    assert_eq!(
        progress["reviewed_changes"],
        json!([change(10), change(11)])
    );
    assert_eq!(progress["change_count"], 2);
    let (status, body) = f
        .rest(
            &f.bob,
            "PUT",
            "proposals/1/changes/zzzz/reviewed",
            &[],
            None,
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::NOT_FOUND, "change_not_found")
    );
    // Alice's progress is her own.
    let progress = f.get(&f.alice, "proposals/1/progress", &[]).await;
    assert_eq!(progress["files_viewed"], 0);

    let mut objects = Objects::new();
    let c2b = objects.commit_files(
        11,
        &[&c1],
        "edit b",
        &[("a.txt", "a1\n"), ("b.txt", "b2\n")],
    );
    let c3 = objects.commit_files(
        12,
        &[&c2b],
        "add c",
        &[("a.txt", "a1\n"), ("b.txt", "b2\n"), ("c.txt", "c\n")],
    );
    f.push(objects, vec![update("feature", Some(&c2), Some(&c3))])
        .await;
    let progress = f.get(&f.bob, "proposals/1/progress", &[]).await;
    assert_eq!(progress["viewed_files"], json!(["a.txt"]));
    assert_eq!(progress["file_count"], 3);
    assert_eq!(progress["reviewed_changes"], json!([change(10)]));
    assert_eq!(progress["change_count"], 3);
    // Bob's approval of group 1 (change 10, unchanged) holds; carol's no longer covers group 2.
    let detail = f.get(&f.alice, "proposals/1", &[]).await;
    assert_eq!(detail["proposal"]["revision"], 2);
    assert_eq!(approvals(&detail), [2, 0]);
    let progress = f
        .mark(
            &f.bob,
            "DELETE",
            &format!("proposals/1/changes/{}/reviewed", change(10)),
        )
        .await;
    assert_eq!(progress["changes_reviewed"], 0);
    let progress = f
        .mark(&f.bob, "DELETE", "proposals/1/files/viewed/a.txt")
        .await;
    assert_eq!(progress["files_viewed"], 0);
    f.mark(&f.bob, "PUT", "proposals/1/files/viewed/b.txt")
        .await;

    let mut objects = Objects::new();
    let c1c = objects.commit_files(10, &[&t1], "edit a", &[("a.txt", "a2\n"), ("b.txt", "b\n")]);
    let c2c = objects.commit_files(
        11,
        &[&c1c],
        "edit b",
        &[("a.txt", "a2\n"), ("b.txt", "b2\n")],
    );
    let c3c = objects.commit_files(
        12,
        &[&c2c],
        "add c",
        &[("a.txt", "a2\n"), ("b.txt", "b2\n"), ("c.txt", "c\n")],
    );
    f.push(objects, vec![update("feature", Some(&c3), Some(&c3c))])
        .await;
    // b.txt's combined diff is unchanged, so it stays viewed.
    let progress = f.get(&f.bob, "proposals/1/progress", &[]).await;
    assert_eq!(progress["viewed_files"], json!(["b.txt"]));

    let evolution = f.get(&f.bob, "proposals/1/evolution", &[]).await;
    let versions: Vec<i64> = evolution["revisions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|column| column["revision"]["version"].as_i64().unwrap())
        .collect();
    assert_eq!(versions, [1, 2, 3]);
    assert!(evolution["revisions"][0]["available"].as_bool().unwrap());
    assert_eq!(
        evolution["revisions"][0]["reviews"]
            .as_array()
            .unwrap()
            .len(),
        4
    );
    let rows = evolution["changes"].as_array().unwrap();
    let ids: Vec<&str> = rows
        .iter()
        .map(|row| row["change_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [change(10), change(11), change(12)]);
    assert_eq!(
        transitions(&rows[0]),
        [json!("new"), json!("unchanged"), json!("rewritten")]
    );
    assert_eq!(
        transitions(&rows[1]),
        [json!("new"), json!("rewritten"), json!("rebased")]
    );
    assert_eq!(
        transitions(&rows[2]),
        [Value::Null, json!("new"), json!("rebased")]
    );
    assert_eq!(rows[1]["cells"][2]["commit_id"], hex::encode(&c2c));
    assert_eq!(rows[2]["cells"][0]["commit_id"], Value::Null);
    assert_eq!(rows[2]["description"], "add c");

    let statuses = |interdiff: &Value| -> Vec<(String, String)> {
        interdiff["changes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|change| {
                (
                    change["change_id"].as_str().unwrap().to_owned(),
                    change["status"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    };
    let latest = f.get(&f.bob, "proposals/1/interdiff", &[]).await;
    assert_eq!(latest["truncated"], false);
    assert_eq!(
        (
            latest["from"]["version"].as_i64(),
            latest["to"]["version"].as_i64()
        ),
        (Some(2), Some(3))
    );
    assert_eq!(
        statuses(&latest),
        [
            (change(10), "changed".to_owned()),
            (change(11), "rebase_only".to_owned()),
            (change(12), "rebase_only".to_owned()),
        ]
    );
    let files = latest["changes"][0]["diff"]["files"].as_array().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["path"], "a.txt");
    let hidden = f
        .get(
            &f.bob,
            "proposals/1/interdiff",
            &[("from", "2"), ("to", "3"), ("hide_rebase_only", "true")],
        )
        .await;
    assert_eq!(statuses(&hidden), [(change(10), "changed".to_owned())]);
    let first = f
        .get(
            &f.bob,
            "proposals/1/interdiff",
            &[("from", "1"), ("to", "2")],
        )
        .await;
    assert_eq!(
        statuses(&first),
        [
            (change(10), "unchanged".to_owned()),
            (change(11), "changed".to_owned()),
            (change(12), "added".to_owned()),
        ]
    );
    assert_eq!(first["changes"][1]["diff"]["files"][0]["path"], "b.txt");
    assert_eq!(first["changes"][2]["diff"]["files"][0]["path"], "c.txt");
    let (status, body) = f
        .rest(
            &f.bob,
            "GET",
            "proposals/1/interdiff",
            &[("from", "9")],
            None,
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::NOT_FOUND, "revision_not_found")
    );

    let timeline = f.get(&f.bob, "proposals/1/timeline", &[]).await;
    let items = timeline["items"].as_array().unwrap();
    let times: Vec<&str> = items
        .iter()
        .map(|item| item["created_at"].as_str().unwrap())
        .collect();
    let parse = |text: &str| chrono::DateTime::parse_from_rfc3339(text).unwrap();
    assert!(
        times
            .windows(2)
            .all(|pair| parse(pair[0]) <= parse(pair[1])),
        "{timeline}"
    );
    let kinds: Vec<String> = items
        .iter()
        .filter(|item| item["kind"] != "event")
        .map(|item| match item["kind"].as_str().unwrap() {
            "revision" => format!("revision {}", item["revision"]["version"]),
            "review" => format!(
                "{} {}",
                item["actor"].as_str().unwrap(),
                item["review"]["state"].as_str().unwrap()
            ),
            "comment" => format!("comment {}", item["comment"]["body"].as_str().unwrap()),
            other => other.to_owned(),
        })
        .collect();
    assert_eq!(
        kinds,
        [
            "revision 1",
            "alice commented",
            "bob approved",
            "comment Looks good so far",
            "carol approved",
            "bob commented",
            "revision 2",
            "revision 3",
        ]
    );

    // A closed proposal takes no review and no marks.
    let (status, body) = f
        .rest(
            &f.alice,
            "PATCH",
            "proposals/1",
            &[],
            Some(json!({ "state": "closed" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = f.review(&f.bob, json!({ "state": "approved" })).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "proposal_closed")
    );
    let (status, body) = f
        .rest(&f.bob, "PUT", "proposals/1/files/viewed/a.txt", &[], None)
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "proposal_closed")
    );
}

/// Creates proposal #1 from bookmark `feature` as alice.
async fn create_proposal(f: &Fixture) {
    let create = json!({ "title": "Feature", "source": { "bookmark": "feature" } });
    let (status, detail) = f
        .rest(&f.alice, "POST", "proposals", &[], Some(create))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{detail}");
}

#[tokio::test]
async fn reviews_check_the_head_and_count_only_maintainer_approvals() {
    let f = Fixture::new().await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", &[("a.txt", "a\n")]);
    let c1 = objects.commit_files(10, &[&t1], "edit a", &[("a.txt", "a1\n")]);
    f.push(
        objects,
        vec![
            update("main", None, Some(&t1)),
            update("feature", None, Some(&c1)),
        ],
    )
    .await;
    create_proposal(&f).await;

    // A non-maintainer's approval is recorded and shown, but does not count.
    let (status, review) = f
        .review(
            &f.erin,
            json!({ "state": "approved", "head_commit_id": hex::encode(&c1) }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{review}");
    assert_eq!(review["counts"], false);
    let (status, review) = f
        .review(
            &f.bob,
            json!({ "state": "approved", "head_commit_id": hex::encode(&c1) }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{review}");
    assert_eq!(review["counts"], true);
    let reviews = f.get(&f.alice, "proposals/1/reviews", &[]).await;
    let counts: Vec<(&str, bool)> = reviews
        .as_array()
        .unwrap()
        .iter()
        .map(|review| {
            (
                review["author"].as_str().unwrap(),
                review["counts"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(counts, [("erin", false), ("bob", true)]);

    // A push moves the head: a review of the head the reviewer saw is stale, and not recorded.
    let mut objects = Objects::new();
    let c2 = objects.commit_files(10, &[&t1], "edit a", &[("a.txt", "a2\n")]);
    f.push(objects, vec![update("feature", Some(&c1), Some(&c2))])
        .await;
    let (status, body) = f
        .review(
            &f.carol,
            json!({ "state": "approved", "head_commit_id": hex::encode(&c1) }),
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "stale_state"),
        "{body}"
    );
    let reviews = f.get(&f.alice, "proposals/1/reviews", &[]).await;
    assert_eq!(reviews.as_array().unwrap().len(), 2);
    let (status, review) = f
        .review(
            &f.carol,
            json!({ "state": "approved", "head_commit_id": hex::encode(&c2) }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{review}");
    assert_eq!(
        review["commits"],
        json!([{ "change_id": change(10), "commit_id": hex::encode(&c2) }])
    );
}

/// A review racing a close either lands while the proposal is open or is refused: submitting
/// holds the project's indexer lock from reading the state through its commit.
#[tokio::test]
async fn a_review_racing_a_close_never_lands_on_the_closed_proposal() {
    let f = Fixture::new().await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", &[("a.txt", "a\n")]);
    let c1 = objects.commit_files(10, &[&t1], "edit a", &[("a.txt", "a1\n")]);
    f.push(
        objects,
        vec![
            update("main", None, Some(&t1)),
            update("feature", None, Some(&c1)),
        ],
    )
    .await;
    create_proposal(&f).await;
    for round in 0..6 {
        if round > 0 {
            let (status, body) = f
                .rest(
                    &f.alice,
                    "PATCH",
                    "proposals/1",
                    &[],
                    Some(json!({ "state": "open" })),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        let close = f.rest(
            &f.alice,
            "PATCH",
            "proposals/1",
            &[],
            Some(json!({ "state": "closed" })),
        );
        let review = f.review(
            &f.bob,
            json!({
                "state": "approved",
                "body": format!("round {round}"),
                "head_commit_id": hex::encode(&c1),
            }),
        );
        let ((closed, close_body), (reviewed, review_body)) = tokio::join!(close, review);
        assert_eq!(closed, StatusCode::OK, "{close_body}");
        match reviewed {
            StatusCode::CREATED => {
                let closed_at = f.row(1).await.unwrap().proposal.closed_at.unwrap();
                let created = chrono::DateTime::parse_from_rfc3339(
                    review_body["created_at"].as_str().unwrap(),
                )
                .unwrap();
                assert!(
                    created <= closed_at,
                    "review {created} after the close {closed_at}"
                );
            }
            StatusCode::CONFLICT => assert_eq!(code(&review_body), "proposal_closed"),
            other => panic!("{other}: {review_body}"),
        }
    }
}

/// A change that left a revision is `merged` there only when a group that had merged by the
/// revision's operation holds it; a later merge does not rewrite earlier history.
#[tokio::test]
async fn evolution_classifies_a_missing_change_by_the_merges_of_its_time() {
    let f = Fixture::new().await;
    // Revision 1: changes 10 and 11; revision 2 abandons 10; revision 3 restores it.
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", &[("a.txt", "a\n"), ("b.txt", "b\n")]);
    let a = objects.commit_files(10, &[&t1], "edit a", &[("a.txt", "a1\n"), ("b.txt", "b\n")]);
    let b = objects.commit_files(11, &[&a], "edit b", &[("a.txt", "a1\n"), ("b.txt", "b1\n")]);
    f.push(
        objects,
        vec![
            update("main", None, Some(&t1)),
            update("feature", None, Some(&b)),
        ],
    )
    .await;
    create_proposal(&f).await;
    let mut objects = Objects::new();
    let b2 = objects.commit_files(11, &[&t1], "edit b", &[("a.txt", "a\n"), ("b.txt", "b1\n")]);
    f.push(objects, vec![update("feature", Some(&b), Some(&b2))])
        .await;
    f.push(Objects::new(), vec![update("feature", Some(&b2), Some(&b))])
        .await;
    let row = f.row(1).await.unwrap();
    let revisions = proposal_revision::Entity::find()
        .filter(proposal_revision::Column::ProposalId.eq(row.proposal.id.clone()))
        .all(&f.state.db)
        .await
        .unwrap();
    let op_seq = |version: i32| {
        revisions
            .iter()
            .find(|revision| revision.version == version)
            .unwrap()
            .op_seq
    };
    // Change 10 lands after revision 3.
    let now = Utc::now();
    let group = proposal_merge_group::ActiveModel {
        id: Set(ProposalMergeGroupId::new()),
        proposal_id: Set(row.proposal.id.clone()),
        title: Set(None),
        state: Set(ProposalGroupState::Merged),
        boundary_change_id: Set(None),
        merge_order: Set(Some(1)),
        merge_strategy: Set(Some(ProposalMergeStrategy::Rebase)),
        merged_by_id: Set(None),
        merged_op_seq: Set(Some(op_seq(3) + 1)),
        merged_base_commit_id: Set(None),
        merged_head_commit_id: Set(None),
        merged_change_ids: Set(Some(json!([change(10)]))),
        merged_at: Set(Some(now)),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(&f.state.db)
    .await
    .unwrap();
    let row_of = |evolution: &Value| -> Vec<Value> {
        let rows = evolution["changes"].as_array().unwrap();
        let found = rows
            .iter()
            .find(|row| row["change_id"] == change(10))
            .unwrap_or_else(|| panic!("no change 10 in {evolution}"));
        transitions(found)
    };
    let evolution = f.get(&f.bob, "proposals/1/evolution", &[]).await;
    assert_eq!(
        row_of(&evolution),
        [json!("new"), json!("abandoned"), json!("new")]
    );
    // Had it landed before revision 2, it would be merged there.
    let mut early: proposal_merge_group::ActiveModel = group.into();
    early.merged_op_seq = Set(Some(op_seq(2)));
    early.update(&f.state.db).await.unwrap();
    let evolution = f.get(&f.bob, "proposals/1/evolution", &[]).await;
    assert_eq!(
        row_of(&evolution),
        [json!("new"), json!("merged"), json!("new")]
    );
}

/// The approval of a banned maintainer doesn't count, until the ban is lifted.
#[tokio::test]
async fn a_ban_takes_approvals_back() {
    let f = Fixture::new().await;
    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", &[("a.txt", "a\n")]);
    let c1 = objects.commit_files(10, &[&t1], "edit a", &[("a.txt", "a1\n")]);
    let bookmarks = [("main", &t1), ("feature", &c1)];
    let bookmarks = bookmarks.map(|(name, commit)| update(name, None, Some(commit)));
    f.push(objects, bookmarks.to_vec()).await;
    create_proposal(&f).await;
    let approve = json!({ "state": "approved", "head_commit_id": hex::encode(&c1) });
    let (status, body) = f.review(&f.bob, approve).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let shown = async || {
        let (status, detail) = f.rest(&f.alice, "GET", "proposals/1", &[], None).await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        approvals(&detail)
    };
    assert_eq!(shown().await, [1]);
    for (change, counted) in [(AccountChange::Ban, 0), (AccountChange::Unban, 1)] {
        accounts::apply(&f.state, &f.dave.user, &f.bob.user.id, change)
            .await
            .unwrap();
        assert_eq!(shown().await, [counted]);
    }
}

/// Four changes on trunk in the proposal #1 of alice, with a cut after the first.
async fn four_changes(f: &Fixture) -> Vec<Bytes> {
    let mut objects = Objects::new();
    let trunk = objects.commit_files(1, &[], "trunk", &[("a.txt", "0\n")]);
    let mut commits = vec![trunk.clone()];
    for seed in 10..14 {
        let text = format!("{seed}\n");
        let parent = commits.last().unwrap().clone();
        commits.push(objects.commit_files(seed, &[&parent], "edit", &[("a.txt", &text)]));
    }
    let head = commits.last().unwrap().clone();
    f.push(
        objects,
        vec![
            update("main", None, Some(&trunk)),
            update("feature", None, Some(&head)),
        ],
    )
    .await;
    create_proposal(f).await;
    let cut = format!("proposals/1/cuts/{}", change(10));
    let (status, body) = f.rest(&f.alice, "PUT", &cut, &[], Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    commits.remove(0);
    commits
}

/// Moves the cut of `caller` from after change `from` to after `to`.
async fn move_cut(f: &Fixture, caller: &TestUser, from: u8, to: u8) {
    let cut = format!("proposals/1/cuts/{}", change(to));
    let body = json!({ "replaces": change(from) });
    let (status, body) = f.rest(caller, "PUT", &cut, &[], Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// An approval of the group `id`, seen with `commits`.
fn approval(id: &Value, commits: &[Bytes], head: &Bytes) -> Value {
    let commits: Vec<String> = commits.iter().map(hex::encode).collect();
    json!({
        "state": "approved",
        "head_commit_id": hex::encode(head),
        "scope": { "group_id": id, "commit_ids": commits },
    })
}

#[tokio::test]
async fn an_approval_covers_only_the_changes_its_reviewer_saw() {
    let f = Fixture::new().await;
    let commits = four_changes(&f).await;
    let head = &commits[3];
    let detail = f.get(&f.bob, "proposals/1", &[]).await;
    let group = detail["groups"][0]["id"].clone();
    let seen = &commits[..1];

    // The author puts two more changes into the group that bob has open.
    move_cut(&f, &f.alice, 10, 12).await;
    let (status, body) = f.review(&f.bob, approval(&group, seen, head)).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "stale_state"),
        "{body}"
    );
    let detail = f.get(&f.bob, "proposals/1", &[]).await;
    assert_eq!(approvals(&detail), [0, 0]);
    let (status, body) = f.review(&f.bob, json!({ "state": "approved" })).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::BAD_REQUEST, "bad_commit_id")
    );

    // The cut moves while two maintainers approve what they see.
    let mut at = 12;
    for _ in 0..8 {
        let count = usize::from(at - 9);
        let to = if at == 12 { 10 } else { 12 };
        let seen = &commits[..count];
        let (bob, carol, ()) = tokio::join!(
            f.review(&f.bob, approval(&group, seen, head)),
            f.review(&f.carol, approval(&group, seen, head)),
            move_cut(&f, &f.alice, at, to),
        );
        for (status, body) in [bob, carol] {
            if status == StatusCode::CREATED {
                assert_eq!(body["commits"].as_array().unwrap().len(), count, "{body}");
            } else {
                assert_eq!(code(&body), "stale_state", "{body}");
            }
        }
        at = to;
    }
}

#[tokio::test]
async fn two_users_approve_and_cut_at_once() {
    let f = Fixture::new().await;
    let commits = four_changes(&f).await;
    let head = hex::encode(&commits[3]);
    let approve = json!({ "state": "approved", "head_commit_id": head });
    let (bob, carol) = tokio::join!(
        f.review(&f.bob, approve.clone()),
        f.review(&f.carol, approve)
    );
    assert_eq!([bob.0, carol.0], [StatusCode::CREATED; 2]);

    // The same cut twice is one.
    let cut = |by, seed| {
        let cut = format!("proposals/1/cuts/{}", change(seed));
        let f = &f;
        async move { f.rest(by, "PUT", &cut, &[], Some(json!({}))).await }
    };
    let results = tokio::join!(
        cut(&f.alice, 11),
        cut(&f.bob, 12),
        cut(&f.alice, 12),
        cut(&f.bob, 11)
    );
    for (status, body) in [results.0, results.1, results.2, results.3] {
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let detail = f.get(&f.bob, "proposals/1", &[]).await;
    assert_eq!(approvals(&detail), [2, 2, 2, 2]);
}

/// Both commits of a divergent change are reviewed, so that the stack can merge.
#[tokio::test]
async fn an_approval_covers_every_commit_of_a_divergent_change() {
    let f = Fixture::new().await;
    let mut objects = Objects::new();
    let trunk = objects.commit_files(1, &[], "trunk", &[("a.txt", "0\n")]);
    let one = objects.commit_files(10, &[&trunk], "one", &[("a.txt", "1\n")]);
    let two = objects.commit_files(10, &[&one], "two", &[("a.txt", "2\n")]);
    f.push(
        objects,
        vec![
            update("main", None, Some(&trunk)),
            update("feature", None, Some(&two)),
        ],
    )
    .await;
    create_proposal(&f).await;
    let approve = json!({ "state": "approved", "head_commit_id": hex::encode(&two) });
    let (status, review) = f.review(&f.bob, approve).await;
    assert_eq!(status, StatusCode::CREATED, "{review}");
    assert_eq!(review["commits"].as_array().unwrap().len(), 2);
    let detail = f.get(&f.bob, "proposals/1", &[]).await;
    assert_eq!(approvals(&detail), [1]);
}

#[tokio::test]
async fn the_approval_of_a_banned_maintainer_no_longer_counts() {
    let f = Fixture::new().await;
    let commits = four_changes(&f).await;
    let approve = json!({ "state": "approved", "head_commit_id": hex::encode(&commits[3]) });
    let (status, review) = f.review(&f.bob, approve).await;
    assert_eq!(status, StatusCode::CREATED, "{review}");
    let detail = f.get(&f.alice, "proposals/1", &[]).await;
    assert_eq!(approvals(&detail), [1, 1]);
    f.state.auth.ban(&f.bob.user.id).await.unwrap();
    let detail = f.get(&f.alice, "proposals/1", &[]).await;
    assert_eq!(approvals(&detail), [0, 0]);
    let reviews = f.get(&f.alice, "proposals/1/reviews", &[]).await;
    assert_eq!(reviews[0]["counts"], false);
}

/// One account can't fill a proposal with reviews.
#[tokio::test]
async fn a_user_has_a_limit_of_reviews() {
    let f = Fixture::new().await;
    let commits = four_changes(&f).await;
    let row = f.row(1).await.unwrap();
    let old = (0..reviews::MAX_USER_REVIEWS).map(|_| proposal_review::ActiveModel {
        id: Set(ProposalReviewId::new()),
        proposal_id: Set(row.proposal.id.clone()),
        user_id: Set(f.erin.id.clone()),
        state: Set(ProposalReviewState::Commented),
        content: Set(Some("spam".into())),
        op_seq: Set(1),
        target_group_id: Set(None),
        created_at: Set(Utc::now()),
    });
    proposal_review::Entity::insert_many(old)
        .exec(&f.state.db)
        .await
        .unwrap();
    let approve = json!({ "state": "approved", "head_commit_id": hex::encode(&commits[3]) });
    let (status, body) = f.review(&f.erin, approve.clone()).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "review_limit")
    );
    let (status, body) = f.review(&f.bob, approve).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

/// Whether each unmerged group is a draft.
async fn drafts(f: &Fixture) -> Vec<bool> {
    let detail = f.get(&f.alice, "proposals/1", &[]).await;
    let groups = detail["groups"].as_array().unwrap().iter();
    groups
        .map(|group| {
            let draft = group["gates"]["draft"].as_bool().unwrap();
            assert_eq!(group["state"] == "draft", draft, "{group}");
            draft
        })
        .collect()
}

#[tokio::test]
async fn a_draft_group_stays_a_draft_when_its_cut_moves_or_goes() {
    let f = Fixture::new().await;
    let commits = four_changes(&f).await;
    let path = f.project_path();
    let mark = async |group: usize, draft: bool| {
        let detail = f.get(&f.alice, "proposals/1", &[]).await;
        let id = detail["groups"][group]["id"].as_str().unwrap().to_owned();
        service::set_group_draft(&f.state, &f.alice.user, &path, 1, &id, draft)
            .await
            .unwrap();
    };
    mark(0, true).await;
    assert_eq!(drafts(&f).await, [true, false]);
    move_cut(&f, &f.alice, 10, 12).await;
    assert_eq!(drafts(&f).await, [true, false]);
    // A cut in the middle of the draft, by another user.
    let cut = format!("proposals/1/cuts/{}", change(10));
    let put = f.rest(&f.bob, "PUT", &cut, &[], Some(json!({})));
    assert_eq!(put.await.0, StatusCode::OK);
    assert_eq!(drafts(&f).await, [true, true, false]);
    let removed = f.rest(&f.bob, "DELETE", &cut, &[], None).await;
    assert_eq!(removed.0, StatusCode::OK);
    assert_eq!(drafts(&f).await, [true, false]);

    // A push abandons what comes after the first change, and with it the cut.
    move_cut(&f, &f.alice, 12, 10).await;
    mark(1, false).await;
    assert_eq!(drafts(&f).await, [true, false]);
    let feature = update("feature", Some(&commits[3]), Some(&commits[0]));
    let push = super::push_request(Bytes::new(), vec![feature]);
    let pushed = f.push_as(&f.alice, push).await;
    assert!(pushed.accepted, "{pushed:?}");
    assert_eq!(drafts(&f).await, [true]);
    // The only group that is left can be marked ready.
    mark(0, false).await;
    assert_eq!(drafts(&f).await, [false]);

    // Closed and opened again, a draft is still one.
    for state in ["draft", "closed"] {
        let body = Some(json!({ "state": state }));
        let (status, body) = f.rest(&f.alice, "PATCH", "proposals/1", &[], body).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    // Again from a page that is out of date, it changes nothing.
    for _ in 0..2 {
        let detail = service::reopen(&f.state, &f.alice.user, &path, 1).await;
        assert_eq!(detail.unwrap().proposal.state, ProposalState::Draft);
    }
}

/// The draft mark goes with the changes that had it, but not from a group with new ones.
#[tokio::test]
async fn a_group_is_ready_once_the_draft_changes_left_it() {
    for replaced in [false, true] {
        let f = Fixture::new().await;
        let commits = four_changes(&f).await;
        let path = f.project_path();
        let detail = f.get(&f.alice, "proposals/1", &[]).await;
        let id = detail["groups"][1]["id"].as_str().unwrap();
        service::set_group_draft(&f.state, &f.alice.user, &path, 1, id, true)
            .await
            .unwrap();
        assert_eq!(drafts(&f).await, [false, true]);
        let mut objects = Objects::new();
        let head = if replaced {
            objects.commit_files(20, &[&commits[0]], "new", &[("a.txt", "new\n")])
        } else {
            commits[0].clone()
        };
        f.push(objects, vec![force("feature", &head)]).await;
        let expected: &[bool] = if replaced { &[false, true] } else { &[false] };
        assert_eq!(drafts(&f).await, expected);
    }
}

/// The draft change 11 squashed into the change below it, which a push then has with new content.
#[tokio::test]
async fn squashing_a_draft_down_makes_its_target_a_draft() {
    // Whether changes on top of the draft are in a group of their own, and stay.
    for with_rest in [false, true] {
        let f = Fixture::new().await;
        let commits = four_changes(&f).await;
        let path = f.project_path();
        if with_rest {
            let cut = format!("proposals/1/cuts/{}", change(11));
            let put = f.rest(&f.alice, "PUT", &cut, &[], Some(json!({}))).await;
            assert_eq!(put.0, StatusCode::OK);
        }
        let detail = f.get(&f.alice, "proposals/1", &[]).await;
        let id = detail["groups"][1]["id"].as_str().unwrap();
        service::set_group_draft(&f.state, &f.alice.user, &path, 1, id, true)
            .await
            .unwrap();
        let mut objects = Objects::new();
        let trunk = objects.commit_files(1, &[], "trunk", &[("a.txt", "0\n")]);
        let mut head = objects.commit_files(10, &[&trunk], "edit", &[("a.txt", "11\n")]);
        assert_ne!(head, commits[0]);
        if with_rest {
            for seed in 12..14 {
                let text = format!("{seed}\n");
                head = objects.commit_files(seed, &[&head], "edit", &[("a.txt", &text)]);
            }
        }
        f.push(objects, vec![force("feature", &head)]).await;
        let expected: &[bool] = if with_rest { &[true, false] } else { &[true] };
        assert_eq!(drafts(&f).await, expected);
    }
}

/// The timeline comes in pages, each with a limited number of entries and length of text, that lead to
/// all of it.
#[tokio::test]
async fn the_timeline_comes_in_pages() {
    let f = Fixture::new().await;
    let commits = four_changes(&f).await;
    let path = f.project_path();
    for index in 0..60 {
        // Long ones come fewer at a time.
        let text = match index {
            50.. => "x".repeat(30_000),
            _ => index.to_string(),
        };
        if index % 10 == 0 {
            let body = json!({ "state": "commented", "body": text });
            assert_eq!(f.review(&f.erin, body).await.0, StatusCode::CREATED);
        } else {
            reviews::add_comment(&f.state, &f.bob.user, &path, 1, &text)
                .await
                .unwrap();
        }
    }
    let approve = json!({ "state": "approved", "head_commit_id": hex::encode(&commits[3]) });
    assert_eq!(f.review(&f.erin, approve).await.0, StatusCode::CREATED);

    let (mut lengths, mut texts) = (Vec::new(), Vec::new());
    let mut until: Option<String> = None;
    loop {
        let query: Vec<_> = until.iter().map(|id| ("until", id.as_str())).collect();
        let page = f.get(&f.bob, "proposals/1/timeline", &query).await;
        assert_eq!(page["later"], until.is_some());
        assert_eq!(
            page["reviewers"],
            json!([{ "username": "erin", "state": "approved", "group_id": null }])
        );
        let items = page["items"].as_array().unwrap();
        lengths.push(items.len());
        texts.extend(items.iter().rev().filter_map(|item| {
            let body = [&item["comment"]["body"], &item["review"]["body"]];
            body.iter().find_map(|body| body.as_str()).map(str::len)
        }));
        match page["earlier"].as_str() {
            Some(earlier) => until = Some(earlier.to_owned()),
            None => break,
        }
    }
    // The approval has no text.
    assert_eq!(lengths[..4], [5, 4, 25, 25]);
    let expected = (0..60).rev().map(|index: usize| match index {
        50.. => 30_000,
        _ => index.to_string().len(),
    });
    assert_eq!(texts, expected.collect::<Vec<_>>());
    // An unknown entry gives the last page.
    let last = f.get(&f.bob, "proposals/1/timeline", &[("until", "x")]);
    assert_eq!(last.await["later"], false);
}

/// Only the latest verdict on a change counts, and the text of reviews is limited.
#[tokio::test]
async fn a_later_verdict_replaces_an_approval_and_texts_have_a_limit() {
    let f = Fixture::new().await;
    let commits = four_changes(&f).await;
    let head = hex::encode(&commits[3]);
    let detail = f.get(&f.bob, "proposals/1", &[]).await;
    let group = &detail["groups"][0]["id"];
    let verdict = async |state: &str, scoped: bool| {
        let mut body = json!({ "state": state, "body": "x", "head_commit_id": head });
        if scoped {
            let seen = [hex::encode(&commits[0])];
            body["scope"] = json!({ "group_id": group, "commit_ids": seen });
        }
        let (status, body) = f.review(&f.bob, body).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        approvals(&f.get(&f.bob, "proposals/1", &[]).await)
    };
    assert_eq!(verdict("approved", false).await, [1, 1]);
    assert_eq!(verdict("changes_requested", true).await, [0, 1]);
    assert_eq!(verdict("commented", false).await, [0, 1]);
    assert_eq!(verdict("approved", true).await, [1, 1]);
    assert_eq!(verdict("changes_requested", false).await, [0, 0]);

    let comment = async |bytes: usize| {
        let body = json!({ "state": "commented", "body": "x".repeat(bytes) });
        let (status, body) = f.review(&f.erin, body).await;
        (status, body["code"].as_str().map(str::to_owned))
    };
    let refused = (StatusCode::BAD_REQUEST, Some("bad_body".to_owned()));
    assert_eq!(comment(threads::MAX_BODY_BYTES + 1).await, refused);
    let fit = reviews::MAX_USER_REVIEW_BYTES as usize / threads::MAX_BODY_BYTES;
    for _ in 0..fit {
        assert_eq!(
            comment(threads::MAX_BODY_BYTES).await.0,
            StatusCode::CREATED
        );
    }
    let refused = (StatusCode::CONFLICT, Some("review_limit".to_owned()));
    assert_eq!(comment(1).await, refused);
    verdict("approved", false).await;
}

/// Comments that were held for a review when the proposal closed can still be posted, but no new ones
/// held.
#[tokio::test]
async fn held_comments_can_be_posted_on_a_closed_proposal() {
    let f = Fixture::new().await;
    let commits = four_changes(&f).await;
    let thread = json!({
        "change_id": change(10),
        "commit_id": hex::encode(&commits[0]),
        "file_path": "a.txt",
        "side": "new",
        "line": 1,
        "body": "Held",
        "pending": true,
    });
    let open = async || {
        let thread = Some(thread.clone());
        f.rest(&f.bob, "POST", "proposals/1/threads", &[], thread)
            .await
    };
    assert_eq!(open().await.0, StatusCode::CREATED);
    let close = Some(json!({ "state": "closed" }));
    let closed = f.rest(&f.alice, "PATCH", "proposals/1", &[], close).await;
    assert_eq!(closed.0, StatusCode::OK);
    let (status, body) = open().await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "proposal_closed")
    );
    let seen = f.get(&f.alice, "proposals/1/threads", &[]).await;
    assert_eq!(seen["threads"], json!([]));
    let (status, review) = f.review(&f.bob, json!({ "state": "commented" })).await;
    assert_eq!(status, StatusCode::CREATED, "{review}");
    assert_eq!(review["comment_count"], 1);
    let seen = f.get(&f.alice, "proposals/1/threads", &[]).await;
    assert_eq!(seen["threads"][0]["comments"][0]["body"], "Held");
}
