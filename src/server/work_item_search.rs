//! Project-scoped SQLite full-text projections of issues and proposals.

use std::sync::Arc;

use treat::assets::sqlx::{self, AssertSqlSafe, SqlitePool};
use treat::extract::Extract;
use treat::search::{
    Document, Hit, Query, SearchIndex, SearchService, SearchTx, SnippetPart, Weight,
};
use treat::sqlite::WriteQueue;

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::enums::WorkItemKind;
use crate::server::subprojects;
use crate::server::typeid::ProjectId;

const TITLE: &str = "title";
const BODY: &str = "body";
const BATCH_SIZE: i64 = 128;
const PALETTE_LIMIT: u32 = 5;

#[treat::schema]
pub struct PaletteMatch {
    pub kind: WorkItemKind,
    pub number: i32,
    pub title: String,
}

/// Quick navigation to indexed work items of the project at `path` and its subprojects. Empty for
/// a project the viewer may not read.
#[treat::rpc(browser)]
pub async fn project_palette_matches(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    text: String,
) -> treat::Result<Vec<PaletteMatch>> {
    let text = text.trim();
    if text.len() > 512 || text.chars().take(2).count() < 2 {
        return Ok(Vec::new());
    }
    let Some(project) = access::find(&state.db, &viewer.user().id, &path).await? else {
        return Ok(Vec::new());
    };
    let family: Vec<ProjectId> = subprojects::family(&state.db, &project)
        .await?
        .into_iter()
        .map(|project| project.id)
        .collect();
    state
        .work_item_search
        .palette(&family, text)
        .await
        .map_err(|err| treat::Error::internal(format!("Searching project palette: {err:#}")))
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchSnippet {
    pub title: Vec<SnippetPart>,
    pub body: Vec<SnippetPart>,
}

impl SearchSnippet {
    pub(crate) fn from_hit(hit: &mut Hit) -> Self {
        let mut parts = std::mem::take(&mut hit.snippets).into_iter();
        Self {
            title: parts.next().unwrap_or_default(),
            body: parts.next().unwrap_or_default(),
        }
    }
}

/// A single SQLite bind parameter; array positions preserve Treat's relevance order.
pub(crate) fn ranked_ids(hits: &[Hit]) -> serde_json::Result<String> {
    serde_json::to_string(&hits.iter().map(|hit| hit.id.as_str()).collect::<Vec<_>>())
}

#[derive(Clone)]
pub(crate) struct WorkItemSearch(Arc<Store>);

struct Store {
    pool: SqlitePool,
    writer: WriteQueue,
    service: SearchService,
    issues: Projection,
    proposals: Projection,
}

struct Projection {
    index: SearchIndex<(String,)>,
    dirty: String,
    batch: String,
    dequeue: String,
}

impl Projection {
    async fn open(tx: &mut treat::sqlite::WriteTx, kind: WorkItemKind) -> anyhow::Result<Self> {
        // All interpolated SQL identifiers below come from these fixed names.
        let (table, stem) = match kind {
            WorkItemKind::Issue => ("issues", "issue"),
            WorkItemKind::Proposal => ("proposals", "proposal"),
        };
        let index = SearchIndex::builder(&format!("shelter_{table}"))
            .scope::<String>("project_id")
            .text(TITLE, Weight::A)
            .text(BODY, Weight::B)
            .build()?;
        let queue = format!("shelter_{stem}_search_pending");
        let initialized: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?)",
        )
        .bind(&queue)
        .fetch_one(&mut **tx)
        .await?;

        // Treat cannot join a SeaORM transaction. Triggers enqueue IDs in the source
        // transaction, including cascades. Resolve those IDs to current rows when draining.
        let enqueue = |id| format!("INSERT INTO {queue} VALUES ({id}) ON CONFLICT(id) DO NOTHING;");
        let new = enqueue("NEW.id");
        let old = enqueue("OLD.id");
        for statement in [
            format!("CREATE TABLE IF NOT EXISTS {queue} (id TEXT PRIMARY KEY) WITHOUT ROWID"),
            format!(
                "CREATE TRIGGER IF NOT EXISTS shelter_{stem}_search_insert
                     AFTER INSERT ON {table} BEGIN {new} END"
            ),
            format!(
                "CREATE TRIGGER IF NOT EXISTS shelter_{stem}_search_update
                     AFTER UPDATE OF name, body, work_item_id ON {table}
                     WHEN OLD.name IS NOT NEW.name OR OLD.body IS NOT NEW.body
                       OR OLD.work_item_id IS NOT NEW.work_item_id BEGIN {new} END"
            ),
            format!(
                "CREATE TRIGGER IF NOT EXISTS shelter_{stem}_search_delete
                     AFTER DELETE ON {table} BEGIN {old} END"
            ),
        ] {
            sqlx::query(AssertSqlSafe(statement))
                .execute(&mut **tx)
                .await?;
        }
        if !initialized {
            sqlx::query(AssertSqlSafe(format!(
                "INSERT INTO {queue} SELECT id FROM {table}"
            )))
            .execute(&mut **tx)
            .await?;
        }
        Ok(Self {
            index,
            dirty: format!("SELECT EXISTS(SELECT 1 FROM {queue})"),
            batch: format!(
                "SELECT p.id, w.project_id, i.name, i.body FROM {queue} p
                 LEFT JOIN {table} i ON i.id = p.id LEFT JOIN work_items w ON w.id = i.work_item_id
                 ORDER BY p.id LIMIT ?"
            ),
            dequeue: format!("DELETE FROM {queue} WHERE id = ?"),
        })
    }
}

impl WorkItemSearch {
    pub(crate) async fn open(pool: &SqlitePool) -> anyhow::Result<Self> {
        let writer = WriteQueue::new(pool.clone());
        let mut tx = writer.begin().await?;
        let issues = Projection::open(&mut tx, WorkItemKind::Issue).await?;
        let proposals = Projection::open(&mut tx, WorkItemKind::Proposal).await?;
        tx.commit().await?;
        let service = SearchService::builder(pool.clone())
            .index(&issues.index)
            .index(&proposals.index)
            .build();
        service.migrate().await?;
        let store = Store {
            pool: pool.clone(),
            writer,
            service,
            issues,
            proposals,
        };
        store.flush(&store.issues).await?;
        store.flush(&store.proposals).await?;
        Ok(Self(Arc::new(store)))
    }

    pub(crate) async fn issues(&self, project: &ProjectId, text: &str) -> anyhow::Result<Vec<Hit>> {
        self.0
            .hits(
                &self.0.issues,
                std::slice::from_ref(project),
                text,
                with_snippets,
            )
            .await
    }

    /// The proposals of `projects` that match, the best first.
    pub(crate) async fn proposals(
        &self,
        projects: &[ProjectId],
        text: &str,
    ) -> anyhow::Result<Vec<Hit>> {
        self.0
            .hits(&self.0.proposals, projects, text, with_snippets)
            .await
    }

    /// The first matches among the issues and proposals of `projects`.
    pub(crate) async fn palette(
        &self,
        projects: &[ProjectId],
        text: &str,
    ) -> anyhow::Result<Vec<PaletteMatch>> {
        self.0.palette(projects, text).await
    }
}

fn with_snippets<'a>(query: Query<'a, (String,)>) -> Query<'a, (String,)> {
    query.snippet(TITLE, 160).snippet(BODY, 160)
}

impl Store {
    async fn palette(
        &self,
        projects: &[ProjectId],
        text: &str,
    ) -> anyhow::Result<Vec<PaletteMatch>> {
        let ids: Vec<&str> = projects.iter().map(ProjectId::as_str).collect();
        let ids = serde_json::to_string(&ids)?;
        let rows: Vec<(String, i32, String)> = if let Some(number) = text
            .strip_prefix('#')
            .and_then(|number| number.parse::<i32>().ok())
            .filter(|&number| number > 0)
        {
            sqlx::query_as(
                "SELECT w.kind, w.scoped_id, coalesce(i.name, p.name)
                 FROM work_items w LEFT JOIN issues i ON i.work_item_id = w.id
                 LEFT JOIN proposals p ON p.work_item_id = w.id
                 WHERE w.project_id IN (SELECT value FROM json_each(?)) AND w.scoped_id = ?
                 AND (i.id IS NOT NULL OR p.id IS NOT NULL)",
            )
            .bind(ids)
            .bind(number)
            .fetch_all(&self.pool)
            .await?
        } else {
            let (mut issues, mut proposals) = tokio::try_join!(
                self.hits(&self.issues, projects, text, |query| query
                    .limit(PALETTE_LIMIT)),
                self.hits(&self.proposals, projects, text, |query| query
                    .limit(PALETTE_LIMIT)),
            )?;
            // The limit held in each project.
            issues.truncate(PALETTE_LIMIT as usize);
            proposals.truncate(PALETTE_LIMIT as usize);
            if issues.is_empty() && proposals.is_empty() {
                return Ok(Vec::new());
            }
            sqlx::query_as(
                "SELECT w.kind, w.scoped_id, i.name, hit.key
                 FROM json_each(?1) hit CROSS JOIN issues i ON i.id = hit.value
                 JOIN work_items w ON w.id = i.work_item_id
                 WHERE w.project_id IN (SELECT value FROM json_each(?3))
                 UNION ALL
                 SELECT w.kind, w.scoped_id, p.name, hit.key
                 FROM json_each(?2) hit CROSS JOIN proposals p ON p.id = hit.value
                 JOIN work_items w ON w.id = p.work_item_id
                 WHERE w.project_id IN (SELECT value FROM json_each(?3))
                 ORDER BY 1, 4",
            )
            .bind(ranked_ids(&issues)?)
            .bind(ranked_ids(&proposals)?)
            .bind(ids)
            .fetch_all(&self.pool)
            .await?
        };
        rows.into_iter()
            .map(|(kind, number, title)| {
                let kind: WorkItemKind = kind
                    .parse()
                    .map_err(|_| anyhow::anyhow!("Unexpected work item kind: {kind}"))?;
                Ok(PaletteMatch {
                    kind,
                    number,
                    title,
                })
            })
            .collect()
    }

    /// The hits in `projects`, the best first. A query has one project as its scope, but the
    /// ranks of all of them come from the same index, so they compare.
    async fn hits(
        &self,
        projection: &Projection,
        projects: &[ProjectId],
        text: &str,
        shape: impl for<'a> Fn(Query<'a, (String,)>) -> Query<'a, (String,)>,
    ) -> anyhow::Result<Vec<Hit>> {
        self.flush(projection).await?;
        let mut found = Vec::new();
        for project in projects {
            let query = self
                .service
                .query(&projection.index, text)
                .scope((project.as_str().to_owned(),));
            found.append(&mut shape(query).hits().await?);
        }
        if projects.len() > 1 {
            found.sort_by(|a, b| b.rank.total_cmp(&a.rank));
        }
        Ok(found)
    }

    async fn flush(&self, projection: &Projection) -> anyhow::Result<()> {
        // A clean index needs no write lock. On a dirty index, process bounded batches without
        // losing a concurrent change: dequeue and index writes commit together.
        let dirty: bool = sqlx::query_scalar(AssertSqlSafe(projection.dirty.as_str()))
            .fetch_one(&self.pool)
            .await?;
        if !dirty {
            return Ok(());
        }
        loop {
            let mut tx = self.writer.begin().await?;
            let rows =
                sqlx::query_as::<_, (String, Option<String>, Option<String>, Option<String>)>(
                    AssertSqlSafe(projection.batch.as_str()),
                )
                .bind(BATCH_SIZE)
                .fetch_all(&mut *tx)
                .await?;
            let last_batch = rows.len() < BATCH_SIZE as usize;
            for (id, project, title, body) in rows {
                if let (Some(project), Some(title), Some(body)) = (project, title, body) {
                    (&mut tx)
                        .upsert(
                            &projection.index,
                            Document::new(id.as_str(), (project,))
                                .text(TITLE, title)
                                .text(BODY, body),
                        )
                        .await?;
                } else {
                    (&mut tx).delete(&projection.index, &id).await?;
                }
                sqlx::query(AssertSqlSafe(projection.dequeue.as_str()))
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            if last_batch {
                return Ok(());
            }
        }
    }
}
