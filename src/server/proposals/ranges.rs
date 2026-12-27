//! The commits that a combined diff of a proposal covers: its Files tab, the scopes of its Changes
//! tab, and the lines of the diff threads on them.
//!
//! Such a diff shows what the proposal changes, so it starts where the commits left the target's
//! history ([`combined_base_tree`](crate::server::repo::diffs::combined_base_tree)). The target
//! moving on, or a merge of it into the proposal, adds no files, and neither does what an earlier
//! merge landed under other commit IDs ([`Stack::start`](super::stack::Stack::start)). The file count and the `Viewed`
//! marks ([`super::reviews`]) are of the same diff.
//!
//! The merged groups of a proposal land one by one, and other work can land between them. A diff
//! from the first to the last is therefore one range per group.

use jj_lib::backend::CommitId;

use super::threads::timed_out;
use super::{rows, service, stack};
use crate::AppState;
use crate::server::entities::proposal_merge_group;
use crate::server::error::{ApiError, ApiResult};
use crate::server::repo::diffs::CommitRange;
use crate::server::storage::ProjectPath;

/// The ranges that the combined diff `from..to` (hex commit IDs) of proposal `#number` covers,
/// oldest first: one, or those of its merged groups when `from` is where one landed and `to` is
/// what a later one landed as.
pub(super) async fn of(
    state: &AppState,
    path: &ProjectPath,
    number: i32,
    from: &str,
    to: &str,
) -> ApiResult<Vec<CommitRange>> {
    let bound = |hex: &str| {
        CommitId::try_from_hex(hex)
            .ok_or_else(|| ApiError::bad_request("bad_commit_id", "invalid diff bound"))
    };
    let range = (bound(from)?, bound(to)?);
    let row = service::find_row(state, path, number).await?;
    let groups = rows::groups(&state.db, &row.proposal.id).await?;
    let landed = service::frozen(&groups)
        .into_iter()
        .filter_map(landed_range)
        .collect::<ApiResult<Vec<_>>>()?;
    let first = landed.iter().position(|(base, _)| *base == range.0);
    let last = landed.iter().rposition(|(_, head)| *head == range.1);
    Ok(match (first, last) {
        (Some(first), Some(last)) if first < last => landed[first..=last].to_vec(),
        _ => {
            let snapshot = state.registry.snapshot(path).await?;
            let start = match stack::load(&snapshot, &range.0, &range.1).await {
                Ok(stack) => stack.start().clone(),
                Err(err) if stack::unreadable(&err) || timed_out(&err) => range.0,
                Err(err) => return Err(err),
            };
            vec![(start, range.1)]
        }
    })
}

/// The commits that a merged group put on the target.
fn landed_range(group: &proposal_merge_group::Model) -> Option<ApiResult<CommitRange>> {
    let base = group.merged_base_commit_id.as_deref()?;
    let head = group.merged_head_commit_id.as_deref()?;
    Some(rows::commit_id(base).and_then(|base| Ok((base, rows::commit_id(head)?))))
}
