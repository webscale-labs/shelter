//! The people of a project: its collaborators, their roles, and invites.
//!
//! A project admin invites a user of this server, who gets no access before accepting
//! (`pending_invite`). Every collaborator can leave again ([`leave_project`]), but not the owner. A
//! subproject has the people of its parent, so it takes no collaborators.
//!
//! The project settings and the home page do this with RPCs, and `shl` with the REST API: the
//! resource `collaborators` of a project ([`crate::server::rest`]), and the caller's open invites,
//! which name projects that the caller may not read yet:
//!
//! | Request | Answer |
//! | --- | --- |
//! | `GET /api/v1/user/project-invites` | `200`, the caller's open invites ([`ProjectInvite`]), newest first |
//! | `POST /api/v1/user/project-invites/{id}` `{"accept"}` | `204`; `404 invite_not_found` |
//!
//! A role that ends also stops the CI runners that need it, with no write here: every query about a
//! runner looks at the roles of who answers for it ([`crate::server::ci_runners`]).

use chrono::{DateTime, Utc};
use sea_orm::sea_query::{Expr, IntoCondition};
use sea_orm::{
    ColumnTrait, Condition, EntityTrait, ExprTrait, FromQueryResult, JoinType, QueryFilter,
    QueryOrder, QuerySelect, RelationTrait, Set, TryInsertResult,
};
use serde::Deserialize;
use shelter_proto::http::error_code;
use shelter_proto::rest::COLLABORATOR_CALLER;
use treat::axum::Json;
use treat::axum::body::Body;
use treat::axum::http::{Method, StatusCode};
use treat::axum::response::{IntoResponse as _, Response};
use treat::extract::Extract;
use treat::form::{ActionError, ActionResult, ValidatedForm};
use treat::schema::issue as field_issue;

use crate::AppState;
use crate::server::access;
use crate::server::api::{self, QueryPairs};
use crate::server::auth::{SignedIn, normalize_github_login};
use crate::server::db::write_txn;
use crate::server::entities::project_collaborator::{Column, Entity as Collaborators, Relation};
use crate::server::entities::{project, project_collaborator, user};
use crate::server::enums::ProjectRole;
use crate::server::error::{ApiError, ApiResult};
use crate::server::issues;
use crate::server::projects;
use crate::server::proposals::links;
use crate::server::registry::check_guard;
use crate::server::rest;
use crate::server::storage::{ProjectId as StorageProjectId, ProjectPath};
use crate::server::typeid::{ProjectCollaboratorId, ProjectId};

const FOLLOWS_PARENT: &str = "follows_parent";
const COLLABORATOR_NOT_FOUND: &str = "collaborator_not_found";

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
    match list(state, signed_in.user(), &path, None).await {
        Ok(settings) => Ok(Some(settings)),
        Err(err) if matches!(err.code, error_code::FORBIDDEN | FOLLOWS_PARENT) => Ok(None),
        Err(err) => Err(err),
    }
}

/// The people of the project at `path`, for a `viewer` who maintains it. With a `guard`, only if it is
/// the project with that ID.
pub async fn list(
    state: &AppState,
    viewer: &user::Model,
    path: &str,
    guard: Option<StorageProjectId>,
) -> ApiResult<CollaboratorSettings> {
    let project = access::readable(&state.db, &viewer.id, path).await?;
    guarded(&project, guard)?;
    let role = projects::role_of(&state.db, &project.id, viewer).await?;
    if role.is_none_or(|role| role < ProjectRole::Maintainer) {
        return Err(ApiError::forbidden(
            "Only project maintainers can see who works on the project",
        ));
    }
    check_no_subproject(&project)?;
    let owner = match &project.owner_id {
        Some(id) => {
            user::Entity::find_by_id(id.clone())
                .into_model::<ProjectOwner>()
                .one(&state.db)
                .await?
        }
        None => None,
    };
    Ok(CollaboratorSettings {
        people: people(state, &project.id).await?,
        project_id: project.id.into_string(),
        owner,
        can_manage: role == Some(ProjectRole::Admin),
    })
}

/// The collaborators of `project`, then its open invites, each by username.
async fn people(state: &AppState, project: &ProjectId) -> ApiResult<Vec<Collaborator>> {
    Ok(Collaborators::find()
        .filter(Column::ProjectId.eq(project.clone()))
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
        .await?)
}

/// `typed` as a username: without spaces around it or a leading `@`.
fn typed_username(typed: &str) -> &str {
    typed.trim().trim_start_matches('@')
}

/// The one of `found` that `typed` names; they all have that username up to case. Usernames that
/// differ only in case can both exist; then the case decides.
fn pick<T>(mut found: Vec<T>, typed: &str, username: impl Fn(&T) -> &str) -> Option<T> {
    if found.len() > 1 {
        found.retain(|one| username(one) == typed);
    }
    found.pop()
}

/// The collaborator or open invite of `project` that the username `typed` names.
async fn find_person(
    state: &AppState,
    project: &project::Model,
    typed: &str,
) -> ApiResult<Collaborator> {
    let typed = typed_username(typed);
    let mut found = people(state, &project.id).await?;
    found.retain(|person| person.username.eq_ignore_ascii_case(typed));
    pick(found, typed, |person| &person.username).ok_or_else(|| {
        ApiError::not_found(
            COLLABORATOR_NOT_FOUND,
            format!("@{typed} is not a collaborator of {}", project.path),
        )
    })
}

/// The project at `path` if `viewer` may change its people. A form also has the ID it knew the
/// project by.
async fn managed_project(
    state: &AppState,
    viewer: &user::Model,
    path: &str,
    id: Option<&str>,
) -> ApiResult<project::Model> {
    let project = access::readable(&state.db, &viewer.id, path).await?;
    if let Some(id) = id {
        check_id(&project, id)?;
    }
    if !projects::project_admin(&state.db, &project.id, viewer).await? {
        return Err(ApiError::forbidden(
            "Only project admins can change who works on the project",
        ));
    }
    check_no_subproject(&project)?;
    Ok(project)
}

/// Refuses a REST request that names another project than `project` as its `guard`.
fn guarded(project: &project::Model, guard: Option<StorageProjectId>) -> ApiResult<()> {
    let path = projects::storage_path(project).map_err(ApiError::internal)?;
    check_guard(&path, projects::storage_id(project), Ok(guard))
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
        FOLLOWS_PARENT,
        format!(
            "{} has the collaborators of its project; change them there",
            project.path
        ),
    ))
}

/// Deletes the row `person` selects among the collaborators and open invites of `project`,
/// unassigns a collaborator from the open issues they can't be assigned to any more, and
/// refreshes the open pages. Returns the row, or `None` when there is none.
async fn remove_person(
    state: &AppState,
    project: &project::Model,
    person: impl IntoCondition,
) -> ApiResult<Option<project_collaborator::Model>> {
    let txn = write_txn(&state.db).await?;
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
        COLLABORATOR_NOT_FOUND,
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
    let project = managed_project(state, viewer, &form.path, Some(&form.project_id)).await?;
    invite(state, viewer, &project, &form.username, form.role)
        .await
        .map_err(|err| match err.code {
            "unknown_user" | "is_owner" | "already_listed" => field_issue(err.code, err.message)
                .at(treat::field!(InviteCollaboratorForm.username))
                .into(),
            _ => ActionError::from(err),
        })?;
    Err(after_change(state, viewer, &project).await?.into())
}

/// Invites the user with the username `typed` to `project` with `role`, as `viewer`, who may
/// change its people.
async fn invite(
    state: &AppState,
    viewer: &user::Model,
    project: &project::Model,
    typed: &str,
    role: ProjectRole,
) -> ApiResult<Collaborator> {
    let typed = typed_username(typed);
    let users = user::Entity::find_by_username_ci(&normalize_github_login(typed))
        .all(&state.db)
        .await?;
    let Some(invitee) = pick(users, typed, |user| &user.username) else {
        return Err(ApiError::not_found(
            "unknown_user",
            format!("No one on this server is called @{typed}. A server admin can invite them."),
        ));
    };
    let name = &invitee.username;
    if project.owner_id.as_ref() == Some(&invitee.id) {
        return Err(ApiError::conflict(
            "is_owner",
            format!("@{name} owns this project"),
        ));
    }
    let id = ProjectCollaboratorId::new();
    let invite = project_collaborator::ActiveModel {
        id: Set(id.clone()),
        project_id: Set(project.id.clone()),
        user_id: Set(invitee.id.clone()),
        role: Set(role),
        pending_invite: Set(true),
        created_at: Set(Utc::now()),
    };
    let inserted = Collaborators::insert(invite)
        .on_conflict_do_nothing_on([Column::ProjectId, Column::UserId])
        .exec(&state.db)
        .await?;
    if !matches!(inserted, TryInsertResult::Inserted(_)) {
        return Err(ApiError::conflict(
            "already_listed",
            format!("@{name} is already on the list"),
        ));
    }
    tracing::info!(project = %project.path, user = %viewer.id, invitee = %invitee.id, ?role, "invited collaborator");
    Ok(Collaborator {
        id,
        username: invitee.username,
        display_name: invitee.display_name,
        avatar_url: invitee.avatar_url,
        role,
        pending_invite: true,
    })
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
    let project = managed_project(state, viewer, &form.path, Some(&form.project_id)).await?;
    change_role(state, viewer, &project, &form.collaborator_id, form.role).await?;
    Err(after_change(state, viewer, &project).await?.into())
}

/// Gives the collaborator or open invite `id` of `project` the role `role`, as `viewer`, who may
/// change its people. Every role can be assigned to issues, so nobody is unassigned.
async fn change_role(
    state: &AppState,
    viewer: &user::Model,
    project: &project::Model,
    id: &ProjectCollaboratorId,
    role: ProjectRole,
) -> ApiResult<()> {
    let updated = Collaborators::update_many()
        .col_expr(Column::Role, Expr::value(role))
        .filter(Column::Id.eq(id.clone()))
        .filter(Column::ProjectId.eq(project.id.clone()))
        .exec(&state.db)
        .await?;
    if updated.rows_affected == 0 {
        return Err(not_listed());
    }
    tracing::info!(project = %project.path, user = %viewer.id, collaborator = %id, ?role, "changed collaborator role");
    touch(state, project).await;
    Ok(())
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
    let project = managed_project(state, viewer, &form.path, Some(&form.project_id)).await?;
    remove(state, viewer, &project, &form.collaborator_id).await?;
    Err(after_change(state, viewer, &project).await?.into())
}

/// Removes the collaborator or open invite `id` of `project`, as `viewer`, who may change its
/// people.
async fn remove(
    state: &AppState,
    viewer: &user::Model,
    project: &project::Model,
    id: &ProjectCollaboratorId,
) -> ApiResult<()> {
    if remove_person(state, project, Column::Id.eq(id.clone()))
        .await?
        .is_none()
    {
        return Err(not_listed());
    }
    tracing::info!(project = %project.path, user = %viewer.id, collaborator = %id, "removed collaborator");
    Ok(())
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
    open_invites(state, signed_in.user()).await
}

async fn open_invites(state: &AppState, viewer: &user::Model) -> ApiResult<Vec<ProjectInvite>> {
    Ok(Collaborators::find()
        .filter(Column::UserId.eq(viewer.id.clone()))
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
    let project = answer(state, viewer, &form.invite_id, form.accept).await?;
    if !form.accept {
        return Err(treat::redirect_local(treat::href!("/")).into());
    }
    Err(open_or_home(state, viewer, &project).await?.into())
}

/// Accepts or declines the open invite `id` of `viewer`; returns its project.
async fn answer(
    state: &AppState,
    viewer: &user::Model,
    id: &ProjectCollaboratorId,
    accept: bool,
) -> ApiResult<project::Model> {
    let own = Condition::all()
        .add(Column::Id.eq(id.clone()))
        .add(Column::UserId.eq(viewer.id.clone()))
        .add(Column::PendingInvite.eq(true));
    let project = Collaborators::find()
        .filter(own.clone())
        .find_also_related(project::Entity)
        .one(&state.db)
        .await?
        .and_then(|(_, project)| project);
    // The invite can be cancelled at any time, so only the write decides.
    let answered = if accept {
        Collaborators::update_many()
            .col_expr(Column::PendingInvite, Expr::value(false))
            .filter(own)
            .exec(&state.db)
            .await?
            .rows_affected
    } else {
        Collaborators::delete_many()
            .filter(own)
            .exec(&state.db)
            .await?
            .rows_affected
    };
    let project = project
        .filter(|_| answered > 0)
        .ok_or_else(invite_not_found)?;
    tracing::info!(project = %project.path, user = %viewer.id, accepted = accept, "answered project invite");
    if accept {
        touch(state, &project).await;
    }
    Ok(project)
}

fn invite_not_found() -> ApiError {
    ApiError::not_found("invite_not_found", "This invite is no longer open")
}

/// The body of `POST collaborators`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewCollaborator {
    username: String,
    role: ProjectRole,
}

/// The body of `PATCH collaborators/{username}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CollaboratorPatch {
    role: ProjectRole,
}

/// The REST write `method` of `collaborators` or `collaborators/{username}` of the project at
/// `path`, whose segments after `collaborators` are `person` ([`rest`]); `None` for one that
/// doesn't exist. The `project_id` in the `query` guards that it is still that project.
pub async fn rest_write(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    method: &Method,
    person: &[&str],
    body: &[u8],
    query: &QueryPairs,
) -> ApiResult<Option<Response>> {
    let path = path.as_str();
    let guard = api::query_guard(query)?;
    let managed = async || {
        let project = managed_project(state, caller, path, None).await?;
        guarded(&project, guard)?;
        ApiResult::Ok(project)
    };
    let changed = match (method, person) {
        (&Method::POST, []) => {
            let body: NewCollaborator = rest::from_json(body)?;
            let project = managed().await?;
            let invited = invite(state, caller, &project, &body.username, body.role).await?;
            return Ok(Some((StatusCode::CREATED, Json(invited)).into_response()));
        }
        (&Method::DELETE, [COLLABORATOR_CALLER]) => {
            let project = access::readable(&state.db, &caller.id, path).await?;
            guarded(&project, guard)?;
            leave(state, caller, &project).await?;
            return Ok(Some(StatusCode::NO_CONTENT.into_response()));
        }
        (&Method::PATCH, [username]) => {
            let patch: CollaboratorPatch = rest::from_json(body)?;
            let project = managed().await?;
            let mut person = find_person(state, &project, username).await?;
            change_role(state, caller, &project, &person.id, patch.role).await?;
            person.role = patch.role;
            person
        }
        (&Method::DELETE, [username]) => {
            let project = managed().await?;
            let person = find_person(state, &project, username).await?;
            remove(state, caller, &project, &person.id).await?;
            person
        }
        _ => return Ok(None),
    };
    Ok(Some(Json(changed).into_response()))
}

/// `GET /api/v1/user/project-invites` by `caller`.
pub async fn rest_invites(state: &AppState, caller: &user::Model) -> Response {
    match open_invites(state, caller).await {
        Ok(invites) => Json(invites).into_response(),
        Err(err) => rest::error_response(err),
    }
}

/// The body of `POST /api/v1/user/project-invites/{id}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InviteAnswer {
    accept: bool,
}

/// `POST /api/v1/user/project-invites/{id}` by `caller`, with a JSON body `{"accept": bool}`.
pub async fn rest_answer(state: &AppState, caller: &user::Model, id: &str, body: Body) -> Response {
    let result = async {
        let bytes = api::read_body(body, rest::MAX_JSON_BODY).await?;
        let body: InviteAnswer = rest::from_json(&bytes)?;
        let id = ProjectCollaboratorId::parse(id).map_err(|_| invite_not_found())?;
        answer(state, caller, &id, body.accept).await
    };
    match result.await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => rest::error_response(err),
    }
}
