//! The signed-in viewer's issue assignments across the projects they may read.

use sea_orm::FromQueryResult;
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::enums::IssueState;
use crate::server::query::{PAGE_SIZE, Page, statement};

/// The assignments of the user `?`, whose ID is its one bind parameter.
fn assignment_scope() -> String {
    format!(
        "FROM issue_assignees a
        JOIN issues i ON i.id = a.issue_id
        JOIN work_items w ON w.id = i.work_item_id
        JOIN projects p ON p.id = w.project_id
        WHERE a.user_id = ? AND {}",
        access::readable_sql("p", "a.user_id")
    )
}

#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy)]
pub enum AssignedSort {
    Votes,
    Newest,
    Oldest,
}

#[treat::schema]
pub struct AssignedIssueQuery {
    pub state: IssueState,
    pub project: String,
    pub sort: AssignedSort,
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
    let viewer = signed_in.user().id.as_str();
    let scope = assignment_scope();
    let projects = ProjectCounts::find_by_statement(statement(
        format!(
            "SELECT p.path, sum(i.state = 'open') AS open, sum(i.state = 'closed') AS closed
            {scope} GROUP BY p.path ORDER BY p.path"
        ),
        [viewer.into()],
    ))
    .all(&state.db)
    .await?;

    let shown = || {
        projects
            .iter()
            .filter(|project| query.project.is_empty() || query.project == project.path)
    };
    let open = shown().map(|project| project.open).sum::<i64>();
    let closed = shown().map(|project| project.closed).sum::<i64>();
    let projects = projects.into_iter().map(|project| project.path).collect();
    let page = Page::at(query.offset);
    let total = match query.state {
        IssueState::Open => open,
        IssueState::Closed => closed,
    };
    let issues = if page.offset < total {
        let order = match query.sort {
            AssignedSort::Newest => "i.created_at DESC",
            AssignedSort::Oldest => "i.created_at ASC",
            AssignedSort::Votes => "votes DESC, i.created_at DESC",
        };
        let mut values = vec![viewer.into(), viewer.into(), query.state.as_str().into()];
        let mut project = "";
        if !query.project.is_empty() {
            values.push(query.project.into());
            project = " AND p.path = ?";
        }
        values.extend([PAGE_SIZE.into(), page.offset.into()]);
        AssignedIssue::find_by_statement(statement(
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
                {scope} AND i.state = ?{project}
                ORDER BY {order}, w.id DESC LIMIT ? OFFSET ?"),
            values,
        ))
        .all(&state.db)
        .await?
    } else {
        Vec::new()
    };
    Ok(AssignedIssuePage {
        issues,
        projects,
        open,
        closed,
        previous_offset: page.previous(),
        next_offset: page.next(total),
    })
}
