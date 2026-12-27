//! Maintainer-only project settings.
//!
//! A form saves only what its user changed, so that a page that was open for a while doesn't undo
//! what someone else changed meanwhile. It sends back what it was opened with ([`Opened`]), and
//! [`changed`] finds the changes and refuses those of a value that has moved (`409 stale_state`).

use chrono::{DateTime, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set,
};
use serde::{Deserialize, Serialize};
use shelter_proto::http::{error_code, is_valid_project_segment, split_subproject_path};
use shelter_proto::pb;
use treat::FailureStatus;
use treat::IntoError as _;
use treat::extract::Extract;
use treat::form::{ActionResult, ValidatedForm};
use treat::schema::issue as field_issue;

use crate::AppState;
use crate::server::auth::SignedIn;
use crate::server::entities::{label, project, user};
use crate::server::enums::{ProjectRole, ProjectVisibility};
use crate::server::error::{ApiError, ApiResult};
use crate::server::new_project::bad_project_name;
use crate::server::projects::{self, MergeRules, can_maintain};
use crate::server::proposals::links;
use crate::server::settings_deletion::{cancel_deletion, deletion_due, schedule_deletion};
use crate::server::settings_issue_types::{self, IssueFieldInput, SettingsIssueType};
use crate::server::subprojects;
use crate::server::typeid::ProjectId;

#[treat::schema]
pub struct GeneralSettings {
    pub id: String,
    /// The path of a subproject's parent, whose trunk rules hold here too. Only the settings of
    /// the parent can change them.
    pub parent: Option<String>,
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
    /// When true, Shelter offers a manual "Update pin" button instead of auto-bumping pins on merge.
    pub pin_updates_manual_only: bool,
    /// Whether the viewer is a project admin, who alone can change the trunk bookmark and the
    /// trunk rules.
    pub can_edit_trunk: bool,
    /// For [`SaveProjectSettings::opened`].
    pub opened: String,
}

/// The values that a settings form was opened with.
#[derive(Serialize, Deserialize)]
struct Opened<Rules> {
    description: String,
    default_bookmark: String,
    rules: Rules,
}

/// The `opened` value of a form for `project`, whose merge rules are `rules` if it has them.
pub(crate) fn opened<Rules: Serialize>(
    project: &project::Model,
    rules: Rules,
) -> ApiResult<String> {
    serde_json::to_string(&Opened {
        description: project.description.clone(),
        default_bookmark: project.default_bookmark.clone(),
        rules,
    })
    .map_err(ApiError::internal)
}

fn read_opened<Rules: serde::de::DeserializeOwned>(text: &str) -> ApiResult<Opened<Rules>> {
    serde_json::from_str(text)
        .map_err(|_| ApiError::bad_request("bad_form", "This page is too old. Reload it."))
}

/// The value to save for a setting that a form has as `wanted`: `None` if its user left it as it
/// was `opened`, or it is so already. If someone else changed `current` meanwhile, it fails with
/// `409 stale_state`, which names the setting as `what`.
pub(crate) fn changed<T: PartialEq>(
    what: &str,
    opened: &T,
    wanted: T,
    current: &T,
) -> ApiResult<Option<T>> {
    if wanted == *opened || wanted == *current {
        return Ok(None);
    }
    if current != opened {
        return Err(ApiError::conflict(
            "stale_state",
            format!(
                "Someone else changed {what} meanwhile. Reload the page, then change it again."
            ),
        ));
    }
    Ok(Some(wanted))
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
    /// The viewer may rename the project ([`projects::can_move`]). A subproject has no name of
    /// its own to change.
    pub can_rename: bool,
    /// Who can read the project ([`crate::server::access`]); for a subproject, its own column,
    /// which means nothing.
    pub visibility: ProjectVisibility,
    /// The viewer is a project admin, and the project no subproject, which follows its parent.
    pub can_change_visibility: bool,
    pub delete_at: Option<DateTime<Utc>>,
    /// The path of the project's wiki, which moves and goes with it.
    pub wiki: Option<String>,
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

/// The project at `path` that a form with the project ID `id` may change.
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
) -> treat::Result<Option<GeneralSettings>> {
    let viewer = viewer.user();
    let Some(project) = authorized_project(state, viewer, &path).await? else {
        return Ok(None);
    };
    let can_edit_trunk = projects::project_admin(&state.db, &project.id, viewer).await?;
    let rules = projects::merge_rules(&state.db, &project).await?;
    let path = projects::storage_path(&project)?;
    let bookmarks = bookmark_choices(state, &project)
        .await
        .map_err(ApiError::into_error)?;
    let opened = opened(&project, shown(rules)).map_err(ApiError::into_error)?;
    Ok(Some(GeneralSettings {
        opened,
        id: project.id.into_string(),
        parent: path.parent().map(str::to_owned),
        description: project.description,
        default_bookmark: project.default_bookmark,
        bookmarks,
        role: rules.role,
        approvals: rules.approvals_required,
        checks: rules.checks_pass,
        signed: rules.changes_signed,
        server_signed: rules.server_signed,
        no_conflicts: rules.no_conflicts,
        admin_push: rules.admin_push,
        pin_updates_manual_only: project.pin_updates_manual_only,
        can_edit_trunk,
    }))
}

/// `rules` as the form shows them.
fn shown(rules: MergeRules) -> MergeRules {
    MergeRules {
        approvals_required: rules.approvals_required.clamp(0, 10),
        ..rules
    }
}

/// The bookmarks that can be the trunk of `project`: those without a conflict, and the current one,
/// which may not exist yet.
pub(crate) async fn bookmark_choices(
    state: &AppState,
    project: &project::Model,
) -> ApiResult<Vec<String>> {
    let path = projects::storage_path(project).map_err(ApiError::internal)?;
    let refs = crate::server::reads::refs(state, &path).await?;
    let mut bookmarks: Vec<String> = refs
        .bookmarks
        .into_iter()
        .filter(|r| !r.conflicted)
        .map(|r| r.name)
        .collect();
    if !bookmarks.contains(&project.default_bookmark) {
        bookmarks.insert(0, project.default_bookmark.clone());
    }
    Ok(bookmarks)
}

#[treat::schema]
pub struct SaveProjectSettings {
    pub path: String,
    pub project_id: String,
    /// [`GeneralSettings::opened`] of the page with the form.
    pub opened: String,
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

/// Toggles the project's "Pin updates: manual only" setting (`agent-docs/combined-checks.md`).
#[treat::rpc(browser)]
pub async fn set_pin_updates_manual_only(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    manual_only: bool,
) -> ApiResult<bool> {
    let viewer = viewer.user();
    let Some(project) = authorized_project(state, viewer, &path)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
    else {
        return Err(ApiError::forbidden(
            "Only project maintainers can change pin update settings",
        ));
    };
    project::ActiveModel {
        id: Set(project.id),
        pin_updates_manual_only: Set(manual_only),
        ..Default::default()
    }
    .update(&state.db)
    .await?;
    state.live.touch(&path).await;
    Ok(manual_only)
}

/// Saves what the user of `form` changed in `project`. A maintainer may change the description; the
/// trunk bookmark and the trunk rules need a project admin. The rules of a subproject can't change,
/// because they are its parent's.
async fn apply_settings(
    state: &AppState,
    viewer: &user::Model,
    project: project::Model,
    form: SaveProjectSettings,
) -> ActionResult<()> {
    let path = projects::storage_path(&project)?;
    let opened: Opened<MergeRules> = read_opened(&form.opened)?;
    let wanted = MergeRules {
        role: form.role,
        approvals_required: if form.require_approvals {
            form.approvals
        } else {
            0
        },
        checks_pass: form.checks,
        changes_signed: form.signed,
        server_signed: form.server_signed,
        no_conflicts: form.no_conflicts,
        admin_push: form.admin_push,
    };
    if wanted != opened.rules {
        if let Some(parent) = path.parent() {
            return Err(treat::Error::public(format!(
                "{path} has the trunk rules of {parent}. Change them in the settings of {parent}."
            ))
            .with_status(FailureStatus::BAD_REQUEST)
            .into());
        }
        if !projects::project_admin(&state.db, &project.id, viewer)
            .await
            .map_err(ApiError::from)?
        {
            return Err(admins_only().into());
        }
    }
    let details = plan_details(
        state,
        viewer,
        &project,
        &opened,
        &form.description,
        &form.default_bookmark,
    );
    let details = details.await.map_err(|err| {
        if err.code != "unknown_bookmark" {
            return err.into();
        }
        treat::form::ActionError::from(
            field_issue(err.code, err.message)
                .at(treat::field!(SaveProjectSettings.default_bookmark)),
        )
    })?;
    if wanted != opened.rules && save_rules(state, &project.id, &opened.rules, wanted).await? {
        // An open proposal shows other gates, and an open wiki editor may have to close.
        state.live.touch(path.as_str()).await;
    }
    save_details(state, &project, details).await?;
    Ok(())
}

/// Changes the merge rules of `project` where `wanted` differs from what the form was `opened`
/// with, and tells whether that changed any.
async fn save_rules(
    state: &AppState,
    project: &ProjectId,
    opened: &MergeRules,
    wanted: MergeRules,
) -> ApiResult<bool> {
    let txn = projects::write_txn(state).await?;
    let row = project::Entity::find_by_id(project.clone())
        .one(&txn)
        .await?;
    let row = row.ok_or_else(|| ApiError::project_not_found(project))?;
    let current = shown(projects::merge_rules(&txn, &row).await?);
    let mut active = project::ActiveModel {
        id: Set(project.clone()),
        ..Default::default()
    };
    macro_rules! change {
        ($($rule:ident => $column:ident, $what:literal;)*) => {$(
            if let Some(value) = changed($what, &opened.$rule, wanted.$rule, &current.$rule)? {
                active.$column = Set(value);
            }
        )*};
    }
    change! {
        role => trunk_merge_role, "who can merge into trunk";
        approvals_required => trunk_merge_approvals_required, "the approvals that trunk needs";
        checks_pass => trunk_merge_checks_pass, "the trunk rule about checks";
        changes_signed => trunk_merge_changes_signed, "the trunk rule about signatures";
        server_signed => trunk_merge_server_signed, "the trunk rule about Shelter’s signature";
        no_conflicts => trunk_merge_no_conflicts, "the trunk rule about conflicts";
        admin_push => trunk_moved_by_admin_push, "whether admins can push to trunk";
    }
    if !active.is_changed() {
        return Ok(false);
    }
    active.update(&txn).await?;
    txn.commit().await?;
    Ok(true)
}

fn admins_only() -> ApiError {
    ApiError::forbidden("Only project admins can change trunk rules and the trunk bookmark")
}

/// What to change of the description and the trunk bookmark of `project`, which `viewer` maintains,
/// for a form with the values `opened`. Another bookmark needs a project admin (`forbidden`), and
/// must exist without a conflict (`unknown_bookmark`).
async fn plan_details<Rules>(
    state: &AppState,
    viewer: &user::Model,
    project: &project::Model,
    opened: &Opened<Rules>,
    description: &str,
    default_bookmark: &str,
) -> ApiResult<pb::UpdateProjectRequest> {
    let description = changed(
        "the description",
        &opened.description.trim(),
        description.trim(),
        &project.description.trim(),
    )?;
    let default_bookmark = changed(
        "the trunk bookmark",
        &opened.default_bookmark.as_str(),
        default_bookmark,
        &project.default_bookmark.as_str(),
    )?;
    if let Some(bookmark) = default_bookmark {
        if !projects::project_admin(&state.db, &project.id, viewer).await? {
            return Err(admins_only());
        }
        let path = projects::storage_path(project).map_err(ApiError::internal)?;
        let refs = crate::server::reads::refs(state, &path).await?;
        if !refs
            .bookmarks
            .iter()
            .any(|r| r.name == bookmark && !r.conflicted)
        {
            return Err(ApiError::bad_request(
                "unknown_bookmark",
                "Choose an existing, unconflicted bookmark",
            ));
        }
    }
    Ok(pb::UpdateProjectRequest {
        description: description.map(str::to_owned),
        default_bookmark: default_bookmark.map(str::to_owned),
        ..Default::default()
    })
}

async fn save_details(
    state: &AppState,
    project: &project::Model,
    details: pb::UpdateProjectRequest,
) -> ApiResult<()> {
    if details.description.is_none() && details.default_bookmark.is_none() {
        return Ok(());
    }
    let path = projects::storage_path(project).map_err(ApiError::internal)?;
    let id = Ok(Some(projects::storage_id(project)));
    projects::update(state, &path, id, details).await?;
    Ok(())
}

/// Saves what the user of a form changed of the description and the trunk bookmark of `project`,
/// which has no merge rules of its own. `opened` is that of [`opened`].
pub(crate) async fn save_form_details(
    state: &AppState,
    viewer: &user::Model,
    project: &project::Model,
    opened: &str,
    description: &str,
    default_bookmark: &str,
) -> ApiResult<()> {
    let opened: Opened<()> = read_opened(opened)?;
    let details = plan_details(
        state,
        viewer,
        project,
        &opened,
        description,
        default_bookmark,
    );
    save_details(state, project, details.await?).await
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

/// The settings page of `project`, at its part `section`. The settings of a subproject are the
/// part of its parent's page that has the name of its slug.
fn settings_href(project: &project::Model, section: &str) -> treat::Result<String> {
    let path = projects::storage_path(project)?;
    let slug = split_subproject_path(path.as_str()).map(|(_, slug)| slug);
    let section = slug.unwrap_or(section);
    let path = path.root();
    let page = treat::href!(
        "/[owner]/[project]/settings",
        owner = path.owner(),
        project = path.name()
    )?;
    Ok(format!("{}#{section}", page.as_str()))
}

#[treat::rpc]
pub async fn danger_settings(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> treat::Result<Option<DangerSettings>> {
    let Some(project) = authorized_project(state, viewer.user(), &path).await? else {
        return Ok(None);
    };
    let can_rename = project.parent_id.is_none()
        && projects::can_move(&state.db, &project.id, viewer.user()).await?;
    let can_change_visibility = project.parent_id.is_none()
        && projects::project_admin(&state.db, &project.id, viewer.user()).await?;
    let wiki = subprojects::wiki(&state.db, &project).await?;
    Ok(Some(DangerSettings {
        can_rename,
        visibility: project.visibility,
        can_change_visibility,
        wiki: wiki.map(|wiki| wiki.path),
        delete_at: deletion_due(&state.db, &project.id).await?,
        project_id: project.id.into_string(),
    }))
}

#[treat::schema]
pub struct ProjectVisibilityForm {
    pub path: String,
    pub project_id: String,
    pub visibility: ProjectVisibility,
}

/// Changes who can read a project and its subprojects. It has a form of its own, so that saving
/// other settings from an old page never opens a private project again.
#[treat::rpc(browser)]
pub async fn change_project_visibility(
    state: &AppState,
    viewer: Extract<SignedIn>,
    form: ValidatedForm<ProjectVisibilityForm>,
) -> ActionResult<()> {
    let form = form.into_inner();
    let viewer = viewer.user();
    let project = writable_project(state, viewer, &form.path, &form.project_id).await?;
    let path = projects::storage_path(&project)?;
    if let Some(parent) = path.parent() {
        return Err(ApiError::bad_request(
            "follows_parent",
            format!("{path} can be seen by the same people as {parent}"),
        )
        .into());
    }
    if !projects::project_admin(&state.db, &project.id, viewer)
        .await
        .map_err(ApiError::from)?
    {
        return Err(
            ApiError::forbidden("Only project admins can change who can see the project").into(),
        );
    }
    let done = settings_href(&project, "danger-zone")?;
    if form.visibility == project.visibility {
        return Err(treat::redirect_local(done).into());
    }
    let id = project.id.clone();
    project::ActiveModel {
        id: Set(id.clone()),
        visibility: Set(form.visibility),
        ..Default::default()
    }
    .update(&state.db)
    .await
    .map_err(ApiError::from)?;
    tracing::info!(project = %path, user = %viewer.id, visibility = ?form.visibility, "changed visibility");
    // The open pages of the project and of linked proposals render again, and find what their
    // viewers may still see.
    state.live.touch(path.as_str()).await;
    links::touch_projects(state, links::linked_projects(&state.db, &[id]).await).await;
    Err(treat::redirect_local(done).into())
}

#[treat::schema]
pub struct RenameProjectForm {
    pub path: String,
    pub project_id: String,
    /// The new last segment of the path. A move to another owner needs the CLI.
    #[check(non_empty)]
    pub name: String,
}

/// Renames a project under its owner, with its subprojects, and goes to its settings there.
#[treat::rpc(browser)]
pub async fn rename_project(
    state: &AppState,
    viewer: Extract<SignedIn>,
    form: ValidatedForm<RenameProjectForm>,
) -> ActionResult<()> {
    let form = form.into_inner();
    let viewer = viewer.user();
    let project = writable_project(state, viewer, &form.path, &form.project_id).await?;
    if !projects::can_move(&state.db, &project.id, viewer)
        .await
        .map_err(ApiError::from)?
    {
        return Err(ApiError::forbidden(
            "Only the project's owner or a server admin can rename it",
        )
        .into());
    }
    let at = treat::field!(RenameProjectForm.name);
    let name = form.name.trim();
    if !is_valid_project_segment(name) {
        return Err(bad_project_name().at(at).into());
    }
    let from = projects::storage_path(&project)?;
    let to = format!("{}/{name}", from.owner());
    let request = pb::UpdateProjectRequest {
        path: Some(to.clone()),
        ..Default::default()
    };
    let id = Ok(Some(projects::storage_id(&project)));
    match projects::update(state, &from, id, request).await {
        Ok(_) => {}
        Err(err) if err.code == error_code::PROJECT_EXISTS => {
            return Err(field_issue(err.code, format!("{to} already exists"))
                .at(at)
                .into());
        }
        Err(err) => return Err(err.into()),
    }
    tracing::info!(project = %from, %to, user = %viewer.id, "renamed project");
    let href = treat::href!(
        "/[owner]/[project]/settings",
        owner = from.owner(),
        project = name
    )?;
    Err(treat::redirect_local(href).into())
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
    let project = writable_project(state, viewer.user(), &form.path, &form.project_id).await?;
    if form.cancel {
        cancel_deletion(state, projects::storage_id(&project), &viewer.user().id).await?;
    } else if form.confirmation != project.path {
        return Err(field_issue(
            "confirmation_mismatch",
            "Type the full project path to confirm deletion",
        )
        .at(treat::field!(ProjectDeletionForm.confirmation))
        .into());
    } else {
        schedule_deletion(state, projects::storage_id(&project), &viewer.user().id).await?;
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
                async |_| Ok(()),
                async |_| (),
            )
            .await
            .unwrap();
        projects::reconcile(state).await.unwrap();
    }

    /// The `opened` value of the form on the settings page of `row`.
    async fn opened_with(state: &AppState, row: &project::Model) -> String {
        let rules = projects::merge_rules(&state.db, row).await.unwrap();
        super::opened(row, shown(rules)).unwrap()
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
        let opened = opened_with(&state, &project).await;
        apply_settings(
            &state,
            &contributor,
            project,
            SaveProjectSettings {
                path: path.into(),
                project_id,
                opened,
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
        let opened = opened_with(&restarted, &updated).await;
        apply_settings(
            &restarted,
            &contributor,
            updated,
            SaveProjectSettings {
                path: path.into(),
                project_id,
                opened,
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
        let stored_rules = |row: &project::Model| MergeRules {
            role: row.trunk_merge_role,
            approvals_required: row.trunk_merge_approvals_required,
            checks_pass: row.trunk_merge_checks_pass,
            changes_signed: row.trunk_merge_changes_signed,
            server_signed: row.trunk_merge_server_signed,
            no_conflicts: row.trunk_merge_no_conflicts,
            admin_push: row.trunk_moved_by_admin_push,
        };
        let stored = |row: &project::Model, description: &str| SaveProjectSettings {
            path: path.into(),
            project_id: row.id.to_string(),
            opened: super::opened(row, stored_rules(row)).unwrap(),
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

        // Pages from before someone else's changes: what their users didn't touch stays, and what
        // both changed is refused, also when only a part of the form is stale.
        let old = reload().await;
        let mut theirs = stored(&old, "Maintained");
        theirs.signed = !old.trunk_merge_changes_signed;
        theirs.no_conflicts = !old.trunk_merge_no_conflicts;
        apply_settings(&state, admin, old.clone(), theirs)
            .await
            .unwrap();
        let mine = stored(&old, "Mine");
        apply_settings(&state, maintainer, reload().await, mine)
            .await
            .unwrap();
        let now = reload().await;
        assert_eq!(now.description, "Mine");
        assert_ne!(
            now.trunk_merge_changes_signed,
            old.trunk_merge_changes_signed
        );
        assert_ne!(now.trunk_merge_no_conflicts, old.trunk_merge_no_conflicts);
        let mut mixed = stored(&old, "Maintained");
        mixed.checks = !old.trunk_merge_checks_pass;
        apply_settings(&state, admin, now.clone(), mixed)
            .await
            .unwrap();
        let now = reload().await;
        assert_ne!(now.trunk_merge_checks_pass, old.trunk_merge_checks_pass);
        let mut stale = stored(&old, "Not mine");
        stale.approvals = 7;
        stale.require_approvals = true;
        let ActionError::Error(error) = apply_settings(&state, admin, now.clone(), stale)
            .await
            .unwrap_err()
        else {
            panic!("expected an error");
        };
        assert_eq!(error.status(), treat::axum::http::StatusCode::CONFLICT);
        let unchanged = reload().await;
        assert_eq!(unchanged.description, now.description);
        assert_eq!(
            unchanged.trunk_merge_approvals_required,
            old.trunk_merge_approvals_required
        );
    }
}
