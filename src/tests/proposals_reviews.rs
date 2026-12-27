//! Review data of proposals ([`crate::server::proposals::reviews`],
//! [`crate::server::proposals::evolution`]): reviews and approvals, `Viewed` and reviewed marks,
//! the timeline, the Evolution matrix, and interdiffs.

use std::ops::Deref;

use chrono::Utc;
use sea_orm::{ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter};
use serde_json::{Value, json};
use treat::axum::http::StatusCode;

use super::fixture::ProjectFixture;
use super::objects::{Objects, change};
use super::{TestUser, code, update};
use crate::server::entities::{
    proposal_diff_comment, proposal_diff_thread, proposal_merge_group, proposal_review,
    proposal_revision, thread_comment,
};
use crate::server::enums::{DiffSide, ProjectRole, ProposalGroupState, ProposalMergeStrategy};

use crate::server::typeid::{
    ProposalDiffCommentId, ProposalDiffThreadId, ProposalMergeGroupId, ThreadCommentId,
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
            json!({ "state": "approved", "scope": { "group_id": "nope" } }),
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::NOT_FOUND, "group_not_found")
    );
    let (status, bob_review) = f
        .review(
            &f.bob,
            json!({ "state": "approved", "scope": { "group_id": group1 } }),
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

    let (status, carol_review) = f.review(&f.carol, json!({ "state": "approved" })).await;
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
    let items = timeline.as_array().unwrap();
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
    let (status, review) = f.review(&f.erin, json!({ "state": "approved" })).await;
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
            json!({ "state": "approved", "body": format!("round {round}") }),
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
