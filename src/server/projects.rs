//! The live table of the hosted projects, which the home page shows and keeps current.
//!
//! The records in [`Storage`](crate::server::storage::Storage) stay the source of truth. This
//! table mirrors them for browsers: the server inserts a row when a project is created, moves it
//! forward after each push, edits it when the project is edited or moved, and deletes it with
//! the project. Every start reconciles the table with the records, so a crash between a record
//! and its row only delays the row.

use std::collections::HashMap;

use chrono::DateTime;
use chrono::Utc;
use shelter_proto::pb;
use treat::RequestContext;
use treat::identity::Actor;
use treat::identity::Identify;
use treat::identity::Identity;
use treat::identity::System;
use treat::live::Allowed;
use treat::live::BuildError;
use treat::live::Commit;
use treat::live::CommitError;
use treat::live::Live;
use treat::live::LiveService;
use treat::live::ReadTx;
use treat::live::Requested;
use treat::live::ScopeResolver;
use treat::live::Sqlite;
use treat::schema;
use uuid::Uuid;

use crate::AppState;
use crate::server::storage::ProjectId;
use crate::server::storage::Storage;

/// The scope of every row: the server has no access control yet, so everyone reads every
/// project.
const PUBLIC: &str = "public";

/// A hosted project, as the home page lists it. Only the server writes these rows.
#[schema(table = "projects", scope = "public")]
pub struct Project {
    /// The project's `project_id`.
    pub id: Uuid,
    /// `owner[/group…]/name`.
    #[table(index)]
    pub path: String,
    pub description: String,
    /// The bookmark that clones check out.
    pub default_bookmark: String,
    pub created_at: DateTime<Utc>,
    /// The sequence number of the latest server operation.
    pub op_seq: i64,
    /// When the latest server operation was written.
    pub updated_at: DateTime<Utc>,
}

impl Project {
    /// The row of a project whose latest operation was written at `updated_at_millis`.
    pub fn new(info: &pb::ProjectInfo, updated_at_millis: i64) -> Option<Self> {
        Some(Self {
            id: ProjectId::from_bytes(&info.project_id)?.uuid(),
            path: info.path.clone(),
            description: info.description.clone(),
            default_bookmark: info.default_bookmark.clone(),
            created_at: DateTime::from_timestamp_millis(info.created_at_millis)?,
            op_seq: i64::try_from(info.op_seq).ok()?,
            updated_at: DateTime::from_timestamp_millis(updated_at_millis)?,
        })
    }
}

/// Every project, by path, for the home page.
#[treat::rpc]
pub async fn all_projects(state: &AppState) -> treat::Result<Live<Project>> {
    let query = Project::query().order_by(Project::PATH.asc());
    state.live.public().live(&query).await
}

/// Builds the live service of the table on the database of `storage`. Each `migrate` keeps the
/// system actor in the state and brings the table up to date with the records.
pub fn live_service(storage: &Storage) -> Result<LiveService, BuildError> {
    LiveService::builder(Sqlite::new(storage.pool().clone()))
        .identify(Anonymous)
        .resolver(Everyone)
        .setup(|state: AppState, system: System| async move {
            let _ = state.system.set(system);
            let mut rows = Vec::new();
            let mut after = String::new();
            loop {
                let (page, next) = state.registry.list("", &after, 1000).await?;
                for info in &page {
                    let id = ProjectId::from_bytes(&info.project_id)
                        .ok_or_else(|| format!("project {} has a bad project_id", info.path))?;
                    let storage = state.registry.storage();
                    let updated_at = storage
                        .latest_op(id)
                        .await?
                        .map_or(info.created_at_millis, |op| op.timestamp_millis);
                    rows.extend(Project::new(info, updated_at));
                }
                if next.is_empty() {
                    break;
                }
                after = next;
            }
            reconcile(&state, rows)
                .await
                .map_err(|err| format!("the projects table could not catch up: {err}"))?;
            Ok(())
        })
        .build()
}

/// Runs `change` as a commit of the system actor.
async fn write(
    state: &AppState,
    change: impl AsyncFnOnce(&mut Commit) -> treat::Result<()>,
) -> Result<(), CommitError<treat::Error>> {
    let Some(system) = state.system.get().copied() else {
        return Err(CommitError::Unmigrated);
    };
    state
        .live
        .commit(state, &Actor::System(system), None, change)
        .await?;
    Ok(())
}

/// Inserts the row of a new project.
pub async fn insert(state: &AppState, row: Project) -> Result<(), CommitError<treat::Error>> {
    write(state, async move |commit: &mut Commit| -> treat::Result<()> {
        commit.insert(row);
        Ok(())
    })
    .await
}

/// Moves the row of a project forward to the operation of `row` after a push. A row never moves
/// back, so concurrent pushes may record in any order, and a missing row (a deleted project, or
/// one the next start catches up) stays missing. Only `op_seq` and `updated_at` change: `row`
/// may come from a request that started before an edit or a move.
pub async fn advance(state: &AppState, row: Project) -> Result<(), CommitError<treat::Error>> {
    write(state, async move |commit: &mut Commit| -> treat::Result<()> {
        let query = Project::query().filter(Project::ID.eq(row.id));
        let stored = commit.tx().read(&query).await?;
        if stored.iter().any(|stored| stored.op_seq < row.op_seq) {
            commit
                .update::<Project>(row.id)
                .set(Project::OP_SEQ, row.op_seq)
                .set(Project::UPDATED_AT, row.updated_at);
        }
        Ok(())
    })
    .await
}

/// Writes the path, description and default bookmark of an edited or moved project, and moves
/// the row forward to the operation that recorded the change (never back). A missing row stays
/// missing until the next start.
pub async fn edit(state: &AppState, row: Project) -> Result<(), CommitError<treat::Error>> {
    write(state, async move |commit: &mut Commit| -> treat::Result<()> {
        let query = Project::query().filter(Project::ID.eq(row.id));
        let Some(stored) = commit.tx().read(&query).await?.into_iter().next() else {
            return Ok(());
        };
        let mut update = commit.update::<Project>(row.id);
        update
            .set(Project::PATH, row.path)
            .set(Project::DESCRIPTION, row.description)
            .set(Project::DEFAULT_BOOKMARK, row.default_bookmark);
        if stored.op_seq < row.op_seq {
            update
                .set(Project::OP_SEQ, row.op_seq)
                .set(Project::UPDATED_AT, row.updated_at);
        }
        Ok(())
    })
    .await
}

/// Deletes the row of a deleted project.
pub async fn remove(state: &AppState, id: ProjectId) -> Result<(), CommitError<treat::Error>> {
    write(state, async move |commit: &mut Commit| -> treat::Result<()> {
        commit.delete::<Project>(id.uuid());
        Ok(())
    })
    .await
}

/// Makes the table match `rows`, the rows of every record: inserts the missing rows, updates the
/// rows whose columns differ (except that `op_seq` never moves back), and deletes the rows
/// without a record.
async fn reconcile(state: &AppState, rows: Vec<Project>) -> Result<(), CommitError<treat::Error>> {
    write(state, async move |commit: &mut Commit| -> treat::Result<()> {
        let mut stored: HashMap<Uuid, Project> = commit
            .tx()
            .read(&Project::query())
            .await?
            .into_iter()
            .map(|row| (row.id, row))
            .collect();
        for row in rows {
            let Some(old) = stored.remove(&row.id) else {
                commit.insert(row);
                continue;
            };
            if old.path != row.path
                || old.description != row.description
                || old.default_bookmark != row.default_bookmark
                || old.created_at != row.created_at
                || old.op_seq < row.op_seq
            {
                let mut changes = commit.update::<Project>(row.id);
                changes
                    .set(Project::PATH, row.path)
                    .set(Project::DESCRIPTION, row.description)
                    .set(Project::DEFAULT_BOOKMARK, row.default_bookmark)
                    .set(Project::CREATED_AT, row.created_at);
                if old.op_seq < row.op_seq {
                    changes
                        .set(Project::OP_SEQ, row.op_seq)
                        .set(Project::UPDATED_AT, row.updated_at);
                }
            }
        }
        for id in stored.into_keys() {
            commit.delete::<Project>(id);
        }
        Ok(())
    })
    .await
}

/// Everyone reads every row.
struct Everyone;

impl ScopeResolver for Everyone {
    async fn allowed(
        &self,
        _actor: &Actor,
        _requested: &Requested,
        _tx: ReadTx<'_>,
    ) -> Result<Vec<Allowed>, treat::Error> {
        Ok(vec![Allowed::pattern(PUBLIC)])
    }
}

/// The server has no accounts, so every live request is anonymous.
struct Anonymous;

impl Identify for Anonymous {
    async fn identify(&self, _context: &RequestContext) -> treat::Result<Identity> {
        Ok(Identity::anonymous())
    }
}
