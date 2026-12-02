//! End-to-end tests for Shelter's SeaORM entities, Jetify TypeID codecs, composite primary keys,
//! native active enums, SQL foreign-key/unique constraints, and relation traversal.

use chrono::{Duration, Utc};
use http_body_util::BodyExt as _;
use prost::Message as _;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, EntityTrait, IntoActiveModel, ModelTrait, QueryOrder,
    TransactionTrait,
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
    label, project, project_collaborator, proposal, proposal_issue, proposal_review,
    thread_comment, thread_comment_revision, user, work_item, work_item_label,
};
use crate::server::enums::{
    FormFieldType, IssueState, ProjectRole, ProposalReviewState, ProposalState, WorkItemKind,
};
use crate::server::project::Limits;
use crate::server::storage::ProjectId as StorageProjectId;
use crate::server::typeid::{
    self, IssueId, IssueTypeId, LabelId, ProjectCollaboratorId, ProjectId, ProposalId,
    ProposalReviewId, ThreadCommentId, ThreadCommentRevisionId, TypeIdError, UserId, WorkItemId,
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
        created_at: Set(now),
        updated_at: Set(now),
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
        id: Set(proposal_id.clone()),
        work_item_id: Set(wi_a2.clone()),
        author_id: Set(alice_id.clone()),
        name: Set("Fix empty pack panic".to_owned()),
        body: Set("Handles 0-object streams".to_owned()),
        state: Set(ProposalState::Open),
        from_bookmark: Set("fix/empty-pack".to_owned()),
        to_bookmark: Set("main".to_owned()),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(&state.db)
    .await
    .unwrap();

    assert!(
        proposal::ActiveModel {
            id: Set(ProposalId::new()),
            work_item_id: Set(wi_a2.clone()),
            author_id: Set(alice_id.clone()),
            name: Set("Dup WI".to_owned()),
            body: Set(String::new()),
            state: Set(ProposalState::Draft),
            from_bookmark: Set("a".to_owned()),
            to_bookmark: Set("main".to_owned()),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(&state.db)
        .await
        .is_err()
    );

    let review_id = ProposalReviewId::new();
    proposal_review::ActiveModel {
        id: Set(review_id.clone()),
        proposal_id: Set(proposal_id.clone()),
        user_id: Set(bob_id.clone()),
        state: Set(ProposalReviewState::Approved),
        content: Set(Some("LGTM".to_owned())),
        created_at: Set(now),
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
        proposal::ActiveModel {
            id: Set(proposal_id.clone()),
            work_item_id: Set(work_item_id),
            author_id: Set(alice.id.clone()),
            name: Set("A proposal".to_owned()),
            body: Set(String::new()),
            state: Set(proposal_state),
            from_bookmark: Set("feature".to_owned()),
            to_bookmark: Set("main".to_owned()),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(&state.db)
        .await
        .unwrap();
        for reviewer in reviewers {
            proposal_review::ActiveModel {
                id: Set(ProposalReviewId::new()),
                proposal_id: Set(proposal_id.clone()),
                user_id: Set(reviewer.id.clone()),
                state: Set(ProposalReviewState::Commented),
                content: Set(None),
                created_at: Set(now),
            }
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
