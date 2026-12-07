//! Treat RPCs of proposals for the web UI, mirroring the REST API. The web creates bookmark
//! proposals only; anonymous ones come from `shl pr` through REST.

use treat::extract::Extract;
use treat::form::{ActionError, ActionResult, ValidatedForm};
use treat::schema::{FieldPath, issue as field_issue};

use super::dto::{ProposalDetail, ProposalPage};
use super::evolution;
use super::evolution::{ProposalEvolution, ProposalInterdiff};
use super::merge;
use super::merge::{MergeOptions, MergeResult};
use super::reviews;
use super::reviews::{
    ProposalReviewProgress, ProposalReviewView, ProposalTimelineItem, ReviewScope, SubmitReview,
};
use super::service;
use super::service::{CreateProposal, ProposalFilter, ProposalPatch, ProposalSort, ProposalSource};
use super::threads;
use super::threads::{
    DeletedComment, DiffComment, DiffThread, DiffThreads, RangeThreads, ThreadDraft,
};
use super::web_index;
use super::web_index::{ProposalIndexData, ProposalPreview};
use crate::AppState;
use crate::server::auth::SignedIn;
use crate::server::entities::user;
use crate::server::enums::{ProposalReviewState, ProposalState};
use crate::server::error::{ApiError, ApiResult};
use crate::server::reads;

/// The signed-in caller.
fn caller(signed_in: &Extract<SignedIn>) -> &user::Model {
    signed_in.0.0.user()
}

/// `err` as an issue of the form field at `field`.
fn issue_at<T>(err: ApiError, field: FieldPath<T>) -> ActionError {
    field_issue(err.code, err.message).at(field).into()
}

/// The proposals of the project at `path`, filtered by state, author, source ref, readiness, or
/// text.
#[treat::rpc]
pub async fn project_proposals(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    proposal_state: Option<ProposalState>,
    author: Option<String>,
    source_ref: Option<String>,
    search: Option<String>,
    sort: Option<ProposalSort>,
    ready_only: bool,
    offset: Option<u64>,
    limit: Option<u64>,
) -> ApiResult<ProposalPage> {
    let filter = ProposalFilter {
        state: proposal_state,
        author,
        source_ref,
        search,
        sort: sort.unwrap_or_default(),
        ready_only,
        offset: offset.unwrap_or(0),
        limit,
    };
    let path = reads::project_path(&path)?;
    service::list(state, caller(&signed_in), &path, filter).await
}

/// The counts, authors, propose-able bookmarks, and recently merged proposals of the project at
/// `path`.
#[treat::rpc]
pub async fn proposal_index(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
) -> ApiResult<ProposalIndexData> {
    let path = reads::project_path(&path)?;
    web_index::index(state, caller(&signed_in), &path).await
}

/// The stack, derived title and body, and Tier 2 choke points of proposing `bookmark` to
/// `to_bookmark` (the project's default bookmark when unset).
#[treat::rpc]
pub async fn proposal_preview(
    state: &AppState,
    _signed_in: Extract<SignedIn>,
    path: String,
    bookmark: String,
    to_bookmark: Option<String>,
) -> ApiResult<ProposalPreview> {
    let path = reads::project_path(&path)?;
    web_index::preview(state, &path, &bookmark, to_bookmark).await
}

/// Proposal `#number` of the project at `path`.
#[treat::rpc]
pub async fn proposal_detail(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
) -> ApiResult<ProposalDetail> {
    let path = reads::project_path(&path)?;
    service::detail(state, caller(&signed_in), &path, number).await
}

/// The form that proposes the changes of `bookmark` to `to_bookmark`.
#[treat::schema]
pub struct NewProposalForm {
    pub path: String,
    pub bookmark: String,
    pub to_bookmark: String,
    #[check(max_length(200))]
    pub title: String,
    #[check(max_length(20000))]
    pub body: String,
    pub draft: bool,
    /// Change IDs (reverse hex) of the cut points.
    pub cuts: Vec<String>,
    /// Numbers of issues of the project the proposal closes.
    pub closes: Vec<i64>,
}

/// Opens a bookmark proposal and goes to its page.
#[treat::rpc(browser)]
pub async fn create_proposal(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    form: ValidatedForm<NewProposalForm>,
) -> ActionResult<()> {
    let form = form.into_inner();
    let path = reads::project_path(&form.path)?;
    let input = CreateProposal {
        title: form.title,
        body: form.body.trim().to_owned(),
        to_bookmark: Some(form.to_bookmark),
        draft: form.draft,
        cuts: form.cuts,
        closes: form.closes,
        source: ProposalSource::Bookmark(form.bookmark),
    };
    let created = service::create(state, caller(&signed_in), &path, input)
        .await
        .map_err(|err| match err.code {
            "bad_title" => issue_at(err, treat::field!(NewProposalForm.title)),
            "bad_cut" => issue_at(err, treat::field!(NewProposalForm.cuts)),
            "issue_not_found" => issue_at(err, treat::field!(NewProposalForm.closes)),
            _ => err.into(),
        })?;
    let number = created.proposal.number;
    Err(treat::redirect_local(format!("/{path}/proposals/{number}")).into())
}

/// The form that edits the title, description, and closed issues of proposal `#number`.
#[treat::schema]
pub struct EditProposalForm {
    pub path: String,
    pub number: i32,
    #[check(max_length(200))]
    pub title: String,
    #[check(max_length(20000))]
    pub body: String,
    /// Numbers of issues of the project the proposal closes, replacing its current links.
    pub closes: Vec<i64>,
}

/// Edits the title, description, and closed issues of proposal `#number`.
#[treat::rpc(browser)]
pub async fn edit_proposal(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    form: ValidatedForm<EditProposalForm>,
) -> ActionResult<()> {
    let form = form.into_inner();
    let path = reads::project_path(&form.path)?;
    let patch = ProposalPatch {
        title: Some(form.title),
        body: Some(form.body),
        state: None,
        closes: Some(form.closes),
    };
    service::update(state, caller(&signed_in), &path, form.number, patch)
        .await
        .map_err(|err| match err.code {
            "bad_title" => issue_at(err, treat::field!(EditProposalForm.title)),
            "issue_not_found" => issue_at(err, treat::field!(EditProposalForm.closes)),
            _ => err.into(),
        })?;
    Ok(())
}

/// Moves proposal `#number` to `draft`, `open` (also reopening it), or `closed`.
#[treat::rpc(browser)]
pub async fn set_proposal_state(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
    proposal_state: ProposalState,
) -> ApiResult<ProposalDetail> {
    let path = reads::project_path(&path)?;
    let patch = ProposalPatch {
        state: Some(proposal_state),
        ..ProposalPatch::default()
    };
    service::update(state, caller(&signed_in), &path, number, patch).await
}

/// Adds a cut point after `change_id`.
#[treat::rpc(browser)]
pub async fn add_proposal_cut(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
    change_id: String,
) -> ApiResult<ProposalDetail> {
    let path = reads::project_path(&path)?;
    service::set_cut(state, caller(&signed_in), &path, number, &change_id, None).await
}

/// Moves the cut point after `from` to after `to`.
#[treat::rpc(browser)]
pub async fn move_proposal_cut(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
    from: String,
    to: String,
) -> ApiResult<ProposalDetail> {
    let path = reads::project_path(&path)?;
    service::set_cut(state, caller(&signed_in), &path, number, &to, Some(&from)).await
}

/// Removes the cut point after `change_id`.
#[treat::rpc(browser)]
pub async fn remove_proposal_cut(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
    change_id: String,
) -> ApiResult<ProposalDetail> {
    let path = reads::project_path(&path)?;
    service::remove_cut(state, caller(&signed_in), &path, number, &change_id).await
}

/// Marks an individual merge group as draft or ready for review.
#[treat::rpc(browser)]
pub async fn set_proposal_group_draft(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
    group_id: String,
    draft: bool,
) -> ApiResult<()> {
    let path = reads::project_path(&path)?;
    service::set_group_draft(state, caller(&signed_in), &path, number, &group_id, draft).await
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
    number: i32,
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
    reviews::submit(state, caller(&signed_in), &path, number, input).await
}

/// The reviews of proposal `#number`, oldest first.
#[treat::rpc]
pub async fn proposal_reviews(
    state: &AppState,
    _signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
) -> ApiResult<Vec<ProposalReviewView>> {
    let path = reads::project_path(&path)?;
    reviews::list(state, &path, number).await
}

/// The caller's files viewed and changes reviewed on proposal `#number` that are still valid.
#[treat::rpc]
pub async fn proposal_review_progress(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
) -> ApiResult<ProposalReviewProgress> {
    let path = reads::project_path(&path)?;
    reviews::progress(state, caller(&signed_in), &path, number).await
}

/// Marks the file `file_path` of proposal `#number` viewed at its current content, or clears
/// the mark.
#[treat::rpc(browser)]
pub async fn set_proposal_file_viewed(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
    file_path: String,
    viewed: bool,
) -> ApiResult<ProposalReviewProgress> {
    let path = reads::project_path(&path)?;
    let caller = caller(&signed_in);
    reviews::set_file_viewed(state, caller, &path, number, &file_path, viewed).await
}

/// Marks the change `change_id` of proposal `#number` reviewed at its current commit, or clears
/// the mark.
#[treat::rpc(browser)]
pub async fn set_proposal_change_reviewed(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
    change_id: String,
    reviewed: bool,
) -> ApiResult<ProposalReviewProgress> {
    let path = reads::project_path(&path)?;
    let caller = caller(&signed_in);
    reviews::set_change_reviewed(state, caller, &path, number, &change_id, reviewed).await
}

/// Adds a comment to the proposal conversation without submitting a review.
#[treat::rpc(browser)]
pub async fn comment_on_proposal(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
    body: String,
) -> ApiResult<()> {
    let path = reads::project_path(&path)?;
    reviews::add_comment(state, caller(&signed_in), &path, number, &body).await
}

/// The activity timeline of proposal `#number`: comments, reviews, events, and revisions,
/// oldest first.
#[treat::rpc]
pub async fn proposal_timeline(
    state: &AppState,
    _signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
) -> ApiResult<Vec<ProposalTimelineItem>> {
    let path = reads::project_path(&path)?;
    reviews::timeline(state, &path, number).await
}

/// The Evolution matrix of proposal `#number`: each change across the revisions.
#[treat::rpc]
pub async fn proposal_evolution(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
) -> ApiResult<ProposalEvolution> {
    let path = reads::project_path(&path)?;
    evolution::evolution(state, caller(&signed_in), &path, number).await
}

/// The interdiff of proposal `#number` from revision `from` (default: the one before `to`) to
/// revision `to` (default: the latest).
#[treat::rpc]
pub async fn proposal_interdiff(
    state: &AppState,
    _signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
    from: Option<i32>,
    to: Option<i32>,
    hide_rebase_only: bool,
) -> ApiResult<ProposalInterdiff> {
    let path = reads::project_path(&path)?;
    evolution::interdiff(state, &path, number, from, to, hide_rebase_only).await
}

/// The diff threads of proposal `#number` positioned at `revision` (default: the latest), with
/// per-file counts.
#[treat::rpc]
pub async fn proposal_threads(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
    revision: Option<i64>,
) -> ApiResult<DiffThreads> {
    let path = reads::project_path(&path)?;
    threads::list(state, caller(&signed_in), &path, number, revision).await
}

/// Positions visible threads on the old and new sides of a displayed combined diff.
#[treat::rpc]
pub async fn proposal_range_threads(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
    from: String,
    to: String,
) -> ApiResult<RangeThreads> {
    let path = reads::project_path(&path)?;
    threads::list_range(state, caller(&signed_in), &path, number, &from, &to).await
}

/// Opens a diff thread with its first comment.
#[treat::rpc(browser)]
pub async fn create_proposal_thread(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
    thread: ThreadDraft,
) -> ApiResult<DiffThread> {
    let path = reads::project_path(&path)?;
    threads::create(state, caller(&signed_in), &path, number, thread.into()).await
}

/// Replies to diff thread `thread_id`.
#[treat::rpc(browser)]
pub async fn reply_proposal_thread(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
    thread_id: String,
    body: String,
    pending: bool,
) -> ApiResult<DiffComment> {
    let path = reads::project_path(&path)?;
    let input = threads::NewComment { body, pending };
    threads::reply(state, caller(&signed_in), &path, number, &thread_id, input).await
}

/// Edits the caller's comment `comment_id` of diff thread `thread_id`.
#[treat::rpc(browser)]
pub async fn edit_proposal_thread_comment(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
    thread_id: String,
    comment_id: String,
    body: String,
) -> ApiResult<DiffComment> {
    let path = reads::project_path(&path)?;
    let user = caller(&signed_in);
    let input = threads::CommentEdit { body };
    threads::edit_comment(state, user, &path, number, &thread_id, &comment_id, input).await
}

/// Deletes the caller's comment `comment_id` of diff thread `thread_id`.
#[treat::rpc(browser)]
pub async fn delete_proposal_thread_comment(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
    thread_id: String,
    comment_id: String,
) -> ApiResult<DeletedComment> {
    let path = reads::project_path(&path)?;
    let user = caller(&signed_in);
    threads::delete_comment(state, user, &path, number, &thread_id, &comment_id).await
}

/// Resolves or unresolves diff thread `thread_id`.
#[treat::rpc(browser)]
pub async fn resolve_proposal_thread(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
    thread_id: String,
    resolved: bool,
) -> ApiResult<DiffThread> {
    let path = reads::project_path(&path)?;
    threads::set_resolved(
        state,
        caller(&signed_in),
        &path,
        number,
        &thread_id,
        resolved,
    )
    .await
}

/// Plans the merge `options` describes of proposal `#number`, without publishing it.
#[treat::rpc(browser)]
pub async fn preview_merge(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
    options: MergeOptions,
) -> ApiResult<MergeResult> {
    let path = reads::project_path(&path)?;
    merge::preview(state, caller(&signed_in), &path, number, options.into()).await
}

/// Merges the next groups of proposal `#number` into its target bookmark as `options` describes,
/// auto-rebasing the rest of the stack.
#[treat::rpc(browser)]
pub async fn merge_proposal(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
    options: MergeOptions,
) -> ApiResult<MergeResult> {
    let path = reads::project_path(&path)?;
    merge::merge(state, caller(&signed_in), &path, number, options.into()).await
}
