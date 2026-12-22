//! Maintainer-only project settings.

use chrono::{DateTime, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set,
};
use shelter_proto::pb;
use treat::FailureStatus;
use treat::IntoError as _;
use treat::extract::Extract;
use treat::form::{ActionResult, ValidatedForm};
use treat::schema::issue as field_issue;

use crate::AppState;
use crate::server::auth::SignedIn;
use crate::server::entities::{label, project, user};
use crate::server::enums::ProjectRole;
use crate::server::error::ApiError;
use crate::server::projects::{self, can_maintain};
use crate::server::settings_deletion::{cancel_deletion, deletion_due, schedule_deletion};
use crate::server::settings_issue_types::{self, IssueFieldInput, SettingsIssueType};

#[treat::schema]
pub struct GeneralSettings {
    pub id: String,
    pub description: String,
    pub default_bookmark: String,
    pub bookmarks: Vec<String>,
    pub role: ProjectRole,
    pub approvals: i32,
    pub checks: bool,
    pub signed: bool,
    pub server_signed: bool,
    pub no_conflicts: bool,
    pub admin_push: bool,
    /// Whether the viewer is a project admin, who alone can change the trunk bookmark and the
    /// trunk rules.
    pub can_edit_trunk: bool,
}

#[treat::schema]
pub struct IssueTypeSettings {
    pub project_id: String,
    pub types: Vec<SettingsIssueType>,
    pub labels: Vec<String>,
}

#[treat::schema]
pub struct DangerSettings {
    pub project_id: String,
    pub delete_at: Option<DateTime<Utc>>,
}

async fn authorized_project(
    state: &AppState,
    viewer: &user::Model,
    path: &str,
) -> treat::Result<Option<project::Model>> {
    let Some(project) = projects::find_by_path(&state.db, path).await? else {
        return Ok(None);
    };
    if !can_maintain(&state.db, &project.id, viewer).await? {
        return Ok(None);
    }
    Ok(Some(project))
}

/// The project at `path`, if `viewer` may schedule and cancel its deletion: they maintain it, or
/// the parent of a subproject, which has no owner or collaborators of its own.
async fn deletable_project(
    state: &AppState,
    viewer: &user::Model,
    path: &str,
) -> treat::Result<Option<project::Model>> {
    let Some(project) = projects::find_by_path(&state.db, path).await? else {
        return Ok(None);
    };
    let maintained = project.parent_id.as_ref().unwrap_or(&project.id);
    if !can_maintain(&state.db, maintained, viewer).await? {
        return Ok(None);
    }
    Ok(Some(project))
}

async fn writable_project(
    state: &AppState,
    viewer: &user::Model,
    path: &str,
    id: &str,
) -> treat::Result<project::Model> {
    require_unchanged(authorized_project(state, viewer, path).await?, id)
}

/// The project that a form with the project ID `id` may change; `None` is a project that the
/// viewer doesn't maintain.
fn require_unchanged(project: Option<project::Model>, id: &str) -> treat::Result<project::Model> {
    let project = project.ok_or_else(|| {
        treat::Error::public("Only project maintainers can change these settings")
            .with_status(FailureStatus::FORBIDDEN)
    })?;
    if project.id.as_str() != id {
        return Err(
            treat::Error::public("This project has changed. Reload its settings.")
                .with_status(FailureStatus::CONFLICT),
        );
    }
    Ok(project)
}

#[treat::rpc]
pub async fn general_settings(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> treat::Result<Option<GeneralSettings>> {
    let viewer = viewer.user();
    let Some(project) = authorized_project(state, viewer, &path).await? else {
        return Ok(None);
    };
    let can_edit_trunk = projects::project_admin(&state.db, &project.id, viewer).await?;
    let refs = crate::server::reads::refs(state, &projects::storage_path(&project)?)
        .await
        .map_err(ApiError::into_error)?;
    let mut bookmarks: Vec<String> = refs
        .bookmarks
        .into_iter()
        .filter(|r| !r.conflicted)
        .map(|r| r.name)
        .collect();
    if !bookmarks.contains(&project.default_bookmark) {
        bookmarks.insert(0, project.default_bookmark.clone());
    }
    Ok(Some(GeneralSettings {
        id: project.id.into_string(),
        description: project.description,
        default_bookmark: project.default_bookmark,
        bookmarks,
        role: project.trunk_merge_role,
        approvals: project.trunk_merge_approvals_required,
        checks: project.trunk_merge_checks_pass,
        signed: project.trunk_merge_changes_signed,
        server_signed: project.trunk_merge_server_signed,
        no_conflicts: project.trunk_merge_no_conflicts,
        admin_push: project.trunk_moved_by_admin_push,
        can_edit_trunk,
    }))
}

#[treat::schema]
pub struct SaveProjectSettings {
    pub path: String,
    pub project_id: String,
    #[check(max_bytes(2048))]
    pub description: String,
    #[check(min_length(1))]
    pub default_bookmark: String,
    pub role: ProjectRole,
    #[check(min(1), max(10))]
    pub approvals: i32,
    pub require_approvals: bool,
    pub checks: bool,
    pub signed: bool,
    /// Commits this server signed count as signed.
    pub server_signed: bool,
    pub no_conflicts: bool,
    pub admin_push: bool,
}

#[treat::rpc(browser)]
pub async fn save_project_settings(
    state: &AppState,
    viewer: Extract<SignedIn>,
    form: ValidatedForm<SaveProjectSettings>,
) -> ActionResult<()> {
    let form = form.into_inner();
    let viewer = viewer.user();
    let project = writable_project(state, viewer, &form.path, &form.project_id).await?;
    apply_settings(state, viewer, project, form).await
}

/// Saves `form` over `project`. A maintainer may save the description; changing the trunk
/// bookmark or a trunk rule (compared with the stored row) needs a project admin.
async fn apply_settings(
    state: &AppState,
    viewer: &user::Model,
    project: project::Model,
    form: SaveProjectSettings,
) -> ActionResult<()> {
    let approvals = if form.require_approvals {
        form.approvals
    } else {
        0
    };
    let trunk_changed = form.default_bookmark != project.default_bookmark
        || form.role != project.trunk_merge_role
        || approvals != project.trunk_merge_approvals_required
        || form.checks != project.trunk_merge_checks_pass
        || form.signed != project.trunk_merge_changes_signed
        || form.server_signed != project.trunk_merge_server_signed
        || form.no_conflicts != project.trunk_merge_no_conflicts
        || form.admin_push != project.trunk_moved_by_admin_push;
    if trunk_changed
        && !projects::project_admin(&state.db, &project.id, viewer)
            .await
            .map_err(treat::Error::from)?
    {
        return Err(treat::Error::public(
            "Only project admins can change trunk rules and the trunk bookmark",
        )
        .with_status(FailureStatus::FORBIDDEN)
        .into());
    }
    let path = projects::storage_path(&project)?;
    if form.default_bookmark != project.default_bookmark {
        let refs = crate::server::reads::refs(state, &path).await?;
        if !refs
            .bookmarks
            .iter()
            .any(|r| r.name == form.default_bookmark && !r.conflicted)
        {
            return Err(field_issue(
                "unknown_bookmark",
                "Choose an existing, unconflicted bookmark",
            )
            .at(treat::field!(SaveProjectSettings.default_bookmark))
            .into());
        }
    }
    // An unchanged bookmark stays out of the update, so it cannot undo a concurrent change.
    let default_bookmark =
        (form.default_bookmark != project.default_bookmark).then_some(form.default_bookmark);
    state
        .registry
        .update(
            &path,
            Ok(Some(projects::storage_id(&project))),
            pb::UpdateProjectRequest {
                description: Some(form.description.trim().to_owned()),
                default_bookmark,
                ..Default::default()
            },
            async |updated: &[(pb::ProjectInfo, i64)]| projects::edit(state, updated).await,
        )
        .await?;
    if !trunk_changed {
        return Ok(());
    }
    // The registry owns the description and bookmark; update only the policy columns here.
    project::ActiveModel {
        id: Set(project.id),
        trunk_merge_role: Set(form.role),
        trunk_merge_approvals_required: Set(approvals),
        trunk_merge_checks_pass: Set(form.checks),
        trunk_merge_changes_signed: Set(form.signed),
        trunk_merge_server_signed: Set(form.server_signed),
        trunk_merge_no_conflicts: Set(form.no_conflicts),
        trunk_moved_by_admin_push: Set(form.admin_push),
        ..Default::default()
    }
    .update(&state.db)
    .await
    .map_err(treat::Error::from)?;
    Ok(())
}

#[treat::rpc]
pub async fn issue_type_settings(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> treat::Result<Option<IssueTypeSettings>> {
    let Some(project) = authorized_project(state, viewer.user(), &path).await? else {
        return Ok(None);
    };
    Ok(Some(IssueTypeSettings {
        types: settings_issue_types::issue_types(state, &project).await?,
        labels: label::Entity::find()
            .filter(label::Column::ProjectId.eq(project.id.clone()))
            .order_by_asc(label::Column::Name)
            .select_only()
            .column(label::Column::Name)
            .into_tuple::<String>()
            .all(&state.db)
            .await?,
        project_id: project.id.into_string(),
    }))
}

#[treat::schema]
pub struct SaveProjectIssueType {
    pub path: String,
    pub project_id: String,
    pub key: String,
    pub name: String,
    pub description: String,
    pub form_title: String,
    pub form_intro: String,
    #[check(max_items(50))]
    pub fields: Vec<IssueFieldInput>,
    #[check(max_items(20))]
    pub labels: Vec<String>,
}

#[treat::rpc(browser)]
pub async fn save_project_issue_type(
    state: &AppState,
    viewer: Extract<SignedIn>,
    form: ValidatedForm<SaveProjectIssueType>,
) -> ActionResult<()> {
    let form = form.into_inner();
    let project = writable_project(state, viewer.user(), &form.path, &form.project_id).await?;
    settings_issue_types::save_issue_type(state, &project, &form).await?;
    Err(treat::redirect_local(settings_href(&project, "issue-types")?).into())
}

/// The settings page of `project`, at its part `section`.
fn settings_href(project: &project::Model, section: &str) -> treat::Result<String> {
    let path = projects::storage_path(project)?;
    let page = treat::href!(
        "/[owner]/[project]/settings",
        owner = path.owner(),
        project = path.name()
    )?;
    Ok(format!("{page}#{section}"))
}

#[treat::rpc]
pub async fn danger_settings(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> treat::Result<Option<DangerSettings>> {
    let Some(project) = deletable_project(state, viewer.user(), &path).await? else {
        return Ok(None);
    };
    Ok(Some(DangerSettings {
        delete_at: deletion_due(state, &project)
            .await
            .map_err(ApiError::into_error)?,
        project_id: project.id.into_string(),
    }))
}

#[treat::schema]
pub struct ProjectDeletionForm {
    pub path: String,
    pub project_id: String,
    pub confirmation: String,
    pub cancel: bool,
}

#[treat::rpc(browser)]
pub async fn change_project_deletion(
    state: &AppState,
    viewer: Extract<SignedIn>,
    form: ValidatedForm<ProjectDeletionForm>,
) -> ActionResult<()> {
    let form = form.into_inner();
    let project = deletable_project(state, viewer.user(), &form.path).await?;
    let project = require_unchanged(project, &form.project_id)?;
    if form.cancel {
        cancel_deletion(state, &project).await?;
    } else if form.confirmation != project.path {
        return Err(field_issue(
            "confirmation_mismatch",
            "Type the full project path to confirm deletion",
        )
        .at(treat::field!(ProjectDeletionForm.confirmation))
        .into());
    } else {
        schedule_deletion(state, &project).await?;
    }
    Err(treat::redirect_local(settings_href(&project, "danger-zone")?).into())
}

#[cfg(test)]
mod tests {
    use treat::form::ActionError;

    use super::*;
    use crate::server::project::Limits;
    use crate::server::storage::ProjectPath;
    use crate::server::typeid::UserId;
    use crate::tests::TestStore;

    /// Creates the project `path` with the trunk bookmark `main` and mirrors it into its row.
    async fn create_project(state: &AppState, path: &str) {
        state
            .registry
            .create(
                &ProjectPath::parse(path).unwrap(),
                pb::CreateProjectRequest {
                    object_format: Some(pb::ObjectFormat {
                        name: "git".into(),
                        object_id_length: 20,
                        change_id_length: 16,
                        root_commit_id: vec![0; 20].into(),
                        root_change_id: vec![0; 16].into(),
                        empty_tree_id: hex::decode("4b825dc642cb6eb9a060e54bf8d69288fbee4904")
                            .unwrap()
                            .into(),
                    }),
                    default_bookmark: "main".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        projects::reconcile(state).await.unwrap();
    }

    #[tokio::test]
    async fn settings_require_maintenance_and_keep_the_mirror_in_sync() {
        let store = TestStore::new().await;
        let path = "alice/example";
        let state = store.state(Limits::default()).await;
        create_project(&state, path).await;
        let mut contributor = user::Model {
            id: UserId::new(),
            username: "alice".into(),
            display_name: "Alice".into(),
            email: "alice@example.test".into(),
            bio: String::new(),
            avatar_url: None,
            is_admin: false,
            created_at: Utc::now(),
            profile_customized: false,
        };
        assert!(
            authorized_project(&state, &contributor, path)
                .await
                .unwrap()
                .is_none()
        );
        contributor.is_admin = true;
        let project = authorized_project(&state, &contributor, path)
            .await
            .unwrap()
            .unwrap();
        assert!(
            writable_project(&state, &contributor, path, "stale")
                .await
                .is_err()
        );
        let project_id = project.id.to_string();
        apply_settings(
            &state,
            &contributor,
            project,
            SaveProjectSettings {
                path: path.into(),
                project_id,
                description: "Updated description".into(),
                default_bookmark: "main".into(),
                role: ProjectRole::Maintainer,
                approvals: 3,
                require_approvals: true,
                checks: false,
                signed: true,
                server_signed: false,
                no_conflicts: true,
                admin_push: false,
            },
        )
        .await
        .unwrap();
        let restarted = store.state(Limits::default()).await;
        let updated = authorized_project(&restarted, &contributor, path)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.description, "Updated description");
        assert_eq!(updated.trunk_merge_role, ProjectRole::Maintainer);
        assert_eq!(updated.trunk_merge_approvals_required, 3);
        assert!(updated.trunk_merge_changes_signed);
        assert!(!updated.trunk_merge_server_signed);
        let project_id = updated.id.to_string();
        apply_settings(
            &restarted,
            &contributor,
            updated,
            SaveProjectSettings {
                path: path.into(),
                project_id,
                description: "Updated description".into(),
                default_bookmark: "main".into(),
                role: ProjectRole::Admin,
                approvals: 3,
                require_approvals: false,
                checks: true,
                signed: true,
                server_signed: true,
                no_conflicts: true,
                admin_push: false,
            },
        )
        .await
        .unwrap();
        let updated = authorized_project(&restarted, &contributor, path)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.trunk_merge_role, ProjectRole::Admin);
        assert_eq!(updated.trunk_merge_approvals_required, 0);
    }

    /// A maintainer may save the description with the stored trunk values, but changing a trunk
    /// rule needs a project admin; an admin collaborator may change it.
    #[tokio::test]
    async fn trunk_settings_need_a_project_admin() {
        use crate::server::entities::project_collaborator;
        use crate::server::typeid::ProjectCollaboratorId;

        let store = TestStore::new().await;
        let path = "alice/example";
        let state = store.state(Limits::default()).await;
        create_project(&state, path).await;
        let row = projects::find_by_path(&state.db, path)
            .await
            .unwrap()
            .unwrap();
        let mut users = Vec::new();
        for (name, role) in [
            ("bob", ProjectRole::Maintainer),
            ("carol", ProjectRole::Admin),
        ] {
            let user = user::ActiveModel {
                id: Set(UserId::new()),
                username: Set(name.into()),
                display_name: Set(name.into()),
                email: Set(format!("{name}@example.test")),
                bio: Set(String::new()),
                avatar_url: Set(None),
                is_admin: Set(false),
                created_at: Set(Utc::now()),
                ..Default::default()
            }
            .insert(&state.db)
            .await
            .unwrap();
            project_collaborator::ActiveModel {
                id: Set(ProjectCollaboratorId::new()),
                project_id: Set(row.id.clone()),
                user_id: Set(user.id.clone()),
                role: Set(role),
                pending_invite: Set(false),
                created_at: Set(Utc::now()),
            }
            .insert(&state.db)
            .await
            .unwrap();
            users.push(user);
        }
        let [maintainer, admin] = &users[..] else {
            unreachable!()
        };
        let stored = |row: &project::Model, description: &str| SaveProjectSettings {
            path: path.into(),
            project_id: row.id.to_string(),
            description: description.into(),
            default_bookmark: row.default_bookmark.clone(),
            role: row.trunk_merge_role,
            approvals: row.trunk_merge_approvals_required.clamp(1, 10),
            require_approvals: row.trunk_merge_approvals_required > 0,
            checks: row.trunk_merge_checks_pass,
            signed: row.trunk_merge_changes_signed,
            server_signed: row.trunk_merge_server_signed,
            no_conflicts: row.trunk_merge_no_conflicts,
            admin_push: row.trunk_moved_by_admin_push,
        };
        let reload = async || {
            authorized_project(&state, admin, path)
                .await
                .unwrap()
                .unwrap()
        };

        let mut changed = stored(&row, "Signed");
        changed.signed = !row.trunk_merge_changes_signed;
        let ActionError::Error(error) = apply_settings(&state, maintainer, row.clone(), changed)
            .await
            .unwrap_err()
        else {
            panic!("expected an error");
        };
        assert_eq!(error.status(), treat::axum::http::StatusCode::FORBIDDEN);
        let description = row.description.clone();
        let row = reload().await;
        assert_eq!(row.description, description);

        apply_settings(&state, maintainer, row.clone(), stored(&row, "Maintained"))
            .await
            .unwrap();
        let row = reload().await;
        assert_eq!(row.description, "Maintained");

        let mut changed = stored(&row, "Maintained");
        changed.signed = !row.trunk_merge_changes_signed;
        let signed = changed.signed;
        apply_settings(&state, admin, row.clone(), changed)
            .await
            .unwrap();
        assert_eq!(reload().await.trunk_merge_changes_signed, signed);
    }
}
