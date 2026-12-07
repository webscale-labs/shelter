//! The signed-in viewer's issue assignments across projects.

use sea_orm::{DbBackend, FromQueryResult, Statement};
use treat::extract::Extract;

use crate::AppState;
use crate::server::auth::SignedIn;
use crate::server::enums::IssueState;

const PAGE_SIZE: i64 = 25;
const ASSIGNMENT_SCOPE: &str = "FROM issue_assignees a
    JOIN issues i ON i.id = a.issue_id
    JOIN work_items w ON w.id = i.work_item_id
    JOIN projects p ON p.id = w.project_id
    WHERE a.user_id = ?";

#[treat::schema]
pub struct AssignedIssueQuery {
    pub state: IssueState,
    pub project: String,
    pub sort: String,
    pub offset: i64,
}

#[treat::schema]
#[derive(FromQueryResult)]
pub struct AssignedIssue {
    pub path: String,
    pub number: i32,
    pub title: String,
    pub issue_type: Option<String>,
    pub votes: i64,
    pub voted: bool,
    pub open_proposals: i64,
    pub merged_proposals: i64,
}

#[treat::schema]
pub struct AssignedIssuePage {
    pub issues: Vec<AssignedIssue>,
    pub projects: Vec<String>,
    pub open: i64,
    pub closed: i64,
    pub previous_offset: Option<i64>,
    pub next_offset: Option<i64>,
}

#[derive(FromQueryResult)]
struct ProjectCounts {
    path: String,
    open: i64,
    closed: i64,
}

#[treat::rpc]
pub async fn assigned_issues(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    query: AssignedIssueQuery,
) -> treat::Result<AssignedIssuePage> {
    let viewer = signed_in.0.0.user().id.as_str();
    let projects = ProjectCounts::find_by_statement(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        format!(
            "SELECT p.path, sum(i.state = 'open') AS open, sum(i.state = 'closed') AS closed
            {ASSIGNMENT_SCOPE} GROUP BY p.path ORDER BY p.path"
        ),
        [viewer.into()],
    ))
    .all(&state.db)
    .await?;

    let (mut open, mut closed) = (0, 0);
    for project in &projects {
        if query.project.is_empty() || query.project == project.path {
            open += project.open;
            closed += project.closed;
        }
    }
    let projects = projects.into_iter().map(|project| project.path).collect();
    let offset = query.offset.clamp(0, i64::from(i32::MAX));
    let total = match query.state {
        IssueState::Open => open,
        IssueState::Closed => closed,
    };
    let mut issues = Vec::new();
    if offset < total {
        let order = match query.sort.as_str() {
            "newest" => "i.created_at DESC",
            "oldest" => "i.created_at ASC",
            _ => "votes DESC, i.created_at DESC",
        };
        let mut values = vec![viewer.into(), viewer.into(), query.state.as_str().into()];
        let project = if query.project.is_empty() {
            ""
        } else {
            values.push(query.project.into());
            " AND p.path = ?"
        };
        values.extend([(PAGE_SIZE + 1).into(), offset.into()]);
        issues = AssignedIssue::find_by_statement(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            format!("SELECT p.path, w.scoped_id AS number, i.name AS title,
                coalesce((SELECT t.name FROM issue_types t WHERE t.id = i.issue_type_id),
                    (SELECT l.name FROM work_item_labels wl JOIN labels l ON l.id = wl.label_id
                     WHERE wl.work_item_id = w.id ORDER BY l.name LIMIT 1)) AS issue_type,
                (SELECT count(*) FROM issue_upvotes v WHERE v.issue_id = i.id) AS votes,
                EXISTS(SELECT 1 FROM issue_upvotes v WHERE v.issue_id = i.id AND v.user_id = ?) AS voted,
                (SELECT count(*) FROM proposal_issues pi JOIN proposals pr ON pr.id = pi.proposal_id
                 WHERE pi.issue_id = i.id AND pr.state IN ('draft', 'open')) AS open_proposals,
                (SELECT count(*) FROM proposal_issues pi JOIN proposals pr ON pr.id = pi.proposal_id
                 WHERE pi.issue_id = i.id AND pr.state = 'merged') AS merged_proposals
                {ASSIGNMENT_SCOPE} AND i.state = ?{project}
                ORDER BY {order}, w.id DESC LIMIT ? OFFSET ?"),
            values,
        ))
        .all(&state.db)
        .await?;
    }
    let next_offset = (issues.len() > PAGE_SIZE as usize).then_some(offset + PAGE_SIZE);
    issues.truncate(PAGE_SIZE as usize);
    let previous_offset = (offset > 0).then_some((offset - PAGE_SIZE).max(0));
    Ok(AssignedIssuePage {
        issues,
        projects,
        open,
        closed,
        previous_offset,
        next_offset,
    })
}
