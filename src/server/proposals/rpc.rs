//! Treat RPCs of proposals for the web UI, mirroring the REST API (C5). The web creates bookmark
//! proposals only; anonymous ones come from `shl pr` through REST.

use treat::ErrorCode;
use treat::extract::Extract;

use super::dto::{ProposalDetail, ProposalPage};
use super::service;
use super::service::{CreateProposal, ProposalFilter, ProposalPatch, ProposalSource};
use crate::AppState;
use crate::server::auth::SignedIn;
use crate::server::enums::ProposalState;
use crate::server::error::ApiError;
use crate::server::reads;

/// The Treat error codes of the API error codes that only proposal calls return.
const RPC_CODES: [(&str, ErrorCode); 16] = [
    ("bad_cut", ErrorCode::new("bad-cut")),
    ("bad_source", ErrorCode::new("bad-source")),
    ("bad_state", ErrorCode::new("bad-state")),
    ("bad_title", ErrorCode::new("bad-title")),
    ("bookmark_conflicted", ErrorCode::new("bookmark-conflicted")),
    ("bookmark_not_found", ErrorCode::new("bookmark-not-found")),
    ("cut_not_found", ErrorCode::new("cut-not-found")),
    ("empty_proposal", ErrorCode::new("empty-proposal")),
    ("issue_not_found", ErrorCode::new("issue-not-found")),
    ("not_allowed", ErrorCode::new("not-allowed")),
    ("proposal_closed", ErrorCode::new("proposal-closed")),
    ("proposal_exists", ErrorCode::new("proposal-exists")),
    ("proposal_merged", ErrorCode::new("proposal-merged")),
    ("proposal_not_found", ErrorCode::new("proposal-not-found")),
    ("source_missing", ErrorCode::new("source-missing")),
    ("target_missing", ErrorCode::new("target-missing")),
];

fn rpc_error(err: ApiError) -> treat::Error {
    let code = RPC_CODES
        .iter()
        .find(|(code, _)| *code == err.code)
        .map(|(_, code)| *code);
    let error = reads::rpc_error(err);
    match code {
        Some(code) => error.with_code(code),
        None => error,
    }
}

fn number(number: i64) -> Result<i32, ApiError> {
    i32::try_from(number)
        .ok()
        .filter(|number| *number > 0)
        .ok_or_else(|| ApiError::not_found("proposal_not_found", format!("no proposal #{number}")))
}

/// The proposals of the project at `path`, most recently updated first, filtered by state,
/// author username, and source ref.
#[treat::rpc]
pub async fn project_proposals(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    proposal_state: Option<ProposalState>,
    author: Option<String>,
    source_ref: Option<String>,
    offset: Option<i64>,
    limit: Option<i64>,
) -> treat::Result<ProposalPage> {
    async {
        let filter = ProposalFilter {
            state: proposal_state,
            author,
            source_ref,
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
    .await
    .map_err(rpc_error)
}

/// Proposal `#number` of the project at `path`.
#[treat::rpc]
pub async fn proposal_detail(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i64,
) -> treat::Result<ProposalDetail> {
    async {
        let path = reads::project_path(&path)?;
        service::detail(state, signed_in.0.0.user(), &path, self::number(number)?).await
    }
    .await
    .map_err(rpc_error)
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
) -> treat::Result<ProposalDetail> {
    async {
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
    .await
    .map_err(rpc_error)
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
) -> treat::Result<ProposalDetail> {
    async {
        let path = reads::project_path(&path)?;
        let patch = ProposalPatch {
            title,
            body,
            state: proposal_state,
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
    .await
    .map_err(rpc_error)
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
) -> treat::Result<ProposalDetail> {
    async {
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
    .await
    .map_err(rpc_error)
}

/// Removes the cut point after `change_id`.
#[treat::rpc(browser)]
pub async fn remove_proposal_cut(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i64,
    change_id: String,
) -> treat::Result<ProposalDetail> {
    async {
        let path = reads::project_path(&path)?;
        let number = self::number(number)?;
        service::remove_cut(state, signed_in.0.0.user(), &path, number, &change_id).await
    }
    .await
    .map_err(rpc_error)
}
