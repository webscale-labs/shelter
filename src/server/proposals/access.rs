//! The database facts a protocol push needs ([`PushContext`]), gathered before the write lock.

use sea_orm::{ConnectionTrait, DbErr};

use super::rows;
use crate::server::entities::user;
use crate::server::enums::ProposalSourceKind;
use crate::server::projects::can_maintain;
use crate::server::push::PushContext;
use crate::server::typeid::ProjectId;

/// The [`PushContext`] of a protocol push by `caller` (`None`: anonymous) to the project
/// `project_id`, from its draft and open proposals:
///
/// - `writable_proposals`: the `pr-N` refs of anonymous proposals the caller authored, or all of
///   them when the caller maintains the project; none for an anonymous caller.
/// - `source_bookmarks`: the source bookmarks of bookmark proposals.
/// - `target_bookmarks`: the target bookmarks of all of them.
pub async fn push_context<C: ConnectionTrait>(
    db: &C,
    project_id: &ProjectId,
    caller: Option<&user::Model>,
) -> Result<PushContext, DbErr> {
    let active = rows::active(db, project_id).await?;
    let mut context = PushContext::default();
    let foreign_anonymous = |user: &user::Model| {
        active.iter().any(|row| {
            row.proposal.source_kind == ProposalSourceKind::Anonymous
                && row.proposal.author_id != user.id
        })
    };
    let maintainer = match caller {
        Some(user) if foreign_anonymous(user) => can_maintain(db, project_id, user).await?,
        _ => false,
    };
    for row in active {
        let proposal = row.proposal;
        context.target_bookmarks.insert(proposal.to_bookmark);
        match proposal.source_kind {
            ProposalSourceKind::Bookmark => {
                context.source_bookmarks.insert(proposal.source_ref);
            }
            ProposalSourceKind::Anonymous => {
                if caller.is_some_and(|user| maintainer || user.id == proposal.author_id) {
                    context.writable_proposals.insert(proposal.source_ref);
                }
            }
        }
    }
    Ok(context)
}
