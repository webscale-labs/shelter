//! SeaORM database connection wrapper, schema synchronization, and shared query helpers.

use sea_orm::sea_query::Index;
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbErr, FromQueryResult,
    SqliteTransactionMode, SqlxSqliteConnector, TransactionOptions, TransactionTrait,
};
use treat::assets::sqlx::SqlitePool;

use crate::server::auth::ShelterUsers;
use crate::server::entities::{
    issue, issue_assignee, issue_type, issue_type_form_field, issue_type_label, issue_upvote,
    label, listed_admin, project, project_app_backup, project_app_data, project_app_host,
    project_app_secret, project_collaborator, project_deploy_setting, project_fetch_host,
    project_input_grant, project_secret, project_ssh_ca_key, proposal, proposal_approval,
    proposal_change_review, proposal_diff_comment, proposal_diff_thread, proposal_event,
    proposal_file_view, proposal_issue, proposal_landed_commit, proposal_link,
    proposal_merge_group, proposal_review, proposal_review_commit, proposal_revision, release,
    release_subproject_pin, secret_audit_event, server_invite, server_signature,
    server_signing_key, signing_key, thread_comment, user, work_item, work_item_label,
};
use crate::server::query::statement;
use crate::server::storage::Storage;
use crate::server::typeid::ProjectId;
use crate::server::{
    ci_automation, ci_bisect, ci_debug, ci_repro, ci_runners, ci_schedules, ci_scratch,
    ci_shelter_pins, lock_update, nix_ecosystem, proposals, scip_index, sites, tokens,
};

/// Wraps Shelter's existing SQLite pool (shared with Treat Assets and VCS storage) as a
/// SeaORM [`DatabaseConnection`].
pub fn connect_sqlite(pool: SqlitePool) -> DatabaseConnection {
    SqlxSqliteConnector::from_sqlx_sqlite_pool(pool)
}

/// The database of `storage` for a subcommand, with all tables, also those of Treat Auth, which the
/// queries about users and runners ask for bans: the server may never have run yet.
pub(crate) async fn for_command(storage: &Storage) -> anyhow::Result<DatabaseConnection> {
    let db = connect_sqlite(storage.pool().clone());
    sync_schema(&db).await?;
    treat_auth::Auth::<ShelterUsers>::migrate(storage.pool()).await?;
    Ok(db)
}

/// A transaction that takes SQLite's write lock up front, for all that read and then write: a deferred
/// one fails with `database is locked` instead of waiting when another writer commits between the two.
pub(crate) async fn write_txn(db: &DatabaseConnection) -> Result<DatabaseTransaction, DbErr> {
    db.begin_with_options(TransactionOptions {
        sqlite_transaction_mode: Some(SqliteTransactionMode::Immediate),
        ..Default::default()
    })
    .await
}

/// Synchronizes Shelter's SeaORM entities against `db` in topological order without touching
/// `shelter_*` or `treat_assets_*` tables.
pub async fn sync_schema(db: &DatabaseConnection) -> Result<(), DbErr> {
    db.get_schema_builder()
        .register(user::Entity)
        .register(server_invite::Entity)
        .register(listed_admin::Entity)
        .register(signing_key::Entity)
        .register(server_signing_key::Entity)
        .register(project::Entity)
        .register(server_signature::Entity)
        .register(project_collaborator::Entity)
        .register(project_deploy_setting::Entity)
        .register(project_fetch_host::Entity)
        .register(project_input_grant::Entity)
        .register(project_secret::Entity)
        .register(project_app_secret::Entity)
        .register(project_app_host::Entity)
        .register(project_app_data::Entity)
        .register(project_app_backup::Entity)
        .register(project_ssh_ca_key::Entity)
        .register(secret_audit_event::Entity)
        .register(work_item::Entity)
        .register(label::Entity)
        .register(work_item_label::Entity)
        .register(thread_comment::Entity)
        .register(issue_type::Entity)
        .register(issue_type_label::Entity)
        .register(issue_type_form_field::Entity)
        .register(issue::Entity)
        .register(issue_upvote::Entity)
        .register(issue_assignee::Entity)
        .register(proposal::Entity)
        .register(proposal_merge_group::Entity)
        .register(proposal_landed_commit::Entity)
        .register(proposal_review::Entity)
        .register(proposal_review_commit::Entity)
        .register(proposal_approval::Entity)
        .register(proposal_issue::Entity)
        .register(proposal_link::Entity)
        .register(proposal_diff_thread::Entity)
        .register(proposal_diff_comment::Entity)
        .register(proposal_file_view::Entity)
        .register(proposal_change_review::Entity)
        .register(proposal_revision::Entity)
        .register(release::Entity)
        .register(release_subproject_pin::Entity)
        .register(proposal_event::Entity)
        .sync(db)
        .await?;
    // The tables without an entity. Their foreign keys lead to tables of entities or of the same module.
    for tables in [
        ci_automation::SCHEMA,
        ci_shelter_pins::SCHEMA,
        ci_runners::SCHEMA,
        ci_schedules::SCHEMA,
        ci_scratch::SCHEMA,
        ci_debug::SCHEMA,
        ci_repro::SCHEMA,
        scip_index::SCHEMA,
        lock_update::schedule::SCHEMA,
        nix_ecosystem::SCHEMA,
        proposals::pins::SCHEMA,
        ci_bisect::SCHEMA,
        sites::SCHEMA,
        tokens::SCHEMA,
    ] {
        for sql in tables {
            db.execute_unprepared(sql).await?;
        }
    }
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
    // A page of a conversation reads the last rows, whose texts come before their time. So does the audit log, and
    // each start of an app looks for its row of the day.
    for (table, column) in [
        ("thread_comments", "work_item_id"),
        ("proposal_reviews", "proposal_id"),
        ("secret_audit_events", "project_id"),
    ] {
        db.execute_raw(statement(
            format!(
                "CREATE INDEX IF NOT EXISTS idx_{table}_page ON {table} ({column}, created_at, id)"
            ),
            [],
        ))
        .await?;
    }
    // The foreign keys of tables without an entity. A delete of the row that one names looks for the
    // rows with it.
    for (table, column) in [
        ("ci_bisect_runs", "created_by_user_id"),
        ("ci_cache_clears", "project_id"),
        ("ci_debug_sessions", "user_id"),
        ("ci_debug_snapshots", "project_id"),
        ("ci_debug_tokens", "created_by_user_id"),
        ("ci_input_approvals", "approved_by"),
        ("lock_update_schedules", "actor_user_id"),
        ("shelter_scip_packages", "target_project_id"),
        ("shelter_scratch_runs", "user_id"),
    ] {
        db.execute_raw(statement(
            format!("CREATE INDEX IF NOT EXISTS idx_{table}_{column} ON {table} ({column})"),
            [],
        ))
        .await?;
    }
    // Work item numbers come from a persistent sequence, so a deleted issue or proposal never
    // frees its number for reuse. See [`next_work_item_scoped_id`].
    db.execute_raw(statement(
        "CREATE TABLE IF NOT EXISTS work_item_numbers (
             project_id TEXT PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
             last_id INTEGER NOT NULL
         ) WITHOUT ROWID",
        [],
    ))
    .await?;
    Ok(())
}

/// Allocates the next `scoped_id` (`#1`, `#2`, ...) of a work item of `project_id`. A project
/// and its subprojects share one sequence, in the row of the project, so `#N` names one work item
/// of the family.
///
/// `UNIQUE (project_id, scoped_id)` holds in each project alone. What keeps a number unique in the
/// family is that every work item gets it here, in the transaction that inserts the item: this
/// one statement finds the family's row and advances it, which takes SQLite's write lock until
/// that transaction ends. So of two creations, in the project and in its wiki, the second one
/// sees the number of the first.
///
/// The number is the larger of the family's highest existing number and its persistent
/// sequence, plus one, and the sequence is then advanced to it. A deleted work item keeps its
/// number out of circulation.
///
/// Call inside a database transaction when inserting a new [`work_item::Model`] alongside its
/// [`issue::Model`] or [`proposal::Model`], before anything else reads in it.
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
         SELECT family.id, 1 + coalesce((
             SELECT max((SELECT max(w.scoped_id) FROM work_items w WHERE w.project_id = p.id))
             FROM projects p WHERE p.id = family.id OR p.parent_id = family.id), 0)
         FROM (SELECT coalesce(parent_id, id) AS id FROM projects WHERE id = ?) family WHERE true
         ON CONFLICT(project_id) DO UPDATE SET last_id = max(last_id + 1, excluded.last_id)
         RETURNING last_id",
        [project_id.as_str().into()],
    ))
    .one(db)
    .await?
    .ok_or_else(|| DbErr::Custom("work item scoped_id not allocated".to_owned()))
    .and_then(|row| {
        i32::try_from(row.last_id)
            .map_err(|_| DbErr::Custom("work item scoped_id overflow".to_owned()))
    })
}
