//! Project mirroring and SeaORM queries for the Shelter web UI.
//!
//! Authoritative project metadata and VCS history live in [`crate::server::storage::Storage`].
//! This module keeps the SeaORM `projects` table synchronized on create, push, edit, move, delete,
//! and server startup while preserving DB-only fields (`owner_id`, custom `name`, and
//! `trunk_merge_*`).

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, DatabaseTransaction, DbErr,
    EntityTrait, IntoActiveModel, PaginatorTrait, QueryFilter, QueryOrder, SqliteTransactionMode,
    TransactionOptions, TransactionTrait,
};
use shelter_proto::pb;

use crate::AppState;
use crate::server::auth::SignedIn;
use crate::server::entities::{issue, project, project_collaborator, proposal, user, work_item};
use crate::server::enums::{IssueState, ProjectRole, ProposalState};
use crate::server::num::saturating_i64;
use crate::server::storage::ProjectId as StorageProjectId;
use crate::server::typeid::ProjectId;

/// Project summary sent to the frontend over Treat RPC.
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
    Ok(read_project_header(&state.db, signed_in.0.0.user(), &path).await?)
}

/// The query of [`project_header`] for `viewer`.
pub async fn read_project_header<C: ConnectionTrait>(
    db: &C,
    viewer: &user::Model,
    path: &str,
) -> Result<Option<ProjectHeader>, DbErr> {
    let Some(row) = project::Entity::find()
        .filter(project::Column::Path.eq(path))
        .one(db)
        .await?
    else {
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

/// Whether `user` maintains the project `project_id`: a server admin, the project's owner, or an
/// `admin` or `maintainer` collaborator whose invite is accepted. The one role check of RPCs,
/// REST, and push.
pub async fn can_maintain<C: ConnectionTrait>(
    db: &C,
    project_id: &ProjectId,
    user: &user::Model,
) -> Result<bool, DbErr> {
    holds_role(
        db,
        project_id,
        user,
        &[ProjectRole::Admin, ProjectRole::Maintainer],
    )
    .await
}

/// Whether `user` is an admin of the project `project_id`: a server admin, the project's owner,
/// or an `admin` collaborator whose invite is accepted. Direct protocol pushes to the default
/// bookmark need it (with `trunk_moved_by_admin_push`).
pub async fn project_admin<C: ConnectionTrait>(
    db: &C,
    project_id: &ProjectId,
    user: &user::Model,
) -> Result<bool, DbErr> {
    holds_role(db, project_id, user, &[ProjectRole::Admin]).await
}

/// Whether `user` is a server admin, the owner of the project `project_id`, or a collaborator
/// with an accepted invite and one of `roles`.
async fn holds_role<C: ConnectionTrait>(
    db: &C,
    project_id: &ProjectId,
    user: &user::Model,
    roles: &[ProjectRole],
) -> Result<bool, DbErr> {
    if user.is_admin {
        return Ok(true);
    }
    let owns = project::Entity::find_by_id(project_id.clone())
        .filter(project::Column::OwnerId.eq(user.id.clone()))
        .count(db)
        .await?
        > 0;
    if owns {
        return Ok(true);
    }
    let collaborates = project_collaborator::Entity::find()
        .filter(project_collaborator::Column::ProjectId.eq(project_id.clone()))
        .filter(project_collaborator::Column::UserId.eq(user.id.clone()))
        .filter(project_collaborator::Column::PendingInvite.eq(false))
        .filter(project_collaborator::Column::Role.is_in(roles.iter().copied()))
        .count(db)
        .await?;
    Ok(collaborates > 0)
}

/// Converts a [`pb::ProjectInfo`] record into a [`project::Model`] with default ERD settings.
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
        trunk_merge_no_conflicts: true,
        trunk_moved_by_admin_push: true,
        op_seq: i64::try_from(info.op_seq).ok()?,
        proposals_op_seq: 0,
        created_at: DateTime::from_timestamp_millis(info.created_at_millis)?,
        updated_at: DateTime::from_timestamp_millis(updated_at_millis)?,
    })
}

fn to_insert_active_model(row: project::Model) -> project::ActiveModel {
    project::ActiveModel {
        id: Set(row.id),
        owner_id: Set(row.owner_id),
        path: Set(row.path),
        name: Set(row.name),
        description: Set(row.description),
        default_bookmark: Set(row.default_bookmark),
        trunk_merge_role: Set(row.trunk_merge_role),
        trunk_merge_approvals_required: Set(row.trunk_merge_approvals_required),
        trunk_merge_checks_pass: Set(row.trunk_merge_checks_pass),
        trunk_merge_changes_signed: Set(row.trunk_merge_changes_signed),
        trunk_merge_no_conflicts: Set(row.trunk_merge_no_conflicts),
        trunk_moved_by_admin_push: Set(row.trunk_moved_by_admin_push),
        op_seq: Set(row.op_seq),
        proposals_op_seq: Set(row.proposals_op_seq),
        created_at: Set(row.created_at),
        updated_at: Set(row.updated_at),
    }
}

/// Inserts a newly created project row.
pub async fn insert(state: &AppState, row: project::Model) -> Result<(), DbErr> {
    to_insert_active_model(row).insert(&state.db).await?;
    Ok(())
}

/// A transaction that takes SQLite's write lock up front: these read a row, then write it, and a
/// deferred transaction fails with `database is locked` instead of waiting when another writer
/// commits between the read and the write.
async fn write_txn(state: &AppState) -> Result<DatabaseTransaction, DbErr> {
    state
        .db
        .begin_with_options(TransactionOptions {
            sqlite_transaction_mode: Some(SqliteTransactionMode::Immediate),
            ..Default::default()
        })
        .await
}

/// Moves the row of a project forward to `row.op_seq` after a push. Never moves `op_seq` backwards
/// and ignores missing rows (deleted projects or ones caught up at next startup).
pub async fn advance(state: &AppState, row: project::Model) -> Result<(), DbErr> {
    let txn = write_txn(state).await?;
    let Some(stored) = project::Entity::find_by_id(row.id).one(&txn).await? else {
        txn.commit().await?;
        return Ok(());
    };
    if stored.op_seq < row.op_seq {
        let mut active = stored.into_active_model();
        active.op_seq = Set(row.op_seq);
        active.updated_at = Set(row.updated_at);
        active.update(&txn).await?;
    }
    txn.commit().await
}

/// Writes the path, description, and default bookmark of an edited or moved project, and advances
/// `op_seq` monotonically. Updates `name` only when `path` changed or existing `name` is empty,
/// preserving `owner_id`, custom `name`, and `trunk_merge_*`.
pub async fn edit(state: &AppState, row: project::Model) -> Result<(), DbErr> {
    let txn = write_txn(state).await?;
    let Some(stored) = project::Entity::find_by_id(row.id).one(&txn).await? else {
        txn.commit().await?;
        return Ok(());
    };
    let path_changed = stored.path != row.path;
    let name_empty = stored.name.is_empty();
    let advance_op = stored.op_seq < row.op_seq;
    let mut active = stored.into_active_model();
    active.path = Set(row.path);
    active.description = Set(row.description);
    active.default_bookmark = Set(row.default_bookmark);
    if path_changed || name_empty {
        active.name = Set(row.name);
    }
    if advance_op {
        active.op_seq = Set(row.op_seq);
        active.updated_at = Set(row.updated_at);
    }
    active.update(&txn).await?;
    txn.commit().await
}

/// Deletes a deleted project's row (and cascades to dependent SeaORM tables).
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
            to_insert_active_model(row).insert(&txn).await?;
            continue;
        };
        if old.path != row.path
            || old.name.is_empty()
            || old.description != row.description
            || old.default_bookmark != row.default_bookmark
            || old.created_at != row.created_at
            || old.op_seq < row.op_seq
        {
            let path_changed = old.path != row.path;
            let name_empty = old.name.is_empty();
            let advance_op = old.op_seq < row.op_seq;
            let mut active = old.into_active_model();
            active.path = Set(row.path);
            active.description = Set(row.description);
            active.default_bookmark = Set(row.default_bookmark);
            active.created_at = Set(row.created_at);
            if path_changed || name_empty {
                active.name = Set(row.name);
            }
            if advance_op {
                active.op_seq = Set(row.op_seq);
                active.updated_at = Set(row.updated_at);
            }
            active.update(&txn).await?;
        }
    }

    for id in stored.into_keys() {
        project::Entity::delete(project::ActiveModel {
            id: Set(id),
            ..Default::default()
        })
        .exec(&txn)
        .await?;
    }

    txn.commit().await?;
    Ok(())
}
