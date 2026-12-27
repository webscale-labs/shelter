//! The data behind the Proposals list and the bookmark-proposal creation page.
//!
//! Alongside the list, [`index`] gives the page its state counts, authors, pushed bookmarks
//! without an active proposal, and the most recently merged proposals. [`preview`] reads a
//! pushed bookmark's stack against the project's default bookmark (or an explicit target) with
//! the same [`Stack`] engine the create path validates, so the page can show the exact commits,
//! line counts, and Tier 2 choke points before [`super::rpc::create_proposal`] writes anything.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use sea_orm::sea_query::{Expr, ExprTrait};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QuerySelect};
use shelter_proto::pb;
use shelter_proto::refs::is_reserved_bookmark_name;
use shelter_proto::rest::breaks_line;

use super::dto::{ProposalRepo, ProposalSummary};
use super::merge;
use super::rows;
use super::service::{self, ProposalFilter, Target};
use super::stack;
use super::stack::Stack;
use crate::AppState;
use crate::server::entities::{proposal, user, work_item};
use crate::server::enums::{ProposalSourceKind, ProposalState};
use crate::server::error::{ApiError, ApiResult};
use crate::server::num::saturating_i64;
use crate::server::reads;
use crate::server::repo::diffs::FileDiff;
use crate::server::repo::merges;
use crate::server::repo::snapshot::{CommitInfo, Snapshot};
use crate::server::storage::ProjectPath;
use crate::server::typeid::{ProjectId, UserId};

/// The proposals of a list, by state.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProposalCounts {
    pub open: i64,
    pub draft: i64,
    pub merged: i64,
    pub closed: i64,
}

/// A pushed bookmark that has no active proposal yet, so the sidebar may offer to propose it.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposalBookmark {
    pub name: String,
    /// The shortest prefix that identifies the head change.
    pub head_change_prefix: String,
    /// When the head change was committed (not when the bookmark was pushed, which the view
    /// does not record).
    pub head_committed_at: DateTime<Utc>,
}

/// Everything the Proposals list needs besides the proposal page itself.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposalIndexData {
    /// The repositories of the project and its subprojects, to filter by; empty without a
    /// subproject.
    pub repos: Vec<ProposalRepo>,
    pub counts: ProposalCounts,
    /// Usernames with at least one proposal, sorted.
    pub authors: Vec<String>,
    /// Pushed bookmarks of the project itself without an active proposal, sorted by name.
    pub bookmarks: Vec<ProposalBookmark>,
    /// The last few merged proposals, most recently updated first.
    pub recently_merged: Vec<ProposalSummary>,
}

/// One commit of a bookmark's stack, as the creation page shows it.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposalPreviewCommit {
    pub commit_id: String,
    /// Reverse hex.
    pub change_id: String,
    /// The shortest leading reverse-hex digits of `change_id` that identify the change.
    pub change_prefix: String,
    /// The first line of the description.
    pub description: String,
    pub additions: Option<i64>,
    pub deletions: Option<i64>,
    /// A merge-group cut may follow this commit (the next commit starts another group).
    pub cut_after: bool,
    pub conflicted: bool,
}

/// A pushed bookmark's stack against its target, as a new proposal would see it.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposalPreview {
    pub bookmark: String,
    pub to_bookmark: String,
    /// The commits of `base..head`, parents (oldest) first.
    pub commits: Vec<ProposalPreviewCommit>,
    /// The title the CLI would derive: the first line of the oldest change's description.
    pub title: String,
    /// The description bodies of the bookmark's changes, in stack order.
    pub body: String,
    /// An existing change is conflicted or rebasing the stack onto the target introduces a conflict.
    pub conflicted: bool,
    /// Rebasing the stack onto the target is too complex for the server
    /// ([`merges`](crate::server::repo::merges)), so nobody can merge it here as it is.
    pub too_complex: bool,
}

/// Most bookmarks [`index`] offers to propose.
const MAX_BOOKMARKS: usize = 12;
/// Most commits of a preview with line counts.
const MAX_COUNTED_COMMITS: usize = 12;
/// Longest preview body, in bytes.
const MAX_PREVIEW_BODY: usize = 20_000;

/// The counts, authors, and recently merged proposals of the project at `path` and its
/// subprojects, or only of the `repo` of them, and the propose-able bookmarks of the project.
pub(super) async fn index(
    state: &AppState,
    caller: Option<&user::Model>,
    path: &ProjectPath,
    repo: Option<ProposalRepo>,
) -> ApiResult<ProposalIndexData> {
    let target = service::target(state, path).await?;
    let project_id = target.row.id.clone();
    let family = service::repositories(state, path, None).await?;
    let repos: Vec<ProposalRepo> = (family.iter())
        .map(|project| ProposalRepo::of(&project.path))
        .collect();
    let ids: Vec<ProjectId> = (family.into_iter().zip(&repos))
        .filter(|(_, of)| repo.is_none_or(|repo| repo == **of))
        .map(|(project, _)| project.id)
        .collect();

    let by_state: Vec<(ProposalState, i64)> = proposal::Entity::find()
        .select_only()
        .column(proposal::Column::State)
        .column_as(
            Expr::col((proposal::Entity, proposal::Column::Id)).count(),
            "count",
        )
        .inner_join(work_item::Entity)
        .filter(work_item::Column::ProjectId.is_in(ids.clone()))
        .group_by(proposal::Column::State)
        .into_tuple()
        .all(&state.db)
        .await?;
    let mut counts = ProposalCounts::default();
    for (proposal_state, count) in by_state {
        let slot = match proposal_state {
            ProposalState::Open => &mut counts.open,
            ProposalState::Draft => &mut counts.draft,
            ProposalState::Merged => &mut counts.merged,
            ProposalState::Closed => &mut counts.closed,
        };
        *slot = count;
    }

    let author_ids = proposal::Entity::find()
        .select_only()
        .column(proposal::Column::AuthorId)
        .inner_join(work_item::Entity)
        .filter(work_item::Column::ProjectId.is_in(ids))
        .distinct()
        .into_tuple::<UserId>()
        .all(&state.db)
        .await?;
    let mut authors: Vec<String> = service::usernames(state, author_ids)
        .await?
        .into_values()
        .collect();
    authors.sort();

    let (snapshot, view) = service::snapshot_view(state, &target.project).await?;
    let active = rows::active(&state.db, &project_id).await?;
    let in_use: HashSet<&str> = active
        .iter()
        .filter(|row| row.proposal.source_kind == ProposalSourceKind::Bookmark)
        .map(|row| row.proposal.source_ref.as_str())
        .collect();
    let mut offered: Vec<(&str, CommitId)> = Vec::new();
    // A visitor proposes nothing.
    for bookmark in view.bookmarks.iter().filter(|_| caller.is_some()) {
        let name = bookmark.name.as_str();
        if name == target.row.default_bookmark
            || is_reserved_bookmark_name(name)
            || in_use.contains(&name)
        {
            continue;
        }
        if let Some(head) = bookmark.target.as_ref().and_then(pb::RefTarget::as_normal) {
            offered.push((name, CommitId::new(head.to_vec())));
        }
    }
    let trunk = service::bookmark_head(&view, &target.row.default_bookmark);
    if let (Ok(trunk), false) = (trunk, offered.is_empty()) {
        let trunk = CommitId::new(trunk.to_vec());
        let heads: Vec<CommitId> = offered.iter().map(|(_, head)| head.clone()).collect();
        let merged = stack::on_target(&target.project, &trunk, heads).await?;
        offered.retain(|(_, head)| !merged.contains(head));
    }
    let mut bookmarks = Vec::new();
    for (name, head) in offered {
        let Ok(info) = snapshot.commit(&head).await else {
            continue;
        };
        bookmarks.push(ProposalBookmark {
            name: name.to_owned(),
            head_change_prefix: change_prefix(&info),
            head_committed_at: reads::utc(&info.committer.timestamp),
        });
        if bookmarks.len() == MAX_BOOKMARKS {
            break;
        }
    }
    bookmarks.sort_by(|a, b| a.name.cmp(&b.name));

    let recently_merged = service::list(
        state,
        caller,
        path,
        ProposalFilter {
            repo,
            state: Some(ProposalState::Merged),
            limit: Some(2),
            ..ProposalFilter::default()
        },
    )
    .await?
    .proposals;

    Ok(ProposalIndexData {
        repos: if repos.len() > 1 { repos } else { Vec::new() },
        counts,
        authors,
        bookmarks,
        recently_merged,
    })
}

/// The stack, derived title and body, and Tier 2 choke points of proposing `bookmark` to
/// `to_bookmark` (the project's default bookmark when unset).
pub(super) async fn preview(
    state: &AppState,
    path: &ProjectPath,
    bookmark: &str,
    to_bookmark: Option<String>,
) -> ApiResult<ProposalPreview> {
    let target: Target = service::target(state, path).await?;
    let to_bookmark = to_bookmark.unwrap_or_else(|| target.row.default_bookmark.clone());
    service::check_bookmark_source(state, &target, bookmark, &to_bookmark).await?;
    let (snapshot, view) = service::snapshot_view(state, &target.project).await?;
    let base = service::bookmark_head(&view, &to_bookmark)?;
    let head = service::bookmark_head(&view, bookmark)?;
    let stack = stack::load(
        &snapshot,
        &CommitId::new(base.to_vec()),
        &CommitId::new(head.to_vec()),
    )
    .await?;
    if stack.is_empty() || stack.is_landed() {
        return Err(ApiError::bad_request(
            "empty_proposal",
            format!("the changes are already in {to_bookmark}"),
        ));
    }
    let (conflicted, too_complex) = match merge::preview_conflicts(&snapshot, &stack).await {
        Err(err) if merges::is_too_complex(&err) => (false, true),
        conflicted => (conflicted?, false),
    };
    let (commits, title, body) = preview_commits(&snapshot, &stack).await?;
    Ok(ProposalPreview {
        bookmark: bookmark.to_owned(),
        to_bookmark,
        commits,
        title,
        body,
        conflicted,
        too_complex,
    })
}

/// The commits of `stack` with the title and body they derive. The line counts of the first
/// [`MAX_COUNTED_COMMITS`] share one diff deadline.
async fn preview_commits(
    snapshot: &Snapshot,
    stack: &Stack,
) -> ApiResult<(Vec<ProposalPreviewCommit>, String, String)> {
    let deadline = tokio::time::Instant::now() + snapshot.project().limits().revset_timeout;
    let mut commits = Vec::with_capacity(stack.len());
    let mut title = String::new();
    let mut body = String::new();
    for (index, commit) in stack.commits().iter().enumerate() {
        let info = snapshot.commit(&commit.commit_id).await?;
        let (subject, rest) = info
            .description
            .split_once('\n')
            .unwrap_or((&info.description, ""));
        if index == 0 {
            title = subject.trim().replace(breaks_line, " ");
        }
        let rest = rest.trim();
        if !rest.is_empty()
            && body.len().saturating_add(rest.len()).saturating_add(2) <= MAX_PREVIEW_BODY
        {
            if !body.is_empty() {
                body.push_str("\n\n");
            }
            body.push_str(rest);
        }
        let stats = if index < MAX_COUNTED_COMMITS && tokio::time::Instant::now() < deadline {
            tokio::time::timeout_at(deadline, snapshot.commit_diff(&commit.commit_id))
                .await
                .ok()
                .and_then(Result::ok)
                .filter(|diff| {
                    !diff.truncated
                        && diff.changed == diff.files.len()
                        && !diff.files.iter().any(|file| file.too_large)
                })
        } else {
            None
        };
        let lines = |count: fn(&FileDiff) -> usize| {
            stats
                .as_ref()
                .map(|diff| saturating_i64(diff.files.iter().map(count).sum::<usize>()))
        };
        commits.push(ProposalPreviewCommit {
            commit_id: commit.commit_id.hex(),
            change_id: commit.change_id.reverse_hex(),
            change_prefix: change_prefix(&info),
            description: subject.to_owned(),
            additions: lines(|file| file.additions),
            deletions: lines(|file| file.deletions),
            cut_after: stack.cut_index(&commit.change_id).is_ok(),
            conflicted: commit.conflicted,
        });
    }
    Ok((commits, title, body))
}

/// The shortest reverse-hex prefix that identifies the change of `info`.
fn change_prefix(info: &CommitInfo) -> String {
    let hex = info.change_id.reverse_hex();
    let len = info.change_prefix_len.clamp(1, hex.len());
    hex[..len].to_owned()
}
