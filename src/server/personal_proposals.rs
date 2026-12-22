//! Proposals authored or reviewed by the signed-in viewer across the projects they may read.

use sea_orm::FromQueryResult;
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::enums::ProposalState;
use crate::server::query::{PAGE_SIZE, Page, statement};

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
    let viewer = viewer.user().id.as_str();
    let readable = access::readable_sql("p", "?1");
    let counts = ProposalWorklistCounts::find_by_statement(statement(
        format!(
            "WITH scoped AS (SELECT {SCOPE} AS tab FROM proposals q
                JOIN work_items w ON w.id = q.work_item_id
                JOIN projects p ON p.id = w.project_id
                WHERE (q.author_id = ?1 OR q.id IN
                    (SELECT proposal_id FROM proposal_reviews WHERE user_id = ?1)) AND {readable})
            SELECT count(CASE WHEN tab = 'mine' THEN 1 END) AS mine,
                   count(CASE WHEN tab = 'reviewing' THEN 1 END) AS reviewing,
                   count(CASE WHEN tab = 'merged' THEN 1 END) AS merged FROM scoped"
        ),
        [viewer.into()],
    ))
    .one(&state.db)
    .await?
    .ok_or_else(|| treat::Error::internal("Proposal counts unavailable"))?;
    let page = Page::at(offset);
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
        WHERE ({SCOPE}) = ?2 AND {readable} ORDER BY q.updated_at DESC, w.id DESC LIMIT ?3 OFFSET ?4"
    );
    let list = |scope: &str, limit: i64, at: i64| {
        PersonalProposal::find_by_statement(statement(
            sql.as_str(),
            [viewer.into(), scope.into(), limit.into(), at.into()],
        ))
    };
    let rows = if page.offset < total {
        list(name, PAGE_SIZE, page.offset).all(&state.db).await?
    } else {
        Vec::new()
    };
    let reviewing_preview =
        if matches!(tab, ProposalWorklistTab::Mine) && page.offset == 0 && counts.reviewing > 0 {
            list("reviewing", 5, 0).all(&state.db).await?
        } else {
            Vec::new()
        };
    Ok(PersonalProposals {
        rows,
        reviewing_preview,
        counts,
        previous_offset: page.previous(),
        next_offset: page.next(total),
    })
}
