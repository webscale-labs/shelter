//! End-to-end tests for Shelter's SeaORM entities, Jetify TypeID codecs, composite primary keys,
//! native active enums, SQL foreign-key/unique constraints, and relation traversal.

use chrono::{Duration, Utc};
use http_body_util::BodyExt as _;
use prost::Message as _;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ConnectionTrait, EntityTrait, IntoActiveModel, ModelTrait,
    QueryOrder, Statement, TransactionTrait,
};
use serde_json::json;
use shelter_proto::http::CONTENT_TYPE_PROTOBUF;
use shelter_proto::pb;
use tower::ServiceExt as _;
use treat::axum::Router;
use treat::axum::body::Body;
use treat::axum::http::{Request, StatusCode, header};
use uuid::{Uuid, Version};

use super::{TestStore, prune, router};
use crate::AppState;
use crate::server::{db, projects, viewer};
use crate::server::entities::{
    issue, issue_assignee, issue_type, issue_type_form_field, issue_type_label, issue_upvote,
    label, project, project_collaborator, proposal, proposal_change_review, proposal_diff_comment,
    proposal_diff_thread, proposal_event, proposal_file_view, proposal_issue,
    proposal_merge_group, proposal_review, proposal_review_commit, proposal_revision,
    thread_comment, thread_comment_revision, user, work_item, work_item_label,
};
use crate::server::enums::{
    DiffSide, FormFieldType, IssueState, ProjectRole, ProposalEventKind, ProposalGroupState,
    ProposalMergeStrategy, ProposalReviewState, ProposalRevisionTrigger, ProposalSourceKind,
    ProposalState, WorkItemKind,
};
use crate::server::project::Limits;
use crate::server::storage::ProjectId as StorageProjectId;
use crate::server::typeid::{
    self, IssueId, IssueTypeId, LabelId, ProjectCollaboratorId, ProjectId, ProposalDiffCommentId,
    ProposalDiffThreadId, ProposalEventId, ProposalId, ProposalMergeGroupId, ProposalReviewId,
    ProposalRevisionId, ThreadCommentId, ThreadCommentRevisionId, TypeIdError, UserId, WorkItemId,
};

async fn patch_project(app: &Router, path: &str, req: pb::UpdateProjectRequest) -> pb::ProjectInfo {
    let request = Request::builder()
        .method("PATCH")
        .uri(format!("/api/shelter/v1/projects/{path}"))
        .header(header::CONTENT_TYPE, CONTENT_TYPE_PROTOBUF)
        .body(Body::from(req.encode_to_vec()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(status, StatusCode::OK, "{body:?}");
    pb::ProjectInfo::decode(body).unwrap()
}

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
    }
}

fn active_project(
    id: ProjectId,
    owner_id: Option<UserId>,
    path: &str,
    name: &str,
) -> project::ActiveModel {
    let now = Utc::now();
    project::ActiveModel {
        id: Set(id),
        owner_id: Set(owner_id),
        path: Set(path.to_owned()),
        name: Set(name.to_owned()),
        description: Set(String::new()),
        default_bookmark: Set("main".to_owned()),
        trunk_merge_role: Set(ProjectRole::Admin),
        trunk_merge_approvals_required: Set(1),
        trunk_merge_checks_pass: Set(true),
        trunk_merge_changes_signed: Set(false),
        trunk_merge_no_conflicts: Set(true),
        trunk_moved_by_admin_push: Set(true),
        op_seq: Set(0),
        proposals_op_seq: Set(0),
        created_at: Set(now),
        updated_at: Set(now),
    }
}

fn active_proposal(
    id: ProposalId,
    work_item_id: WorkItemId,
    author_id: UserId,
    state: ProposalState,
    source_ref: &str,
) -> proposal::ActiveModel {
    let now = Utc::now();
    proposal::ActiveModel {
        id: Set(id),
        work_item_id: Set(work_item_id),
        author_id: Set(author_id),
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
    id: ProposalReviewId,
    proposal_id: ProposalId,
    user_id: UserId,
    state: ProposalReviewState,
) -> proposal_review::ActiveModel {
    proposal_review::ActiveModel {
        id: Set(id),
        proposal_id: Set(proposal_id),
        user_id: Set(user_id),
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

    check_typeid_wrapper!(UserId, typeid::PREFIX_USER);
    check_typeid_wrapper!(ProjectId, typeid::PREFIX_PROJECT);
    check_typeid_wrapper!(ProjectCollaboratorId, typeid::PREFIX_PROJECT_COLLABORATOR);
    check_typeid_wrapper!(WorkItemId, typeid::PREFIX_WORK_ITEM);
    check_typeid_wrapper!(IssueId, typeid::PREFIX_ISSUE);
    check_typeid_wrapper!(LabelId, typeid::PREFIX_LABEL);
    check_typeid_wrapper!(ProposalId, typeid::PREFIX_PROPOSAL);
    check_typeid_wrapper!(ProposalReviewId, typeid::PREFIX_PROPOSAL_REVIEW);
    check_typeid_wrapper!(ProposalMergeGroupId, typeid::PREFIX_PROPOSAL_MERGE_GROUP);
    check_typeid_wrapper!(ProposalRevisionId, typeid::PREFIX_PROPOSAL_REVISION);
    check_typeid_wrapper!(ProposalEventId, typeid::PREFIX_PROPOSAL_EVENT);
    check_typeid_wrapper!(ProposalDiffThreadId, typeid::PREFIX_PROPOSAL_DIFF_THREAD);
    check_typeid_wrapper!(ProposalDiffCommentId, typeid::PREFIX_PROPOSAL_DIFF_COMMENT);
    check_typeid_wrapper!(ThreadCommentId, typeid::PREFIX_THREAD_COMMENT);
    check_typeid_wrapper!(
        ThreadCommentRevisionId,
        typeid::PREFIX_THREAD_COMMENT_REVISION
    );
    check_typeid_wrapper!(IssueTypeId, typeid::PREFIX_ISSUE_TYPE);

    assert_eq!(
        UserId::parse(&encoded),
        Err(TypeIdError::WrongPrefix {
            expected: "user".to_owned()
        })
    );
    assert_eq!(
        typeid::parse("other", &encoded),
        Err(TypeIdError::WrongPrefix {
            expected: "other".to_owned()
        })
    );
    assert_eq!(
        typeid::parse("prefix", "prefix_01h455vb4p"),
        Err(TypeIdError::BadLength { actual: 10 })
    );
    assert_eq!(
        typeid::parse("prefix", "prefix_01h455vb4pex5vsknk084sn02i"),
        Err(TypeIdError::InvalidCharacter('i'))
    );
    assert_eq!(
        typeid::parse("prefix", "prefix_01h455vb4pex5vsknk084sn02A"),
        Err(TypeIdError::InvalidCharacter('A'))
    );
    assert_eq!(
        typeid::parse("prefix", "prefix_80000000000000000000000000"),
        Err(TypeIdError::Overflow)
    );
}

#[tokio::test]
async fn users_and_projects_reconcile_and_foreign_keys() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let app = router(state.clone());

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

    let fetched_alice = user::Entity::find_by_id(alice_id.clone())
        .one(&state.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fetched_alice.email, "alice@example.org");
    assert_eq!(
        fetched_alice.avatar_url.as_deref(),
        Some("https://example.org/alice.png")
    );
    let fetched_bob = user::Entity::find_by_id(bob_id.clone())
        .one(&state.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fetched_bob.avatar_url, None);

    // SQL UNIQUE constraints on `username` and `email`.
    assert!(
        active_user(
            UserId::new(),
            "alice",
            "Dup Username",
            "other@example.org",
            None
        )
        .insert(&state.db)
        .await
        .is_err()
    );
    assert!(
        active_user(
            UserId::new(),
            "other",
            "Dup Email",
            "alice@example.org",
            None
        )
        .insert(&state.db)
        .await
        .is_err()
    );

    // Create project via HTTP POST and check ERD defaults.
    let storage_project_id: StorageProjectId = prune::create(&app).await;
    let project_id = ProjectId::from_uuid(storage_project_id.uuid());

    let created = project::Entity::find_by_id(project_id.clone())
        .one(&state.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(created.path, "alice/demo");
    assert_eq!(created.name, "demo");
    assert_eq!(created.owner_id, None);
    assert_eq!(created.trunk_merge_role, ProjectRole::Admin);
    assert_eq!(created.trunk_merge_approvals_required, 1);
    assert!(created.trunk_merge_checks_pass);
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

    let after_patch = project::Entity::find_by_id(project_id.clone())
        .one(&state.db)
        .await
        .unwrap()
        .unwrap();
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
    let after_restart = project::Entity::find_by_id(project_id.clone())
        .one(&restarted_state.db)
        .await
        .unwrap()
        .unwrap();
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

    let after_move = project::Entity::find_by_id(project_id.clone())
        .one(&restarted_state.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after_move.path, "alice/renamed-repo");
    assert_eq!(after_move.name, "renamed-repo");
    assert_eq!(after_move.owner_id, Some(alice_id.clone()));
    assert_eq!(after_move.trunk_merge_role, ProjectRole::Maintainer);

    // ProjectCollaborator: valid insert, DB UNIQUE (project_id, user_id), and invalid FK checks.
    let collab_id = ProjectCollaboratorId::new();
    project_collaborator::ActiveModel {
        id: Set(collab_id.clone()),
        project_id: Set(project_id.clone()),
        user_id: Set(alice_id.clone()),
        role: Set(ProjectRole::Maintainer),
        pending_invite: Set(true),
        created_at: Set(Utc::now()),
    }
    .insert(&restarted_state.db)
    .await
    .unwrap();

    // Duplicate (project_id, user_id) rejected by unique_key index.
    assert!(
        project_collaborator::ActiveModel {
            id: Set(ProjectCollaboratorId::new()),
            project_id: Set(project_id.clone()),
            user_id: Set(alice_id.clone()),
            role: Set(ProjectRole::Contributor),
            pending_invite: Set(false),
            created_at: Set(Utc::now()),
        }
        .insert(&restarted_state.db)
        .await
        .is_err()
    );

    // Invalid user FK rejected by foreign key constraint.
    assert!(
        project_collaborator::ActiveModel {
            id: Set(ProjectCollaboratorId::new()),
            project_id: Set(project_id.clone()),
            user_id: Set(UserId::new()),
            role: Set(ProjectRole::Contributor),
            pending_invite: Set(false),
            created_at: Set(Utc::now()),
        }
        .insert(&restarted_state.db)
        .await
        .is_err()
    );

    // Deleting owner sets Project.owner_id = None (ON DELETE SET NULL) and cascades collaborator.
    user::Entity::delete_by_id(alice_id)
        .exec(&restarted_state.db)
        .await
        .unwrap();

    let after_owner_delete = project::Entity::find_by_id(project_id)
        .one(&restarted_state.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after_owner_delete.owner_id, None);
    assert!(
        project_collaborator::Entity::find_by_id(collab_id)
            .one(&restarted_state.db)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn work_items_composite_pks_constraints_and_relations() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;

    let now = Utc::now();
    let alice_id = UserId::new();
    let bob_id = UserId::new();
    let project_a = ProjectId::new();
    let project_b = ProjectId::new();

    active_user(
        alice_id.clone(),
        "alice",
        "Alice",
        "alice@example.org",
        None,
    )
    .insert(&state.db)
    .await
    .unwrap();
    active_user(bob_id.clone(), "bob", "Bob", "bob@example.org", None)
        .insert(&state.db)
        .await
        .unwrap();
    active_project(
        project_a.clone(),
        Some(alice_id.clone()),
        "alice/alpha",
        "alpha",
    )
    .insert(&state.db)
    .await
    .unwrap();
    active_project(
        project_b.clone(),
        Some(alice_id.clone()),
        "alice/beta",
        "beta",
    )
    .insert(&state.db)
    .await
    .unwrap();

    // Sequential scoped_id allocation per project (#1, #2, #3 in A; #1 in B).
    let wi_a1 = WorkItemId::new();
    let wi_a2 = WorkItemId::new();
    let wi_a3 = WorkItemId::new();
    let wi_b1 = WorkItemId::new();

    let txn = state.db.begin().await.unwrap();
    for (wi_id, proj_id, kind, expected_scoped) in [
        (&wi_a1, &project_a, WorkItemKind::Issue, 1),
        (&wi_a2, &project_a, WorkItemKind::Proposal, 2),
        (&wi_a3, &project_a, WorkItemKind::Issue, 3),
        (&wi_b1, &project_b, WorkItemKind::Issue, 1),
    ] {
        let scoped_id = db::next_work_item_scoped_id(&txn, proj_id).await.unwrap();
        assert_eq!(scoped_id, expected_scoped);
        work_item::ActiveModel {
            id: Set(wi_id.clone()),
            project_id: Set(proj_id.clone()),
            scoped_id: Set(scoped_id),
            kind: Set(kind),
            created_at: Set(now),
        }
        .insert(&txn)
        .await
        .unwrap();
    }
    txn.commit().await.unwrap();

    // DB UNIQUE (project_id, scoped_id) rejects duplicate scoped_id in same project.
    assert!(
        work_item::ActiveModel {
            id: Set(WorkItemId::new()),
            project_id: Set(project_a.clone()),
            scoped_id: Set(1),
            kind: Set(WorkItemKind::Issue),
            created_at: Set(now),
        }
        .insert(&state.db)
        .await
        .is_err()
    );

    // Label + UNIQUE (project_id, name).
    let label_bug = LabelId::new();
    let label_docs = LabelId::new();
    label::ActiveModel {
        id: Set(label_bug.clone()),
        project_id: Set(project_a.clone()),
        name: Set("bug".to_owned()),
        description: Set("Defect".to_owned()),
        color: Set("#d73a4a".to_owned()),
        created_at: Set(now),
    }
    .insert(&state.db)
    .await
    .unwrap();
    label::ActiveModel {
        id: Set(label_docs.clone()),
        project_id: Set(project_a.clone()),
        name: Set("docs".to_owned()),
        description: Set("Documentation".to_owned()),
        color: Set("#0075ca".to_owned()),
        created_at: Set(now),
    }
    .insert(&state.db)
    .await
    .unwrap();

    assert!(
        label::ActiveModel {
            id: Set(LabelId::new()),
            project_id: Set(project_a.clone()),
            name: Set("bug".to_owned()),
            description: Set(String::new()),
            color: Set("#000000".to_owned()),
            created_at: Set(now),
        }
        .insert(&state.db)
        .await
        .is_err()
    );

    // IssueType + UNIQUE (project_id, name).
    let issue_type_bug = IssueTypeId::new();
    issue_type::ActiveModel {
        id: Set(issue_type_bug.clone()),
        project_id: Set(project_a.clone()),
        name: Set("Bug Report".to_owned()),
        description: Set("Report defects".to_owned()),
        form_title: Set("File a Bug".to_owned()),
        form_intro: Set(Some("Provide repro steps.".to_owned())),
        created_at: Set(now),
    }
    .insert(&state.db)
    .await
    .unwrap();

    assert!(
        issue_type::ActiveModel {
            id: Set(IssueTypeId::new()),
            project_id: Set(project_a.clone()),
            name: Set("Bug Report".to_owned()),
            description: Set(String::new()),
            form_title: Set("Dup".to_owned()),
            form_intro: Set(None),
            created_at: Set(now),
        }
        .insert(&state.db)
        .await
        .is_err()
    );

    // Composite PK 1: IssueTypeLabel (issue_type_id, label_id).
    issue_type_label::ActiveModel {
        issue_type_id: Set(issue_type_bug.clone()),
        label_id: Set(label_bug.clone()),
    }
    .insert(&state.db)
    .await
    .unwrap();
    assert!(
        issue_type_label::Entity::find_by_id((issue_type_bug.clone(), label_bug.clone()))
            .one(&state.db)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        issue_type_label::ActiveModel {
            issue_type_id: Set(issue_type_bug.clone()),
            label_id: Set(label_bug.clone()),
        }
        .insert(&state.db)
        .await
        .is_err()
    );
    assert!(
        issue_type_label::ActiveModel {
            issue_type_id: Set(issue_type_bug.clone()),
            label_id: Set(LabelId::new()),
        }
        .insert(&state.db)
        .await
        .is_err()
    );

    // Composite PK 2: IssueTypeFormField (issue_type_id, order).
    issue_type_form_field::ActiveModel {
        issue_type_id: Set(issue_type_bug.clone()),
        order: Set(0),
        label: Set("Severity".to_owned()),
        description: Set(Some("Impact level".to_owned())),
        required: Set(true),
        field_type: Set(FormFieldType::Select),
        options: Set(Some(json!(["low", "high"]))),
    }
    .insert(&state.db)
    .await
    .unwrap();
    issue_type_form_field::ActiveModel {
        issue_type_id: Set(issue_type_bug.clone()),
        order: Set(1),
        label: Set("Repro steps".to_owned()),
        description: Set(None),
        required: Set(false),
        field_type: Set(FormFieldType::LongText),
        options: Set(None),
    }
    .insert(&state.db)
    .await
    .unwrap();

    let fetched_field_0 = issue_type_form_field::Entity::find_by_id((issue_type_bug.clone(), 0))
        .one(&state.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fetched_field_0.field_type, FormFieldType::Select);
    assert_eq!(fetched_field_0.options, Some(json!(["low", "high"])));

    let fetched_field_1 = issue_type_form_field::Entity::find_by_id((issue_type_bug.clone(), 1))
        .one(&state.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fetched_field_1.field_type, FormFieldType::LongText);
    assert_eq!(fetched_field_1.options, None);

    // Duplicate composite PK (issue_type_id, order) fails.
    assert!(
        issue_type_form_field::ActiveModel {
            issue_type_id: Set(issue_type_bug.clone()),
            order: Set(0),
            label: Set("Dup".to_owned()),
            description: Set(None),
            required: Set(false),
            field_type: Set(FormFieldType::Checkbox),
            options: Set(None),
        }
        .insert(&state.db)
        .await
        .is_err()
    );

    // Issues (#1 with template & form_values, #3 plain with None form_values).
    let issue_1_id = IssueId::new();
    let issue_3_id = IssueId::new();
    let issue_b1_id = IssueId::new();
    let issue_1 = issue::ActiveModel {
        id: Set(issue_1_id.clone()),
        work_item_id: Set(wi_a1.clone()),
        author_id: Set(alice_id.clone()),
        issue_type_id: Set(Some(issue_type_bug.clone())),
        name: Set("Crash on empty pack".to_owned()),
        body: Set("Details".to_owned()),
        form_values: Set(Some(json!({ "severity": "high" }))),
        state: Set(IssueState::Open),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(&state.db)
    .await
    .unwrap();

    let issue_3 = issue::ActiveModel {
        id: Set(issue_3_id.clone()),
        work_item_id: Set(wi_a3.clone()),
        author_id: Set(bob_id.clone()),
        issue_type_id: Set(None),
        name: Set("Closed plain issue".to_owned()),
        body: Set(String::new()),
        form_values: Set(None),
        state: Set(IssueState::Closed),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(&state.db)
    .await
    .unwrap();
    assert_eq!(issue_3.form_values, None);
    assert_eq!(issue_3.state, IssueState::Closed);

    issue::ActiveModel {
        id: Set(issue_b1_id.clone()),
        work_item_id: Set(wi_b1.clone()),
        author_id: Set(alice_id.clone()),
        issue_type_id: Set(None),
        name: Set("Project B issue".to_owned()),
        body: Set(String::new()),
        form_values: Set(None),
        state: Set(IssueState::Open),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(&state.db)
    .await
    .unwrap();

    // DB UNIQUE (work_item_id) and invalid work_item_id FK.
    assert!(
        issue::ActiveModel {
            id: Set(IssueId::new()),
            work_item_id: Set(wi_a1.clone()),
            author_id: Set(alice_id.clone()),
            issue_type_id: Set(None),
            name: Set("Dup WI".to_owned()),
            body: Set(String::new()),
            form_values: Set(None),
            state: Set(IssueState::Open),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(&state.db)
        .await
        .is_err()
    );
    assert!(
        issue::ActiveModel {
            id: Set(IssueId::new()),
            work_item_id: Set(WorkItemId::new()),
            author_id: Set(alice_id.clone()),
            issue_type_id: Set(None),
            name: Set("Bad FK".to_owned()),
            body: Set(String::new()),
            form_values: Set(None),
            state: Set(IssueState::Open),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(&state.db)
        .await
        .is_err()
    );

    // Composite PK 3: WorkItemLabel (work_item_id, label_id).
    work_item_label::ActiveModel {
        work_item_id: Set(wi_a1.clone()),
        label_id: Set(label_bug.clone()),
        created_at: Set(now),
    }
    .insert(&state.db)
    .await
    .unwrap();
    assert!(
        work_item_label::Entity::find_by_id((wi_a1.clone(), label_bug.clone()))
            .one(&state.db)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        work_item_label::ActiveModel {
            work_item_id: Set(wi_a1.clone()),
            label_id: Set(label_bug.clone()),
            created_at: Set(now),
        }
        .insert(&state.db)
        .await
        .is_err()
    );

    // Composite PK 4: IssueUpvote (issue_id, user_id).
    issue_upvote::ActiveModel {
        issue_id: Set(issue_1_id.clone()),
        user_id: Set(alice_id.clone()),
        created_at: Set(now),
    }
    .insert(&state.db)
    .await
    .unwrap();
    assert!(
        issue_upvote::Entity::find_by_id((issue_1_id.clone(), alice_id.clone()))
            .one(&state.db)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        issue_upvote::ActiveModel {
            issue_id: Set(issue_1_id.clone()),
            user_id: Set(alice_id.clone()),
            created_at: Set(now),
        }
        .insert(&state.db)
        .await
        .is_err()
    );

    // Composite PK 5: IssueAssignee (issue_id, user_id).
    issue_assignee::ActiveModel {
        issue_id: Set(issue_1_id.clone()),
        user_id: Set(bob_id.clone()),
        created_at: Set(now),
    }
    .insert(&state.db)
    .await
    .unwrap();
    assert!(
        issue_assignee::Entity::find_by_id((issue_1_id.clone(), bob_id.clone()))
            .one(&state.db)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        issue_assignee::ActiveModel {
            issue_id: Set(issue_1_id.clone()),
            user_id: Set(bob_id.clone()),
            created_at: Set(now),
        }
        .insert(&state.db)
        .await
        .is_err()
    );

    // ThreadComment + ThreadCommentRevision.
    let comment_id = ThreadCommentId::new();
    let comment = thread_comment::ActiveModel {
        id: Set(comment_id.clone()),
        work_item_id: Set(wi_a1.clone()),
        author_id: Set(alice_id.clone()),
        content: Set("Initial comment".to_owned()),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(&state.db)
    .await
    .unwrap();

    let revision_id = ThreadCommentRevisionId::new();
    thread_comment_revision::ActiveModel {
        id: Set(revision_id.clone()),
        thread_comment_id: Set(comment_id.clone()),
        previous_content: Set("Initial comment".to_owned()),
        created_at: Set(now),
    }
    .insert(&state.db)
    .await
    .unwrap();

    let mut comment_active = comment.clone().into_active_model();
    comment_active.content = Set("Edited comment".to_owned());
    comment_active.updated_at = Set(now + Duration::seconds(5));
    let comment = comment_active.update(&state.db).await.unwrap();
    assert_eq!(comment.content, "Edited comment");

    let revisions = comment
        .find_related(thread_comment_revision::Entity)
        .all(&state.db)
        .await
        .unwrap();
    assert_eq!(revisions.len(), 1);
    assert_eq!(revisions[0].previous_content, "Initial comment");

    // Proposal + ProposalReview + Composite PK 6: ProposalIssue (proposal_id, issue_id).
    let proposal_id = ProposalId::new();
    let prop = proposal::ActiveModel {
        name: Set("Fix empty pack panic".to_owned()),
        body: Set("Handles 0-object streams".to_owned()),
        ..active_proposal(
            proposal_id.clone(),
            wi_a2.clone(),
            alice_id.clone(),
            ProposalState::Open,
            "fix/empty-pack",
        )
    }
    .insert(&state.db)
    .await
    .unwrap();
    assert_eq!(prop.source_kind, ProposalSourceKind::Bookmark);
    assert_eq!(prop.source_ref, "fix/empty-pack");

    assert!(
        active_proposal(
            ProposalId::new(),
            wi_a2.clone(),
            alice_id.clone(),
            ProposalState::Draft,
            "a",
        )
        .insert(&state.db)
        .await
        .is_err()
    );

    let review_id = ProposalReviewId::new();
    proposal_review::ActiveModel {
        content: Set(Some("LGTM".to_owned())),
        ..active_review(
            review_id.clone(),
            proposal_id.clone(),
            bob_id.clone(),
            ProposalReviewState::Approved,
        )
    }
    .insert(&state.db)
    .await
    .unwrap();

    proposal_issue::ActiveModel {
        proposal_id: Set(proposal_id.clone()),
        issue_id: Set(issue_1_id.clone()),
        created_at: Set(now),
    }
    .insert(&state.db)
    .await
    .unwrap();
    assert!(
        proposal_issue::Entity::find_by_id((proposal_id.clone(), issue_1_id.clone()))
            .one(&state.db)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        proposal_issue::ActiveModel {
            proposal_id: Set(proposal_id.clone()),
            issue_id: Set(issue_1_id.clone()),
            created_at: Set(now),
        }
        .insert(&state.db)
        .await
        .is_err()
    );
    assert!(
        proposal_issue::ActiveModel {
            proposal_id: Set(proposal_id.clone()),
            issue_id: Set(IssueId::new()),
            created_at: Set(now),
        }
        .insert(&state.db)
        .await
        .is_err()
    );

    // SeaORM relation traversal (`belongs_to`, `has_many`, and many-to-many `via`).
    let related_wi = issue_1
        .find_related(work_item::Entity)
        .one(&state.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(related_wi.scoped_id, 1);

    let wi_labels = related_wi
        .find_related(label::Entity)
        .all(&state.db)
        .await
        .unwrap();
    assert_eq!(wi_labels.len(), 1);
    assert_eq!(wi_labels[0].name, "bug");

    let linked_proposals = issue_1
        .find_related(proposal::Entity)
        .all(&state.db)
        .await
        .unwrap();
    assert_eq!(linked_proposals.len(), 1);
    assert_eq!(linked_proposals[0].id, proposal_id);

    let linked_issues = prop
        .find_related(issue::Entity)
        .all(&state.db)
        .await
        .unwrap();
    assert_eq!(linked_issues.len(), 1);
    assert_eq!(linked_issues[0].id, issue_1_id);

    let it_model = issue_type::Entity::find_by_id(issue_type_bug.clone())
        .one(&state.db)
        .await
        .unwrap()
        .unwrap();
    let it_labels = it_model
        .find_related(label::Entity)
        .all(&state.db)
        .await
        .unwrap();
    assert_eq!(it_labels.len(), 1);
    assert_eq!(it_labels[0].id, label_bug);

    let ordered_fields = it_model
        .find_related(issue_type_form_field::Entity)
        .order_by_asc(issue_type_form_field::Column::Order)
        .all(&state.db)
        .await
        .unwrap();
    assert_eq!(ordered_fields.len(), 2);
    assert_eq!(ordered_fields[0].order, 0);
    assert_eq!(ordered_fields[1].order, 1);

    assert_eq!(
        issue_1
            .find_related(issue_upvote::Entity)
            .all(&state.db)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        issue_1
            .find_related(issue_assignee::Entity)
            .all(&state.db)
            .await
            .unwrap()
            .len(),
        1
    );

    // Deleting IssueType sets Issue.issue_type_id to None and cascades form fields & label links.
    issue_type::Entity::delete_by_id(issue_type_bug.clone())
        .exec(&state.db)
        .await
        .unwrap();
    let issue_1_after_type_del = issue::Entity::find_by_id(issue_1_id.clone())
        .one(&state.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(issue_1_after_type_del.issue_type_id, None);
    assert!(
        issue_type_form_field::Entity::find_by_id((issue_type_bug.clone(), 0))
            .one(&state.db)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        issue_type_label::Entity::find_by_id((issue_type_bug, label_bug.clone()))
            .one(&state.db)
            .await
            .unwrap()
            .is_none()
    );

    // Deleting Proposal cascades ProposalReview and ProposalIssue while leaving Issue #1 intact.
    proposal::Entity::delete_by_id(proposal_id.clone())
        .exec(&state.db)
        .await
        .unwrap();
    assert!(
        proposal_review::Entity::find_by_id(review_id)
            .one(&state.db)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        proposal_issue::Entity::find_by_id((proposal_id, issue_1_id.clone()))
            .one(&state.db)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        issue::Entity::find_by_id(issue_1_id.clone())
            .one(&state.db)
            .await
            .unwrap()
            .is_some()
    );

    // Deleting Project A cascades all WorkItems/Issues/Comments/Revisions/Labels in A, keeping B.
    project::Entity::delete_by_id(project_a)
        .exec(&state.db)
        .await
        .unwrap();
    assert!(
        work_item::Entity::find_by_id(wi_a1)
            .one(&state.db)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        issue::Entity::find_by_id(issue_1_id)
            .one(&state.db)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        thread_comment_revision::Entity::find_by_id(revision_id)
            .one(&state.db)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        issue::Entity::find_by_id(issue_b1_id)
            .one(&state.db)
            .await
            .unwrap()
            .is_some()
    );
}

async fn insert_work_item(state: &AppState, project_id: &ProjectId, kind: WorkItemKind) -> WorkItemId {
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
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let now = Utc::now();
    let alpha = ProjectId::new();
    let beta = ProjectId::new();

    let alice = active_user(UserId::new(), "alice", "Alice", "alice@example.org", None)
        .insert(&state.db)
        .await
        .unwrap();
    let bob = active_user(UserId::new(), "bob", "Bob", "bob@example.org", None)
        .insert(&state.db)
        .await
        .unwrap();
    let carol = active_user(UserId::new(), "carol", "Carol", "carol@example.org", None)
        .insert(&state.db)
        .await
        .unwrap();
    for (id, path, name) in [(&alpha, "alice/alpha", "alpha"), (&beta, "alice/beta", "beta")] {
        active_project(id.clone(), Some(alice.id.clone()), path, name)
            .insert(&state.db)
            .await
            .unwrap();
    }
    project_collaborator::ActiveModel {
        id: Set(ProjectCollaboratorId::new()),
        project_id: Set(alpha.clone()),
        user_id: Set(carol.id.clone()),
        role: Set(ProjectRole::Maintainer),
        pending_invite: Set(false),
        created_at: Set(now),
    }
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
        let proposal_id = ProposalId::new();
        active_proposal(
            proposal_id.clone(),
            work_item_id,
            alice.id.clone(),
            proposal_state,
            "feature",
        )
        .insert(&state.db)
        .await
        .unwrap();
        for reviewer in reviewers {
            active_review(
                ProposalReviewId::new(),
                proposal_id.clone(),
                reviewer.id.clone(),
                ProposalReviewState::Commented,
            )
            .insert(&state.db)
            .await
            .unwrap();
        }
    }

    let header = |viewer: &user::Model| {
        let db = state.db.clone();
        let viewer = viewer.clone();
        async move {
            projects::read_project_header(&db, &viewer, "alice/alpha")
                .await
                .unwrap()
                .unwrap()
        }
    };
    let for_bob = header(&bob).await;
    assert_eq!(for_bob.path, "alice/alpha");
    assert_eq!((for_bob.open_issues, for_bob.open_proposals), (2, 2));
    assert!(!for_bob.can_maintain);
    assert!(header(&alice).await.can_maintain, "the owner maintains");
    assert!(header(&carol).await.can_maintain, "a maintainer collaborator maintains");
    assert!(
        projects::read_project_header(&state.db, &bob, "alice/missing")
            .await
            .unwrap()
            .is_none()
    );

    // Alice authored three draft or open proposals; her review of her own counts once.
    let alice_viewer = viewer::read_shell_viewer(&state.db, &alice).await.unwrap();
    assert_eq!((alice_viewer.open_proposals, alice_viewer.assigned_issues), (3, 0));
    // Bob reviews two open proposals, one of them twice, and is assigned three open issues.
    let bob_viewer = viewer::read_shell_viewer(&state.db, &bob).await.unwrap();
    assert_eq!((bob_viewer.open_proposals, bob_viewer.assigned_issues), (2, 3));
    assert_eq!(bob_viewer.username, "bob");
}

/// Every proposal table, children first.
const PROPOSAL_TABLES: [&str; 11] = [
    "proposal_events",
    "proposal_revisions",
    "proposal_change_reviews",
    "proposal_file_views",
    "proposal_diff_comments",
    "proposal_diff_threads",
    "proposal_review_commits",
    "proposal_issues",
    "proposal_reviews",
    "proposal_merge_groups",
    "proposals",
];

async fn execute_sql(state: &AppState, sql: &str) {
    state
        .db
        .execute_unprepared(sql)
        .await
        .unwrap_or_else(|err| panic!("{sql}: {err}"));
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
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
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

    let alice = active_user(UserId::new(), "alice", "Alice", "alice@example.org", None)
        .insert(&state.db)
        .await
        .unwrap();
    let bob = active_user(UserId::new(), "bob", "Bob", "bob@example.org", None)
        .insert(&state.db)
        .await
        .unwrap();
    let project_id = ProjectId::new();
    let project = active_project(project_id.clone(), Some(alice.id.clone()), "alice/p", "p")
        .insert(&state.db)
        .await
        .unwrap();
    assert_eq!(project.proposals_op_seq, 0);

    let proposal_id = ProposalId::new();
    let work_item_id = insert_work_item(&state, &project_id, WorkItemKind::Proposal).await;
    let prop = proposal::ActiveModel {
        source_kind: Set(ProposalSourceKind::Anonymous),
        pending_merge: Set(Some(json!({ "targets": ["main"] }))),
        ..active_proposal(
            proposal_id.clone(),
            work_item_id,
            alice.id.clone(),
            ProposalState::Open,
            "pr-1",
        )
    }
    .insert(&state.db)
    .await
    .unwrap();
    assert_eq!(prop.pending_merge, Some(json!({ "targets": ["main"] })));
    assert_eq!((prop.last_op_seq, prop.merged_at, prop.closed_at), (None, None, None));

    // `source_ref` is not unique: a closed proposal keeps the bookmark a new one reuses.
    let other_id = ProposalId::new();
    let other_work_item = insert_work_item(&state, &project_id, WorkItemKind::Proposal).await;
    active_proposal(
        other_id.clone(),
        other_work_item,
        alice.id.clone(),
        ProposalState::Closed,
        "feature",
    )
    .insert(&state.db)
    .await
    .unwrap();
    let reuse_work_item = insert_work_item(&state, &project_id, WorkItemKind::Proposal).await;
    active_proposal(
        ProposalId::new(),
        reuse_work_item,
        alice.id.clone(),
        ProposalState::Open,
        "feature",
    )
    .insert(&state.db)
    .await
    .unwrap();

    // Merge groups: the unmerged tail, a cut point, and a frozen merged group.
    let group = |state: ProposalGroupState, boundary: Option<&str>| proposal_merge_group::ActiveModel {
        id: Set(ProposalMergeGroupId::new()),
        proposal_id: Set(proposal_id.clone()),
        title: Set(None),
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
        updated_at: Set(now),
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
    let review_id = ProposalReviewId::new();
    let review = proposal_review::ActiveModel {
        target_group_id: Set(Some(cut.id.clone())),
        op_seq: Set(3),
        ..active_review(
            review_id.clone(),
            proposal_id.clone(),
            alice.id.clone(),
            ProposalReviewState::Approved,
        )
    }
    .insert(&state.db)
    .await
    .unwrap();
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
            .find_related(proposal_review_commit::Entity)
            .all(&state.db)
            .await
            .unwrap()
            .len(),
        2
    );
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
        viewed_at: Set(now),
    };
    file_view("a.rs").insert(&state.db).await.unwrap();
    file_view("b.rs").insert(&state.db).await.unwrap();
    assert!(file_view("a.rs").insert(&state.db).await.is_err());
    assert!(
        proposal_file_view::Entity::find_by_id((
            proposal_id.clone(),
            alice.id.clone(),
            "a.rs".to_owned()
        ))
        .one(&state.db)
        .await
        .unwrap()
        .is_some()
    );
    let change_review = |change_id: &str| proposal_change_review::ActiveModel {
        proposal_id: Set(proposal_id.clone()),
        user_id: Set(alice.id.clone()),
        change_id: Set(change_id.to_owned()),
        commit_id: Set("cc".repeat(20)),
        reviewed_at: Set(now),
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
            ProposalRevisionTrigger::AutoRebased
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
    user::Entity::delete_by_id(bob.id.clone())
        .exec(&state.db)
        .await
        .unwrap();
    let merged = proposal_merge_group::Entity::find_by_id(merged.id)
        .one(&state.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(merged.merged_by_id, None);
    assert_eq!(merged.merge_strategy, Some(ProposalMergeStrategy::Squash));
    let thread = proposal_diff_thread::Entity::find_by_id(thread_id.clone())
        .one(&state.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(thread.resolved_by_id, None);
    assert!(thread.resolved_at.is_some());
    let first_revision = proposal_revision::Entity::find_by_id(first_revision.id)
        .one(&state.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first_revision.actor_id, None);
    let event = proposal_event::Entity::find_by_id(event_id.clone())
        .one(&state.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.actor_id, None);

    // Deleting the cut group unlinks the review; deleting the review keeps its comment.
    proposal_merge_group::Entity::delete_by_id(cut.id)
        .exec(&state.db)
        .await
        .unwrap();
    let review = proposal_review::Entity::find_by_id(review_id.clone())
        .one(&state.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(review.target_group_id, None);
    proposal_review::Entity::delete_by_id(review_id.clone())
        .exec(&state.db)
        .await
        .unwrap();
    assert_eq!(count_rows(&state, "proposal_review_commits").await, 0);
    let comment = proposal_diff_comment::Entity::find_by_id(comment_id.clone())
        .one(&state.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(comment.review_id, None);

    // Deleting the proposal cascades to every proposal table; the other proposals stay.
    proposal::Entity::delete_by_id(proposal_id.clone())
        .exec(&state.db)
        .await
        .unwrap();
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

#[tokio::test]
async fn sync_schema_drops_legacy_proposal_tables() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let now = Utc::now();

    let alice = active_user(UserId::new(), "alice", "Alice", "alice@example.org", None)
        .insert(&state.db)
        .await
        .unwrap();
    let project_id = ProjectId::new();
    active_project(project_id.clone(), Some(alice.id.clone()), "alice/p", "p")
        .insert(&state.db)
        .await
        .unwrap();
    let issue_item = insert_work_item(&state, &project_id, WorkItemKind::Issue).await;
    let issue_id = IssueId::new();
    issue::ActiveModel {
        id: Set(issue_id.clone()),
        work_item_id: Set(issue_item.clone()),
        author_id: Set(alice.id.clone()),
        issue_type_id: Set(None),
        name: Set("An issue".to_owned()),
        body: Set(String::new()),
        form_values: Set(None),
        state: Set(IssueState::Open),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(&state.db)
    .await
    .unwrap();
    let proposal_item = insert_work_item(&state, &project_id, WorkItemKind::Proposal).await;
    let comment = |work_item_id: &WorkItemId| thread_comment::ActiveModel {
        id: Set(ThreadCommentId::new()),
        work_item_id: Set(work_item_id.clone()),
        author_id: Set(alice.id.clone()),
        content: Set("A comment".to_owned()),
        created_at: Set(now),
        updated_at: Set(now),
    };
    let issue_comment = comment(&issue_item).insert(&state.db).await.unwrap();
    let proposal_comment = comment(&proposal_item).insert(&state.db).await.unwrap();

    // Rewind the database to the first proposal schema.
    for table in PROPOSAL_TABLES {
        execute_sql(&state, &format!("DROP TABLE {table}")).await;
    }
    execute_sql(&state, "ALTER TABLE projects DROP COLUMN proposals_op_seq").await;
    execute_sql(
        &state,
        "CREATE TABLE proposals (
            id TEXT NOT NULL PRIMARY KEY,
            work_item_id TEXT NOT NULL UNIQUE REFERENCES work_items (id) ON DELETE CASCADE,
            author_id TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
            name TEXT NOT NULL,
            body TEXT NOT NULL DEFAULT '',
            state TEXT NOT NULL,
            from_bookmark TEXT NOT NULL,
            to_bookmark TEXT NOT NULL,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        )",
    )
    .await;
    execute_sql(
        &state,
        "CREATE TABLE proposal_reviews (
            id TEXT NOT NULL PRIMARY KEY,
            proposal_id TEXT NOT NULL REFERENCES proposals (id) ON DELETE CASCADE,
            user_id TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
            state TEXT NOT NULL,
            content TEXT,
            created_at TEXT NOT NULL
        )",
    )
    .await;
    execute_sql(
        &state,
        "CREATE TABLE proposal_issues (
            proposal_id TEXT NOT NULL REFERENCES proposals (id) ON DELETE CASCADE,
            issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
            created_at TEXT NOT NULL,
            PRIMARY KEY (proposal_id, issue_id)
        )",
    )
    .await;
    let legacy_proposal = ProposalId::new();
    execute_sql(
        &state,
        &format!(
            "INSERT INTO proposals VALUES ('{legacy_proposal}', '{proposal_item}', '{}', 'Old', \
             '', 'open', 'feature', 'main', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            alice.id
        ),
    )
    .await;
    execute_sql(
        &state,
        &format!(
            "INSERT INTO proposal_reviews VALUES ('{}', '{legacy_proposal}', '{}', 'approved', \
             NULL, '2026-01-01T00:00:00Z')",
            ProposalReviewId::new(),
            alice.id
        ),
    )
    .await;
    execute_sql(
        &state,
        &format!(
            "INSERT INTO proposal_issues VALUES ('{legacy_proposal}', '{issue_id}', \
             '2026-01-01T00:00:00Z')"
        ),
    )
    .await;

    db::sync_schema(&state.db).await.unwrap();

    // The proposal's work item and comment are gone; the issue, its comment, and the project stay.
    assert!(
        work_item::Entity::find_by_id(proposal_item)
            .one(&state.db)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        thread_comment::Entity::find_by_id(proposal_comment.id)
            .one(&state.db)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        work_item::Entity::find_by_id(issue_item)
            .one(&state.db)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        issue::Entity::find_by_id(issue_id.clone())
            .one(&state.db)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        thread_comment::Entity::find_by_id(issue_comment.id)
            .one(&state.db)
            .await
            .unwrap()
            .is_some()
    );
    let project = project::Entity::find_by_id(project_id.clone())
        .one(&state.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(project.proposals_op_seq, 0);
    for table in PROPOSAL_TABLES {
        assert_eq!(count_rows(&state, table).await, 0, "{table}");
    }

    // The recreated tables take the new shape, and the next sync leaves them alone.
    let work_item_id = insert_work_item(&state, &project_id, WorkItemKind::Proposal).await;
    let proposal_id = ProposalId::new();
    active_proposal(
        proposal_id.clone(),
        work_item_id,
        alice.id.clone(),
        ProposalState::Open,
        "feature",
    )
    .insert(&state.db)
    .await
    .unwrap();
    active_review(
        ProposalReviewId::new(),
        proposal_id.clone(),
        alice.id.clone(),
        ProposalReviewState::Commented,
    )
    .insert(&state.db)
    .await
    .unwrap();
    proposal_issue::ActiveModel {
        proposal_id: Set(proposal_id.clone()),
        issue_id: Set(issue_id),
        created_at: Set(now),
    }
    .insert(&state.db)
    .await
    .unwrap();
    db::sync_schema(&state.db).await.unwrap();
    assert!(
        proposal::Entity::find_by_id(proposal_id)
            .one(&state.db)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(count_rows(&state, "proposal_reviews").await, 1);
    assert_eq!(count_rows(&state, "proposal_issues").await, 1);
}
