//! The signed-in user as the app shell shows them: their name, and the counts of their own work
//! on the site nav and in the account menu.

use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, JoinType, PaginatorTrait, QueryFilter,
    QuerySelect, RelationTrait,
};
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::{SignedIn, Visitor};
use crate::server::entities::{issue, issue_assignee, proposal, proposal_review, user, work_item};
use crate::server::enums::{IssueState, ProposalState};
use crate::server::projects;

#[treat::schema]
pub struct ShellViewer {
    /// Whose unsaved text the browser keeps (`src/lib/drafts.ts`).
    pub id: String,
    pub username: String,
    pub display_name: String,
    pub avatar_url: Option<String>,
    pub is_admin: bool,
    /// Draft or open proposals that the viewer authored or reviewed.
    pub open_proposals: u64,
    /// Open issues assigned to the viewer.
    pub assigned_issues: u64,
}

#[treat::rpc]
pub async fn shell_viewer(
    state: &AppState,
    signed_in: Extract<SignedIn>,
) -> treat::Result<ShellViewer> {
    Ok(read_shell_viewer(&state.db, signed_in.user()).await?)
}

/// [`shell_viewer`] on a page that visitors see too: `None` without an account.
#[treat::rpc]
pub async fn visiting_viewer(
    state: &AppState,
    visitor: Extract<Visitor>,
) -> treat::Result<Option<ShellViewer>> {
    match visitor.user() {
        Some(viewer) => Ok(Some(read_shell_viewer(&state.db, viewer).await?)),
        None => Ok(None),
    }
}

/// The viewer of a page that the server renders without knowing them.
#[treat::schema]
pub struct PageViewer {
    pub viewer: ShellViewer,
    /// They maintain the project of the page.
    pub can_maintain: bool,
}

/// Who reads a page that is the same for everybody, and whether they maintain the project at
/// `path`, for the browser to add to it. `None` without an account.
#[treat::rpc(browser)]
pub async fn page_viewer(
    state: &AppState,
    visitor: Extract<Visitor>,
    path: Option<String>,
) -> treat::Result<Option<PageViewer>> {
    let Some(user) = visitor.user() else {
        return Ok(None);
    };
    let can_maintain = match path {
        Some(path) => projects::maintained(&state.db, user, &path).await?,
        None => false,
    };
    Ok(Some(PageViewer {
        viewer: read_shell_viewer(&state.db, user).await?,
        can_maintain,
    }))
}

/// The counts cover the projects that the viewer may read, like the lists they link to.
pub async fn read_shell_viewer<C: ConnectionTrait>(
    db: &C,
    viewer: &user::Model,
) -> Result<ShellViewer, DbErr> {
    let open = [ProposalState::Draft, ProposalState::Open];
    let readable = access::readable_by(&viewer.id);
    let authored = proposal::Entity::find()
        .inner_join(work_item::Entity)
        .join(JoinType::InnerJoin, work_item::Relation::Project.def())
        .filter(readable.clone())
        .filter(proposal::Column::AuthorId.eq(viewer.id.clone()))
        .filter(proposal::Column::State.is_in(open))
        .count(db);
    // A viewer reviews a proposal of someone else once, however many reviews they leave.
    let reviewing = proposal_review::Entity::find()
        .inner_join(proposal::Entity)
        .join(JoinType::InnerJoin, proposal::Relation::WorkItem.def())
        .join(JoinType::InnerJoin, work_item::Relation::Project.def())
        .filter(readable.clone())
        .filter(proposal_review::Column::UserId.eq(viewer.id.clone()))
        .filter(proposal::Column::AuthorId.ne(viewer.id.clone()))
        .filter(proposal::Column::State.is_in(open))
        .select_only()
        .column(proposal_review::Column::ProposalId)
        .distinct()
        .count(db);
    let assigned = issue_assignee::Entity::find()
        .inner_join(issue::Entity)
        .join(JoinType::InnerJoin, issue::Relation::WorkItem.def())
        .join(JoinType::InnerJoin, work_item::Relation::Project.def())
        .filter(readable)
        .filter(issue_assignee::Column::UserId.eq(viewer.id.clone()))
        .filter(issue::Column::State.eq(IssueState::Open))
        .count(db);
    let (authored, reviewing, assigned_issues) = tokio::try_join!(authored, reviewing, assigned)?;

    Ok(ShellViewer {
        id: viewer.id.as_str().to_owned(),
        username: viewer.username.clone(),
        display_name: viewer.display_name.clone(),
        avatar_url: viewer.avatar_url.clone(),
        is_admin: viewer.is_admin,
        open_proposals: authored.saturating_add(reviewing),
        assigned_issues,
    })
}
