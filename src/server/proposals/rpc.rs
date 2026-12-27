//! Treat RPCs of proposals for the web UI, mirroring the REST API. The form of the web
//! creates bookmark proposals only; anonymous ones come from `shl pr` through REST, and from edits
//! on the web (`file_edit`).

use std::collections::HashSet;

use treat::extract::Extract;
use treat::form::{ActionError, ActionResult, ValidatedForm};
use treat::schema::{FieldPath, issue as field_issue};

use super::dto::{ProposalDetail, ProposalPage, ProposalRepo};
use super::evolution;
use super::evolution::{ProposalEvolution, ProposalInterdiff};
use super::links;
use super::links::{
    AddProposalLink, ConfirmedMerge, MergeSetPlan, MergeSetResult, ProposalLinks, Reference,
};
use super::merge;
use super::merge::{MergeOptions, MergeResult};
use super::ranges;
use super::reviews;
use super::reviews::{
    ProposalReviewProgress, ProposalReviewView, ProposalTimeline, ReviewScope, SubmitReview,
};
use super::service;
use super::service::{
    CreateProposal, OpenedProposal, ProposalFilter, ProposalPatch, ProposalSort, ProposalSource,
};
use super::threads;
use super::threads::{DeletedComment, DiffThread, DiffThreads, RangeThreads, ThreadDraft};
use super::web_index;
use super::web_index::{ProposalIndexData, ProposalPreview};
use crate::AppState;
use crate::server::access;
use crate::server::auth::{SignedIn, Visitor};
use crate::server::entities::user;
use crate::server::enums::{ProposalLinkKind, ProposalReviewState, ProposalState};
use crate::server::error::{ApiError, ApiResult};
use crate::server::reads::{self, DiffView};
use crate::server::storage::ProjectPath;
use crate::server::subprojects;
use crate::server::visitors;

/// `err` as an issue of the form field at `field`.
fn issue_at<T>(err: ApiError, field: FieldPath<T>) -> ActionError {
    field_issue(err.code, err.message).at(field).into()
}

/// `err` as an issue of the comment body at `field` when the body is what it rejects.
fn body_error<T>(err: ApiError, field: FieldPath<T>) -> ActionError {
    match err.code {
        "bad_body" | "empty_review" => issue_at(err, field),
        _ => err.into(),
    }
}

/// The proposals of the project at `path` and its subprojects, filtered by repository, state,
/// author, source ref, readiness, or text.
#[treat::rpc]
pub async fn project_proposals(
    state: &AppState,
    visitor: Extract<Visitor>,
    path: String,
    repo: Option<ProposalRepo>,
    proposal_state: Option<ProposalState>,
    author: Option<String>,
    source_ref: Option<String>,
    search: Option<String>,
    sort: Option<ProposalSort>,
    ready_only: bool,
    offset: Option<u64>,
    limit: Option<u64>,
) -> ApiResult<ProposalPage> {
    // Each search, and each set of filters, is a page of its own.
    let narrowed = ready_only || author.is_some() || source_ref.is_some() || search.is_some();
    if narrowed && visitor.user().is_none() {
        visitor.fail_page();
        return Err(access::sign_in_required());
    }
    let filter = ProposalFilter {
        repo,
        state: proposal_state,
        author,
        source_ref,
        search,
        sort: sort.unwrap_or_default(),
        ready_only,
        offset: offset.unwrap_or(0),
        limit,
    };
    let (path, permit) = visitors::page_read(state, &visitor, &path).await?;
    visitors::within(&permit, service::list(state, visitor.user(), &path, filter)).await
}

/// The counts, authors, and recently merged proposals of the project at `path` and its
/// subprojects, or of the `repo` of them, and the propose-able bookmarks of the project.
#[treat::rpc]
pub async fn proposal_index(
    state: &AppState,
    visitor: Extract<Visitor>,
    path: String,
    repo: Option<ProposalRepo>,
) -> ApiResult<ProposalIndexData> {
    let (path, permit) = visitors::page_read(state, &visitor, &path).await?;
    visitors::within(
        &permit,
        web_index::index(state, visitor.user(), &path, repo),
    )
    .await
}

/// The path of the repository that holds proposal `#number` of the project at `path`: the project
/// or one of its subprojects. The page of a proposal has the project's URL, and passes this path
/// to every other function.
#[treat::rpc]
pub async fn locate_proposal(
    state: &AppState,
    visitor: Extract<Visitor>,
    path: String,
    number: i32,
) -> ApiResult<String> {
    let (path, _permit) = visitors::page_read(state, &visitor, &path).await?;
    let project = access::readable(&state.db, visitor.id(), path.as_str()).await?;
    let found = subprojects::locate(&state.db, &project, number).await?;
    found
        .map(|project| project.path)
        .ok_or_else(|| service::not_found(path.as_str(), number, None))
}

/// The stack, derived title and body, and Tier 2 choke points of proposing `bookmark` to
/// `to_bookmark` (the project's default bookmark when unset).
#[treat::rpc]
pub async fn proposal_preview(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    bookmark: String,
    to_bookmark: Option<String>,
) -> ApiResult<ProposalPreview> {
    let path = access::project_path(state, &signed_in.user().id, &path).await?;
    web_index::preview(state, &path, &bookmark, to_bookmark).await
}

/// Proposal `#number` of the project at `path`.
#[treat::rpc]
pub async fn proposal_detail(
    state: &AppState,
    visitor: Extract<Visitor>,
    path: String,
    number: i32,
) -> ApiResult<ProposalDetail> {
    let (path, permit) = visitors::page_read(state, &visitor, &path).await?;
    visitors::within(
        &permit,
        service::detail(state, visitor.user(), &path, number),
    )
    .await
}

/// The form that proposes the changes of `bookmark` to `to_bookmark`.
#[treat::schema]
pub struct NewProposalForm {
    pub path: String,
    pub bookmark: String,
    pub to_bookmark: String,
    #[check(max_length(200))]
    pub title: String,
    #[check(max_bytes(65536))]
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
    let path = access::project_path(state, &signed_in.user().id, &form.path).await?;
    let input = CreateProposal {
        title: form.title,
        body: form.body.trim().to_owned(),
        to_bookmark: Some(form.to_bookmark),
        draft: form.draft,
        cuts: form.cuts,
        closes: form.closes,
        source: ProposalSource::Bookmark(form.bookmark),
    };
    let created = service::create(state, signed_in.user(), &path, input)
        .await
        .map_err(|err| match err.code {
            "bad_title" => issue_at(err, treat::field!(NewProposalForm.title)),
            "bad_body" => issue_at(err, treat::field!(NewProposalForm.body)),
            "bad_cut" => issue_at(err, treat::field!(NewProposalForm.cuts)),
            "issue_not_found" => issue_at(err, treat::field!(NewProposalForm.closes)),
            _ => err.into(),
        })?;
    let number = created.proposal.number;
    state.live.touch(path.as_str()).await;
    let page = path.root();
    let href = treat::href!(
        "/[owner]/[project]/proposals/[number]",
        owner = page.owner(),
        project = page.name(),
        number = number
    )?;
    Err(treat::redirect_local(href).into())
}

/// The form that edits the title, description, and closed issues of proposal `#number`.
#[treat::schema]
pub struct EditProposalForm {
    pub path: String,
    pub number: i32,
    #[check(max_length(200))]
    pub title: String,
    #[check(max_bytes(65536))]
    pub body: String,
    /// Numbers of issues of the project the proposal closes, replacing its current links.
    pub closes: Vec<i64>,
    /// The values that the form was opened with. Only what differs from them is changed.
    pub opened_title: String,
    pub opened_body: String,
    pub opened_closes: Vec<i64>,
}

/// Edits the title, description, and closed issues of proposal `#number`. It fails with
/// `stale_state` if someone else changed the same one since the form was opened.
#[treat::rpc(browser)]
pub async fn edit_proposal(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    form: ValidatedForm<EditProposalForm>,
) -> ActionResult<()> {
    let form = form.into_inner();
    let path = access::project_path(state, &signed_in.user().id, &form.path).await?;
    let patch = ProposalPatch {
        title: Some(form.title),
        body: Some(form.body),
        state: None,
        reopen: false,
        closes: Some(form.closes),
        opened: Some(OpenedProposal {
            title: form.opened_title,
            body: form.opened_body,
            closes: form.opened_closes,
        }),
    };
    service::update(state, signed_in.user(), &path, form.number, patch)
        .await
        .map_err(|err| match err.code {
            "bad_title" => issue_at(err, treat::field!(EditProposalForm.title)),
            "bad_body" => issue_at(err, treat::field!(EditProposalForm.body)),
            "issue_not_found" => issue_at(err, treat::field!(EditProposalForm.closes)),
            _ => err.into(),
        })?;
    state.live.touch(path.as_str()).await;
    Ok(())
}

/// Opens the closed proposal `#number` again, as a draft if it was one.
#[treat::rpc(browser)]
pub async fn reopen_proposal(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
) -> ApiResult<ProposalDetail> {
    let path = access::project_path(state, &signed_in.user().id, &path).await?;
    let detail = service::reopen(state, signed_in.user(), &path, number).await?;
    state.live.touch(path.as_str()).await;
    Ok(detail)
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
    let path = access::project_path(state, &signed_in.user().id, &path).await?;
    let patch = ProposalPatch {
        state: Some(proposal_state),
        ..ProposalPatch::default()
    };
    let detail = service::update(state, signed_in.user(), &path, number, patch).await?;
    state.live.touch(path.as_str()).await;
    Ok(detail)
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
    let path = access::project_path(state, &signed_in.user().id, &path).await?;
    let detail = service::set_cut(state, signed_in.user(), &path, number, &change_id, None).await?;
    state.live.touch(path.as_str()).await;
    Ok(detail)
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
    let path = access::project_path(state, &signed_in.user().id, &path).await?;
    let detail = service::set_cut(state, signed_in.user(), &path, number, &to, Some(&from)).await?;
    state.live.touch(path.as_str()).await;
    Ok(detail)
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
    let path = access::project_path(state, &signed_in.user().id, &path).await?;
    let detail = service::remove_cut(state, signed_in.user(), &path, number, &change_id).await?;
    state.live.touch(path.as_str()).await;
    Ok(detail)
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
    let path = access::project_path(state, &signed_in.user().id, &path).await?;
    service::set_group_draft(state, signed_in.user(), &path, number, &group_id, draft).await?;
    state.live.touch(path.as_str()).await;
    Ok(())
}

/// The links of proposal `#number`, in both directions.
#[treat::rpc]
pub async fn proposal_links(
    state: &AppState,
    visitor: Extract<Visitor>,
    path: String,
    number: i32,
) -> ApiResult<ProposalLinks> {
    let (path, permit) = visitors::page_read(state, &visitor, &path).await?;
    visitors::within(&permit, links::list(state, visitor.user(), &path, number)).await
}

/// Links proposal `#number` to `to`, which is `owner/name#N`, or `#N` in the same project and its
/// subprojects.
#[treat::rpc(browser)]
pub async fn add_proposal_link(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
    to: String,
    kind: ProposalLinkKind,
) -> ApiResult<ProposalLinks> {
    let path = access::project_path(state, &signed_in.user().id, &path).await?;
    let input = AddProposalLink { to, kind };
    links::add(state, signed_in.user(), &path, number, input).await
}

/// Removes the link from proposal `#number` to `to` (as [`add_proposal_link`] takes it).
#[treat::rpc(browser)]
pub async fn remove_proposal_link(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
    to: String,
) -> ApiResult<ProposalLinks> {
    let path = access::project_path(state, &signed_in.user().id, &path).await?;
    let to = Reference::parse(&to, &path)?;
    links::remove(state, signed_in.user(), &path, number, &to).await
}

/// Removes the links of `kind` from proposal `#number` to every proposal that the viewer may not
/// read.
#[treat::rpc(browser)]
pub async fn remove_hidden_proposal_links(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
    kind: ProposalLinkKind,
) -> ApiResult<ProposalLinks> {
    let path = access::project_path(state, &signed_in.user().id, &path).await?;
    links::remove_hidden(state, signed_in.user(), &path, number, kind).await
}

/// The form that reviews proposal `#number`.
#[treat::schema]
pub struct ProposalReviewForm {
    pub path: String,
    pub number: i32,
    pub review_state: ProposalReviewState,
    #[check(max_bytes(65536))]
    pub body: String,
    /// The unmerged group reviewed; empty for the whole unmerged stack.
    pub group_id: String,
    /// The commits of that group that the reviewer saw, oldest first.
    pub commit_ids: Vec<String>,
    /// The head the reviewer saw.
    pub head_commit_id: String,
}

/// Submits a review of proposal `#number`: `approved`, `changes_requested`, or `commented`, of
/// the unmerged group `group_id` or of the whole unmerged stack. It submits the caller's pending
/// diff comments, and fails `stale_state` when the proposal's head moved since `head_commit_id`, or
/// the group has other commits than `commit_ids`.
#[treat::rpc(browser)]
pub async fn submit_proposal_review(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    form: ValidatedForm<ProposalReviewForm>,
) -> ActionResult<()> {
    let form = form.into_inner();
    let path = access::project_path(state, &signed_in.user().id, &form.path).await?;
    let input = SubmitReview {
        state: form.review_state,
        body: Some(form.body),
        scope: (!form.group_id.is_empty()).then_some(ReviewScope {
            group_id: form.group_id,
            commit_ids: form.commit_ids,
        }),
        head_commit_id: Some(form.head_commit_id),
    };
    reviews::submit(state, signed_in.user(), &path, form.number, input)
        .await
        .map_err(|err| body_error(err, treat::field!(ProposalReviewForm.body)))?;
    state.live.touch(path.as_str()).await;
    Ok(())
}

/// The reviews of proposal `#number`, oldest first.
#[treat::rpc]
pub async fn proposal_reviews(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
) -> ApiResult<Vec<ProposalReviewView>> {
    let path = access::project_path(state, &signed_in.user().id, &path).await?;
    reviews::list(state, &path, number).await
}

/// The caller's files viewed and changes reviewed on proposal `#number` that are still valid.
#[treat::rpc]
pub async fn proposal_review_progress(
    state: &AppState,
    visitor: Extract<Visitor>,
    path: String,
    number: i32,
) -> ApiResult<ProposalReviewProgress> {
    let (path, permit) = visitors::page_read(state, &visitor, &path).await?;
    visitors::within(
        &permit,
        reviews::progress(state, visitor.user(), &path, number),
    )
    .await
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
    let path = access::project_path(state, &signed_in.user().id, &path).await?;
    let caller = signed_in.user();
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
    let path = access::project_path(state, &signed_in.user().id, &path).await?;
    let caller = signed_in.user();
    let progress =
        reviews::set_change_reviewed(state, caller, &path, number, &change_id, reviewed).await?;
    state.live.touch(path.as_str()).await;
    Ok(progress)
}

/// The form that comments on proposal `#number` without submitting a review.
#[treat::schema]
pub struct ProposalCommentForm {
    pub path: String,
    pub number: i32,
    #[check(non_empty, max_bytes(65536))]
    pub body: String,
}

/// Adds a comment to the proposal conversation without submitting a review.
#[treat::rpc(browser)]
pub async fn comment_on_proposal(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    form: ValidatedForm<ProposalCommentForm>,
) -> ActionResult<()> {
    let form = form.into_inner();
    let path = access::project_path(state, &signed_in.user().id, &form.path).await?;
    reviews::add_comment(state, signed_in.user(), &path, form.number, &form.body)
        .await
        .map_err(|err| body_error(err, treat::field!(ProposalCommentForm.body)))?;
    state.live.touch(path.as_str()).await;
    Ok(())
}

/// A page of the activity timeline of proposal `#number`: comments, reviews, events, and revisions,
/// oldest first. The last page, or the one that ends with the entry `until`.
#[treat::rpc]
pub async fn proposal_timeline(
    state: &AppState,
    visitor: Extract<Visitor>,
    path: String,
    number: i32,
    until: Option<String>,
) -> ApiResult<ProposalTimeline> {
    let (path, permit) = visitors::page_read(state, &visitor, &path).await?;
    visitors::within(
        &permit,
        reviews::timeline(state, visitor.user(), &path, number, until.as_deref()),
    )
    .await
}

/// The Evolution matrix of proposal `#number`: each change across the revisions.
#[treat::rpc]
pub async fn proposal_evolution(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
) -> ApiResult<ProposalEvolution> {
    let path = access::project_path(state, &signed_in.user().id, &path).await?;
    evolution::evolution(state, signed_in.user(), &path, number).await
}

/// The interdiff of proposal `#number` from revision `from` (default: the one before `to`) to
/// revision `to` (default: the latest).
#[treat::rpc]
pub async fn proposal_interdiff(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
    from: Option<i32>,
    to: Option<i32>,
    hide_rebase_only: bool,
) -> ApiResult<ProposalInterdiff> {
    let path = access::project_path(state, &signed_in.user().id, &path).await?;
    evolution::interdiff(state, &path, number, from, to, hide_rebase_only).await
}

/// The diff threads of proposal `#number` positioned at `revision` (default: the latest), with
/// per-file counts.
#[treat::rpc]
pub async fn proposal_threads(
    state: &AppState,
    visitor: Extract<Visitor>,
    path: String,
    number: i32,
    revision: Option<i64>,
) -> ApiResult<DiffThreads> {
    if revision.is_some() && visitor.user().is_none() {
        visitor.fail_page();
        return Err(access::sign_in_required());
    }
    let (path, permit) = visitors::page_read(state, &visitor, &path).await?;
    let list = threads::list(state, visitor.user(), &path, number, revision);
    visitors::within(&permit, list).await
}

/// Refuses a visitor the diff between commits that proposal `#number` doesn't name: any two commits
/// of the project would be a page of their own.
async fn check_range(
    state: &AppState,
    viewer: Option<&user::Model>,
    path: &ProjectPath,
    number: i32,
    range: [&str; 2],
) -> ApiResult<()> {
    if viewer.is_some() {
        return Ok(());
    }
    let detail = service::detail(state, None, path, number).await?;
    let groups = detail.groups.iter().flat_map(|group| {
        [
            &group.tip_commit_id,
            &group.merged_base_commit_id,
            &group.merged_head_commit_id,
        ]
    });
    let named: HashSet<&str> = [
        &detail.proposal.base_commit_id,
        &detail.proposal.head_commit_id,
    ]
    .into_iter()
    .chain(groups)
    .flatten()
    .chain(detail.commits.iter().map(|commit| &commit.commit_id))
    .map(String::as_str)
    .collect();
    if range.iter().all(|commit| named.contains(commit)) {
        Ok(())
    } else {
        Err(access::sign_in_required())
    }
}

/// What the commits `from..to` of proposal `#number` changed: of its stack, of a group, or of what
/// landed. The changes start where `to` left the history of `from` ([`ranges`]).
#[treat::rpc]
pub async fn proposal_diff(
    state: &AppState,
    visitor: Extract<Visitor>,
    path: String,
    number: i32,
    from: String,
    to: String,
) -> ApiResult<DiffView> {
    let (path, permit) = visitors::page_read(state, &visitor, &path).await?;
    let diff = async {
        check_range(state, visitor.user(), &path, number, [&from, &to]).await?;
        let ranges = ranges::of(state, &path, number, &from, &to).await?;
        reads::combined(state, &path, ranges).await
    };
    visitors::within(&permit, diff).await
}

/// Positions visible threads on the old and new sides of a displayed combined diff.
#[treat::rpc]
pub async fn proposal_range_threads(
    state: &AppState,
    visitor: Extract<Visitor>,
    path: String,
    number: i32,
    from: String,
    to: String,
) -> ApiResult<RangeThreads> {
    let (path, permit) = visitors::page_read(state, &visitor, &path).await?;
    let list = async {
        check_range(state, visitor.user(), &path, number, [&from, &to]).await?;
        threads::list_range(state, visitor.user(), &path, number, &from, &to).await
    };
    visitors::within(&permit, list).await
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
    let path = access::project_path(state, &signed_in.user().id, &path).await?;
    let created = threads::create(state, signed_in.user(), &path, number, thread.into()).await?;
    state.live.touch(path.as_str()).await;
    Ok(created)
}

/// The form that replies to diff thread `thread_id`.
#[treat::schema]
pub struct ThreadReplyForm {
    pub path: String,
    pub number: i32,
    pub thread_id: String,
    #[check(non_empty, max_bytes(65536))]
    pub body: String,
}

/// Replies to diff thread `thread_id`.
#[treat::rpc(browser)]
pub async fn reply_proposal_thread(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    form: ValidatedForm<ThreadReplyForm>,
) -> ActionResult<()> {
    let form = form.into_inner();
    let path = access::project_path(state, &signed_in.user().id, &form.path).await?;
    let input = threads::NewComment {
        body: form.body,
        pending: false,
    };
    threads::reply(
        state,
        signed_in.user(),
        &path,
        form.number,
        &form.thread_id,
        input,
    )
    .await
    .map_err(|err| body_error(err, treat::field!(ThreadReplyForm.body)))?;
    state.live.touch(path.as_str()).await;
    Ok(())
}

/// The form that edits the caller's comment `comment_id` of diff thread `thread_id`.
#[treat::schema]
pub struct ThreadCommentEditForm {
    pub path: String,
    pub number: i32,
    pub thread_id: String,
    pub comment_id: String,
    #[check(non_empty, max_bytes(65536))]
    pub body: String,
}

/// Edits the caller's comment `comment_id` of diff thread `thread_id`.
#[treat::rpc(browser)]
pub async fn edit_proposal_thread_comment(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    form: ValidatedForm<ThreadCommentEditForm>,
) -> ActionResult<()> {
    let form = form.into_inner();
    let path = access::project_path(state, &signed_in.user().id, &form.path).await?;
    let input = threads::CommentEdit { body: form.body };
    let user = signed_in.user();
    threads::edit_comment(
        state,
        user,
        &path,
        form.number,
        &form.thread_id,
        &form.comment_id,
        input,
    )
    .await
    .map_err(|err| body_error(err, treat::field!(ThreadCommentEditForm.body)))?;
    state.live.touch(path.as_str()).await;
    Ok(())
}

/// Deletes the comment `comment_id` of diff thread `thread_id`: one of the caller, or as a
/// maintainer that of anyone.
#[treat::rpc(browser)]
pub async fn delete_proposal_thread_comment(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
    thread_id: String,
    comment_id: String,
) -> ApiResult<DeletedComment> {
    let path = access::project_path(state, &signed_in.user().id, &path).await?;
    let user = signed_in.user();
    let deleted =
        threads::delete_comment(state, user, &path, number, &thread_id, &comment_id).await?;
    state.live.touch(path.as_str()).await;
    Ok(deleted)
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
    let path = access::project_path(state, &signed_in.user().id, &path).await?;
    let thread =
        threads::set_resolved(state, signed_in.user(), &path, number, &thread_id, resolved).await?;
    state.live.touch(path.as_str()).await;
    Ok(thread)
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
    let path = access::project_path(state, &signed_in.user().id, &path).await?;
    merge::preview(state, signed_in.user(), &path, number, options.into()).await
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
    let path = access::project_path(state, &signed_in.user().id, &path).await?;
    merge::merge(state, signed_in.user(), &path, number, options.into()).await
}

/// Plans merging proposal `#number` after every unmerged proposal it depends on, without
/// publishing anything.
#[treat::rpc(browser)]
pub async fn plan_merge_set(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
) -> ApiResult<MergeSetPlan> {
    let path = access::project_path(state, &signed_in.user().id, &path).await?;
    links::plan(state, signed_in.user(), &path, number).await
}

/// Merges proposal `#number` after every unmerged proposal it depends on, if `proposals` still
/// are what [`plan_merge_set`] plans. It fails only when the first merge does.
#[treat::rpc(browser)]
pub async fn merge_set(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i32,
    proposals: Vec<ConfirmedMerge>,
) -> ApiResult<MergeSetResult> {
    let path = access::project_path(state, &signed_in.user().id, &path).await?;
    links::merge_set(state, signed_in.user(), &path, number, proposals).await
}
