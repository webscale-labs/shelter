//! End-to-end tests for Shelter's SeaORM entities, Jetify TypeID codecs, composite primary keys,
//! native active enums, SQL foreign-key/unique constraints, and relation traversal.

use chrono::Utc;
use prost::Message as _;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ConnectionTrait, EntityTrait, IntoActiveModel, ModelTrait,
    PrimaryKeyTrait, Statement, TransactionTrait,
};
use serde_json::json;
use shelter_proto::http::CONTENT_TYPE_PROTOBUF;
use shelter_proto::pb;
use treat::axum::Router;
use treat::axum::http::{StatusCode, header};
use uuid::{Uuid, Version};

use super::{insert_user, project_uri, router, send, server};
use crate::AppState;
use crate::server::entities::{
    issue, issue_assignee, issue_type, issue_type_form_field, issue_type_label, issue_upvote,
    label, project, project_collaborator, proposal, proposal_change_review, proposal_diff_comment,
    proposal_diff_thread, proposal_event, proposal_file_view, proposal_issue, proposal_merge_group,
    proposal_review, proposal_review_commit, proposal_revision, thread_comment, user, work_item,
    work_item_label,
};
use crate::server::enums::{
    DiffSide, FormFieldType, IssueState, ProjectRole, ProjectVisibility, ProposalEventKind,
    ProposalGroupState, ProposalMergeStrategy, ProposalReviewState, ProposalRevisionTrigger,
    ProposalSourceKind, ProposalState, WorkItemKind,
};
use crate::server::project::Limits;
use crate::server::storage::{ProjectId as StorageProjectId, ProjectPath};
use crate::server::typeid::{
    self, IssueId, IssueTypeId, LabelId, ProjectCollaboratorId, ProjectId, ProposalDiffCommentId,
    ProposalDiffThreadId, ProposalEventId, ProposalId, ProposalMergeGroupId, ProposalReviewId,
    ProposalRevisionId, ThreadCommentId, TypeIdError, UserId, WorkItemId,
};
use crate::server::{db, projects, viewer};

async fn patch_project(app: &Router, path: &str, req: pb::UpdateProjectRequest) {
    let content_type = (header::CONTENT_TYPE.as_str(), CONTENT_TYPE_PROTOBUF);
    let request = req.encode_to_vec();
    let body = send(app, "PATCH", &project_uri(path), &[content_type], request)
        .await
        .expect(StatusCode::OK);
    pb::ProjectInfo::decode(body).unwrap();
}

/// The row with the key `id`.
async fn find<E: EntityTrait>(state: &AppState, id: Key<E>) -> Option<E::Model> {
    E::find_by_id(id).one(&state.db).await.unwrap()
}

async fn delete<E: EntityTrait>(state: &AppState, id: Key<E>) {
    E::delete_by_id(id).exec(&state.db).await.unwrap();
}

type Key<E> = <<E as EntityTrait>::PrimaryKey as PrimaryKeyTrait>::ValueType;

fn active_user(
    id: UserId,
    username: &str,
    display_name: &str,
    email: &str,
    avatar_url: Option<&str>,
) -> user::ActiveModel {
    user::ActiveModel {
        id: Set(id),
        display_name: Set(display_name.to_owned()),
        username: Set(username.to_owned()),
        email: Set(email.to_owned()),
        bio: Set(String::new()),
        avatar_url: Set(avatar_url.map(str::to_owned)),
        is_admin: Set(false),
        created_at: Set(Utc::now()),
        ..Default::default()
    }
}

async fn insert_project(state: &AppState, owner: &UserId, path: &str) -> project::Model {
    let now = Utc::now();
    let project = project::ActiveModel {
        id: Set(ProjectId::new()),
        owner_id: Set(Some(owner.clone())),
        parent_id: Set(None),
        path: Set(path.to_owned()),
        name: Set(path.rsplit('/').next().unwrap().to_owned()),
        description: Set(String::new()),
        default_bookmark: Set("main".to_owned()),
        visibility: Set(ProjectVisibility::Members),
        trunk_merge_role: Set(ProjectRole::Admin),
        trunk_merge_approvals_required: Set(1),
        trunk_merge_checks_pass: Set(true),
        trunk_merge_changes_signed: Set(false),
        trunk_merge_server_signed: Set(true),
        trunk_merge_no_conflicts: Set(true),
        trunk_moved_by_admin_push: Set(true),
        pin_updates_manual_only: Set(false),
        cache_dev_shells: Set(true),
        site_previews: Set(false),
        op_seq: Set(0),
        proposals_op_seq: Set(0),
        created_at: Set(now),
        updated_at: Set(now),
    };
    project.insert(&state.db).await.unwrap()
}

fn active_proposal(
    work_item_id: &WorkItemId,
    author_id: &UserId,
    state: ProposalState,
    source_ref: &str,
) -> proposal::ActiveModel {
    let now = Utc::now();
    proposal::ActiveModel {
        id: Set(ProposalId::new()),
        work_item_id: Set(work_item_id.clone()),
        author_id: Set(author_id.clone()),
        name: Set("A proposal".to_owned()),
        body: Set(String::new()),
        state: Set(state),
        source_kind: Set(ProposalSourceKind::Bookmark),
        source_ref: Set(source_ref.to_owned()),
        to_bookmark: Set("main".to_owned()),
        last_op_seq: Set(None),
        pending_merge: Set(None),
        merged_at: Set(None),
        closed_at: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
    }
}

fn active_review(
    proposal_id: &ProposalId,
    user_id: &UserId,
    state: ProposalReviewState,
) -> proposal_review::ActiveModel {
    proposal_review::ActiveModel {
        id: Set(ProposalReviewId::new()),
        proposal_id: Set(proposal_id.clone()),
        user_id: Set(user_id.clone()),
        state: Set(state),
        content: Set(None),
        op_seq: Set(1),
        target_group_id: Set(None),
        created_at: Set(Utc::now()),
    }
}

macro_rules! check_typeid_wrapper {
    ($ty:ty, $prefix:expr) => {{
        let id = <$ty>::new();
        assert_eq!(<$ty>::PREFIX, $prefix);
        assert_eq!(id.uuid().get_version(), Some(Version::SortRand));
        let text = id.to_string();
        assert!(text.starts_with(&format!("{}_", $prefix)));
        assert_eq!(<$ty>::parse(&text), Ok(id.clone()));
        assert_eq!(text.parse::<$ty>(), Ok(id.clone()));
        assert_eq!(<$ty>::from_uuid(id.uuid()), id);
        assert_eq!(id.as_str(), text.as_str());
    }};
}

#[test]
fn typeid_spec_vector_and_typed_wrappers() {
    let uuid = Uuid::parse_str("01890a5d-ac96-774b-bcce-b302099a8057").unwrap();
    let encoded = typeid::format("prefix", uuid);
    assert_eq!(encoded, "prefix_01h455vb4pex5vsknk084sn02q");
    assert_eq!(typeid::parse("prefix", &encoded), Ok(uuid));

    let bare = typeid::format("", uuid);
    assert_eq!(bare, "01h455vb4pex5vsknk084sn02q");
    assert_eq!(typeid::parse("", &bare), Ok(uuid));

    check_typeid_wrapper!(UserId, "user");
    check_typeid_wrapper!(ProjectId, "project");
    check_typeid_wrapper!(ProjectCollaboratorId, "project_collaborator");
    check_typeid_wrapper!(WorkItemId, "work_item");
    check_typeid_wrapper!(IssueId, "issue");
    check_typeid_wrapper!(LabelId, "label");
    check_typeid_wrapper!(ProposalId, "proposal");
    check_typeid_wrapper!(ProposalReviewId, "proposal_review");
    check_typeid_wrapper!(ProposalMergeGroupId, "proposal_merge_group");
    check_typeid_wrapper!(ProposalRevisionId, "proposal_revision");
    check_typeid_wrapper!(ProposalEventId, "proposal_event");
    check_typeid_wrapper!(ProposalDiffThreadId, "proposal_diff_thread");
    check_typeid_wrapper!(ProposalDiffCommentId, "proposal_diff_comment");
    check_typeid_wrapper!(ThreadCommentId, "thread_comment");
    check_typeid_wrapper!(IssueTypeId, "issue_type");

    let id = UserId::new();
    let json = serde_json::to_string(&id).unwrap();
    assert_eq!(serde_json::from_str::<UserId>(&json).unwrap(), id);
    assert!(serde_json::from_str::<UserId>("\"user_bad\"").is_err());
    assert!(serde_json::from_str::<UserId>(&json.replace("user_", "issue_")).is_err());

    let wrong_prefix = |expected: &str| TypeIdError::WrongPrefix {
        expected: expected.to_owned(),
    };
    assert_eq!(UserId::parse(&encoded), Err(wrong_prefix("user")));
    for (prefix, text, error) in [
        ("other", encoded.as_str(), wrong_prefix("other")),
        (
            "prefix",
            "prefix_01h455vb4p",
            TypeIdError::BadLength { actual: 10 },
        ),
        (
            "prefix",
            "prefix_01h455vb4pex5vsknk084sn02i",
            TypeIdError::InvalidCharacter('i'),
        ),
        (
            "prefix",
            "prefix_01h455vb4pex5vsknk084sn02A",
            TypeIdError::InvalidCharacter('A'),
        ),
        (
            "prefix",
            "prefix_80000000000000000000000000",
            TypeIdError::Overflow,
        ),
    ] {
        assert_eq!(typeid::parse(prefix, text), Err(error), "{text}");
    }
}

#[tokio::test]
async fn users_and_projects_reconcile_and_foreign_keys() {
    let (store, state, app) = server().await;

    let alice_id = UserId::new();
    let bob_id = UserId::new();

    active_user(
        alice_id.clone(),
        "alice",
        "Alice Example",
        "alice@example.org",
        Some("https://example.org/alice.png"),
    )
    .insert(&state.db)
    .await
    .unwrap();
    active_user(
        bob_id.clone(),
        "bob",
        "Bob Example",
        "bob@example.org",
        None,
    )
    .insert(&state.db)
    .await
    .unwrap();

    let fetched_alice = find::<user::Entity>(&state, alice_id.clone())
        .await
        .unwrap();
    assert_eq!(fetched_alice.email, "alice@example.org");
    assert_eq!(
        fetched_alice.avatar_url.as_deref(),
        Some("https://example.org/alice.png")
    );
    let fetched_bob = find::<user::Entity>(&state, bob_id).await.unwrap();
    assert_eq!(fetched_bob.avatar_url, None);

    // SQL UNIQUE constraints on `username` and `email`.
    for (username, name, email) in [
        ("alice", "Dup Username", "other@example.org"),
        ("other", "Dup Email", "alice@example.org"),
    ] {
        let user = active_user(UserId::new(), username, name, email, None);
        assert!(user.insert(&state.db).await.is_err(), "{name}");
    }

    // Create project via HTTP POST and check ERD defaults.
    let storage_project_id: StorageProjectId =
        super::storage_id(&super::create_project(&app, "alice/demo").await);
    let project_id = ProjectId::from_uuid(storage_project_id.uuid());

    let project = async |state: &AppState| {
        let row = find::<project::Entity>(state, project_id.clone()).await;
        row.unwrap()
    };
    let created = project(&state).await;
    assert_eq!(created.path, "alice/demo");
    assert_eq!(created.name, "demo");
    // The protocol create makes its caller, the test router's default caller, the owner.
    let tester = super::user_with_token(&state, super::DEFAULT_CALLER, true)
        .await
        .user;
    assert_eq!(created.owner_id, Some(tester.id));
    assert_eq!(created.trunk_merge_role, ProjectRole::Admin);
    assert_eq!(created.trunk_merge_approvals_required, 1);
    assert!(!created.trunk_merge_checks_pass);
    assert!(!created.trunk_merge_changes_signed);
    assert!(created.trunk_merge_no_conflicts);
    assert!(created.trunk_moved_by_admin_push);

    // Customize owner_id, custom name, and trunk settings directly in DB.
    let mut active = created.into_active_model();
    active.owner_id = Set(Some(alice_id.clone()));
    active.name = Set("Demo Custom".to_owned());
    active.trunk_merge_role = Set(ProjectRole::Maintainer);
    active.trunk_merge_approvals_required = Set(2);
    active.trunk_merge_checks_pass = Set(false);
    active.trunk_merge_changes_signed = Set(true);
    active.trunk_merge_no_conflicts = Set(false);
    active.trunk_moved_by_admin_push = Set(false);
    active.update(&state.db).await.unwrap();

    // HTTP PATCH description preserves owner_id, custom name, and trunk_merge_*.
    patch_project(
        &app,
        "alice/demo",
        pb::UpdateProjectRequest {
            project_id: storage_project_id.as_bytes().to_vec().into(),
            description: Some("Updated description".to_owned()),
            ..Default::default()
        },
    )
    .await;

    let after_patch = project(&state).await;
    assert_eq!(after_patch.description, "Updated description");
    assert_eq!(after_patch.name, "Demo Custom");
    assert_eq!(after_patch.owner_id, Some(alice_id.clone()));
    assert_eq!(after_patch.trunk_merge_role, ProjectRole::Maintainer);
    assert_eq!(after_patch.trunk_merge_approvals_required, 2);
    assert!(!after_patch.trunk_merge_checks_pass);
    assert!(after_patch.trunk_merge_changes_signed);
    assert!(!after_patch.trunk_merge_no_conflicts);
    assert!(!after_patch.trunk_moved_by_admin_push);

    // Server restart reconciliation preserves owner_id, custom name, and trunk_merge_*.
    let restarted_state = store.state(Limits::default()).await;
    let restarted_app = router(restarted_state.clone());
    let after_restart = project(&restarted_state).await;
    assert_eq!(after_restart.description, "Updated description");
    assert_eq!(after_restart.name, "Demo Custom");
    assert_eq!(after_restart.owner_id, Some(alice_id.clone()));
    assert_eq!(after_restart.trunk_merge_role, ProjectRole::Maintainer);
    assert_eq!(after_restart.trunk_merge_approvals_required, 2);

    // Moving path updates `name` to new leaf segment while preserving owner_id and trunk rules.
    patch_project(
        &restarted_app,
        "alice/demo",
        pb::UpdateProjectRequest {
            project_id: storage_project_id.as_bytes().to_vec().into(),
            path: Some("alice/renamed-repo".to_owned()),
            ..Default::default()
        },
    )
    .await;

    let after_move = project(&restarted_state).await;
    assert_eq!(after_move.path, "alice/renamed-repo");
    assert_eq!(after_move.name, "renamed-repo");
    assert_eq!(after_move.owner_id, Some(alice_id.clone()));
    assert_eq!(after_move.trunk_merge_role, ProjectRole::Maintainer);

    // ProjectCollaborator: valid insert, DB UNIQUE (project_id, user_id), and invalid FK checks.
    let collaborator = |user: &UserId, role: ProjectRole, pending: bool| {
        super::collaborator(&project_id, user, role, pending)
    };
    let db = &restarted_state.db;
    let invited = collaborator(&alice_id, ProjectRole::Maintainer, true);
    let collab_id = invited.insert(db).await.unwrap().id;

    // Duplicate (project_id, user_id) rejected by unique_key index.
    let duplicate = collaborator(&alice_id, ProjectRole::Contributor, false);
    assert!(duplicate.insert(db).await.is_err());

    // Invalid user FK rejected by foreign key constraint.
    let unknown = collaborator(&UserId::new(), ProjectRole::Contributor, false);
    assert!(unknown.insert(db).await.is_err());

    // Deleting owner sets Project.owner_id = None (ON DELETE SET NULL) and cascades collaborator.
    delete::<user::Entity>(&restarted_state, alice_id).await;
    assert_eq!(project(&restarted_state).await.owner_id, None);
    let collaborator = find::<project_collaborator::Entity>(&restarted_state, collab_id);
    assert!(collaborator.await.is_none());
}

#[tokio::test]
async fn work_items_composite_pks_constraints_and_relations() {
    let (_store, state, _) = server().await;
    let db = &state.db;

    let now = Utc::now();
    let alice_id = insert_user(&state, "alice", false).await.id;
    let bob_id = insert_user(&state, "bob", false).await.id;
    let project_a = insert_project(&state, &alice_id, "alice/alpha").await.id;
    let project_b = insert_project(&state, &alice_id, "alice/beta").await.id;

    // Sequential scoped_id allocation per project (#1, #2, #3 in A; #1 in B).
    let wi_a1 = WorkItemId::new();
    let wi_a2 = WorkItemId::new();
    let wi_a3 = WorkItemId::new();
    let wi_b1 = WorkItemId::new();
    let work_item =
        |id: &WorkItemId, project: &ProjectId, scoped_id, kind| work_item::ActiveModel {
            id: Set(id.clone()),
            project_id: Set(project.clone()),
            scoped_id: Set(scoped_id),
            kind: Set(kind),
            created_at: Set(now),
        };

    let txn = db.begin().await.unwrap();
    for (wi_id, proj_id, kind, expected_scoped) in [
        (&wi_a1, &project_a, WorkItemKind::Issue, 1),
        (&wi_a2, &project_a, WorkItemKind::Proposal, 2),
        (&wi_a3, &project_a, WorkItemKind::Issue, 3),
        (&wi_b1, &project_b, WorkItemKind::Issue, 1),
    ] {
        let scoped_id = db::next_work_item_scoped_id(&txn, proj_id).await.unwrap();
        assert_eq!(scoped_id, expected_scoped);
        let item = work_item(wi_id, proj_id, scoped_id, kind);
        item.insert(&txn).await.unwrap();
    }
    txn.commit().await.unwrap();

    // DB UNIQUE (project_id, scoped_id) rejects duplicate scoped_id in same project.
    let taken = work_item(&WorkItemId::new(), &project_a, 1, WorkItemKind::Issue);
    assert!(taken.insert(db).await.is_err());

    // Label + UNIQUE (project_id, name).
    let label = |name: &str, color: &str| label::ActiveModel {
        id: Set(LabelId::new()),
        project_id: Set(project_a.clone()),
        name: Set(name.to_owned()),
        color: Set(color.to_owned()),
        created_at: Set(now),
    };
    let label_bug = label("bug", "#d73a4a").insert(db).await.unwrap().id;
    label("docs", "#0075ca").insert(db).await.unwrap();
    assert!(label("bug", "#000000").insert(db).await.is_err());

    // IssueType + UNIQUE (project_id, name).
    let issue_type =
        |description: &str, form_title: &str, form_intro: Option<&str>| issue_type::ActiveModel {
            id: Set(IssueTypeId::new()),
            project_id: Set(project_a.clone()),
            name: Set("Bug Report".to_owned()),
            description: Set(description.to_owned()),
            form_title: Set(form_title.to_owned()),
            form_intro: Set(form_intro.map(str::to_owned)),
            created_at: Set(now),
        };
    let bug_report = issue_type("Report defects", "File a Bug", Some("Provide repro steps."));
    let issue_type_bug = bug_report.insert(db).await.unwrap().id;
    assert!(issue_type("", "Dup", None).insert(db).await.is_err());

    // Composite PK 1: IssueTypeLabel (issue_type_id, label_id).
    let type_label = |label: &LabelId| issue_type_label::ActiveModel {
        issue_type_id: Set(issue_type_bug.clone()),
        label_id: Set(label.clone()),
    };
    type_label(&label_bug).insert(db).await.unwrap();
    let type_label_key = (issue_type_bug.clone(), label_bug.clone());
    let found = find::<issue_type_label::Entity>(&state, type_label_key.clone());
    assert!(found.await.is_some());
    assert!(type_label(&label_bug).insert(db).await.is_err());
    assert!(type_label(&LabelId::new()).insert(db).await.is_err());

    // Composite PK 2: IssueTypeFormField (issue_type_id, order).
    let form_field =
        |order: i32, label: &str, kind: FormFieldType| issue_type_form_field::ActiveModel {
            issue_type_id: Set(issue_type_bug.clone()),
            order: Set(order),
            label: Set(label.to_owned()),
            description: Set(None),
            required: Set(false),
            field_type: Set(kind),
            options: Set(None),
        };
    let severity = issue_type_form_field::ActiveModel {
        description: Set(Some("Impact level".to_owned())),
        required: Set(true),
        options: Set(Some(json!(["low", "high"]))),
        ..form_field(0, "Severity", FormFieldType::Select)
    };
    severity.insert(db).await.unwrap();
    let steps = form_field(1, "Repro steps", FormFieldType::LongText);
    steps.insert(db).await.unwrap();
    let find_field = async |order: i32| {
        find::<issue_type_form_field::Entity>(&state, (issue_type_bug.clone(), order)).await
    };

    let fetched_field_0 = find_field(0).await.unwrap();
    assert_eq!(fetched_field_0.field_type, FormFieldType::Select);
    assert_eq!(fetched_field_0.options, Some(json!(["low", "high"])));
    let fetched_field_1 = find_field(1).await.unwrap();
    assert_eq!(fetched_field_1.field_type, FormFieldType::LongText);
    assert_eq!(fetched_field_1.options, None);

    // Duplicate composite PK (issue_type_id, order) fails.
    let duplicate = form_field(0, "Dup", FormFieldType::Checkbox);
    assert!(duplicate.insert(db).await.is_err());

    // Issues (#1 with template & form_values, #3 plain with None form_values).
    let issue = |work_item: &WorkItemId, author: &UserId, name: &str| issue::ActiveModel {
        id: Set(IssueId::new()),
        work_item_id: Set(work_item.clone()),
        author_id: Set(author.clone()),
        issue_type_id: Set(None),
        name: Set(name.to_owned()),
        body: Set(String::new()),
        form_values: Set(None),
        answer_comment_id: Set(None),
        state: Set(IssueState::Open),
        created_at: Set(now),
        updated_at: Set(now),
    };
    let issue_1 = issue::ActiveModel {
        issue_type_id: Set(Some(issue_type_bug.clone())),
        body: Set("Details".to_owned()),
        form_values: Set(Some(json!({ "severity": "high" }))),
        ..issue(&wi_a1, &alice_id, "Crash on empty pack")
    };
    let issue_1_id = issue_1.insert(db).await.unwrap().id;
    let issue_3 = issue::ActiveModel {
        state: Set(IssueState::Closed),
        ..issue(&wi_a3, &bob_id, "Closed plain issue")
    };
    let issue_3 = issue_3.insert(db).await.unwrap();
    assert_eq!(issue_3.form_values, None);
    assert_eq!(issue_3.state, IssueState::Closed);
    let issue_b1 = issue(&wi_b1, &alice_id, "Project B issue");
    let issue_b1_id = issue_b1.insert(db).await.unwrap().id;

    // DB UNIQUE (work_item_id) and invalid work_item_id FK.
    for (work_item, name) in [(&wi_a1, "Dup WI"), (&WorkItemId::new(), "Bad FK")] {
        let refused = issue(work_item, &alice_id, name).insert(db).await;
        assert!(refused.is_err(), "{name}");
    }

    // Composite PK 3: WorkItemLabel (work_item_id, label_id).
    let item_label = || work_item_label::ActiveModel {
        work_item_id: Set(wi_a1.clone()),
        label_id: Set(label_bug.clone()),
        created_at: Set(now),
    };
    item_label().insert(db).await.unwrap();
    let key = (wi_a1.clone(), label_bug.clone());
    let found = find::<work_item_label::Entity>(&state, key).await;
    assert!(found.is_some());
    assert!(item_label().insert(db).await.is_err());

    // Composite PK 4: IssueUpvote (issue_id, user_id).
    let upvote = || issue_upvote::ActiveModel {
        issue_id: Set(issue_1_id.clone()),
        user_id: Set(alice_id.clone()),
        created_at: Set(now),
    };
    upvote().insert(db).await.unwrap();
    let key = (issue_1_id.clone(), alice_id.clone());
    let found = find::<issue_upvote::Entity>(&state, key).await;
    assert!(found.is_some());
    assert!(upvote().insert(db).await.is_err());

    // Composite PK 5: IssueAssignee (issue_id, user_id).
    let assignee = || issue_assignee::ActiveModel {
        issue_id: Set(issue_1_id.clone()),
        user_id: Set(bob_id.clone()),
        assigned_by: Set(None),
        created_at: Set(now),
    };
    assignee().insert(db).await.unwrap();
    let key = (issue_1_id.clone(), bob_id.clone());
    let found = find::<issue_assignee::Entity>(&state, key).await;
    assert!(found.is_some());
    assert!(assignee().insert(db).await.is_err());

    let comment = thread_comment::ActiveModel {
        id: Set(ThreadCommentId::new()),
        work_item_id: Set(wi_a1.clone()),
        author_id: Set(alice_id.clone()),
        content: Set("Initial comment".to_owned()),
        created_at: Set(now),
        updated_at: Set(now),
    };
    let comment_id = comment.insert(db).await.unwrap().id;

    // Proposal + ProposalReview + Composite PK 6: ProposalIssue (proposal_id, issue_id).
    let prop = proposal::ActiveModel {
        name: Set("Fix empty pack panic".to_owned()),
        body: Set("Handles 0-object streams".to_owned()),
        ..active_proposal(&wi_a2, &alice_id, ProposalState::Open, "fix/empty-pack")
    };
    let prop = prop.insert(db).await.unwrap();
    assert_eq!(prop.source_kind, ProposalSourceKind::Bookmark);
    assert_eq!(prop.source_ref, "fix/empty-pack");
    let proposal_id = prop.id;
    let second = active_proposal(&wi_a2, &alice_id, ProposalState::Draft, "a");
    assert!(second.insert(db).await.is_err());

    let review = proposal_review::ActiveModel {
        content: Set(Some("LGTM".to_owned())),
        ..active_review(&proposal_id, &bob_id, ProposalReviewState::Approved)
    };
    let review_id = review.insert(db).await.unwrap().id;

    let closes = |issue: &IssueId| proposal_issue::ActiveModel {
        proposal_id: Set(proposal_id.clone()),
        issue_id: Set(issue.clone()),
        created_at: Set(now),
    };
    closes(&issue_1_id).insert(db).await.unwrap();
    let closes_key = (proposal_id.clone(), issue_1_id.clone());
    let found = find::<proposal_issue::Entity>(&state, closes_key.clone());
    assert!(found.await.is_some());
    assert!(closes(&issue_1_id).insert(db).await.is_err());
    assert!(closes(&IssueId::new()).insert(db).await.is_err());

    // Deleting IssueType sets Issue.issue_type_id to None and cascades form fields & label links.
    delete::<issue_type::Entity>(&state, issue_type_bug.clone()).await;
    let find_issue = async |id: &IssueId| find::<issue::Entity>(&state, id.clone()).await;
    let issue_1_after_type_del = find_issue(&issue_1_id).await.unwrap();
    assert_eq!(issue_1_after_type_del.issue_type_id, None);
    assert!(find_field(0).await.is_none());
    let found = find::<issue_type_label::Entity>(&state, type_label_key);
    assert!(found.await.is_none());

    // Deleting Proposal cascades ProposalReview and ProposalIssue while leaving Issue #1 intact.
    delete::<proposal::Entity>(&state, proposal_id.clone()).await;
    let review = find::<proposal_review::Entity>(&state, review_id).await;
    assert!(review.is_none());
    let found = find::<proposal_issue::Entity>(&state, closes_key).await;
    assert!(found.is_none());
    assert!(find_issue(&issue_1_id).await.is_some());

    // Deleting Project A cascades all WorkItems/Issues/Comments/Revisions/Labels in A, keeping B.
    delete::<project::Entity>(&state, project_a.clone()).await;
    let item = find::<work_item::Entity>(&state, wi_a1.clone()).await;
    assert!(item.is_none());
    assert!(find_issue(&issue_1_id).await.is_none());
    let comment = find::<thread_comment::Entity>(&state, comment_id).await;
    assert!(comment.is_none());
    assert!(find_issue(&issue_b1_id).await.is_some());
}

async fn insert_work_item(
    state: &AppState,
    project_id: &ProjectId,
    kind: WorkItemKind,
) -> WorkItemId {
    let id = WorkItemId::new();
    let scoped_id = db::next_work_item_scoped_id(&state.db, project_id)
        .await
        .unwrap();
    work_item::ActiveModel {
        id: Set(id.clone()),
        project_id: Set(project_id.clone()),
        scoped_id: Set(scoped_id),
        kind: Set(kind),
        created_at: Set(Utc::now()),
    }
    .insert(&state.db)
    .await
    .unwrap();
    id
}

#[tokio::test]
async fn shell_reads_count_open_work_and_who_maintains() {
    let (_store, state, _) = server().await;
    let now = Utc::now();
    let alice = insert_user(&state, "alice", false).await;
    let bob = insert_user(&state, "bob", false).await;
    let carol = insert_user(&state, "carol", false).await;
    let alpha = insert_project(&state, &alice.id, "alice/alpha").await.id;
    let beta = insert_project(&state, &alice.id, "alice/beta").await.id;
    super::collaborator(&alpha, &carol.id, ProjectRole::Maintainer, false)
        .insert(&state.db)
        .await
        .unwrap();

    // Bob is assigned to every issue; three of them are open.
    for (project_id, issue_state) in [
        (&alpha, IssueState::Open),
        (&alpha, IssueState::Open),
        (&alpha, IssueState::Closed),
        (&beta, IssueState::Open),
    ] {
        let work_item_id = insert_work_item(&state, project_id, WorkItemKind::Issue).await;
        let issue_id = IssueId::new();
        issue::ActiveModel {
            id: Set(issue_id.clone()),
            work_item_id: Set(work_item_id),
            author_id: Set(alice.id.clone()),
            issue_type_id: Set(None),
            name: Set("An issue".to_owned()),
            body: Set(String::new()),
            form_values: Set(None),
            answer_comment_id: Set(None),
            state: Set(issue_state),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(&state.db)
        .await
        .unwrap();
        issue_assignee::ActiveModel {
            issue_id: Set(issue_id),
            user_id: Set(bob.id.clone()),
            assigned_by: Set(None),
            created_at: Set(now),
        }
        .insert(&state.db)
        .await
        .unwrap();
    }

    // Alice authors every proposal; the listed users review it.
    for (project_id, proposal_state, reviewers) in [
        (&alpha, ProposalState::Draft, vec![&bob, &bob]),
        (&alpha, ProposalState::Open, vec![&alice]),
        (&alpha, ProposalState::Merged, vec![&bob]),
        (&alpha, ProposalState::Closed, vec![]),
        (&beta, ProposalState::Open, vec![&bob]),
    ] {
        let work_item_id = insert_work_item(&state, project_id, WorkItemKind::Proposal).await;
        let proposal = active_proposal(&work_item_id, &alice.id, proposal_state, "feature");
        let proposal = proposal.insert(&state.db).await.unwrap();
        for reviewer in reviewers {
            let review = active_review(&proposal.id, &reviewer.id, ProposalReviewState::Commented);
            review.insert(&state.db).await.unwrap();
        }
    }

    let header = async |viewer: &user::Model| {
        let header = projects::read_project_header(&state.db, viewer, "alice/alpha").await;
        header.unwrap().unwrap()
    };
    let for_bob = header(&bob).await;
    assert_eq!(for_bob.path, "alice/alpha");
    assert_eq!((for_bob.open_issues, for_bob.open_proposals), (2, 2));
    assert!(!for_bob.can_maintain);
    assert!(header(&alice).await.can_maintain, "the owner maintains");
    assert!(
        header(&carol).await.can_maintain,
        "a maintainer collaborator maintains"
    );
    assert!(
        projects::read_project_header(&state.db, &bob, "alice/missing")
            .await
            .unwrap()
            .is_none()
    );

    // Alice authored three draft or open proposals; her review of her own counts once.
    let alice_viewer = viewer::read_shell_viewer(&state.db, &alice).await.unwrap();
    assert_eq!(
        (alice_viewer.open_proposals, alice_viewer.assigned_issues),
        (3, 0)
    );
    // Bob reviews two open proposals, one of them twice, and is assigned three open issues.
    let bob_viewer = viewer::read_shell_viewer(&state.db, &bob).await.unwrap();
    assert_eq!(
        (bob_viewer.open_proposals, bob_viewer.assigned_issues),
        (2, 3)
    );
    assert_eq!(bob_viewer.username, "bob");
}

async fn count_rows(state: &AppState, table: &str) -> i64 {
    let row = state
        .db
        .query_one_raw(Statement::from_string(
            state.db.get_database_backend(),
            format!("SELECT COUNT(*) AS n FROM {table}"),
        ))
        .await
        .unwrap()
        .unwrap();
    row.try_get("", "n").unwrap()
}

#[tokio::test]
async fn proposal_tables_constraints_cascades_and_set_null() {
    let (_store, state, _) = server().await;
    let now = Utc::now();

    // A fresh schema syncs again without changes, keeping the composite thread index.
    db::sync_schema(&state.db).await.unwrap();
    let index = state
        .db
        .query_one_raw(Statement::from_string(
            state.db.get_database_backend(),
            "SELECT name FROM sqlite_master WHERE type = 'index' \
             AND name = 'idx-proposal_diff_threads-proposal_change'",
        ))
        .await
        .unwrap();
    assert!(index.is_some());

    let alice = insert_user(&state, "alice", false).await;
    let bob = insert_user(&state, "bob", false).await;
    let project = insert_project(&state, &alice.id, "alice/p").await;
    assert_eq!(project.proposals_op_seq, 0);
    let proposal = async |state_: ProposalState, source_ref: &str| {
        let item = insert_work_item(&state, &project.id, WorkItemKind::Proposal).await;
        active_proposal(&item, &alice.id, state_, source_ref)
    };

    let prop = proposal::ActiveModel {
        source_kind: Set(ProposalSourceKind::Anonymous),
        pending_merge: Set(Some(json!({ "targets": ["main"] }))),
        ..proposal(ProposalState::Open, "pr-1").await
    }
    .insert(&state.db)
    .await
    .unwrap();
    assert_eq!(prop.pending_merge, Some(json!({ "targets": ["main"] })));
    assert_eq!(
        (prop.last_op_seq, prop.merged_at, prop.closed_at),
        (None, None, None)
    );
    let proposal_id = prop.id;

    // `source_ref` is not unique: a closed proposal keeps the bookmark a new one reuses.
    let other = proposal(ProposalState::Closed, "feature").await;
    let other_id = other.insert(&state.db).await.unwrap().id;
    let reuse = proposal(ProposalState::Open, "feature").await;
    reuse.insert(&state.db).await.unwrap();

    // Merge groups: the unmerged tail, a cut point, and a frozen merged group.
    let group =
        |state: ProposalGroupState, boundary: Option<&str>| proposal_merge_group::ActiveModel {
            id: Set(ProposalMergeGroupId::new()),
            proposal_id: Set(proposal_id.clone()),
            state: Set(state),
            boundary_change_id: Set(boundary.map(str::to_owned)),
            merge_order: Set(None),
            merge_strategy: Set(None),
            merged_by_id: Set(None),
            merged_op_seq: Set(None),
            merged_base_commit_id: Set(None),
            merged_head_commit_id: Set(None),
            merged_change_ids: Set(None),
            merged_at: Set(None),
            created_at: Set(now),
        };
    let tail = group(ProposalGroupState::Open, None)
        .insert(&state.db)
        .await
        .unwrap();
    let cut = group(ProposalGroupState::Draft, Some("zzzz"))
        .insert(&state.db)
        .await
        .unwrap();
    let merged = proposal_merge_group::ActiveModel {
        merge_order: Set(Some(1)),
        merge_strategy: Set(Some(ProposalMergeStrategy::Squash)),
        merged_by_id: Set(Some(bob.id.clone())),
        merged_op_seq: Set(Some(7)),
        merged_base_commit_id: Set(Some("aa".repeat(20))),
        merged_head_commit_id: Set(Some("bb".repeat(20))),
        merged_change_ids: Set(Some(json!(["yyyy"]))),
        merged_at: Set(Some(now)),
        ..group(ProposalGroupState::Merged, Some("yyyy"))
    }
    .insert(&state.db)
    .await
    .unwrap();
    assert_eq!(tail.boundary_change_id, None);

    // A review of the cut group, with its reviewed commits (composite PK).
    let review = proposal_review::ActiveModel {
        target_group_id: Set(Some(cut.id.clone())),
        op_seq: Set(3),
        ..active_review(&proposal_id, &alice.id, ProposalReviewState::Approved)
    };
    let review = review.insert(&state.db).await.unwrap();
    let review_id = review.id.clone();
    let review_commit = |change_id: &str| proposal_review_commit::ActiveModel {
        review_id: Set(review_id.clone()),
        change_id: Set(change_id.to_owned()),
        commit_id: Set("cc".repeat(20)),
    };
    review_commit("zzzz").insert(&state.db).await.unwrap();
    review_commit("xxxx").insert(&state.db).await.unwrap();
    assert!(review_commit("zzzz").insert(&state.db).await.is_err());
    assert_eq!(
        review
            .find_related(proposal_merge_group::Entity)
            .one(&state.db)
            .await
            .unwrap()
            .map(|group| group.id),
        Some(cut.id.clone())
    );

    // A diff thread resolved by Bob and a comment of Alice's review.
    let thread_id = ProposalDiffThreadId::new();
    proposal_diff_thread::ActiveModel {
        id: Set(thread_id.clone()),
        proposal_id: Set(proposal_id.clone()),
        change_id: Set("zzzz".to_owned()),
        file_path: Set("src/lib.rs".to_owned()),
        side: Set(DiffSide::New),
        line: Set(12),
        original_commit_id: Set("cc".repeat(20)),
        original_revision_version: Set(1),
        resolved_at: Set(Some(now)),
        resolved_by_id: Set(Some(bob.id.clone())),
        created_at: Set(now),
    }
    .insert(&state.db)
    .await
    .unwrap();
    let comment_id = ProposalDiffCommentId::new();
    proposal_diff_comment::ActiveModel {
        id: Set(comment_id.clone()),
        thread_id: Set(thread_id.clone()),
        author_id: Set(alice.id.clone()),
        review_id: Set(Some(review_id.clone())),
        is_pending: Set(true),
        body: Set("Nit".to_owned()),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(&state.db)
    .await
    .unwrap();

    // File views and change reviews: three-column composite PKs.
    let file_view = |path: &str| proposal_file_view::ActiveModel {
        proposal_id: Set(proposal_id.clone()),
        user_id: Set(alice.id.clone()),
        file_path: Set(path.to_owned()),
        commit_id: Set("cc".repeat(20)),
    };
    file_view("a.rs").insert(&state.db).await.unwrap();
    file_view("b.rs").insert(&state.db).await.unwrap();
    assert!(file_view("a.rs").insert(&state.db).await.is_err());
    let key = (proposal_id.clone(), alice.id.clone(), "a.rs".to_owned());
    let found = find::<proposal_file_view::Entity>(&state, key).await;
    assert!(found.is_some());
    let change_review = |change_id: &str| proposal_change_review::ActiveModel {
        proposal_id: Set(proposal_id.clone()),
        user_id: Set(alice.id.clone()),
        change_id: Set(change_id.to_owned()),
        commit_id: Set("cc".repeat(20)),
    };
    change_review("zzzz").insert(&state.db).await.unwrap();
    assert!(change_review("zzzz").insert(&state.db).await.is_err());

    // Revision versions are unique per proposal, not across proposals.
    let revision = |proposal_id: &ProposalId, version: i32| proposal_revision::ActiveModel {
        id: Set(ProposalRevisionId::new()),
        proposal_id: Set(proposal_id.clone()),
        version: Set(version),
        op_seq: Set(i64::from(version)),
        head_commit_id: Set("dd".repeat(20)),
        base_commit_id: Set("ee".repeat(20)),
        trigger: Set(if version == 1 {
            ProposalRevisionTrigger::Opened
        } else {
            ProposalRevisionTrigger::Pushed
        }),
        actor_id: Set(Some(bob.id.clone())),
        created_at: Set(now),
    };
    let first_revision = revision(&proposal_id, 1).insert(&state.db).await.unwrap();
    revision(&proposal_id, 2).insert(&state.db).await.unwrap();
    assert!(revision(&proposal_id, 1).insert(&state.db).await.is_err());
    revision(&other_id, 1).insert(&state.db).await.unwrap();

    let event_id = ProposalEventId::new();
    proposal_event::ActiveModel {
        id: Set(event_id.clone()),
        proposal_id: Set(proposal_id.clone()),
        actor_id: Set(Some(bob.id.clone())),
        kind: Set(ProposalEventKind::CutAdded),
        payload: Set(Some(json!({ "change_id": "zzzz" }))),
        created_at: Set(now),
    }
    .insert(&state.db)
    .await
    .unwrap();

    // Deleting Bob nulls every actor column that points at him.
    delete::<user::Entity>(&state, bob.id.clone()).await;
    let merged = find::<proposal_merge_group::Entity>(&state, merged.id).await;
    let merged = merged.unwrap();
    assert_eq!(merged.merged_by_id, None);
    assert_eq!(merged.merge_strategy, Some(ProposalMergeStrategy::Squash));
    let thread = find::<proposal_diff_thread::Entity>(&state, thread_id.clone()).await;
    let thread = thread.unwrap();
    assert_eq!(thread.resolved_by_id, None);
    assert!(thread.resolved_at.is_some());
    let first_revision = find::<proposal_revision::Entity>(&state, first_revision.id).await;
    assert_eq!(first_revision.unwrap().actor_id, None);
    let event = find::<proposal_event::Entity>(&state, event_id.clone()).await;
    assert_eq!(event.unwrap().actor_id, None);

    // Deleting the cut group unlinks the review; deleting the review keeps its comment.
    delete::<proposal_merge_group::Entity>(&state, cut.id).await;
    let review = find::<proposal_review::Entity>(&state, review_id.clone()).await;
    assert_eq!(review.unwrap().target_group_id, None);
    delete::<proposal_review::Entity>(&state, review_id.clone()).await;
    assert_eq!(count_rows(&state, "proposal_review_commits").await, 0);
    let comment = find::<proposal_diff_comment::Entity>(&state, comment_id.clone()).await;
    assert_eq!(comment.unwrap().review_id, None);

    // Deleting the proposal cascades to every proposal table; the other proposals stay.
    delete::<proposal::Entity>(&state, proposal_id.clone()).await;
    for table in [
        "proposal_merge_groups",
        "proposal_reviews",
        "proposal_diff_threads",
        "proposal_diff_comments",
        "proposal_file_views",
        "proposal_change_reviews",
        "proposal_events",
    ] {
        assert_eq!(count_rows(&state, table).await, 0, "{table}");
    }
    assert_eq!(count_rows(&state, "proposal_revisions").await, 1);
    assert_eq!(count_rows(&state, "proposals").await, 2);
}

/// A delete looks up the rows that refer to each deleted one. Without an index it scans their whole
/// table each time, while nobody else can write.
#[tokio::test]
async fn every_foreign_key_has_an_index() {
    let (_store, state, _) = server().await;
    let missing: Vec<String> = treat::assets::sqlx::query_scalar(
        "SELECT t.name || '.' || f.\"from\" FROM sqlite_master t
         JOIN pragma_foreign_key_list(t.name) f ON f.seq = 0
         WHERE t.type = 'table' AND NOT EXISTS (
             SELECT 1 FROM pragma_table_info(t.name) c WHERE c.name = f.\"from\" AND c.pk = 1
         ) AND NOT EXISTS (
             SELECT 1 FROM pragma_index_list(t.name) i JOIN pragma_index_info(i.name) c
             WHERE NOT i.partial AND c.seqno = 0 AND c.name = f.\"from\"
         ) ORDER BY 1",
    )
    .fetch_all(state.registry.storage().pool())
    .await
    .unwrap();
    assert!(missing.is_empty(), "{missing:#?}");
}

#[tokio::test]
async fn a_project_with_many_replies_deletes_in_no_time() {
    let (_store, state, _) = server().await;
    let alice = insert_user(&state, "alice", false).await;
    let doomed = insert_project(&state, &alice.id, "alice/doomed").await.id;
    let kept = insert_project(&state, &alice.id, "alice/kept").await.id;
    // `replies` for each issue.
    for (project, issues, replies) in [(&doomed, 1_000, 10), (&kept, 5_000, 0)] {
        for sql in [
            "INSERT INTO work_items (id, project_id, scoped_id, kind, created_at)
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?2)
             SELECT 'work_item_' || ?1 || i, ?1, i, 'issue', '2026-01-01T00:00:00Z' FROM n
             WHERE ?3 >= 0 AND ?4 <> ''",
            "INSERT INTO issues (id, work_item_id, author_id, name, body, state, created_at, updated_at)
             SELECT 'issue_' || id, id, ?4, 'An issue', '', 'open', created_at, created_at
             FROM work_items WHERE project_id = ?1 AND ?2 >= 0 AND ?3 >= 0",
            "INSERT INTO thread_comments (id, work_item_id, author_id, content, created_at, updated_at)
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?3)
             SELECT 'thread_comment_' || id || '_' || i, id, ?4, 'A reply', created_at, created_at
             FROM work_items, n WHERE project_id = ?1 AND ?2 >= 0 AND ?3 > 0",
        ] {
            treat::assets::sqlx::query(sql)
                .bind(project.as_str())
                .bind(issues)
                .bind(replies)
                .bind(alice.id.as_str())
                .execute(state.registry.storage().pool())
                .await
                .unwrap();
        }
    }
    assert_eq!(count_rows(&state, "thread_comments").await, 10_000);
    let deleted = [(
        StorageProjectId::from_bytes(doomed.uuid().as_bytes()).unwrap(),
        ProjectPath::parse("alice/doomed").unwrap(),
    )];
    let start = std::time::Instant::now();
    projects::remove(&state, &deleted).await;
    let took = start.elapsed();
    println!("deleted 10,000 replies in {took:?}");
    assert_eq!(count_rows(&state, "thread_comments").await, 0);
    assert_eq!(count_rows(&state, "issues").await, 5_000);
    // It takes a tenth of a second, but other tests can hold the machine.
    assert!(took < std::time::Duration::from_secs(5), "{took:?}");
}
