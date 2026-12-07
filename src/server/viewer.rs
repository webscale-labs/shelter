//! The signed-in user as the app shell shows them: their name, and the counts of their own work
//! on the site nav and in the account menu.

use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, PaginatorTrait, QueryFilter, QuerySelect,
};
use treat::extract::Extract;

use crate::AppState;
use crate::server::auth::SignedIn;
use crate::server::entities::{issue, issue_assignee, proposal, proposal_review, user};
use crate::server::enums::{IssueState, ProposalState};
use crate::server::num::saturating_i64;

/// The signed-in user of the app shell.
#[treat::schema]
pub struct ShellViewer {
    pub username: String,
    pub display_name: String,
    pub avatar_url: Option<String>,
    pub is_admin: bool,
    /// Draft or open proposals that the viewer authored or reviewed.
    pub open_proposals: i64,
    /// Open issues assigned to the viewer.
    pub assigned_issues: i64,
}

#[treat::rpc]
pub async fn shell_viewer(
    state: &AppState,
    signed_in: Extract<SignedIn>,
) -> treat::Result<ShellViewer> {
    Ok(read_shell_viewer(&state.db, signed_in.0.0.user()).await?)
}

/// The query of [`shell_viewer`] for `viewer`.
pub async fn read_shell_viewer<C: ConnectionTrait>(
    db: &C,
    viewer: &user::Model,
) -> Result<ShellViewer, DbErr> {
    let open = [ProposalState::Draft, ProposalState::Open];
    let authored = proposal::Entity::find()
        .filter(proposal::Column::AuthorId.eq(viewer.id.clone()))
        .filter(proposal::Column::State.is_in(open))
        .count(db)
        .await?;
    // A viewer reviews a proposal of someone else once, however many reviews they leave.
    let reviewing = proposal_review::Entity::find()
        .inner_join(proposal::Entity)
        .filter(proposal_review::Column::UserId.eq(viewer.id.clone()))
        .filter(proposal::Column::AuthorId.ne(viewer.id.clone()))
        .filter(proposal::Column::State.is_in(open))
        .select_only()
        .column(proposal_review::Column::ProposalId)
        .distinct()
        .count(db)
        .await?;
    let assigned = issue_assignee::Entity::find()
        .inner_join(issue::Entity)
        .filter(issue_assignee::Column::UserId.eq(viewer.id.clone()))
        .filter(issue::Column::State.eq(IssueState::Open))
        .count(db)
        .await?;

    Ok(ShellViewer {
        username: viewer.username.clone(),
        display_name: viewer.display_name.clone(),
        avatar_url: viewer.avatar_url.clone(),
        is_admin: viewer.is_admin,
        open_proposals: saturating_i64(authored + reviewing),
        assigned_issues: saturating_i64(assigned),
    })
}
