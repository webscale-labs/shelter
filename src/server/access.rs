//! Who may read a project: the one rule behind every page, API, and list ([`readable_sql`]).
//!
//! Every entry point that takes a project path from a caller goes through [`project_path`],
//! [`readable`], or [`project`] before it reads or writes anything of the project. An unreadable
//! project gives the same error as a missing one, so that the answer doesn't confirm that it
//! exists. Lists across projects filter with [`readable_by`] or [`readable_sql`].
//!
//! A reader is a user, or `None` for a visitor without an account, who reads public projects
//! only. An unreadable or missing project tells a visitor to sign in (`401 unauthorized`).

use std::collections::HashSet;
use std::sync::Arc;

use sea_orm::sea_query::{Expr, SimpleExpr};
use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QuerySelect};
use shelter_proto::pb;
use treat::axum::http::StatusCode;

use crate::AppState;
use crate::server::entities::{project, user};
use crate::server::error::{ApiError, ApiResult};
use crate::server::project::Project;
use crate::server::projects::can_maintain;
use crate::server::proposals::rows::project_id;
use crate::server::reads;
use crate::server::storage::ProjectId as StorageProjectId;
use crate::server::storage::ProjectPath;
use crate::server::typeid::{ProjectId, UserId};

/// An SQL condition: the user with the ID `user` (NULL for a visitor) may read the `projects` row
/// `project`. The arguments are SQL: a table name or alias, and an expression, which appears once.
///
/// Everyone reads a public project, and every user one for members. A private one is for server
/// admins, its owner, and its collaborators whose invite is accepted. A subproject follows its
/// parent; its own `visibility` never counts.
pub(crate) fn readable_sql(project: &str, user: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM projects access_p LEFT JOIN users access_u ON access_u.id = {user}
            WHERE access_p.id = coalesce({project}.parent_id, {project}.id)
            AND (access_p.visibility = 'public'
                OR (access_u.id IS NOT NULL AND (access_p.visibility = 'members'
                    OR access_u.is_admin OR access_p.owner_id = access_u.id
                    OR EXISTS (SELECT 1 FROM project_collaborators access_c
                        WHERE access_c.project_id = access_p.id
                        AND access_c.user_id = access_u.id AND NOT access_c.pending_invite)))))"
    )
}

/// [`readable_sql`] as a filter of a query that selects from or joins `projects`.
pub(crate) fn readable_by<'a>(user: impl Into<Option<&'a UserId>>) -> SimpleExpr {
    let user = user.into().map(|user| user.as_str().to_owned());
    Expr::cust_with_values(readable_sql("projects", "?"), [user])
}

/// The error of a project that `user` may not read, or that doesn't exist.
fn unreadable(user: Option<&UserId>, path: impl std::fmt::Display) -> ApiError {
    match user {
        Some(_) => ApiError::project_not_found(path),
        None => sign_in_required(),
    }
}

/// The refusal of a request that needs an account.
pub fn sign_in_required() -> ApiError {
    ApiError::new(
        StatusCode::UNAUTHORIZED,
        "unauthorized",
        "authentication required: sign in, or send an API token as `Authorization: Bearer <token>`",
    )
}

/// The row of the project at `path`, if it exists and `user` may read it.
pub async fn find<'a, C: ConnectionTrait>(
    db: &C,
    user: impl Into<Option<&'a UserId>>,
    path: &str,
) -> Result<Option<project::Model>, DbErr> {
    project::Entity::find()
        .filter(project::Column::Path.eq(path))
        .filter(readable_by(user))
        .one(db)
        .await
}

/// Whether `user` may read the project with the ID `project`, wherever it is.
pub async fn may_read<C: ConnectionTrait>(
    db: &C,
    user: &UserId,
    project: &ProjectId,
) -> Result<bool, DbErr> {
    let readable = readable_ids(db, Some(user), [project.clone()]).await?;
    Ok(!readable.is_empty())
}

/// The row of the project at `path`; `project_not_found` if it doesn't exist or `user` may not
/// read it.
pub async fn readable<'a, C: ConnectionTrait>(
    db: &C,
    user: impl Into<Option<&'a UserId>>,
    path: &str,
) -> ApiResult<project::Model> {
    let user = user.into();
    find(db, user, path)
        .await?
        .ok_or_else(|| unreadable(user, path))
}

/// `path` as the path of a stored project that `user` may read; else `bad_project_path` or
/// `project_not_found`.
pub async fn project_path<'a>(
    state: &AppState,
    user: impl Into<Option<&'a UserId>>,
    path: &str,
) -> ApiResult<ProjectPath> {
    let path = reads::project_path(path)?;
    check(state, user, &path).await?;
    Ok(path)
}

/// The row of the project at `path`: fails as [`project_path`] does.
pub async fn readable_path(
    state: &AppState,
    user: &UserId,
    path: &str,
) -> ApiResult<project::Model> {
    let path = project_path(state, user, path).await?;
    readable(&state.db, user, path.as_str()).await
}

/// The row of the project at `path`, which `user` must maintain: fails as [`project_path`] does, or with
/// `403` and `refusal`.
pub async fn maintained(
    state: &AppState,
    user: &user::Model,
    path: &str,
    refusal: &str,
) -> ApiResult<project::Model> {
    let project = readable_path(state, &user.id, path).await?;
    if !can_maintain(&state.db, &project.id, user).await? {
        return Err(ApiError::forbidden(refusal));
    }
    Ok(project)
}

/// Checks that there is a stored project at `path` that `user` may read, without loading it; else
/// `project_not_found`.
pub async fn check<'a>(
    state: &AppState,
    user: impl Into<Option<&'a UserId>>,
    path: &ProjectPath,
) -> ApiResult<()> {
    stored_id(state, user.into(), path).await.map(drop)
}

/// The ID of the stored project at `path`, if `user` may read it; else `project_not_found`. It
/// takes the ID from storage, as a row can miss a move until the next start, and never loads the
/// project, so an outsider can't tell an unreadable one by a slow answer or a failed load.
///
/// A project whose row is missing is for server admins only, who can then still delete it.
async fn stored_id(
    state: &AppState,
    user: Option<&UserId>,
    path: &ProjectPath,
) -> ApiResult<ProjectId> {
    let not_found = || unreadable(user, path);
    let config = state.registry.storage().project(path).await?;
    let config = config.ok_or_else(not_found)?;
    let id = StorageProjectId::from_bytes(&config.project_id).ok_or_else(not_found)?;
    let id = ProjectId::from_uuid(id.uuid());
    let db = &state.db;
    if readable_ids(db, user, [id.clone()]).await?.contains(&id) {
        return Ok(id);
    }
    let user = user.ok_or_else(not_found)?;
    let admin = user::Entity::find_by_id(user.clone())
        .filter(user::Column::IsAdmin.eq(true))
        .one(db)
        .await?;
    admin.map(|_| id).ok_or_else(not_found)
}

/// The stored project at `path`, for the protocol and Git; `project_not_found` if it doesn't
/// exist or `user` may not read it.
pub async fn project<'a>(
    state: &AppState,
    user: impl Into<Option<&'a UserId>>,
    path: &ProjectPath,
) -> ApiResult<Arc<Project>> {
    let user = user.into();
    let id = stored_id(state, user, path).await?;
    let project = state.registry.get(path).await?;
    // Another project moved here after the check.
    if project_id(&project) != id {
        return Err(unreadable(user, path));
    }
    Ok(project)
}

/// Those of `paths` at which there is a project that `user` may read.
pub async fn readable_paths<'a, C: ConnectionTrait>(
    db: &C,
    user: impl Into<Option<&'a UserId>>,
    paths: HashSet<&str>,
) -> Result<HashSet<String>, DbErr> {
    if paths.is_empty() {
        return Ok(HashSet::new());
    }
    Ok(project::Entity::find()
        .select_only()
        .column(project::Column::Path)
        .filter(project::Column::Path.is_in(paths))
        .filter(readable_by(user))
        .into_tuple::<String>()
        .all(db)
        .await?
        .into_iter()
        .collect())
}

/// Those of `projects` that `user` may read, in their order.
pub async fn readable_infos<'a, C: ConnectionTrait>(
    db: &C,
    user: impl Into<Option<&'a UserId>>,
    projects: Vec<pb::ProjectInfo>,
) -> Result<Vec<pb::ProjectInfo>, DbErr> {
    let id = |info: &pb::ProjectInfo| {
        StorageProjectId::from_bytes(&info.project_id).map(|id| ProjectId::from_uuid(id.uuid()))
    };
    let readable = readable_ids(db, user.into(), projects.iter().filter_map(id)).await?;
    Ok(projects
        .into_iter()
        .filter(|info| id(info).is_some_and(|id| readable.contains(&id)))
        .collect())
}

pub(crate) async fn readable_ids<C: ConnectionTrait>(
    db: &C,
    user: Option<&UserId>,
    ids: impl IntoIterator<Item = ProjectId>,
) -> Result<HashSet<ProjectId>, DbErr> {
    Ok(project::Entity::find()
        .select_only()
        .column(project::Column::Id)
        .filter(project::Column::Id.is_in(ids))
        .filter(readable_by(user))
        .into_tuple::<ProjectId>()
        .all(db)
        .await?
        .into_iter()
        .collect())
}
