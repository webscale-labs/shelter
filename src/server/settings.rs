//! Maintainer-only project settings.

use chrono::{DateTime, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set,
};
use shelter_proto::pb;
use treat::FailureStatus;
use treat::extract::Extract;
use treat::form::{ActionResult, ValidatedForm};

use crate::AppState;
use crate::server::auth::SignedIn;
use crate::server::entities::{label, project, user};
use crate::server::enums::ProjectRole;
use crate::server::error::ApiError;
use crate::server::projects::{self, can_maintain_project};
use crate::server::settings_deletion::{change_deletion, deletion_due};
use crate::server::settings_issue_types::{self, SettingsIssueType};
use crate::server::storage::{ProjectId, ProjectPath};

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
    pub no_conflicts: bool,
    pub admin_push: bool,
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

fn rpc_error(error: ApiError) -> treat::Error {
    let status = FailureStatus::new(error.status.as_u16());
    if error.status.is_server_error() {
        treat::Error::internal(error.message)
    } else {
        treat::Error::public(error.message).with_status(status)
    }
}

fn bad(message: &str) -> treat::Error {
    treat::Error::public(message.to_owned()).with_status(FailureStatus::BAD_REQUEST)
}

async fn authorized_project(
    state: &AppState,
    viewer: &user::Model,
    path: &str,
) -> treat::Result<Option<project::Model>> {
    let Some(project) = project::Entity::find()
        .filter(project::Column::Path.eq(path))
        .one(&state.db)
        .await?
    else {
        return Ok(None);
    };
    if !can_maintain_project(&state.db, viewer, &project).await? {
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
    let project = authorized_project(state, viewer, path)
        .await?
        .ok_or_else(|| {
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
    include_bookmarks: bool,
) -> treat::Result<Option<GeneralSettings>> {
    let Some(project) = authorized_project(state, viewer.0.0.user(), &path).await? else {
        return Ok(None);
    };
    let mut bookmarks = Vec::new();
    if include_bookmarks {
        let path = ProjectPath::parse(&project.path).ok_or_else(|| bad("Invalid project path"))?;
        let refs = crate::server::reads::refs(state, &path)
            .await
            .map_err(rpc_error)?;
        bookmarks.extend(
            refs.bookmarks
                .into_iter()
                .filter(|r| !r.conflicted)
                .map(|r| r.name),
        );
        if !bookmarks.contains(&project.default_bookmark) {
            bookmarks.insert(0, project.default_bookmark.clone());
        }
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
        no_conflicts: project.trunk_merge_no_conflicts,
        admin_push: project.trunk_moved_by_admin_push,
    }))
}

#[treat::schema]
pub struct SaveProjectSettings {
    pub path: String,
    pub project_id: String,
    pub trunk_only: bool,
    pub description: String,
    pub default_bookmark: String,
    pub role: String,
    pub approvals: i32,
    pub require_approvals: bool,
    pub checks: bool,
    pub signed: bool,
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
    let project = writable_project(state, viewer.0.0.user(), &form.path, &form.project_id).await?;
    apply_settings(state, project, form).await?;
    Ok(())
}

async fn apply_settings(
    state: &AppState,
    project: project::Model,
    form: SaveProjectSettings,
) -> treat::Result<()> {
    let role = ProjectRole::parse(&form.role).ok_or_else(|| bad("Choose a project role"))?;
    if !(1..=10).contains(&form.approvals) {
        return Err(bad("Choose between 1 and 10 approvals"));
    }
    if !form.trunk_only {
        if form.description.len() > 2048 || form.default_bookmark.is_empty() {
            return Err(bad(
                "Enter a trunk bookmark and a description of at most 2048 bytes",
            ));
        }
        let path = ProjectPath::parse(&project.path).ok_or_else(|| bad("Invalid project path"))?;
        if form.default_bookmark != project.default_bookmark {
            let refs = crate::server::reads::refs(state, &path)
                .await
                .map_err(rpc_error)?;
            if !refs
                .bookmarks
                .iter()
                .any(|r| r.name == form.default_bookmark && !r.conflicted)
            {
                return Err(bad("Choose an existing, unconflicted bookmark"));
            }
        }
        state.registry.update(
            &path,
            Ok(Some(ProjectId::new(*project.id.uuid().as_bytes()))),
            pb::UpdateProjectRequest {
                description: Some(form.description.trim().to_owned()),
                default_bookmark: Some(form.default_bookmark),
                ..Default::default()
            },
            async |info: &pb::ProjectInfo, at| {
                if let Some(row) = projects::from_info(info, at)
                    && let Err(error) = projects::edit(state, row).await
                {
                    tracing::warn!(project = %path, "the projects table missed a settings edit: {error}");
                }
            },
        ).await.map_err(rpc_error)?;
    }
    // The registry owns the description and bookmark; update only the policy columns here.
    project::ActiveModel {
        id: Set(project.id),
        trunk_merge_role: Set(role),
        trunk_merge_approvals_required: Set(if form.require_approvals {
            form.approvals
        } else {
            0
        }),
        trunk_merge_checks_pass: Set(form.checks),
        trunk_merge_changes_signed: Set(form.signed),
        trunk_merge_no_conflicts: Set(form.no_conflicts),
        trunk_moved_by_admin_push: Set(form.admin_push),
        ..Default::default()
    }
    .update(&state.db)
    .await?;
    Ok(())
}

#[treat::rpc]
pub async fn issue_type_settings(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> treat::Result<Option<IssueTypeSettings>> {
    let Some(project) = authorized_project(state, viewer.0.0.user(), &path).await? else {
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
    pub fields_json: String,
    pub labels_json: String,
}

#[treat::rpc(browser)]
pub async fn save_project_issue_type(
    state: &AppState,
    viewer: Extract<SignedIn>,
    form: ValidatedForm<SaveProjectIssueType>,
) -> ActionResult<()> {
    let form = form.into_inner();
    let project = writable_project(state, viewer.0.0.user(), &form.path, &form.project_id).await?;
    settings_issue_types::save_issue_type(
        state,
        &project,
        &form.key,
        &form.name,
        &form.description,
        &form.form_title,
        &form.form_intro,
        &form.fields_json,
        &form.labels_json,
    )
    .await?;
    Err(treat::redirect_local(format!("/{}/-/settings/issue-types", project.path)).into())
}

#[treat::rpc]
pub async fn danger_settings(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> treat::Result<Option<DangerSettings>> {
    let Some(project) = authorized_project(state, viewer.0.0.user(), &path).await? else {
        return Ok(None);
    };
    Ok(Some(DangerSettings {
        delete_at: deletion_due(state, &project).await?,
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
    let project = writable_project(state, viewer.0.0.user(), &form.path, &form.project_id).await?;
    if !form.cancel && form.confirmation != project.path {
        return Err(bad("Type the full project path to confirm deletion").into());
    }
    change_deletion(state, &project, form.cancel).await?;
    Err(treat::redirect_local(format!("/{}/-/settings/danger-zone", project.path)).into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::project::Limits;
    use crate::server::typeid::UserId;
    use crate::tests::TestStore;

    #[tokio::test]
    async fn settings_require_maintenance_and_keep_the_mirror_in_sync() {
        let store = TestStore::new().await;
        let path = "alice/example";
        let state = store.state(Limits::default()).await;
        let key = ProjectPath::parse(path).unwrap();
        state
            .registry
            .create(
                &key,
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
        projects::reconcile(&state).await.unwrap();
        let mut contributor = user::Model {
            id: UserId::new(),
            username: "alice".into(),
            display_name: "Alice".into(),
            email: "alice@example.test".into(),
            bio: String::new(),
            avatar_url: None,
            is_admin: false,
            created_at: Utc::now(),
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
            project,
            SaveProjectSettings {
                path: path.into(),
                project_id,
                trunk_only: false,
                description: "Updated description".into(),
                default_bookmark: "main".into(),
                role: "maintainer".into(),
                approvals: 3,
                require_approvals: true,
                checks: false,
                signed: true,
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
        let project_id = updated.id.to_string();
        apply_settings(
            &restarted,
            updated,
            SaveProjectSettings {
                path: path.into(),
                project_id,
                trunk_only: true,
                description: "Must not overwrite General".into(),
                default_bookmark: String::new(),
                role: "admin".into(),
                approvals: 3,
                require_approvals: false,
                checks: true,
                signed: true,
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
        assert_eq!(updated.description, "Updated description");
        assert_eq!(updated.default_bookmark, "main");
        assert_eq!(updated.trunk_merge_approvals_required, 0);
    }
}
