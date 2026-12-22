//! SeaORM database connection wrapper, schema synchronization, and shared query helpers.

use sea_orm::sea_query::Index;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr, FromQueryResult, SqlxSqliteConnector};
use treat::assets::sqlx::SqlitePool;

use crate::server::entities::{
    issue, issue_assignee, issue_type, issue_type_form_field, issue_type_label, issue_upvote,
    label, project, project_collaborator, proposal, proposal_change_review, proposal_diff_comment,
    proposal_diff_thread, proposal_event, proposal_file_view, proposal_issue, proposal_link,
    proposal_merge_group, proposal_review, proposal_review_commit, proposal_revision, release,
    server_invite, server_signature, server_signing_key, signing_key, thread_comment,
    thread_comment_revision, user, work_item, work_item_label,
};
use crate::server::query::statement;
use crate::server::typeid::ProjectId;

/// Wraps Shelter's existing SQLite pool (shared with Treat Assets and VCS storage) as a
/// SeaORM [`DatabaseConnection`].
pub fn connect_sqlite(pool: SqlitePool) -> DatabaseConnection {
    SqlxSqliteConnector::from_sqlx_sqlite_pool(pool)
}

/// Synchronizes Shelter's SeaORM entities against `db` in topological order without touching
/// `shelter_*` or `treat_assets_*` tables.
pub async fn sync_schema(db: &DatabaseConnection) -> Result<(), DbErr> {
    db.get_schema_builder()
        .register(user::Entity)
        .register(server_invite::Entity)
        .register(signing_key::Entity)
        .register(server_signing_key::Entity)
        .register(project::Entity)
        .register(server_signature::Entity)
        .register(project_collaborator::Entity)
        .register(work_item::Entity)
        .register(label::Entity)
        .register(work_item_label::Entity)
        .register(thread_comment::Entity)
        .register(thread_comment_revision::Entity)
        .register(issue_type::Entity)
        .register(issue_type_label::Entity)
        .register(issue_type_form_field::Entity)
        .register(issue::Entity)
        .register(issue_upvote::Entity)
        .register(issue_assignee::Entity)
        .register(proposal::Entity)
        .register(proposal_merge_group::Entity)
        .register(proposal_review::Entity)
        .register(proposal_review_commit::Entity)
        .register(proposal_issue::Entity)
        .register(proposal_link::Entity)
        .register(proposal_diff_thread::Entity)
        .register(proposal_diff_comment::Entity)
        .register(proposal_file_view::Entity)
        .register(proposal_change_review::Entity)
        .register(proposal_revision::Entity)
        .register(release::Entity)
        .register(proposal_event::Entity)
        .sync(db)
        .await?;
    crate::server::ci::sync_schema(db).await?;
    // `#[sea_orm::model]` only declares single-column indexes; sync leaves non-unique indexes it
    // does not know about in place.
    db.execute(
        Index::create()
            .name("idx-proposal_diff_threads-proposal_change")
            .table(proposal_diff_thread::Entity)
            .col(proposal_diff_thread::Column::ProposalId)
            .col(proposal_diff_thread::Column::ChangeId)
            .if_not_exists(),
    )
    .await?;
    // Project-local work item numbers come from a persistent sequence, so a deleted issue or
    // proposal never frees its number for reuse. See [`next_work_item_scoped_id`].
    db.execute_raw(statement(
        "CREATE TABLE IF NOT EXISTS work_item_numbers (
             project_id TEXT PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
             last_id INTEGER NOT NULL
         ) WITHOUT ROWID",
        [],
    ))
    .await?;
    db.execute_raw(statement(
        "INSERT INTO work_item_numbers (project_id, last_id)
         SELECT project_id, max(scoped_id) FROM work_items GROUP BY project_id
         ON CONFLICT(project_id) DO UPDATE SET last_id = max(last_id, excluded.last_id)",
        [],
    ))
    .await?;
    Ok(())
}

/// Allocates the next project-local `scoped_id` (`#1`, `#2`, ...) for `project_id`.
///
/// The number is the larger of the project's highest existing number and its persistent
/// sequence, plus one, and the sequence is then advanced to it. Inserting the sequence row
/// first also takes SQLite's write lock, so two contributors cannot reserve the same number.
/// A deleted work item keeps its number out of circulation, and projects predating the
/// sequence adopt their highest existing number on the next allocation.
///
/// Call inside a database transaction when inserting a new [`work_item::Model`] alongside its
/// [`issue::Model`] or [`proposal::Model`].
pub async fn next_work_item_scoped_id<C: ConnectionTrait>(
    db: &C,
    project_id: &ProjectId,
) -> Result<i32, DbErr> {
    #[derive(FromQueryResult)]
    struct Number {
        last_id: i64,
    }
    Number::find_by_statement(statement(
        "INSERT INTO work_item_numbers (project_id, last_id)
         SELECT ?, coalesce(max(scoped_id), 0) + 1 FROM work_items WHERE project_id = ?
         ON CONFLICT(project_id) DO UPDATE SET last_id = max(last_id, (
             SELECT coalesce(max(scoped_id), 0) FROM work_items WHERE project_id = ?)) + 1
         RETURNING last_id",
        [
            project_id.as_str().into(),
            project_id.as_str().into(),
            project_id.as_str().into(),
        ],
    ))
    .one(db)
    .await?
    .ok_or_else(|| DbErr::Custom("work item scoped_id not allocated".to_owned()))
    .and_then(|row| {
        i32::try_from(row.last_id)
            .map_err(|_| DbErr::Custom("work item scoped_id overflow".to_owned()))
    })
}
