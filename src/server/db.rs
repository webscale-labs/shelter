//! SeaORM database connection wrapper, schema synchronization, and shared query helpers.

use sea_orm::sea_query::{Index, Table};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, DbErr, EntityTrait, QueryFilter, QueryOrder,
    SqlxSqliteConnector, Statement, TransactionTrait,
};
use treat::assets::sqlx::SqlitePool;

use crate::server::entities::{
    issue, issue_assignee, issue_type, issue_type_form_field, issue_type_label, issue_upvote,
    label, project, project_collaborator, proposal, proposal_change_review, proposal_diff_comment,
    proposal_diff_thread, proposal_event, proposal_file_view, proposal_issue, proposal_merge_group,
    proposal_review, proposal_review_commit, proposal_revision, server_invite, thread_comment,
    thread_comment_revision, user, work_item, work_item_label,
};
use crate::server::enums::WorkItemKind;
use crate::server::typeid::ProjectId;

/// Wraps Shelter's existing SQLite pool (shared with Treat Assets and VCS storage) as a
/// SeaORM [`DatabaseConnection`].
pub fn connect_sqlite(pool: SqlitePool) -> DatabaseConnection {
    SqlxSqliteConnector::from_sqlx_sqlite_pool(pool)
}

/// Synchronizes all 26 Shelter SeaORM entities against `db` in topological order without touching
/// `shelter_*` or `treat_assets_*` tables, after dropping the legacy proposal tables (see
/// [`drop_legacy_proposals`]).
pub async fn sync_schema(db: &DatabaseConnection) -> Result<(), DbErr> {
    drop_legacy_proposals(db).await?;
    db.get_schema_builder()
        .register(user::Entity)
        .register(server_invite::Entity)
        .register(project::Entity)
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
        .register(proposal_diff_thread::Entity)
        .register(proposal_diff_comment::Entity)
        .register(proposal_file_view::Entity)
        .register(proposal_change_review::Entity)
        .register(proposal_revision::Entity)
        .register(proposal_event::Entity)
        .sync(db)
        .await?;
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
    Ok(())
}

/// Drops the proposal tables of the first proposal schema (`proposals.from_bookmark`), which
/// `sync` cannot migrate, together with the work items of their proposals (whose comments and
/// label links cascade). Runs only while the legacy `from_bookmark` column exists; remove it once
/// deployed databases have run it.
async fn drop_legacy_proposals(db: &DatabaseConnection) -> Result<(), DbErr> {
    let probe = Statement::from_string(
        db.get_database_backend(),
        "SELECT from_bookmark FROM proposals LIMIT 0",
    );
    if db.query_all_raw(probe).await.is_err() {
        return Ok(());
    }
    let txn = db.begin().await?;
    txn.execute(Table::drop().table(proposal_issue::Entity).if_exists())
        .await?;
    txn.execute(Table::drop().table(proposal_review::Entity).if_exists())
        .await?;
    txn.execute(Table::drop().table(proposal::Entity).if_exists())
        .await?;
    work_item::Entity::delete_many()
        .filter(work_item::Column::Kind.eq(WorkItemKind::Proposal))
        .exec(&txn)
        .await?;
    txn.commit().await
}

/// Allocates the next project-local `scoped_id` (`#1`, `#2`, ...) for `project_id`.
///
/// Call inside a database transaction when inserting a new [`work_item::Model`] alongside its
/// [`issue::Model`] or [`proposal::Model`].
pub async fn next_work_item_scoped_id<C: ConnectionTrait>(
    db: &C,
    project_id: &ProjectId,
) -> Result<i32, DbErr> {
    let latest = work_item::Entity::find()
        .filter(work_item::Column::ProjectId.eq(project_id.clone()))
        .order_by_desc(work_item::Column::ScopedId)
        .one(db)
        .await?;
    match latest {
        Some(item) => item
            .scoped_id
            .checked_add(1)
            .ok_or_else(|| DbErr::Custom("work item scoped_id overflow".to_owned())),
        None => Ok(1),
    }
}
