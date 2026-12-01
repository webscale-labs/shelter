//! Project mirroring and SeaORM queries for the Shelter web UI.
//!
//! Authoritative project metadata and VCS history live in [`crate::server::storage::Storage`].
//! This module keeps the SeaORM `projects` table synchronized on create, push, edit, move, delete,
//! and server startup while preserving DB-only fields (`owner_id`, custom `name`, and
//! `trunk_merge_*`).

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, DbErr, EntityTrait, IntoActiveModel, QueryOrder,
    TransactionTrait,
};
use shelter_proto::pb;

use crate::AppState;
use crate::server::auth::SignedIn;
use crate::server::entities::project;
use crate::server::enums::ProjectRole;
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
        trunk_merge_checks_pass: true,
        trunk_merge_changes_signed: false,
        trunk_merge_no_conflicts: true,
        trunk_moved_by_admin_push: true,
        op_seq: i64::try_from(info.op_seq).ok()?,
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
        created_at: Set(row.created_at),
        updated_at: Set(row.updated_at),
    }
}

/// Inserts a newly created project row.
pub async fn insert(state: &AppState, row: project::Model) -> Result<(), DbErr> {
    to_insert_active_model(row).insert(&state.db).await?;
    Ok(())
}

/// Moves the row of a project forward to `row.op_seq` after a push. Never moves `op_seq` backwards
/// and ignores missing rows (deleted projects or ones caught up at next startup).
pub async fn advance(state: &AppState, row: project::Model) -> Result<(), DbErr> {
    let txn = state.db.begin().await?;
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
    let txn = state.db.begin().await?;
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

    let txn = state.db.begin().await?;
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
