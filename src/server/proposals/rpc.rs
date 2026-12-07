//! Treat RPCs of proposals for the web UI, mirroring the REST API (C5). The web creates bookmark
//! proposals only; anonymous ones come from `shl pr` through REST.

use treat::extract::Extract;

use super::dto::{ProposalDetail, ProposalPage};
use super::evolution;
use super::evolution::{ProposalEvolution, ProposalInterdiff};
use super::merge;
use super::merge::{MergeRequest, MergeResult};
use super::reviews;
use super::reviews::{
    ProposalReviewProgress, ProposalReviewView, ProposalTimelineItem, ReviewScope, SubmitReview,
};
use super::service;
use super::service::{CreateProposal, ProposalFilter, ProposalPatch, ProposalSort, ProposalSource};
use crate::AppState;
use crate::server::auth::SignedIn;
use crate::server::enums::{ProposalMergeStrategy, ProposalReviewState, ProposalState};
use crate::server::error::{ApiError, ApiResult};
use crate::server::reads;

fn number(number: i64) -> Result<i32, ApiError> {
    i32::try_from(number)
        .ok()
        .filter(|number| *number > 0)
        .ok_or_else(|| ApiError::not_found("proposal_not_found", format!("no proposal #{number}")))
}

/// The proposals of the project at `path`, filtered by state, author, source ref, readiness, or text.
#[treat::rpc]
pub async fn project_proposals(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    proposal_state: Option<ProposalState>,
    author: Option<String>,
    source_ref: Option<String>,
    search: Option<String>,
    sort: Option<String>,
    ready_only: bool,
    offset: Option<i64>,
    limit: Option<i64>,
) -> ApiResult<ProposalPage> {
    let filter = ProposalFilter {
        state: proposal_state,
        author,
        source_ref,
        search,
        sort: match sort.as_deref() {
            Some("oldest") => ProposalSort::Oldest,
            Some("recent") => ProposalSort::Recent,
            _ => ProposalSort::Relevance,
        },
        ready_only,
        offset: offset
            .and_then(|offset| u64::try_from(offset).ok())
            .unwrap_or(0),
        limit: limit.and_then(|limit| u64::try_from(limit).ok()),
    };
    service::list(
        state,
        signed_in.0.0.user(),
        &reads::project_path(&path)?,
        filter,
    )
    .await
}

/// Proposal `#number` of the project at `path`.
#[treat::rpc]
pub async fn proposal_detail(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i64,
) -> ApiResult<ProposalDetail> {
    let path = reads::project_path(&path)?;
    service::detail(state, signed_in.0.0.user(), &path, self::number(number)?).await
}

/// Proposes the changes of `bookmark` to `to_bookmark` (the default bookmark when unset).
#[treat::rpc(browser)]
pub async fn create_proposal(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    bookmark: String,
    title: String,
    body: Option<String>,
    to_bookmark: Option<String>,
    draft: bool,
    cuts: Vec<String>,
    closes: Vec<i64>,
) -> ApiResult<ProposalDetail> {
    let input = CreateProposal {
        title,
        body: body.unwrap_or_default(),
        to_bookmark,
        draft,
        cuts,
        closes,
        source: ProposalSource::Bookmark(bookmark),
    };
    service::create(
        state,
        signed_in.0.0.user(),
        &reads::project_path(&path)?,
        input,
    )
    .await
}

/// Edits the title, body, or state of proposal `#number`: `draft`, `open` (also reopening it), or
/// `closed`.
#[treat::rpc(browser)]
pub async fn update_proposal(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i64,
    title: Option<String>,
    body: Option<String>,
    proposal_state: Option<ProposalState>,
    closes: Option<Vec<i64>>,
) -> ApiResult<ProposalDetail> {
    let path = reads::project_path(&path)?;
    let patch = ProposalPatch {
        title,
        body,
        state: proposal_state,
        closes,
    };
    service::update(
        state,
        signed_in.0.0.user(),
        &path,
        self::number(number)?,
        patch,
    )
    .await
}

/// Adds a cut point after `change_id`, or moves the cut point at `replaces` there.
#[treat::rpc(browser)]
pub async fn set_proposal_cut(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i64,
    change_id: String,
    replaces: Option<String>,
) -> ApiResult<ProposalDetail> {
    let path = reads::project_path(&path)?;
    let number = self::number(number)?;
    let caller = signed_in.0.0.user();
    service::set_cut(
        state,
        caller,
        &path,
        number,
        &change_id,
        replaces.as_deref(),
    )
    .await
}

/// Removes the cut point after `change_id`.
#[treat::rpc(browser)]
pub async fn remove_proposal_cut(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i64,
    change_id: String,
) -> ApiResult<ProposalDetail> {
    let path = reads::project_path(&path)?;
    let number = self::number(number)?;
    service::remove_cut(state, signed_in.0.0.user(), &path, number, &change_id).await
}

/// Marks an individual merge group as draft or ready for review.
#[treat::rpc(browser)]
pub async fn set_proposal_group_draft(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i64,
    group_id: String,
    draft: bool,
) -> ApiResult<()> {
    let path = reads::project_path(&path)?;
    service::set_group_draft(
        state,
        signed_in.0.0.user(),
        &path,
        self::number(number)?,
        &group_id,
        draft,
    )
    .await
}

/// Submits a review of proposal `#number`: `approved`, `changes_requested`, or `commented`, of
/// the unmerged group `group_id` or of the whole unmerged stack. It submits the caller's pending
/// diff comments. With `head_commit_id` (the head the reviewer saw), it fails `stale_state`
/// when the proposal's head moved since.
#[treat::rpc(browser)]
pub async fn submit_proposal_review(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i64,
    review_state: ProposalReviewState,
    body: Option<String>,
    group_id: Option<String>,
    head_commit_id: Option<String>,
) -> ApiResult<ProposalReviewView> {
    let path = reads::project_path(&path)?;
    let input = SubmitReview {
        state: review_state,
        body,
        scope: group_id.map(|group_id| ReviewScope { group_id }),
        head_commit_id,
    };
    let number = self::number(number)?;
    reviews::submit(state, signed_in.0.0.user(), &path, number, input).await
}

/// The reviews of proposal `#number`, oldest first.
#[treat::rpc]
pub async fn proposal_reviews(
    state: &AppState,
    _signed_in: Extract<SignedIn>,
    path: String,
    number: i64,
) -> ApiResult<Vec<ProposalReviewView>> {
    let path = reads::project_path(&path)?;
    reviews::list(state, &path, self::number(number)?).await
}

/// The caller's files viewed and changes reviewed on proposal `#number` that are still valid.
#[treat::rpc]
pub async fn proposal_review_progress(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i64,
) -> ApiResult<ProposalReviewProgress> {
    let path = reads::project_path(&path)?;
    reviews::progress(state, signed_in.0.0.user(), &path, self::number(number)?).await
}

/// Marks the file `file_path` of proposal `#number` viewed at its current content, or clears
/// the mark.
#[treat::rpc(browser)]
pub async fn set_proposal_file_viewed(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i64,
    file_path: String,
    viewed: bool,
) -> ApiResult<ProposalReviewProgress> {
    let path = reads::project_path(&path)?;
    let number = self::number(number)?;
    let caller = signed_in.0.0.user();
    reviews::set_file_viewed(state, caller, &path, number, &file_path, viewed).await
}

/// Marks the change `change_id` of proposal `#number` reviewed at its current commit, or clears
/// the mark.
#[treat::rpc(browser)]
pub async fn set_proposal_change_reviewed(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i64,
    change_id: String,
    reviewed: bool,
) -> ApiResult<ProposalReviewProgress> {
    let path = reads::project_path(&path)?;
    let number = self::number(number)?;
    let caller = signed_in.0.0.user();
    reviews::set_change_reviewed(state, caller, &path, number, &change_id, reviewed).await
}

/// Adds a comment to the proposal conversation without submitting a review.
#[treat::rpc(browser)]
pub async fn comment_on_proposal(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i64,
    body: String,
) -> ApiResult<()> {
    let path = reads::project_path(&path)?;
    reviews::add_comment(
        state,
        signed_in.0.0.user(),
        &path,
        self::number(number)?,
        &body,
    )
    .await
}

/// The activity timeline of proposal `#number`: comments, reviews, events, and revisions,
/// oldest first.
#[treat::rpc]
pub async fn proposal_timeline(
    state: &AppState,
    _signed_in: Extract<SignedIn>,
    path: String,
    number: i64,
) -> ApiResult<Vec<ProposalTimelineItem>> {
    let path = reads::project_path(&path)?;
    reviews::timeline(state, &path, self::number(number)?).await
}

/// The Evolution matrix of proposal `#number`: each change across the revisions.
#[treat::rpc]
pub async fn proposal_evolution(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i64,
) -> ApiResult<ProposalEvolution> {
    let path = reads::project_path(&path)?;
    evolution::evolution(state, signed_in.0.0.user(), &path, self::number(number)?).await
}

/// The interdiff of proposal `#number` from revision `from` (default: the one before `to`) to
/// revision `to` (default: the latest).
#[treat::rpc]
pub async fn proposal_interdiff(
    state: &AppState,
    _signed_in: Extract<SignedIn>,
    path: String,
    number: i64,
    from: Option<i64>,
    to: Option<i64>,
    hide_rebase_only: bool,
) -> ApiResult<ProposalInterdiff> {
    let path = reads::project_path(&path)?;
    let number = self::number(number)?;
    let version = |version: i64| {
        i32::try_from(version).map_err(|_| {
            ApiError::not_found("revision_not_found", format!("no revision {version}"))
        })
    };
    let from = from.map(version).transpose()?;
    let to = to.map(version).transpose()?;
    evolution::interdiff(state, &path, number, from, to, hide_rebase_only).await
}

/// Merges the next `groups` (default 1) groups of proposal `#number` into its target bookmark with
/// `strategy` (default `rebase`), auto-rebasing the rest of the stack; with `dry_run`, only plans
/// it. `head_commit_id` is the proposal head the caller saw: a different head is `stale_state`.
/// `message` describes a squashed single group; `delete_bookmark` deletes a bookmark proposal's
/// source after its final group; `close_issues` (default true) closes the linked issues then.
#[treat::rpc(browser)]
pub async fn merge_proposal(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i64,
    head_commit_id: String,
    groups: Option<i64>,
    strategy: Option<ProposalMergeStrategy>,
    message: Option<String>,
    delete_bookmark: Option<bool>,
    close_issues: Option<bool>,
    dry_run: bool,
) -> ApiResult<MergeResult> {
    let path = reads::project_path(&path)?;
    let number = self::number(number)?;
    let groups = groups
        .map(|groups| {
            u32::try_from(groups).map_err(|_| {
                ApiError::bad_request("bad_groups", format!("{groups} is not a group count"))
            })
        })
        .transpose()?;
    let request = MergeRequest {
        head_commit_id,
        groups,
        strategy,
        message,
        delete_bookmark: delete_bookmark.unwrap_or(false),
        close_issues,
    };
    merge::merge(state, signed_in.0.0.user(), &path, number, request, dry_run).await
}
