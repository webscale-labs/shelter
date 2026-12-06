//! Treat RPCs behind the Proposals list and the bookmark-proposal creation page.
//!
//! Alongside the list, [`proposal_index`] gives the page real state counts, authors, pushed
//! bookmarks without an active proposal, and the most recently merged proposals.
//! [`proposal_preview`] reads a pushed bookmark's stack against the project's default bookmark
//! (or an explicit target) with the same [`Stack`] engine the create path validates, so the page
//! can show the exact commits, line counts, and Tier 2 choke points before
//! [`super::rpc::create_proposal`] writes anything.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, QuerySelect};
use shelter_proto::pb;
use shelter_proto::refs::is_reserved_bookmark_name;
use treat::extract::Extract;

use crate::AppState;
use crate::server::auth::SignedIn;
use crate::server::entities::{proposal, user, work_item};
use crate::server::enums::{ProposalSourceKind, ProposalState};
use crate::server::error::ApiError;
use crate::server::reads;
use crate::server::repo::snapshot::Snapshot;
use crate::server::signing::KeyRing;
use crate::server::typeid::UserId;

use super::dto::ProposalSummary;
use super::rows::{self, db_err};
use super::rpc::rpc_error;
use super::service::{self, ProposalFilter};
use super::stack::Stack;

/// The proposals of a project, by state.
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
    pub counts: ProposalCounts,
    /// Usernames with at least one proposal in the project, sorted.
    pub authors: Vec<String>,
    /// Pushed bookmarks without an active proposal, sorted by name.
    pub bookmarks: Vec<ProposalBookmark>,
    /// The last few merged proposals, most recently updated first.
    pub recently_merged: Vec<ProposalSummary>,
    /// The project requires checks to pass (no check system is configured, so this does not block).
    pub checks_required: bool,
}

/// One commit of a bookmark's stack, as the creation page shows it.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposalPreviewCommit {
    pub commit_id: String,
    /// Reverse hex.
    pub change_id: String,
    /// The leading reverse-hex digits of `change_id` that identify the change.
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
    pub base_change_prefix: String,
    /// The commits of `base..head`, parents (oldest) first.
    pub commits: Vec<ProposalPreviewCommit>,
    /// The title the CLI would derive: the first line of the oldest change's description.
    pub title: String,
    /// The description bodies of the bookmark's changes, in stack order.
    pub body: String,
    /// Some commit of the stack has a conflicted tree.
    pub conflicted: bool,
    /// Every commit of the stack carries a verified signature.
    pub signed: bool,
}

/// The counts, authors, propose-able bookmarks, and recently merged proposals of the project at
/// `path`.
#[treat::rpc]
pub async fn proposal_index(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
) -> treat::Result<ProposalIndexData> {
    async {
        let caller = signed_in.0.0.user();
        let path = reads::project_path(&path)?;
        let target = service::target(state, &path).await?;
        let project_id = target.row.id.clone();

        let count = |proposal_state: ProposalState| {
            let project_id = project_id.clone();
            async move {
                proposal::Entity::find()
                    .inner_join(work_item::Entity)
                    .filter(work_item::Column::ProjectId.eq(project_id))
                    .filter(proposal::Column::State.eq(proposal_state))
                    .count(&state.db)
                    .await
                    .map(|count| i64::try_from(count).unwrap_or(i64::MAX))
            }
        };
        let counts = ProposalCounts {
            open: count(ProposalState::Open).await.map_err(rows::db_err)?,
            draft: count(ProposalState::Draft).await.map_err(rows::db_err)?,
            merged: count(ProposalState::Merged).await.map_err(rows::db_err)?,
            closed: count(ProposalState::Closed).await.map_err(rows::db_err)?,
        };

        let author_ids = proposal::Entity::find()
            .select_only()
            .column(proposal::Column::AuthorId)
            .inner_join(work_item::Entity)
            .filter(work_item::Column::ProjectId.eq(project_id.clone()))
            .distinct()
            .into_tuple::<UserId>()
            .all(&state.db)
            .await
            .map_err(rows::db_err)?;
        let mut authors: Vec<String> = if author_ids.is_empty() {
            Vec::new()
        } else {
            user::Entity::find()
                .filter(user::Column::Id.is_in(author_ids))
                .all(&state.db)
                .await
                .map_err(rows::db_err)?
                .into_iter()
                .map(|user| user.username)
                .collect()
        };
        authors.sort();

        let (snapshot, view) = service::snapshot_view(state, &target.project).await?;
        let active = rows::active(&state.db, &project_id)
            .await
            .map_err(rows::db_err)?;
        let in_use: HashSet<&str> = active
            .iter()
            .filter(|row| row.proposal.source_kind == ProposalSourceKind::Bookmark)
            .map(|row| row.proposal.source_ref.as_str())
            .collect();
        let mut bookmarks = Vec::new();
        for bookmark in &view.bookmarks {
            let name = bookmark.name.as_str();
            if name == target.row.default_bookmark
                || is_reserved_bookmark_name(name)
                || in_use.contains(&name)
            {
                continue;
            }
            let Some(head) = bookmark.target.as_ref().and_then(pb::RefTarget::as_normal) else {
                continue;
            };
            let id = CommitId::new(head.to_vec());
            let Ok(info) = snapshot.commit(&id).await else {
                continue;
            };
            bookmarks.push(ProposalBookmark {
                name: name.to_owned(),
                head_change_prefix: short_change(&info),
                head_committed_at: millis(info.committer.timestamp.timestamp.0),
            });
            if bookmarks.len() == 12 {
                break;
            }
        }
        bookmarks.sort_by(|a, b| a.name.cmp(&b.name));

        let recently_merged = service::list(
            state,
            caller,
            &path,
            ProposalFilter {
                state: Some(ProposalState::Merged),
                limit: Some(2),
                ..ProposalFilter::default()
            },
        )
        .await?
        .proposals;

        Ok(ProposalIndexData {
            counts,
            authors,
            bookmarks,
            recently_merged,
            checks_required: target.row.trunk_merge_checks_pass,
        })
    }
    .await
    .map_err(rpc_error)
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
) -> treat::Result<ProposalPreview> {
    async {
        let path = reads::project_path(&path)?;
        let target = service::target(state, &path).await?;
        preview(state, &target, &bookmark, to_bookmark).await
    }
    .await
    .map_err(rpc_error)
}

async fn preview(
    state: &AppState,
    target: &service::Target,
    bookmark: &str,
    to_bookmark: Option<String>,
) -> Result<ProposalPreview, ApiError> {
    let to_bookmark = to_bookmark.unwrap_or_else(|| target.row.default_bookmark.clone());
    service::check_bookmark_source(state, target, bookmark, &to_bookmark).await?;
    let (snapshot, view) = service::snapshot_view(state, &target.project).await?;
    let base = service::bookmark_head(&view, &to_bookmark)?;
    let head = service::bookmark_head(&view, bookmark)?;
    let base_info = snapshot.commit(&CommitId::new(base.to_vec())).await?;
    let mut stack = super::stack::load(
        &snapshot,
        &CommitId::new(base.to_vec()),
        &CommitId::new(head.to_vec()),
    )
    .await?;
    if stack.is_empty() {
        return Err(ApiError::bad_request(
            "empty_proposal",
            format!("the changes are already in {to_bookmark}"),
        ));
    }
    stack.verify_signatures(&KeyRing::load(&state.db).await.map_err(db_err)?);
    let (commits, title, body) = preview_commits(&snapshot, &stack).await?;
    Ok(ProposalPreview {
        bookmark: bookmark.to_owned(),
        to_bookmark,
        base_change_prefix: short_change(&base_info),
        commits,
        title,
        body,
        conflicted: stack.commits().iter().any(|commit| commit.conflicted),
        signed: stack
            .commits()
            .iter()
            .all(|commit| commit.verified_signer.is_some()),
    })
}

/// Reads descriptions in one repository job. Optional line counts share one diff deadline.
async fn preview_commits(
    snapshot: &Snapshot,
    stack: &Stack,
) -> Result<(Vec<ProposalPreviewCommit>, String, String), ApiError> {
    use jj_lib::repo::Repo as _;
    let ids = stack
        .commits()
        .iter()
        .map(|commit| commit.commit_id.clone())
        .collect::<Vec<_>>();
    let descriptions = snapshot
        .with_repo(move |repo| {
            ids.iter()
                .map(|id| {
                    crate::server::repo::job::check()
                        .map_err(|_| crate::server::repo::job::JobError::TimedOut)?;
                    futures::executor::block_on(repo.store().get_commit_async(id))
                        .map(|commit| commit.description().to_owned())
                        .map_err(crate::server::repo::jj_repo::backend_err)
                })
                .collect::<Result<Vec<_>, ApiError>>()
        })
        .await??;
    let deadline = tokio::time::Instant::now() + snapshot.project().limits().revset_timeout;
    let mut commits = Vec::with_capacity(stack.len());
    let mut title = String::new();
    let mut body = String::new();
    for (index, (commit, description)) in stack.commits().iter().zip(descriptions).enumerate() {
        let (subject, rest) = description.split_once('\n').unwrap_or((&description, ""));
        if index == 0 {
            title = subject.trim().to_owned();
        }
        let rest = rest.trim();
        if !rest.is_empty() && body.len().saturating_add(rest.len()).saturating_add(2) <= 20_000 {
            if !body.is_empty() {
                body.push_str("\n\n");
            }
            body.push_str(rest);
        }
        let stats = if index < 12 && tokio::time::Instant::now() < deadline {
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
        let change_id = commit.change_id.reverse_hex();
        commits.push(ProposalPreviewCommit {
            commit_id: commit.commit_id.hex(),
            change_prefix: change_id[..8.min(change_id.len())].to_owned(),
            change_id,
            description: subject.to_owned(),
            additions: stats
                .as_ref()
                .map(|diff| diff.files.iter().map(|file| file.additions as i64).sum()),
            deletions: stats
                .as_ref()
                .map(|diff| diff.files.iter().map(|file| file.deletions as i64).sum()),
            cut_after: stack.cut_index(&commit.change_id).is_ok(),
            conflicted: commit.conflicted,
        });
    }
    Ok((commits, title, body))
}

fn millis(value: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(value).unwrap_or_default()
}

fn short_change(info: &crate::server::repo::snapshot::CommitInfo) -> String {
    let hex = info.change_id.reverse_hex();
    let len = info.change_prefix_len.clamp(1, hex.len());
    hex[..len].to_owned()
}
