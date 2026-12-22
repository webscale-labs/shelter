//! Who may read a project: the one rule behind every page, API, and list ([`readable_sql`]).
//!
//! Every entry point that takes a project path from a caller goes through [`project_path`],
//! [`readable`], or [`project`] before it reads or writes anything of the project. An unreadable
//! project gives the same error as a missing one, so that the answer doesn't confirm that it
//! exists. Lists across projects filter with [`readable_by`] or [`readable_sql`].

use std::collections::HashSet;
use std::sync::Arc;

use sea_orm::sea_query::{Expr, SimpleExpr};
use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter, QuerySelect};
use shelter_proto::pb;

use crate::AppState;
use crate::server::entities::project;
use crate::server::error::{ApiError, ApiResult};
use crate::server::project::Project;
use crate::server::proposals::rows::project_id;
use crate::server::reads;
use crate::server::storage::ProjectId as StorageProjectId;
use crate::server::storage::ProjectPath;
use crate::server::typeid::{ProjectId, UserId};

/// An SQL condition: the user with the ID `user` may read the `projects` row `project`. The
/// arguments are SQL: a table name or alias, and an expression, which appears once.
///
/// Every user reads a public project and one for members. A private one is for server admins, its
/// owner, and its collaborators whose invite is accepted. A subproject follows its parent; its
/// own `visibility` never counts.
pub(crate) fn readable_sql(project: &str, user: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM projects access_p JOIN users access_u ON access_u.id = {user}
            WHERE access_p.id = coalesce({project}.parent_id, {project}.id)
            AND (access_p.visibility IN ('public', 'members') OR access_u.is_admin
                OR access_p.owner_id = access_u.id
                OR EXISTS (SELECT 1 FROM project_collaborators access_c
                    WHERE access_c.project_id = access_p.id AND access_c.user_id = access_u.id
                    AND NOT access_c.pending_invite)))"
    )
}

/// [`readable_sql`] as a filter of a query that selects from or joins `projects`.
pub(crate) fn readable_by(user: &UserId) -> SimpleExpr {
    Expr::cust_with_values(readable_sql("projects", "?"), [user.as_str()])
}

/// The row of the project at `path`, if it exists and `user` may read it.
pub async fn find<C: ConnectionTrait>(
    db: &C,
    user: &UserId,
    path: &str,
) -> Result<Option<project::Model>, DbErr> {
    project::Entity::find()
        .filter(project::Column::Path.eq(path))
        .filter(readable_by(user))
        .one(db)
        .await
}

/// The row of the project at `path`; `project_not_found` if it doesn't exist or `user` may not
/// read it.
pub async fn readable<C: ConnectionTrait>(
    db: &C,
    user: &UserId,
    path: &str,
) -> ApiResult<project::Model> {
    find(db, user, path)
        .await?
        .ok_or_else(|| ApiError::project_not_found(path))
}

/// `path` as the path of a project that `user` may read; else `bad_project_path` or
/// `project_not_found`.
pub async fn project_path(state: &AppState, user: &UserId, path: &str) -> ApiResult<ProjectPath> {
    let path = reads::project_path(path)?;
    readable(&state.db, user, path.as_str()).await?;
    Ok(path)
}

/// The stored project at `path`, for the protocol and Git; `project_not_found` if it doesn't
/// exist or `user` may not read it. It finds the row by ID, as a row can miss a move until the
/// next start.
pub async fn project(
    state: &AppState,
    user: &UserId,
    path: &ProjectPath,
) -> ApiResult<Arc<Project>> {
    let project = state.registry.get(path).await?;
    if readable_ids(&state.db, user, [project_id(&project)])
        .await?
        .is_empty()
    {
        return Err(ApiError::project_not_found(path));
    }
    Ok(project)
}

/// Those of `projects` that `user` may read, in their order.
pub async fn readable_infos<C: ConnectionTrait>(
    db: &C,
    user: &UserId,
    projects: Vec<pb::ProjectInfo>,
) -> Result<Vec<pb::ProjectInfo>, DbErr> {
    let id = |info: &pb::ProjectInfo| {
        StorageProjectId::from_bytes(&info.project_id).map(|id| ProjectId::from_uuid(id.uuid()))
    };
    let readable = readable_ids(db, user, projects.iter().filter_map(id)).await?;
    Ok(projects
        .into_iter()
        .filter(|info| id(info).is_some_and(|id| readable.contains(&id)))
        .collect())
}

async fn readable_ids<C: ConnectionTrait>(
    db: &C,
    user: &UserId,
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
