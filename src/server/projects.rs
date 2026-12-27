//! Project mirroring and SeaORM queries for the Shelter web UI.
//!
//! Authoritative project metadata and VCS history live in [`crate::server::storage::Storage`].
//! This module keeps the SeaORM `projects` table synchronized on create, push, edit, move, delete,
//! and server startup while preserving DB-only fields (`owner_id`, custom `name`, and
//! `trunk_merge_*`).
//!
//! Every creation, edit, move, and deletion of a project goes through [`create`],
//! [`subprojects::create`], [`update`], or [`delete_due`]. Storage commits first and
//! the rows follow, under the lock of the registry. Each runs in a task of its own
//! ([`uninterrupted`]), so a request that is dropped in between can't leave the rows behind. A
//! project whose row can't be written is deleted again; a row that can't be changed or deleted
//! afterwards waits for [`reconcile`] at the next start.
//!
//! The row of a subproject names its parent in `parent_id`, which always follows from its path.
//! Lists of projects leave these rows out. A subproject has the roles and merge rules of its
//! parent ([`governing`]); the owner, collaborators, and `trunk_merge_*` of its own row mean
//! nothing.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, Condition, ConnectionTrait,
    DatabaseTransaction, DbErr, EntityTrait, IntoActiveModel, PaginatorTrait, QueryFilter,
    QueryOrder, QuerySelect, SqliteTransactionMode, TransactionOptions, TransactionTrait,
};
use serde::{Deserialize, Serialize};
use shelter_proto::http::split_subproject_path;
use shelter_proto::pb;

use crate::AppState;
use crate::server::access;
use crate::server::auth::Visitor;
use crate::server::entities::{issue, project, project_collaborator, proposal, user, work_item};
use crate::server::enums::{IssueState, ProjectRole, ProjectVisibility, ProposalState};
use crate::server::error::{ApiError, ApiResult};
use crate::server::num::saturating_i64;
use crate::server::project::Project;
use crate::server::project_data;
use crate::server::proposals::links;
use crate::server::proposals::merge::uninterrupted;
use crate::server::settings_deletion;
use crate::server::storage::Listing;
use crate::server::storage::ProjectId as StorageProjectId;
use crate::server::storage::ProjectPath;
use crate::server::subprojects::{self, is_wiki};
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

/// Every project the viewer may read except subprojects, ordered by path, for the home page and
/// the command palette.
#[treat::rpc]
pub async fn all_projects(
    state: &AppState,
    visitor: treat::extract::Extract<Visitor>,
) -> treat::Result<Vec<ProjectSummary>> {
    let rows = listed(&state.db, visitor.id()).await?;
    Ok(rows.into_iter().map(ProjectSummary::from).collect())
}

/// The rows of [`all_projects`] for `user`.
pub async fn listed(
    db: &sea_orm::DatabaseConnection,
    user: Option<&UserId>,
) -> Result<Vec<project::Model>, DbErr> {
    project::Entity::find()
        .filter(project::Column::ParentId.is_null())
        .filter(access::readable_by(user))
        .order_by_asc(project::Column::Path)
        .all(db)
        .await
}

/// What the project header shows: the project, the counts on its section tabs, and whether the
/// viewer may open its settings. A subproject shows the header of its parent.
#[treat::schema]
pub struct ProjectHeader {
    pub path: String,
    pub description: String,
    /// Issues in the `open` state.
    pub open_issues: i64,
    /// Proposals of the project and its subprojects that are drafts or open, so not yet merged or
    /// closed.
    pub open_proposals: i64,
    /// The viewer maintains the project ([`can_maintain`]).
    pub can_maintain: bool,
    /// The project's ID if the viewer can leave it: they are a collaborator and not the owner.
    pub leavable_id: Option<String>,
    /// The project has a wiki, with or without pages.
    pub has_wiki: bool,
    /// When the project is permanently deleted, if that is scheduled and the viewer maintains it.
    pub delete_at: Option<DateTime<Utc>>,
}

/// The header of the project at `path` for the viewer, or `None` when no project that
/// they may read has that path.
#[treat::rpc]
pub async fn project_header(
    state: &AppState,
    visitor: treat::extract::Extract<Visitor>,
    path: String,
) -> treat::Result<Option<ProjectHeader>> {
    Ok(read_project_header(&state.db, visitor.user(), &path).await?)
}

pub async fn read_project_header<'a, C: ConnectionTrait>(
    db: &C,
    viewer: impl Into<Option<&'a user::Model>>,
    path: &str,
) -> Result<Option<ProjectHeader>, DbErr> {
    let viewer = viewer.into();
    let Some(row) = access::find(db, viewer.map(|viewer| &viewer.id), path).await? else {
        return Ok(None);
    };
    let row = governing(db, &row).await?.into_owned();
    let open_issues = issue::Entity::find()
        .inner_join(work_item::Entity)
        .filter(work_item::Column::ProjectId.eq(row.id.clone()))
        .filter(issue::Column::State.eq(IssueState::Open))
        .count(db)
        .await?;
    let open_proposals = proposal::Entity::find()
        .inner_join(work_item::Entity)
        .filter(work_item::Column::ProjectId.in_subquery(subprojects::family_ids(&row.id)))
        .filter(proposal::Column::State.is_in([ProposalState::Draft, ProposalState::Open]))
        .count(db)
        .await?;
    let collaborates = match viewer {
        Some(viewer) if row.owner_id.as_ref() != Some(&viewer.id) => {
            accepted_collaborator(db, &row.id, &viewer.id)
                .await?
                .is_some()
        }
        _ => false,
    };
    let can_maintain = maintains(db, &row.id, viewer).await?;
    let delete_at = if can_maintain {
        settings_deletion::deletion_due(db, &row.id).await?
    } else {
        None
    };
    Ok(Some(ProjectHeader {
        leavable_id: collaborates.then(|| row.id.to_string()),
        can_maintain,
        delete_at,
        has_wiki: subprojects::wiki(db, &row).await?.is_some(),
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

/// The ID of [`governing`]`(project)`, which needs no query.
pub fn governing_id(project: &project::Model) -> &ProjectId {
    project.parent_id.as_ref().unwrap_or(&project.id)
}

/// The project whose owner, collaborators, and merge rules hold for `project`: the parent of a
/// subproject, as it is now, else `project` itself.
pub async fn governing<'a, C: ConnectionTrait>(
    db: &C,
    project: &'a project::Model,
) -> Result<Cow<'a, project::Model>, DbErr> {
    let id = governing_id(project);
    if *id == project.id {
        return Ok(Cow::Borrowed(project));
    }
    let parent = project::Entity::find_by_id(id.clone()).one(db).await?;
    parent
        .map(Cow::Owned)
        .ok_or_else(|| DbErr::RecordNotFound(format!("the parent of {} has no row", project.path)))
}

/// What a project requires of merges and of direct moves of its trunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeRules {
    /// The role a merge needs.
    pub role: ProjectRole,
    pub approvals_required: i32,
    pub checks_pass: bool,
    pub changes_signed: bool,
    /// Signatures by this server count.
    pub server_signed: bool,
    pub no_conflicts: bool,
    /// Project admins may move trunk with a push.
    pub admin_push: bool,
}

impl MergeRules {
    /// Whether the server may write changes for the users of the project. It signs them itself,
    /// so it can't when changes must have the signature of a user. They are pushed then.
    pub fn web_commits(&self) -> bool {
        !self.changes_signed || self.server_signed
    }
}

/// The merge rules of `project`: the `trunk_merge_*` and `trunk_moved_by_admin_push` of the
/// project that governs it ([`governing`]). A wiki never requires checks: it may have no flake,
/// so the checks its parent requires could never pass.
pub async fn merge_rules<C: ConnectionTrait>(
    db: &C,
    project: &project::Model,
) -> Result<MergeRules, DbErr> {
    let governing = governing(db, project).await?;
    Ok(MergeRules {
        role: governing.trunk_merge_role,
        approvals_required: governing.trunk_merge_approvals_required,
        checks_pass: governing.trunk_merge_checks_pass && !is_wiki(&project.path),
        changes_signed: governing.trunk_merge_changes_signed,
        server_signed: governing.trunk_merge_server_signed,
        no_conflicts: governing.trunk_merge_no_conflicts,
        admin_push: governing.trunk_moved_by_admin_push,
    })
}

/// The collaborator roles that maintain a project.
const MAINTAINER_ROLES: [ProjectRole; 2] = [ProjectRole::Admin, ProjectRole::Maintainer];

/// Whether `user` maintains the project `project_id`: a server admin, the project's owner, or an
/// `admin` or `maintainer` collaborator whose invite is accepted, for a subproject those of its
/// parent. The one role check of RPCs, REST, and push.
pub async fn can_maintain<C: ConnectionTrait>(
    db: &C,
    project_id: &ProjectId,
    user: &user::Model,
) -> Result<bool, DbErr> {
    Ok(role_of(db, project_id, user)
        .await?
        .is_some_and(|role| role >= ProjectRole::Maintainer))
}

/// [`can_maintain`] for a viewer who may have no account.
pub async fn maintains<C: ConnectionTrait>(
    db: &C,
    project_id: &ProjectId,
    viewer: Option<&user::Model>,
) -> Result<bool, DbErr> {
    match viewer {
        Some(viewer) => can_maintain(db, project_id, viewer).await,
        None => Ok(false),
    }
}

/// Every user [`can_maintain`] accepts for `project`.
pub async fn maintainer_ids<C: ConnectionTrait>(
    db: &C,
    project: &project::Model,
) -> Result<HashSet<UserId>, DbErr> {
    let project = governing(db, project).await?;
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

/// Whether `user` is an admin of the project `project_id` ([`role_of`]). Direct protocol pushes to
/// the default bookmark need it (with [`MergeRules::admin_push`]).
pub async fn project_admin<C: ConnectionTrait>(
    db: &C,
    project_id: &ProjectId,
    user: &user::Model,
) -> Result<bool, DbErr> {
    Ok(role_of(db, project_id, user).await? == Some(ProjectRole::Admin))
}

/// Whether `user` may rename or move the project `project_id`: a server admin, or its owner, for
/// a subproject that of its parent. No collaborator may, whatever their role.
pub async fn can_move<C: ConnectionTrait>(
    db: &C,
    project_id: &ProjectId,
    user: &user::Model,
) -> Result<bool, DbErr> {
    if user.is_admin {
        return Ok(true);
    }
    let Some(project) = project::Entity::find_by_id(project_id.clone())
        .one(db)
        .await?
    else {
        return Ok(false);
    };
    Ok(governing(db, &project).await?.owner_id.as_ref() == Some(&user.id))
}

/// The role of `user` in the project `project_id`: `admin` for a server admin or the project's
/// owner, else the role of an accepted collaborator invite. A subproject has the owner and the
/// collaborators of its parent ([`governing`]).
pub async fn role_of<C: ConnectionTrait>(
    db: &C,
    project_id: &ProjectId,
    user: &user::Model,
) -> Result<Option<ProjectRole>, DbErr> {
    if user.is_admin {
        return Ok(Some(ProjectRole::Admin));
    }
    let Some(project) = project::Entity::find_by_id(project_id.clone())
        .one(db)
        .await?
    else {
        return Ok(None);
    };
    let project = governing(db, &project).await?;
    if project.owner_id.as_ref() == Some(&user.id) {
        return Ok(Some(ProjectRole::Admin));
    }
    let collaborator = accepted_collaborator(db, &project.id, &user.id).await?;
    Ok(collaborator.map(|collaborator| collaborator.role))
}

/// The collaborator row of `user` in the project `project_id`, which is no subproject, once they
/// accepted the invite.
async fn accepted_collaborator<C: ConnectionTrait>(
    db: &C,
    project_id: &ProjectId,
    user: &UserId,
) -> Result<Option<project_collaborator::Model>, DbErr> {
    project_collaborator::Entity::find()
        .filter(project_collaborator::Column::ProjectId.eq(project_id.clone()))
        .filter(project_collaborator::Column::UserId.eq(user.clone()))
        .filter(project_collaborator::Column::PendingInvite.eq(false))
        .one(db)
        .await
}

/// The [`project::Model`] of a [`pb::ProjectInfo`] record: no owner, the default merge policy
/// (`trunk_merge_*`), and no parent, which the caller sets for a subproject. It is private, as
/// storage doesn't know the visibility; the code that creates a project sets it.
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
        parent_id: None,
        path: info.path.clone(),
        name,
        description: info.description.clone(),
        default_bookmark: info.default_bookmark.clone(),
        visibility: ProjectVisibility::Private,
        trunk_merge_role: ProjectRole::Admin,
        trunk_merge_approvals_required: 1,
        // Merging with checks required needs a CI server; new projects opt in explicitly.
        trunk_merge_checks_pass: false,
        trunk_merge_changes_signed: false,
        trunk_merge_server_signed: true,
        trunk_merge_no_conflicts: true,
        trunk_moved_by_admin_push: true,
        pin_updates_manual_only: false,
        cache_dev_shells: true,
        op_seq: i64::try_from(info.op_seq).ok()?,
        proposals_op_seq: 0,
        created_at: DateTime::from_timestamp_millis(info.created_at_millis)?,
        updated_at: DateTime::from_timestamp_millis(updated_at_millis)?,
    })
}

/// Creates an ordinary project at `key` for `owner`, readable by members, with its record in
/// storage and its row, or neither.
pub async fn create(
    state: &AppState,
    key: &ProjectPath,
    request: pb::CreateProjectRequest,
    owner: &UserId,
) -> ApiResult<Arc<Project>> {
    let (state, key, owner) = (state.clone(), key.clone(), owner.clone());
    uninterrupted(async move {
        let mirror = async |project: &Project| {
            let mut row = new_row(project)?;
            row.owner_id = Some(owner);
            row.visibility = ProjectVisibility::Members;
            Ok(insert(&state, row).await?)
        };
        let undo = async |stored: &[(StorageProjectId, ProjectPath)]| {
            remove(&state, stored).await;
        };
        state.registry.create(&key, request, mirror, undo).await
    })
    .await
}

/// The row of the new project `project`, as [`from_info`] gives it.
pub fn new_row(project: &Project) -> ApiResult<project::Model> {
    from_info(&project.info(), project.config.created_at_millis)
        .ok_or_else(|| ApiError::internal(format!("project {} has a bad record", project.key)))
}

/// Edits or moves the project at `key`, with its subprojects and all their rows
/// ([`Registry::update`](crate::server::project::Registry::update)).
pub async fn update(
    state: &AppState,
    key: &ProjectPath,
    guard: ApiResult<Option<StorageProjectId>>,
    request: pb::UpdateProjectRequest,
) -> ApiResult<pb::ProjectInfo> {
    let (state, key) = (state.clone(), key.clone());
    uninterrupted(async move {
        let mirror = async |updated: &[(pb::ProjectInfo, i64)]| edit(&state, updated).await;
        state.registry.update(&key, guard, request, mirror).await
    })
    .await
}

/// Deletes the project `id`, with its subprojects and all their rows, if its scheduled deletion is
/// due at `now`, and returns what it deleted
/// ([`Registry::delete_due`](crate::server::project::Registry::delete_due)).
pub async fn delete_due(
    state: &AppState,
    id: StorageProjectId,
    now: i64,
) -> ApiResult<Vec<(StorageProjectId, ProjectPath)>> {
    let state = state.clone();
    uninterrupted(async move {
        let mut gone = Vec::new();
        let mirror = async |deleted: &[(StorageProjectId, ProjectPath)]| {
            gone = remove(&state, deleted).await;
        };
        let deleted = state.registry.delete_due(id, now, mirror).await;
        // They can be many gigabytes, so the registry is unlocked by now.
        remove_files(&state, gone).await;
        deleted
    })
    .await
}

/// Writes the row of a new project. The row of a subproject needs the row of its parent, also
/// in a table without the foreign key.
///
/// Another server process that starts right after the project is stored may have added the row
/// already ([`reconcile`]); it then gets the owner and the visibility of `row`. A row of another
/// project at this path is outdated, as storage gave the path to this one, so it lets go of it.
pub async fn insert(state: &AppState, row: project::Model) -> Result<(), DbErr> {
    #[cfg(test)]
    hooks::before_rows(&row.path).await;
    let txn = write_txn(state).await?;
    if let Some(parent) = &row.parent_id
        && project::Entity::find_by_id(parent.clone())
            .count(&txn)
            .await?
            == 0
    {
        return Err(DbErr::RecordNotFound(format!(
            "the parent of {} has no row",
            row.path
        )));
    }
    project::Entity::update_many()
        .col_expr(project::Column::Path, Expr::col(project::Column::Id))
        .filter(project::Column::Path.eq(row.path.as_str()))
        .filter(project::Column::Id.ne(row.id.clone()))
        .exec(&txn)
        .await?;
    match project::Entity::find_by_id(row.id.clone())
        .one(&txn)
        .await?
    {
        Some(stored) => {
            let mut active = stored.into_active_model();
            active.owner_id = Set(row.owner_id);
            active.visibility = Set(row.visibility);
            active.update(&txn).await?;
        }
        None => {
            row.into_active_model().reset_all().insert(&txn).await?;
        }
    }
    txn.commit().await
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

/// For each of `rows`, writes `merge` of the stored row of the same ID and it, all in one write
/// transaction. A missing row stays missing: a deleted project, or one the next startup catches
/// up.
async fn update_stored(
    state: &AppState,
    rows: Vec<project::Model>,
    mut merge: impl FnMut(project::Model, project::Model) -> Option<project::ActiveModel>,
) -> Result<(), DbErr> {
    let txn = write_txn(state).await?;
    for row in rows {
        if let Some(stored) = project::Entity::find_by_id(row.id.clone())
            .one(&txn)
            .await?
            && let Some(active) = merge(stored, row)
        {
            active.update(&txn).await?;
        }
    }
    txn.commit().await
}

/// Moves the row of a project forward to `row.op_seq` after a push; never backwards.
pub async fn advance(state: &AppState, row: project::Model) -> Result<(), DbErr> {
    update_stored(state, vec![row], |stored, row| {
        (stored.op_seq < row.op_seq).then(|| {
            let mut active = stored.into_active_model();
            active.op_seq = Set(row.op_seq);
            active.updated_at = Set(row.updated_at);
            active
        })
    })
    .await
}

/// Writes the paths, descriptions, and default bookmarks of the projects that
/// [`Registry::update`](crate::server::project::Registry::update) edited or moved together, all
/// or none of them. Their records are already committed, so a failure is only logged, and delays
/// the rows until the next start. A move also refreshes the pages of each project at both paths,
/// so that an open one says that the project isn't there any more, and those of the proposals
/// linked with theirs, which show their paths. Another trunk of a subproject refreshes the pages
/// of its parent, as the parent's wiki pages show it.
async fn edit(state: &AppState, updated: &[(pb::ProjectInfo, i64)]) {
    #[cfg(test)]
    hooks::before_rows(&updated[0].0.path).await;
    let rows = updated
        .iter()
        .filter_map(|(info, updated_at)| from_info(info, *updated_at))
        .collect();
    let mut moved = Vec::new();
    let mut touched = Vec::new();
    let written = update_stored(state, rows, |stored, row| {
        if stored.path != row.path {
            moved.push(stored.id.clone());
            touched.extend([stored.path.clone(), row.path.clone()]);
        } else if stored.parent_id.is_some() && stored.default_bookmark != row.default_bookmark {
            touched.push(stored.path.clone());
        }
        Some(merged(stored, row))
    });
    if let Err(err) = written.await {
        let paths: Vec<_> = updated.iter().map(|(info, _)| &info.path).collect();
        tracing::warn!(projects = ?paths, "the projects table missed an update: {err}");
        return;
    }
    if !moved.is_empty() {
        let linked = links::linked_projects(&state.db, &moved).await;
        links::touch_projects(state, linked).await;
    }
    for path in touched {
        state.live.touch(&path).await;
    }
}

/// `stored` with the storage-owned fields of `row`. It keeps `owner_id`, `parent_id`, a custom
/// `name` (unless the path changed or the name is empty), `visibility`, and `trunk_merge_*`, and
/// advances `op_seq` (with `updated_at`) only forward.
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

/// Deletes the rows of the projects `deleted`, which storage deleted together: a project and its
/// subprojects. Gives the projects whose files are left to delete ([`remove_files`]). A subproject row
/// that missed its own deletion goes with its parent too, also in a table without the foreign key that
/// cascades. The records are already gone, so a failure is only logged, and delays the deletion until
/// the next start; until then the pages of the parent leave the row out ([`subprojects::family`]).
/// Those pages refresh, and so do the ones of the proposals that were linked with theirs.
pub async fn remove(
    state: &AppState,
    deleted: &[(StorageProjectId, ProjectPath)],
) -> Vec<ProjectId> {
    #[cfg(test)]
    if let Some((_, path)) = deleted.first() {
        hooks::before_rows(path.as_str()).await;
    }
    let mut ids: Vec<ProjectId> = deleted
        .iter()
        .map(|(id, _)| ProjectId::from_uuid(id.uuid()))
        .collect();
    let children = project::Entity::find()
        .select_only()
        .column(project::Column::Id)
        .filter(project::Column::ParentId.is_in(ids.clone()))
        .filter(project::Column::Id.is_not_in(ids.clone()))
        .into_tuple::<ProjectId>()
        .all(&state.db)
        .await;
    match children {
        Ok(children) => ids.extend(children),
        Err(err) => tracing::warn!(projects = ?ids, "could not list the subprojects: {err}"),
    }
    // The links go with the rows.
    let linked = links::linked_projects(&state.db, &ids).await;
    let removed = project::Entity::delete_many()
        .filter(
            Condition::any()
                .add(project::Column::Id.is_in(ids.clone()))
                .add(project::Column::ParentId.is_in(ids.clone())),
        )
        .exec(&state.db)
        .await;
    match removed {
        Ok(_) => links::touch_projects(state, linked).await,
        Err(err) => tracing::warn!(projects = ?ids, "the projects table missed a delete: {err}"),
    }
    for (_, path) in deleted {
        state.live.touch(path.as_str()).await;
    }
    ids
}

/// Deletes the files ([`project_data`]) of the projects `ids`, which storage has deleted already, so
/// also of those whose rows are still there.
async fn remove_files(state: &AppState, ids: Vec<ProjectId>) {
    if ids.is_empty() {
        return;
    }
    let data_dir = state.data_dir.clone();
    let files = tokio::task::spawn_blocking(move || {
        for id in ids {
            if let Err(err) = project_data::remove(&data_dir, &id) {
                tracing::warn!(
                    project = id.as_str(),
                    "could not delete the files of a project: {err:#}"
                );
            }
        }
    });
    if let Err(err) = files.await {
        tracing::warn!("could not delete the files of deleted projects: {err}");
    }
}

/// Test hooks of the changes of projects.
#[cfg(test)]
pub mod hooks {
    use std::sync::LazyLock;

    use crate::server::proposals::merge::hooks::{Hooks, run};

    /// Runs between the storage write of a creation, an edit, a move, or a deletion, and its rows.
    /// The key is the path of the project, after a move the new one.
    pub static BEFORE_ROWS: Hooks<()> = LazyLock::new(Default::default);

    pub(super) async fn before_rows(path: &str) {
        run(&BEFORE_ROWS, path).await;
    }
}

/// The owner of a project whose row a stop during its creation lost: the user under whose name it is,
/// so that they can open and delete it. A user who came later is somebody else with the same name.
/// `None` for a subproject, which has the owner of its parent.
async fn lost_owner(
    db: &impl ConnectionTrait,
    row: &project::Model,
) -> Result<Option<UserId>, DbErr> {
    if row.parent_id.is_some() {
        return Ok(None);
    }
    let name = row.path.split('/').next().unwrap_or_default();
    let owner = user::Entity::find()
        .filter(user::Column::Username.eq(name))
        .filter(user::Column::CreatedAt.lte(row.created_at))
        .one(db)
        .await?;
    Ok(owner.map(|owner| owner.id))
}

/// Reconciles the SeaORM `projects` table with every project stored in `state.registry`: it
/// inserts missing rows, brings paths, `parent_id`, and the other storage-owned fields up to
/// date, and deletes the rows of projects that storage no longer has.
///
/// That repairs what a stop between a storage write and its rows leaves behind: the missing row
/// of a new project or subproject, the old paths of a moved project and its subprojects, and the
/// rows of a deleted project and its subprojects. A project without a row is private, and belongs to
/// the user it is named after ([`lost_owner`]).
pub async fn reconcile(state: &AppState) -> anyhow::Result<()> {
    let mut rows: Vec<project::Model> = Vec::new();
    // The ID of each stored path. The listing has a parent before its subprojects.
    let mut ids: HashMap<String, ProjectId> = HashMap::new();
    let mut kept: HashSet<ProjectId> = HashSet::new();
    let mut after = String::new();
    let storage = state.registry.storage();
    loop {
        let (page, next) = state
            .registry
            .list(Listing::WithSubprojects, "", &after, 1000)
            .await?;
        for info in &page {
            let id = StorageProjectId::from_bytes(&info.project_id)
                .ok_or_else(|| anyhow::anyhow!("project {} has a bad project_id", info.path))?;
            let updated_at = storage
                .latest_op(id)
                .await?
                .map_or(info.created_at_millis, |op| op.timestamp_millis);
            let Some(mut row) = from_info(info, updated_at) else {
                continue;
            };
            kept.insert(row.id.clone());
            if let Some((parent, _)) = split_subproject_path(&row.path) {
                row.parent_id = ids.get(parent).cloned();
                if row.parent_id.is_none() {
                    // Only a server version from before subprojects can leave one behind. Without
                    // a parent it gets no row, and a row it still has keeps its proposals.
                    tracing::error!(project = %row.path, "a stored subproject has no parent");
                    continue;
                }
            }
            ids.insert(row.path.clone(), row.id.clone());
            rows.push(row);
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

    // A row that missed an update or a deletion may hold a path that another project has by now,
    // or name a wrong parent. Clear both first, so that no write below runs into a taken path,
    // and deleting a row cascades to no subproject of another project.
    let outdated: Vec<ProjectId> = rows
        .iter()
        .filter(|row| {
            stored
                .get(&row.id)
                .is_some_and(|old| old.path != row.path || old.parent_id != row.parent_id)
        })
        .map(|row| row.id.clone())
        .collect();
    if !outdated.is_empty() {
        project::Entity::update_many()
            .col_expr(project::Column::Path, Expr::col(project::Column::Id))
            .col_expr(
                project::Column::ParentId,
                Expr::value(Option::<ProjectId>::None),
            )
            .filter(project::Column::Id.is_in(outdated))
            .exec(&txn)
            .await?;
    }
    let deleted: Vec<ProjectId> = stored
        .keys()
        .filter(|id| !kept.contains(id))
        .cloned()
        .collect();
    if !deleted.is_empty() {
        project::Entity::delete_many()
            .filter(project::Column::Id.is_in(deleted))
            .exec(&txn)
            .await?;
    }

    for row in rows {
        let Some(old) = stored.remove(&row.id) else {
            let owner_id = lost_owner(&txn, &row).await?;
            let row = project::Model { owner_id, ..row };
            row.into_active_model().reset_all().insert(&txn).await?;
            continue;
        };
        if old.path != row.path
            || old.parent_id != row.parent_id
            || old.name.is_empty()
            || old.description != row.description
            || old.default_bookmark != row.default_bookmark
            || old.created_at != row.created_at
            || old.op_seq < row.op_seq
        {
            let created_at = row.created_at;
            let parent_id = row.parent_id.clone();
            let mut active = merged(old, row);
            active.created_at = Set(created_at);
            active.parent_id = Set(parent_id);
            active.update(&txn).await?;
        }
    }

    txn.commit().await?;
    Ok(())
}
