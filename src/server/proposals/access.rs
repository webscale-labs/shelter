//! The database facts a protocol push needs ([`PushContext`]), gathered before the write lock.

use sea_orm::{ConnectionTrait, DbErr, EntityTrait};

use super::rows;
use crate::server::entities::{project, user};
use crate::server::enums::ProposalSourceKind;
use crate::server::projects::{can_maintain, merge_rules, project_admin};
use crate::server::push::{PushContext, TrunkRules};
use crate::server::signing::KeyRing;
use crate::server::typeid::ProjectId;

/// The [`PushContext`] of a protocol push by `caller` to the project `project_id`, from its
/// settings and its draft and open proposals:
///
/// - `writable_proposals`: the `pr-N` refs of anonymous proposals the caller authored, or all of
///   them when the caller maintains the project.
/// - `source_bookmarks`: the source bookmarks of bookmark proposals.
/// - `target_bookmarks`: the target bookmarks of all of them.
/// - `trunk`: the rules of the default bookmark and, in a wiki, of the bookmarks that releases pin,
///   which the push itself reads ([`merge_rules`]): the caller may create, move, or
///   delete it only when `trunk_moved_by_admin_push` is set and the caller is a project admin
///   ([`project_admin`]); the commits a move lands must follow `trunk_merge_changes_signed`
///   and `trunk_merge_server_signed` (with the [`KeyRing`], loaded only then) and
///   `trunk_merge_no_conflicts`. A project without its row yet (mirrored after the next
///   push or start) has the defaults of a new row.
pub async fn push_context<C: ConnectionTrait>(
    db: &C,
    project_id: &ProjectId,
    caller: &user::Model,
) -> Result<PushContext, DbErr> {
    let active = rows::active(db, project_id).await?;
    let mut context = PushContext::default();
    let foreign_anonymous = active.iter().any(|row| {
        row.proposal.source_kind == ProposalSourceKind::Anonymous
            && row.proposal.author_id != caller.id
    });
    let maintainer = foreign_anonymous && can_maintain(db, project_id, caller).await?;
    for row in active {
        let proposal = row.proposal;
        context.target_bookmarks.insert(proposal.to_bookmark);
        match proposal.source_kind {
            ProposalSourceKind::Bookmark => {
                context.source_bookmarks.insert(proposal.source_ref);
            }
            ProposalSourceKind::Anonymous => {
                if maintainer || caller.id == proposal.author_id {
                    context.writable_proposals.insert(proposal.source_ref);
                }
            }
        }
    }

    let rules = match project::Entity::find_by_id(project_id.clone())
        .one(db)
        .await?
    {
        Some(row) => Some(merge_rules(db, &row).await?),
        None => None,
    };
    // A missing row has the defaults of a new one (`projects::from_info`).
    let admin_push = rules.is_none_or(|rules| rules.admin_push);
    let require_signed = rules.is_some_and(|rules| rules.changes_signed);
    let server_signed = rules.is_none_or(|rules| rules.server_signed);
    let no_conflicts = rules.is_none_or(|rules| rules.no_conflicts);
    let may_push = admin_push && project_admin(db, project_id, caller).await?;
    let keys = if may_push && require_signed {
        Some(KeyRing::load(db).await?)
    } else {
        None
    };
    context.trunk = Some(TrunkRules {
        may_push,
        server_signed,
        no_conflicts,
        keys,
    });
    Ok(context)
}
