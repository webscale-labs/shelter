//! Project mirroring and SeaORM queries for the Shelter web UI.
//!
//! Authoritative project metadata and VCS history live in [`crate::server::storage::Storage`].
//! This module keeps the SeaORM `projects` table synchronized on create, push, edit, move, delete,
//! and server startup while preserving DB-only fields (`owner_id`, custom `name`, and
//! `trunk_merge_*`).

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, DatabaseTransaction, DbErr,
    EntityTrait, IntoActiveModel, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect,
    SqliteTransactionMode, TransactionOptions, TransactionTrait,
};
use shelter_proto::pb;

use crate::AppState;
use crate::server::auth::SignedIn;
use crate::server::entities::{issue, project, project_collaborator, proposal, user, work_item};
use crate::server::enums::{IssueState, ProjectRole, ProposalState};
use crate::server::num::saturating_i64;
use crate::server::storage::ProjectId as StorageProjectId;
use crate::server::storage::ProjectPath;
use crate::server::typeid::{ProjectId, UserId};

#[treat::schema]
pub struct ProjectSummary {
    pub id: String,
    pub path: String,
    pub name: String,
    pub description: String,
    pub default_bookmark: String,
    pub created_at: DateTime<Utc>,
    pub op_seq: i64,
    pub updated_at: DateTime<Utc>,
}

impl From<project::Model> for ProjectSummary {
    fn from(model: project::Model) -> Self {
        Self {
            id: model.id.into_string(),
            path: model.path,
            name: model.name,
            description: model.description,
            default_bookmark: model.default_bookmark,
            created_at: model.created_at,
            op_seq: model.op_seq,
            updated_at: model.updated_at,
        }
    }
}

/// Every project, ordered by path, for the home page.
#[treat::rpc]
pub async fn all_projects(
    state: &AppState,
    _signed_in: treat::extract::Extract<SignedIn>,
) -> treat::Result<Vec<ProjectSummary>> {
    let rows = project::Entity::find()
        .order_by_asc(project::Column::Path)
        .all(&state.db)
        .await?;
    Ok(rows.into_iter().map(ProjectSummary::from).collect())
}

/// What the project header shows: the project, the counts on its section tabs, and whether the
/// viewer may open its settings.
#[treat::schema]
pub struct ProjectHeader {
    pub path: String,
    pub description: String,
    /// Issues in the `open` state.
    pub open_issues: i64,
    /// Proposals that are drafts or open, so not yet merged or closed.
    pub open_proposals: i64,
    /// The viewer is a server admin, the owner, or an admin or maintainer collaborator.
    pub can_maintain: bool,
}

/// The header of the project at `path` for the signed-in viewer, or `None` when no project has
/// that path.
#[treat::rpc]
pub async fn project_header(
    state: &AppState,
    signed_in: treat::extract::Extract<SignedIn>,
    path: String,
) -> treat::Result<Option<ProjectHeader>> {
    Ok(read_project_header(&state.db, signed_in.user(), &path).await?)
}

pub async fn read_project_header<C: ConnectionTrait>(
    db: &C,
    viewer: &user::Model,
    path: &str,
) -> Result<Option<ProjectHeader>, DbErr> {
    let Some(row) = find_by_path(db, path).await? else {
        return Ok(None);
    };
    let open_issues = issue::Entity::find()
        .inner_join(work_item::Entity)
        .filter(work_item::Column::ProjectId.eq(row.id.clone()))
        .filter(issue::Column::State.eq(IssueState::Open))
        .count(db)
        .await?;
    let open_proposals = proposal::Entity::find()
        .inner_join(work_item::Entity)
        .filter(work_item::Column::ProjectId.eq(row.id.clone()))
        .filter(proposal::Column::State.is_in([ProposalState::Draft, ProposalState::Open]))
        .count(db)
        .await?;
    Ok(Some(ProjectHeader {
        can_maintain: can_maintain(db, &row.id, viewer).await?,
        path: row.path,
        description: row.description,
        open_issues: saturating_i64(open_issues),
        open_proposals: saturating_i64(open_proposals),
    }))
}

/// The `projects` row of the project at `path`; a missing one is the caller's
/// [`ApiError::project_not_found`](crate::server::error::ApiError::project_not_found).
pub async fn find_by_path<C: ConnectionTrait>(
    db: &C,
    path: &str,
) -> Result<Option<project::Model>, DbErr> {
    project::Entity::find()
        .filter(project::Column::Path.eq(path))
        .one(db)
        .await
}

/// The storage path of the row `project`, whose path was valid when it was written.
pub fn storage_path(project: &project::Model) -> treat::Result<ProjectPath> {
    ProjectPath::parse(&project.path).ok_or_else(|| {
        treat::Error::internal(format!("project row with invalid path {:?}", project.path))
    })
}

/// The storage ID of the row `project`: both stores key a project by the same UUID.
pub fn storage_id(project: &project::Model) -> StorageProjectId {
    StorageProjectId::new(project.id.uuid().into_bytes())
}

/// The collaborator roles that maintain a project.
const MAINTAINER_ROLES: [ProjectRole; 2] = [ProjectRole::Admin, ProjectRole::Maintainer];

/// Whether `user` maintains the project `project_id`: a server admin, the project's owner, or an
/// `admin` or `maintainer` collaborator whose invite is accepted. The one role check of RPCs,
/// REST, and push.
pub async fn can_maintain<C: ConnectionTrait>(
    db: &C,
    project_id: &ProjectId,
    user: &user::Model,
) -> Result<bool, DbErr> {
    Ok(role_of(db, project_id, user)
        .await?
        .is_some_and(|role| role >= ProjectRole::Maintainer))
}

/// Every user [`can_maintain`] accepts for `project`: the server admins, the owner, and the
/// `admin` or `maintainer` collaborators whose invite is accepted.
pub async fn maintainer_ids<C: ConnectionTrait>(
    db: &C,
    project: &project::Model,
) -> Result<HashSet<UserId>, DbErr> {
    let admins = user::Entity::find()
        .select_only()
        .column(user::Column::Id)
        .filter(user::Column::IsAdmin.eq(true))
        .into_tuple::<UserId>()
        .all(db)
        .await?;
    let collaborators = project_collaborator::Entity::find()
        .select_only()
        .column(project_collaborator::Column::UserId)
        .filter(project_collaborator::Column::ProjectId.eq(project.id.clone()))
        .filter(project_collaborator::Column::PendingInvite.eq(false))
        .filter(project_collaborator::Column::Role.is_in(MAINTAINER_ROLES))
        .into_tuple::<UserId>()
        .all(db)
        .await?;
    Ok(admins
        .into_iter()
        .chain(collaborators)
        .chain(project.owner_id.clone())
        .collect())
}

/// Whether `user` is an admin of the project `project_id`: a server admin, the project's owner,
/// or an `admin` collaborator whose invite is accepted. Direct protocol pushes to the default
/// bookmark need it (with `trunk_moved_by_admin_push`).
pub async fn project_admin<C: ConnectionTrait>(
    db: &C,
    project_id: &ProjectId,
    user: &user::Model,
) -> Result<bool, DbErr> {
    Ok(role_of(db, project_id, user).await? == Some(ProjectRole::Admin))
}

/// The role of `user` in the project `project_id`: `admin` for a server admin or the project's
/// owner, else the role of an accepted collaborator invite.
pub async fn role_of<C: ConnectionTrait>(
    db: &C,
    project_id: &ProjectId,
    user: &user::Model,
) -> Result<Option<ProjectRole>, DbErr> {
    if user.is_admin {
        return Ok(Some(ProjectRole::Admin));
    }
    let owns = project::Entity::find_by_id(project_id.clone())
        .filter(project::Column::OwnerId.eq(user.id.clone()))
        .count(db)
        .await?
        > 0;
    if owns {
        return Ok(Some(ProjectRole::Admin));
    }
    let collaborator = project_collaborator::Entity::find()
        .filter(project_collaborator::Column::ProjectId.eq(project_id.clone()))
        .filter(project_collaborator::Column::UserId.eq(user.id.clone()))
        .filter(project_collaborator::Column::PendingInvite.eq(false))
        .one(db)
        .await?;
    Ok(collaborator.map(|collaborator| collaborator.role))
}

/// The [`project::Model`] of a [`pb::ProjectInfo`] record: no owner, and the default merge policy
/// (`trunk_merge_*`).
pub fn from_info(info: &pb::ProjectInfo, updated_at_millis: i64) -> Option<project::Model> {
    let storage_id = StorageProjectId::from_bytes(&info.project_id)?;
    let name = info
        .path
        .rsplit('/')
        .next()
        .unwrap_or(&info.path)
        .to_owned();
    Some(project::Model {
        id: ProjectId::from_uuid(storage_id.uuid()),
        owner_id: None,
        path: info.path.clone(),
        name,
        description: info.description.clone(),
        default_bookmark: info.default_bookmark.clone(),
        trunk_merge_role: ProjectRole::Admin,
        trunk_merge_approvals_required: 1,
        // Merging with checks required needs a CI server; new projects opt in explicitly.
        trunk_merge_checks_pass: false,
        trunk_merge_changes_signed: false,
        trunk_merge_server_signed: true,
        trunk_merge_no_conflicts: true,
        trunk_moved_by_admin_push: true,
        op_seq: i64::try_from(info.op_seq).ok()?,
        proposals_op_seq: 0,
        created_at: DateTime::from_timestamp_millis(info.created_at_millis)?,
        updated_at: DateTime::from_timestamp_millis(updated_at_millis)?,
    })
}

pub async fn insert(state: &AppState, row: project::Model) -> Result<(), DbErr> {
    row.into_active_model()
        .reset_all()
        .insert(&state.db)
        .await?;
    Ok(())
}

/// A transaction that takes SQLite's write lock up front: these read a row, then write it, and a
/// deferred transaction fails with `database is locked` instead of waiting when another writer
/// commits between the read and the write.
pub(crate) async fn write_txn(state: &AppState) -> Result<DatabaseTransaction, DbErr> {
    state
        .db
        .begin_with_options(TransactionOptions {
            sqlite_transaction_mode: Some(SqliteTransactionMode::Immediate),
            ..Default::default()
        })
        .await
}

/// Writes `merge` of the stored row of `row.id` and `row`, in one write transaction. A missing
/// row stays missing: a deleted project, or one the next startup catches up.
async fn update_stored(
    state: &AppState,
    row: project::Model,
    merge: fn(project::Model, project::Model) -> Option<project::ActiveModel>,
) -> Result<(), DbErr> {
    let txn = write_txn(state).await?;
    if let Some(stored) = project::Entity::find_by_id(row.id.clone())
        .one(&txn)
        .await?
        && let Some(active) = merge(stored, row)
    {
        active.update(&txn).await?;
    }
    txn.commit().await
}

/// Moves the row of a project forward to `row.op_seq` after a push; never backwards.
pub async fn advance(state: &AppState, row: project::Model) -> Result<(), DbErr> {
    update_stored(state, row, |stored, row| {
        (stored.op_seq < row.op_seq).then(|| {
            let mut active = stored.into_active_model();
            active.op_seq = Set(row.op_seq);
            active.updated_at = Set(row.updated_at);
            active
        })
    })
    .await
}

/// Writes the path, description, and default bookmark of an edited or moved project.
pub async fn edit(state: &AppState, row: project::Model) -> Result<(), DbErr> {
    update_stored(state, row, |stored, row| Some(merged(stored, row))).await
}

/// `stored` with the storage-owned fields of `row`. It keeps `owner_id`, a custom `name` (unless
/// the path changed or the name is empty), and `trunk_merge_*`, and advances `op_seq` (with
/// `updated_at`) only forward.
fn merged(stored: project::Model, row: project::Model) -> project::ActiveModel {
    let rename = stored.path != row.path || stored.name.is_empty();
    let advance = stored.op_seq < row.op_seq;
    let mut active = stored.into_active_model();
    active.path = Set(row.path);
    active.description = Set(row.description);
    active.default_bookmark = Set(row.default_bookmark);
    if rename {
        active.name = Set(row.name);
    }
    if advance {
        active.op_seq = Set(row.op_seq);
        active.updated_at = Set(row.updated_at);
    }
    active
}

pub async fn remove(state: &AppState, id: StorageProjectId) -> Result<(), DbErr> {
    project::Entity::delete_by_id(ProjectId::from_uuid(id.uuid()))
        .exec(&state.db)
        .await?;
    Ok(())
}

/// Reconciles the SeaORM `projects` table with every project stored in `state.registry`.
pub async fn reconcile(state: &AppState) -> anyhow::Result<()> {
    let mut rows = Vec::new();
    let mut after = String::new();
    let storage = state.registry.storage();
    loop {
        let (page, next) = state.registry.list("", &after, 1000).await?;
        for info in &page {
            let id = StorageProjectId::from_bytes(&info.project_id)
                .ok_or_else(|| anyhow::anyhow!("project {} has a bad project_id", info.path))?;
            let updated_at = storage
                .latest_op(id)
                .await?
                .map_or(info.created_at_millis, |op| op.timestamp_millis);
            rows.extend(from_info(info, updated_at));
        }
        if next.is_empty() {
            break;
        }
        after = next;
    }

    let txn = write_txn(state).await?;
    let mut stored: HashMap<ProjectId, project::Model> = project::Entity::find()
        .all(&txn)
        .await?
        .into_iter()
        .map(|row| (row.id.clone(), row))
        .collect();

    for row in rows {
        let Some(old) = stored.remove(&row.id) else {
            row.into_active_model().reset_all().insert(&txn).await?;
            continue;
        };
        if old.path != row.path
            || old.name.is_empty()
            || old.description != row.description
            || old.default_bookmark != row.default_bookmark
            || old.created_at != row.created_at
            || old.op_seq < row.op_seq
        {
            let created_at = row.created_at;
            let mut active = merged(old, row);
            active.created_at = Set(created_at);
            active.update(&txn).await?;
        }
    }

    if !stored.is_empty() {
        project::Entity::delete_many()
            .filter(project::Column::Id.is_in(stored.into_keys()))
            .exec(&txn)
            .await?;
    }

    txn.commit().await?;
    Ok(())
}
