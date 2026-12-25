//! The people of a project: its collaborators, their roles, and invites.
//!
//! A project admin invites a user of this server, who gets no access before accepting
//! (`pending_invite`). Every collaborator can leave again ([`leave_project`]), but not the owner. A
//! subproject has the people of its parent, so it takes no collaborators.

use chrono::{DateTime, Utc};
use sea_orm::sea_query::{Expr, IntoCondition};
use sea_orm::{
    ColumnTrait, Condition, EntityTrait, ExprTrait, FromQueryResult, JoinType, QueryFilter,
    QueryOrder, QuerySelect, RelationTrait, Set, TryInsertResult,
};
use treat::extract::Extract;
use treat::form::{ActionResult, ValidatedForm};
use treat::schema::issue as field_issue;

use crate::AppState;
use crate::server::access;
use crate::server::auth::{SignedIn, normalize_github_login};
use crate::server::entities::project_collaborator::{Column, Entity as Collaborators, Relation};
use crate::server::entities::{project, project_collaborator, user};
use crate::server::enums::ProjectRole;
use crate::server::error::{ApiError, ApiResult};
use crate::server::issues;
use crate::server::projects;
use crate::server::proposals::links;
use crate::server::typeid::ProjectCollaboratorId;

#[treat::schema]
#[derive(FromQueryResult)]
pub struct ProjectOwner {
    pub username: String,
    pub display_name: String,
    pub avatar_url: Option<String>,
}

#[treat::schema]
#[derive(FromQueryResult)]
pub struct Collaborator {
    #[schema(as = String)]
    pub id: ProjectCollaboratorId,
    pub username: String,
    pub display_name: String,
    pub avatar_url: Option<String>,
    pub role: ProjectRole,
    /// The invite isn't accepted, so the role gives no access yet.
    pub pending_invite: bool,
}

#[treat::schema]
pub struct CollaboratorSettings {
    pub project_id: String,
    pub owner: Option<ProjectOwner>,
    pub people: Vec<Collaborator>,
    /// The viewer is a project admin, who alone can change the list.
    pub can_manage: bool,
}

/// The people of the project at `path`; `None` for a viewer who doesn't maintain it, and for a
/// subproject.
#[treat::rpc]
pub async fn collaborator_settings(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
) -> ApiResult<Option<CollaboratorSettings>> {
    let viewer = signed_in.user();
    let project = access::readable(&state.db, &viewer.id, &path).await?;
    let role = projects::role_of(&state.db, &project.id, viewer).await?;
    if project.parent_id.is_some() || role.is_none_or(|role| role < ProjectRole::Maintainer) {
        return Ok(None);
    }
    let owner = match &project.owner_id {
        Some(id) => {
            user::Entity::find_by_id(id.clone())
                .into_model::<ProjectOwner>()
                .one(&state.db)
                .await?
        }
        None => None,
    };
    let people = Collaborators::find()
        .filter(Column::ProjectId.eq(project.id.clone()))
        .join(JoinType::InnerJoin, Relation::User.def())
        .select_only()
        .columns([Column::Id, Column::Role, Column::PendingInvite])
        .columns([
            user::Column::Username,
            user::Column::DisplayName,
            user::Column::AvatarUrl,
        ])
        .order_by_asc(Column::PendingInvite)
        .order_by_asc(user::Column::Username)
        .into_model::<Collaborator>()
        .all(&state.db)
        .await?;
    Ok(Some(CollaboratorSettings {
        project_id: project.id.into_string(),
        owner,
        people,
        can_manage: role == Some(ProjectRole::Admin),
    }))
}

/// The project at `path`, whose ID a form knew as `id`, if `viewer` may change its people.
async fn managed_project(
    state: &AppState,
    viewer: &user::Model,
    path: &str,
    id: &str,
) -> ApiResult<project::Model> {
    let project = access::readable(&state.db, &viewer.id, path).await?;
    check_id(&project, id)?;
    if !projects::project_admin(&state.db, &project.id, viewer).await? {
        return Err(ApiError::forbidden(
            "Only project admins can change who works on the project",
        ));
    }
    check_no_subproject(&project)?;
    Ok(project)
}

/// Refuses a form that knew the project at its path as `id`, if another one took the path since.
fn check_id(project: &project::Model, id: &str) -> ApiResult<()> {
    if project.id.as_str() == id {
        return Ok(());
    }
    Err(ApiError::conflict(
        "project_changed",
        "This project has changed. Reload the page.",
    ))
}

fn check_no_subproject(project: &project::Model) -> ApiResult<()> {
    if project.parent_id.is_none() {
        return Ok(());
    }
    Err(ApiError::bad_request(
        "follows_parent",
        format!(
            "{} has the collaborators of its project; change them there",
            project.path
        ),
    ))
}

/// Deletes the row `person` selects among the collaborators and open invites of `project`,
/// unassigns a collaborator from the open issues they can't be assigned to any more, and
/// refreshes the open pages. Returns the row, or `None` when there is none.
///
/// A change of the role needs no such step, as every role can be assigned.
async fn remove_person(
    state: &AppState,
    project: &project::Model,
    person: impl IntoCondition,
) -> ApiResult<Option<project_collaborator::Model>> {
    let txn = projects::write_txn(state).await?;
    let row = Collaborators::find()
        .filter(Column::ProjectId.eq(project.id.clone()))
        .filter(person)
        .one(&txn)
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    Collaborators::delete_by_id(row.id.clone())
        .exec(&txn)
        .await?;
    let unassigned = if row.pending_invite {
        Vec::new()
    } else {
        issues::unassign_outsider(&txn, project, &row.user_id).await?
    };
    txn.commit().await?;
    touch(state, project).await;
    for path in unassigned.iter().filter(|path| **path != project.path) {
        state.live.touch(path).await;
    }
    Ok(Some(row))
}

/// Where `viewer` goes after a change to the people of `project`: back to the list, or to what
/// they may still see after changing their own role.
async fn after_change(
    state: &AppState,
    viewer: &user::Model,
    project: &project::Model,
) -> treat::Result<treat::Error> {
    if !projects::can_maintain(&state.db, &project.id, viewer).await? {
        return open_or_home(state, viewer, project).await;
    }
    let path = projects::storage_path(project)?;
    let page = treat::href!(
        "/[owner]/[project]/settings",
        owner = path.owner(),
        project = path.name()
    )?;
    let list = format!("{}#collaborators", page.as_str());
    Ok(treat::redirect_local(list))
}

/// A redirect to the page of `project`, or to the home page if `viewer` can't read the project.
async fn open_or_home(
    state: &AppState,
    viewer: &user::Model,
    project: &project::Model,
) -> treat::Result<treat::Error> {
    if access::find(&state.db, &viewer.id, &project.path)
        .await?
        .is_none()
    {
        return Ok(treat::redirect_local(treat::href!("/")));
    }
    let path = projects::storage_path(project)?;
    let page = treat::href!(
        "/[owner]/[project]",
        owner = path.owner(),
        project = path.name()
    )?;
    Ok(treat::redirect_local(page))
}

/// Renders the open pages of `project` and of linked proposals again, which may now show less.
async fn touch(state: &AppState, project: &project::Model) {
    state.live.touch(&project.path).await;
    let linked = links::linked_projects(&state.db, std::slice::from_ref(&project.id)).await;
    links::touch_projects(state, linked).await;
}

fn not_listed() -> ApiError {
    ApiError::not_found(
        "collaborator_not_found",
        "This person is no longer on the list. Reload the page.",
    )
}

#[treat::schema]
pub struct InviteCollaboratorForm {
    pub path: String,
    pub project_id: String,
    #[check(non_empty)]
    pub username: String,
    pub role: ProjectRole,
}

/// Invites a user of this server to a project.
#[treat::rpc(browser)]
pub async fn invite_collaborator(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    form: ValidatedForm<InviteCollaboratorForm>,
) -> ActionResult<()> {
    let form = form.into_inner();
    let viewer = signed_in.user();
    let project = managed_project(state, viewer, &form.path, &form.project_id).await?;
    let refuse = |code: &'static str, message: String| {
        field_issue(code, message).at(treat::field!(InviteCollaboratorForm.username))
    };
    let typed = form.username.trim().trim_start_matches('@');
    let mut users = user::Entity::find_by_username_ci(&normalize_github_login(typed))
        .all(&state.db)
        .await
        .map_err(ApiError::from)?;
    // Usernames that differ only in case can both exist; then the case decides.
    if users.len() > 1 {
        users.retain(|user| user.username == typed);
    }
    let Some(invitee) = users.pop() else {
        return Err(refuse(
            "unknown_user",
            format!("No one on this server is called @{typed}. A server admin can invite them."),
        )
        .into());
    };
    let name = &invitee.username;
    if project.owner_id.as_ref() == Some(&invitee.id) {
        return Err(refuse("is_owner", format!("@{name} owns this project")).into());
    }
    let invite = project_collaborator::ActiveModel {
        id: Set(ProjectCollaboratorId::new()),
        project_id: Set(project.id.clone()),
        user_id: Set(invitee.id.clone()),
        role: Set(form.role),
        pending_invite: Set(true),
        created_at: Set(Utc::now()),
    };
    let inserted = Collaborators::insert(invite)
        .on_conflict_do_nothing_on([Column::ProjectId, Column::UserId])
        .exec(&state.db)
        .await
        .map_err(ApiError::from)?;
    if !matches!(inserted, TryInsertResult::Inserted(_)) {
        return Err(refuse("already_listed", format!("@{name} is already on the list")).into());
    }
    tracing::info!(project = %project.path, user = %viewer.id, invitee = %invitee.id, role = ?form.role, "invited collaborator");
    Err(after_change(state, viewer, &project).await?.into())
}

#[treat::schema]
pub struct CollaboratorRoleForm {
    pub path: String,
    pub project_id: String,
    #[schema(as = String)]
    pub collaborator_id: ProjectCollaboratorId,
    pub role: ProjectRole,
}

/// Changes the role of a collaborator, or the one an open invite offers.
#[treat::rpc(browser)]
pub async fn change_collaborator_role(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    form: ValidatedForm<CollaboratorRoleForm>,
) -> ActionResult<()> {
    let form = form.into_inner();
    let viewer = signed_in.user();
    let project = managed_project(state, viewer, &form.path, &form.project_id).await?;
    let updated = Collaborators::update_many()
        .col_expr(Column::Role, Expr::value(form.role))
        .filter(Column::Id.eq(form.collaborator_id.clone()))
        .filter(Column::ProjectId.eq(project.id.clone()))
        .exec(&state.db)
        .await
        .map_err(ApiError::from)?;
    if updated.rows_affected == 0 {
        return Err(not_listed().into());
    }
    tracing::info!(project = %project.path, user = %viewer.id, collaborator = %form.collaborator_id, role = ?form.role, "changed collaborator role");
    touch(state, &project).await;
    Err(after_change(state, viewer, &project).await?.into())
}

#[treat::schema]
pub struct RemoveCollaboratorForm {
    pub path: String,
    pub project_id: String,
    #[schema(as = String)]
    pub collaborator_id: ProjectCollaboratorId,
}

/// Removes a collaborator, or cancels their invite.
#[treat::rpc(browser)]
pub async fn remove_collaborator(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    form: ValidatedForm<RemoveCollaboratorForm>,
) -> ActionResult<()> {
    let form = form.into_inner();
    let viewer = signed_in.user();
    let project = managed_project(state, viewer, &form.path, &form.project_id).await?;
    let person = Column::Id.eq(form.collaborator_id.clone());
    if remove_person(state, &project, person).await?.is_none() {
        return Err(not_listed().into());
    }
    tracing::info!(project = %project.path, user = %viewer.id, collaborator = %form.collaborator_id, "removed collaborator");
    Err(after_change(state, viewer, &project).await?.into())
}

/// Takes `viewer` off the people of `project`, whatever their role. Its owner can't leave, and an
/// open invite is declined instead.
async fn leave(state: &AppState, viewer: &user::Model, project: &project::Model) -> ApiResult<()> {
    check_no_subproject(project)?;
    let path = &project.path;
    if project.owner_id.as_ref() == Some(&viewer.id) {
        return Err(ApiError::conflict(
            "is_owner",
            format!("You own {path}, so you can't leave it"),
        ));
    }
    let own = Column::UserId
        .eq(viewer.id.clone())
        .and(Column::PendingInvite.eq(false));
    if remove_person(state, project, own).await?.is_none() {
        return Err(ApiError::not_found(
            "not_a_collaborator",
            format!("You are not a collaborator of {path}"),
        ));
    }
    tracing::info!(project = %path, user = %viewer.id, "left project");
    Ok(())
}

#[treat::schema]
pub struct LeaveProjectForm {
    pub path: String,
    pub project_id: String,
}

/// Ends the viewer's own role in a project, and opens the project, or the home page when they
/// can't read it any more.
#[treat::rpc(browser)]
pub async fn leave_project(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    form: ValidatedForm<LeaveProjectForm>,
) -> ActionResult<()> {
    let form = form.into_inner();
    let viewer = signed_in.user();
    let project = access::readable(&state.db, &viewer.id, &form.path).await?;
    check_id(&project, &form.project_id)?;
    leave(state, viewer, &project).await?;
    Err(open_or_home(state, viewer, &project).await?.into())
}

/// An invite that waits for the viewer's answer. It names the project even when that is private.
#[treat::schema]
#[derive(FromQueryResult)]
pub struct ProjectInvite {
    #[schema(as = String)]
    pub id: ProjectCollaboratorId,
    pub path: String,
    pub role: ProjectRole,
    pub created_at: DateTime<Utc>,
}

/// The viewer's open invites, newest first.
#[treat::rpc]
pub async fn project_invites(
    state: &AppState,
    signed_in: Extract<SignedIn>,
) -> ApiResult<Vec<ProjectInvite>> {
    Ok(Collaborators::find()
        .filter(Column::UserId.eq(signed_in.user().id.clone()))
        .filter(Column::PendingInvite.eq(true))
        .join(JoinType::InnerJoin, Relation::Project.def())
        .select_only()
        .columns([Column::Id, Column::Role, Column::CreatedAt])
        .column(project::Column::Path)
        .order_by_desc(Column::CreatedAt)
        .into_model::<ProjectInvite>()
        .all(&state.db)
        .await?)
}

#[treat::schema]
pub struct AnswerInviteForm {
    #[schema(as = String)]
    pub invite_id: ProjectCollaboratorId,
    pub accept: bool,
}

/// Accepts an invite of the viewer and opens the project, or declines it.
#[treat::rpc(browser)]
pub async fn answer_project_invite(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    form: ValidatedForm<AnswerInviteForm>,
) -> ActionResult<()> {
    let form = form.into_inner();
    let viewer = signed_in.user();
    let own = Condition::all()
        .add(Column::Id.eq(form.invite_id.clone()))
        .add(Column::UserId.eq(viewer.id.clone()))
        .add(Column::PendingInvite.eq(true));
    let project = Collaborators::find()
        .filter(own.clone())
        .find_also_related(project::Entity)
        .one(&state.db)
        .await
        .map_err(ApiError::from)?
        .and_then(|(_, project)| project);
    // The invite can be cancelled at any time, so only the write decides.
    let answered = if form.accept {
        Collaborators::update_many()
            .col_expr(Column::PendingInvite, Expr::value(false))
            .filter(own)
            .exec(&state.db)
            .await
            .map_err(ApiError::from)?
            .rows_affected
    } else {
        Collaborators::delete_many()
            .filter(own)
            .exec(&state.db)
            .await
            .map_err(ApiError::from)?
            .rows_affected
    };
    let Some(project) = project.filter(|_| answered > 0) else {
        return Err(
            ApiError::not_found("invite_not_found", "This invite is no longer open").into(),
        );
    };
    tracing::info!(project = %project.path, user = %viewer.id, accepted = form.accept, "answered project invite");
    if !form.accept {
        return Err(treat::redirect_local(treat::href!("/")).into());
    }
    touch(state, &project).await;
    Err(open_or_home(state, viewer, &project).await?.into())
}
