//! Proposals authored or reviewed by the signed-in viewer across projects.

use sea_orm::{DbBackend, FromQueryResult, Statement};
use treat::extract::Extract;

use crate::AppState;
use crate::server::auth::SignedIn;
use crate::server::enums::ProposalState;

const PAGE_SIZE: i64 = 25;
const SCOPE: &str = "CASE
    WHEN q.author_id = ?1 AND q.state IN ('draft', 'open') THEN 'mine'
    WHEN q.author_id = ?1 AND q.state = 'merged' THEN 'merged'
    WHEN q.state IN ('draft', 'open') AND EXISTS (
        SELECT 1 FROM proposal_reviews r WHERE r.proposal_id = q.id AND r.user_id = ?1
    ) THEN 'reviewing' END";

#[treat::schema(rename_all = "snake_case")]
pub enum ProposalWorklistTab {
    Mine,
    Reviewing,
    Merged,
}

#[treat::schema]
#[derive(FromQueryResult)]
pub struct PersonalProposal {
    pub path: String,
    pub number: i32,
    pub title: String,
    pub author: String,
    pub state: ProposalState,
    pub source: Option<String>,
    pub target: String,
    pub revision: Option<i32>,
}

#[treat::schema]
#[derive(FromQueryResult)]
pub struct ProposalWorklistCounts {
    pub mine: i64,
    pub reviewing: i64,
    pub merged: i64,
}

#[treat::schema]
pub struct PersonalProposals {
    pub rows: Vec<PersonalProposal>,
    pub reviewing_preview: Vec<PersonalProposal>,
    pub counts: ProposalWorklistCounts,
    pub previous_offset: Option<i64>,
    pub next_offset: Option<i64>,
}

#[treat::rpc]
pub async fn personal_proposals(
    state: &AppState,
    viewer: Extract<SignedIn>,
    tab: ProposalWorklistTab,
    offset: i64,
) -> treat::Result<PersonalProposals> {
    let viewer = viewer.0.0.user().id.as_str();
    let counts = ProposalWorklistCounts::find_by_statement(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        format!(
            "WITH scoped AS (SELECT {SCOPE} AS tab FROM proposals q)
            SELECT count(CASE WHEN tab = 'mine' THEN 1 END) AS mine,
                   count(CASE WHEN tab = 'reviewing' THEN 1 END) AS reviewing,
                   count(CASE WHEN tab = 'merged' THEN 1 END) AS merged FROM scoped"
        ),
        [viewer.into()],
    ))
    .one(&state.db)
    .await?
    .ok_or_else(|| treat::Error::internal("Proposal counts unavailable"))?;
    let offset = offset.clamp(0, i64::from(i32::MAX));
    let (name, total) = match tab {
        ProposalWorklistTab::Mine => ("mine", counts.mine),
        ProposalWorklistTab::Reviewing => ("reviewing", counts.reviewing),
        ProposalWorklistTab::Merged => ("merged", counts.merged),
    };
    let sql = format!(
        "SELECT p.path, w.scoped_id AS number, q.name AS title, u.username AS author,
            q.state, CASE WHEN q.source_kind = 'bookmark' THEN q.source_ref END AS source,
            q.to_bookmark AS target,
            (SELECT max(r.version) FROM proposal_revisions r WHERE r.proposal_id = q.id) AS revision
        FROM proposals q JOIN work_items w ON w.id = q.work_item_id
        JOIN projects p ON p.id = w.project_id JOIN users u ON u.id = q.author_id
        WHERE ({SCOPE}) = ?2 ORDER BY q.updated_at DESC, w.id DESC LIMIT ?3 OFFSET ?4"
    );
    let list = |tab: &str, limit: i64, offset: i64| {
        PersonalProposal::find_by_statement(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            sql.as_str(),
            [viewer.into(), tab.into(), limit.into(), offset.into()],
        ))
    };
    let rows = if offset < total {
        list(name, PAGE_SIZE, offset).all(&state.db).await?
    } else {
        Vec::new()
    };
    let reviewing_preview = if name == "mine" && offset == 0 && counts.reviewing > 0 {
        list("reviewing", 5, 0).all(&state.db).await?
    } else {
        Vec::new()
    };
    Ok(PersonalProposals {
        rows,
        reviewing_preview,
        counts,
        previous_offset: (offset > 0).then(|| (offset - PAGE_SIZE).max(0)),
        next_offset: (offset + PAGE_SIZE < total).then_some(offset + PAGE_SIZE),
    })
}
