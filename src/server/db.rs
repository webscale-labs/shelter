//! SeaORM database connection wrapper, schema synchronization, and shared query helpers.

use sea_orm::sea_query::Index;
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DbErr, FromQueryResult, SqliteTransactionMode,
    SqlxSqliteConnector, TransactionOptions, TransactionTrait,
};
use treat::assets::sqlx::SqlitePool;

use crate::server::ci_effects::immediate;
use crate::server::entities::{
    issue, issue_assignee, issue_type, issue_type_form_field, issue_type_label, issue_upvote,
    label, listed_admin, project, project_collaborator, project_deploy_setting, project_fetch_host,
    project_input_grant, project_secret, project_ssh_ca_key, proposal, proposal_approval,
    proposal_change_review, proposal_diff_comment, proposal_diff_thread, proposal_event,
    proposal_file_view, proposal_issue, proposal_landed_commit, proposal_link,
    proposal_merge_group, proposal_review, proposal_review_commit, proposal_revision, release,
    release_subproject_pin, secret_audit_event, server_invite, server_signature,
    server_signing_key, signing_key, thread_comment, user, work_item, work_item_label,
};
use crate::server::query::statement;
use crate::server::typeid::{ProjectId, WorkItemId};

/// Wraps Shelter's existing SQLite pool (shared with Treat Assets and VCS storage) as a
/// SeaORM [`DatabaseConnection`].
pub fn connect_sqlite(pool: SqlitePool) -> DatabaseConnection {
    SqlxSqliteConnector::from_sqlx_sqlite_pool(pool)
}

/// Rebuilds `table` in the form of `ddl`, a `CREATE TABLE IF NOT EXISTS` whose `id` is
/// `AUTOINCREMENT`, with those of `columns` that it already has. SQLite can change neither a
/// constraint nor how IDs are given out. No later row gets an ID that the table ever had, as far as
/// that is known, or that one of the columns in `seen` (a table that may not exist, and its column)
/// still names.
pub(super) async fn rebuild_table(
    db: &DatabaseConnection,
    table: &str,
    ddl: &str,
    columns: &[&str],
    seen: &[(&str, &str)],
) -> Result<(), DbErr> {
    let txn = db.begin_with_options(immediate()).await?;
    let number = async |sql: &str, value: &str| -> Result<i64, DbErr> {
        let row = txn.query_one_raw(statement(sql, [value.into()])).await?;
        let number = row.map(|row| row.try_get_by_index::<Option<i64>>(0));
        Ok(number.transpose()?.flatten().unwrap_or(0))
    };
    let mut kept = Vec::new();
    for column in columns {
        let sql = format!("SELECT count(*) FROM pragma_table_info('{table}') WHERE name = ?");
        if number(&sql, column).await? > 0 {
            kept.push(*column);
        }
    }
    let kept = kept.join(", ");
    let next = format!("{table}_v2");
    let create = ddl.replacen(
        &format!("CREATE TABLE IF NOT EXISTS {table} "),
        &format!("CREATE TABLE {next} "),
        1,
    );
    for sql in [&format!("DROP TABLE IF EXISTS {next}"), &create] {
        txn.execute_raw(statement(sql, [])).await?;
    }
    // `sqlite_sequence` exists from the first table on that is `AUTOINCREMENT`.
    let mut last = number("SELECT seq FROM sqlite_sequence WHERE name = ?", table).await?;
    for (table, column) in [(table, "id")].iter().chain(seen) {
        let exists = "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?";
        if number(exists, table).await? > 0 {
            let max = format!("SELECT max({column}) FROM {table} WHERE ? <> ''");
            last = last.max(number(&max, table).await?);
        }
    }
    for sql in [
        &format!("INSERT INTO {next} ({kept}) SELECT {kept} FROM {table}"),
        &format!("DROP TABLE {table}"),
        &format!("ALTER TABLE {next} RENAME TO {table}"),
    ] {
        txn.execute_raw(statement(sql, [])).await?;
    }
    txn.execute_raw(statement(
        "DELETE FROM sqlite_sequence WHERE name = ?",
        [table.into()],
    ))
    .await?;
    txn.execute_raw(statement(
        "INSERT INTO sqlite_sequence (name, seq) VALUES (?, ?)",
        [table.into(), last.into()],
    ))
    .await?;
    txn.commit().await
}

/// The statement that made `table`, or nothing without it.
pub(super) async fn table_sql(db: &DatabaseConnection, table: &str) -> Result<String, DbErr> {
    let row = db
        .query_one_raw(statement(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?",
            [table.into()],
        ))
        .await?;
    let sql = row.map(|row| row.try_get_by_index(0)).transpose()?;
    Ok(sql.unwrap_or_default())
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
    crate::server::ci::sync_schema(db).await?;
    // Findings that were stored per commit; reports scan the closures anew.
    db.execute_unprepared("DROP TABLE IF EXISTS shelter_cve_reports")
        .await?;
    crate::server::ci_runners::sync_schema(db).await?;
    crate::server::ci_schedules::sync_schema(db).await?;
    crate::server::ci_scratch::sync_schema(db).await?;
    crate::server::ci_debug::sync_schema(db).await?;
    crate::server::ci_repro::sync_schema(db).await?;
    crate::server::scip_index::sync_schema(db).await?;
    crate::server::lock_update::sync_schema(db).await?;
    crate::server::nix_ecosystem::sync_schema(db).await?;
    crate::server::proposals::pins::sync_schema(db).await?;
    crate::server::ci_bisect::sync_schema(db).await?;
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
    // A page of a conversation reads the last rows, whose texts come before their time.
    for (table, column) in [
        ("thread_comments", "work_item_id"),
        ("proposal_reviews", "proposal_id"),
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
    share_work_item_numbers(db).await
}

/// Brings `work_item_numbers` up to date with the work items: one sequence for each project and
/// its subprojects, in the row of the project.
///
/// A database from before the shared sequence can have a row for a subproject, and work items of
/// it with numbers that the parent uses too. The row goes into the parent's, and those work items
/// get new numbers, since `#N` names one work item of the family. A renumbered anonymous proposal
/// keeps its ref, which `proposals.source_ref` names.
async fn share_work_item_numbers(db: &DatabaseConnection) -> Result<(), DbErr> {
    #[derive(FromQueryResult)]
    struct Taken {
        id: WorkItemId,
        project_id: ProjectId,
        path: String,
        scoped_id: i32,
    }
    let txn = db
        .begin_with_options(TransactionOptions {
            sqlite_transaction_mode: Some(SqliteTransactionMode::Immediate),
            ..Default::default()
        })
        .await?;
    txn.execute_raw(statement(
        "INSERT INTO work_item_numbers (project_id, last_id)
         SELECT coalesce(p.parent_id, p.id), max(n.last_id) FROM (
             SELECT project_id, max(scoped_id) AS last_id FROM work_items GROUP BY project_id
             UNION ALL SELECT project_id, last_id FROM work_item_numbers
         ) n JOIN projects p ON p.id = n.project_id GROUP BY 1
         ON CONFLICT(project_id) DO UPDATE SET last_id = max(last_id, excluded.last_id)",
        [],
    ))
    .await?;
    txn.execute_raw(statement(
        "DELETE FROM work_item_numbers
         WHERE project_id IN (SELECT id FROM projects WHERE parent_id IS NOT NULL)",
        [],
    ))
    .await?;
    let taken = Taken::find_by_statement(statement(
        "SELECT w.id, w.project_id, p.path, w.scoped_id FROM projects p
         JOIN work_items w ON w.project_id = p.id
         JOIN work_items o ON o.project_id = p.parent_id AND o.scoped_id = w.scoped_id
         ORDER BY p.path, w.scoped_id",
        [],
    ))
    .all(&txn)
    .await?;
    for item in taken {
        let number = next_work_item_scoped_id(&txn, &item.project_id).await?;
        tracing::warn!(
            project = item.path,
            "renumbered #{} to #{number}, since the parent project has a #{0} too",
            item.scoped_id
        );
        txn.execute_raw(statement(
            "UPDATE work_items SET scoped_id = ? WHERE id = ?",
            [number.into(), item.id.as_str().into()],
        ))
        .await?;
    }
    txn.commit().await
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
