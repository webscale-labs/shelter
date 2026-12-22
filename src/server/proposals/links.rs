//! Links between proposals of any two projects (`agent-docs/linked-proposals.md`): `depends_on`
//! (the `from` proposal needs the `to` proposal to merge first) and `related` (for context only).
//!
//! - A link belongs to its `from` proposal: only that proposal's author and its project's
//!   maintainers add and remove it (`403 not_allowed`), and only while the proposal is a draft or
//!   open (`409 proposal_merged` / `proposal_closed`). The `to` proposal may be in any state, and
//!   its project has no say. [`list`] shows a link from both ends.
//! - A [`Reference`] names a proposal as `owner/name#N`, or `#N` in the `from` project
//!   (`400 bad_reference` or `bad_project_path`; `404 project_not_found` or `proposal_not_found`).
//! - [`add`] refuses a link of a proposal to itself (`400 self_link`), a second link between the
//!   same two proposals in the same direction, whatever its kind (`409 link_exists`), and a
//!   `depends_on` link that closes a cycle (`409 link_cycle`). [`remove`] of a link that does not
//!   exist is `404 link_not_found`.
//! - A write holds the [`indexer::lock`](super::indexer::lock) of the `from` project only
//!   ([`service::lock_writable`]), so no link appears in the middle of a merge. The locks of two
//!   projects don't exclude each other, so the cycle check and the insert share one immediate
//!   write transaction: of two opposite links added at once, the second sees the first.
//! - Each write records `link_added` or `link_removed` on the `from` proposal's timeline (payload
//!   `kind`, `path`, `number`) and touches the live stamps of both projects.
//! - A `depends_on` link blocks every merge group of its `from` proposal until the whole `to`
//!   proposal has merged ([`unmerged_dependencies`], for
//!   [`stack::DependencyGate`](super::stack::DependencyGate)). A closed one keeps blocking until
//!   the link is removed.
//! - What changes the state of a proposal calls [`touch_linked`] after its commit, since the
//!   pages of the proposals at the other ends of its links show it.

use std::collections::HashMap;

use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ConnectionTrait, DbErr, EntityTrait, FromQueryResult,
};
use serde::Deserialize;
use serde_json::json;

use super::rows;
use super::service;
use super::stack::UnmergedDependency;
use crate::AppState;
use crate::server::ci::{self, CheckStatus};
use crate::server::entities::{proposal, proposal_link, user};
use crate::server::enums::{ProposalEventKind, ProposalLinkKind, ProposalState};
use crate::server::error::{ApiError, ApiResult};
use crate::server::projects;
use crate::server::query::statement;
use crate::server::reads;
use crate::server::storage::ProjectPath;
use crate::server::typeid::ProposalId;

/// The body of `POST …/proposals/{n}/links`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddProposalLink {
    /// The proposal to link to, as [`Reference::parse`] reads it.
    pub to: String,
    pub kind: ProposalLinkKind,
}

/// A proposal named by its project and number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reference {
    pub path: ProjectPath,
    pub number: i32,
}

impl Reference {
    /// Parses `owner/name#N`, or `#N` for a proposal of the project at `home`.
    pub fn parse(text: &str, home: &ProjectPath) -> ApiResult<Self> {
        let text = text.trim();
        let bad = || {
            ApiError::bad_request(
                "bad_reference",
                format!("{text:?} names no proposal; write owner/name#N, or #N in this project"),
            )
        };
        let (path, number) = text.rsplit_once('#').ok_or_else(bad)?;
        let number = Some(number)
            .filter(|digits| digits.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|digits| digits.parse().ok())
            .filter(|number| *number > 0)
            .ok_or_else(bad)?;
        let path = if path.is_empty() {
            home.clone()
        } else {
            reads::project_path(path)?
        };
        Ok(Self { path, number })
    }

    /// The proposal this names.
    async fn find<C: ConnectionTrait>(&self, db: &C) -> ApiResult<ProposalId> {
        let project = projects::find_by_path(db, self.path.as_str())
            .await?
            .ok_or_else(|| ApiError::project_not_found(&self.path))?;
        let row = rows::by_number(db, &project.id, self.number)
            .await?
            .ok_or_else(|| {
                ApiError::not_found(
                    "proposal_not_found",
                    format!("proposal #{} not found in {}", self.number, self.path),
                )
            })?;
        Ok(row.proposal.id)
    }
}

impl std::fmt::Display for Reference {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}#{}", self.path, self.number)
    }
}

/// A link of a proposal, described by the proposal at its other end.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq, FromQueryResult)]
pub struct ProposalLink {
    pub kind: ProposalLinkKind,
    /// The path of the other proposal's project.
    pub path: String,
    pub number: i64,
    pub title: String,
    pub state: ProposalState,
    /// The check of its latest revision's head; `None` when none ran or waits to.
    pub checks: Option<CheckStatus>,
}

/// The links of a proposal, each list with `depends_on` links first, then by project and number.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposalLinks {
    /// The proposal's own links: what it depends on or relates to.
    pub outgoing: Vec<ProposalLink>,
    /// The links of other proposals to it: what depends on it or relates to it.
    pub incoming: Vec<ProposalLink>,
}

/// The links of proposal `#number` of the project at `path`, in both directions.
pub async fn list(state: &AppState, path: &ProjectPath, number: i32) -> ApiResult<ProposalLinks> {
    let row = service::find_row(state, path, number).await?;
    Ok(links_of(state, &row.proposal.id).await?)
}

async fn links_of(state: &AppState, proposal_id: &ProposalId) -> Result<ProposalLinks, DbErr> {
    let checks = ci::run_status_sql("q.id", "r.head_commit_id", "?2");
    let ends = async |own: &str, other: &str| {
        ProposalLink::find_by_statement(statement(
            format!(
                "SELECT l.kind, p.path, w.scoped_id AS number, q.name AS title, q.state,
                     {checks} AS checks
                 FROM proposal_links l JOIN proposals q ON q.id = l.{other}
                 JOIN work_items w ON w.id = q.work_item_id JOIN projects p ON p.id = w.project_id
                 LEFT JOIN proposal_revisions r ON r.proposal_id = q.id AND r.version =
                     (SELECT max(version) FROM proposal_revisions WHERE proposal_id = q.id)
                 WHERE l.{own} = ?1 ORDER BY l.kind, p.path, w.scoped_id"
            ),
            [proposal_id.as_str().into(), state.ci.is_some().into()],
        ))
        .all(&state.db)
        .await
    };
    Ok(ProposalLinks {
        outgoing: ends("from_proposal_id", "to_proposal_id").await?,
        incoming: ends("to_proposal_id", "from_proposal_id").await?,
    })
}

/// Links proposal `#number` of the project at `path` to `input.to` as `caller`; gives the
/// proposal's links.
pub async fn add(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    number: i32,
    input: AddProposalLink,
) -> ApiResult<ProposalLinks> {
    let to = Reference::parse(&input.to, path)?;
    let from_id = {
        let (_target, _guard, from) =
            service::lock_writable(state, caller, path, number, true).await?;
        let from_id = from.proposal.id;
        let txn = projects::write_txn(state).await?;
        let to_id = to.find(&txn).await?;
        if to_id == from_id {
            return Err(ApiError::bad_request(
                "self_link",
                "a proposal cannot link to itself",
            ));
        }
        if let Some(link) = proposal_link::Entity::find_by_id((from_id.clone(), to_id.clone()))
            .one(&txn)
            .await?
        {
            let verb = match link.kind {
                ProposalLinkKind::DependsOn => "depends on",
                ProposalLinkKind::Related => "relates to",
            };
            return Err(ApiError::conflict(
                "link_exists",
                format!("proposal #{number} already {verb} {to}"),
            ));
        }
        if input.kind == ProposalLinkKind::DependsOn && depends_on(&txn, &to_id, &from_id).await? {
            return Err(ApiError::conflict(
                "link_cycle",
                format!("{to} already depends on proposal #{number}, so neither could merge first"),
            ));
        }
        proposal_link::ActiveModel {
            from_proposal_id: Set(from_id.clone()),
            to_proposal_id: Set(to_id),
            kind: Set(input.kind),
            created_by_id: Set(Some(caller.id.clone())),
            created_at: Set(Utc::now()),
        }
        .insert(&txn)
        .await?;
        record(
            &txn,
            caller,
            &from_id,
            ProposalEventKind::LinkAdded,
            input.kind,
            &to,
        )
        .await?;
        txn.commit().await?;
        from_id
    };
    touch(state, path, &to).await;
    Ok(links_of(state, &from_id).await?)
}

/// Removes the link from proposal `#number` of the project at `path` to `to` as `caller`; gives
/// the proposal's links.
pub async fn remove(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    number: i32,
    to: &Reference,
) -> ApiResult<ProposalLinks> {
    let from_id = {
        let (_target, _guard, from) =
            service::lock_writable(state, caller, path, number, true).await?;
        let from_id = from.proposal.id;
        let txn = projects::write_txn(state).await?;
        let id = (from_id.clone(), to.find(&txn).await?);
        let link = proposal_link::Entity::find_by_id(id.clone())
            .one(&txn)
            .await?
            .ok_or_else(|| {
                ApiError::not_found(
                    "link_not_found",
                    format!("proposal #{number} has no link to {to}"),
                )
            })?;
        proposal_link::Entity::delete_by_id(id).exec(&txn).await?;
        record(
            &txn,
            caller,
            &from_id,
            ProposalEventKind::LinkRemoved,
            link.kind,
            to,
        )
        .await?;
        txn.commit().await?;
        from_id
    };
    touch(state, path, to).await;
    Ok(links_of(state, &from_id).await?)
}

/// Whether the proposal `start` depends on `end`, directly or through other proposals.
async fn depends_on<C: ConnectionTrait>(
    db: &C,
    start: &ProposalId,
    end: &ProposalId,
) -> Result<bool, DbErr> {
    let found = db
        .query_one_raw(statement(
            "WITH RECURSIVE needed (id) AS (
                 SELECT ?1 UNION
                 SELECT l.to_proposal_id FROM needed
                 JOIN proposal_links l ON l.from_proposal_id = needed.id AND l.kind = 'depends_on'
             )
             SELECT 1 FROM needed WHERE id = ?2",
            [start.as_str().into(), end.as_str().into()],
        ))
        .await?;
    Ok(found.is_some())
}

/// The unmerged proposals that each draft or open one of `proposals` depends on, by project and
/// number, in one query. The others merge no more, so they are left out.
pub(super) async fn unmerged_dependencies<'a, C: ConnectionTrait>(
    db: &C,
    proposals: impl IntoIterator<Item = &'a proposal::Model>,
) -> Result<HashMap<ProposalId, Vec<UnmergedDependency>>, DbErr> {
    #[derive(FromQueryResult)]
    struct Found {
        from_id: ProposalId,
        #[sea_orm(nested)]
        dependency: UnmergedDependency,
    }
    let ids: Vec<&str> = proposals
        .into_iter()
        .filter(|proposal| rows::ACTIVE.contains(&proposal.state))
        .map(|proposal| proposal.id.as_str())
        .collect();
    let mut unmerged: HashMap<ProposalId, Vec<UnmergedDependency>> = HashMap::new();
    if ids.is_empty() {
        return Ok(unmerged);
    }
    let found = Found::find_by_statement(statement(
        "SELECT l.from_proposal_id AS from_id, p.path, w.scoped_id AS number, q.name AS title,
             q.state, (SELECT count(*) FROM proposal_merge_groups g
                 WHERE g.proposal_id = q.id AND g.state = 'merged') AS merged_groups
         FROM json_each(?) dependent
         CROSS JOIN proposal_links l ON l.from_proposal_id = dependent.value
         JOIN proposals q ON q.id = l.to_proposal_id
         JOIN work_items w ON w.id = q.work_item_id JOIN projects p ON p.id = w.project_id
         WHERE l.kind = 'depends_on' AND q.state <> 'merged' ORDER BY p.path, w.scoped_id",
        [json!(ids).to_string().into()],
    ))
    .all(db)
    .await?;
    for Found {
        from_id,
        dependency,
    } in found
    {
        unmerged.entry(from_id).or_default().push(dependency);
    }
    Ok(unmerged)
}

/// Touches the live stamps of the projects with a proposal at the other end of a link of
/// `proposal_id`, whose merge gates and links show its state. Call after the commit that changed
/// the state; a failure is logged, since that change is done.
pub(super) async fn touch_linked(state: &AppState, proposal_id: &ProposalId) {
    #[derive(FromQueryResult)]
    struct Linked {
        path: String,
    }
    let linked = Linked::find_by_statement(statement(
        "SELECT p.path FROM projects p JOIN work_items w ON w.project_id = p.id
         JOIN proposals q ON q.work_item_id = w.id WHERE q.id IN (
             SELECT from_proposal_id FROM proposal_links WHERE to_proposal_id = ?1 UNION
             SELECT to_proposal_id FROM proposal_links WHERE from_proposal_id = ?1
         ) GROUP BY p.path",
        [proposal_id.as_str().into()],
    ))
    .all(&state.db)
    .await;
    match linked {
        Ok(linked) => {
            for Linked { path } in linked {
                state.live.touch(&path).await;
            }
        }
        Err(err) => tracing::warn!(
            proposal = %proposal_id,
            "the pages of linked proposals missed an update: {err}"
        ),
    }
}

/// Records a change of the link to `to` on the timeline of the proposal `from_id`.
async fn record<C: ConnectionTrait>(
    db: &C,
    caller: &user::Model,
    from_id: &ProposalId,
    event: ProposalEventKind,
    kind: ProposalLinkKind,
    to: &Reference,
) -> Result<(), DbErr> {
    rows::touch(db, from_id, Utc::now()).await?;
    let payload = json!({ "kind": kind.as_str(), "path": to.path.as_str(), "number": to.number });
    rows::event(db, from_id, Some(caller.id.clone()), event, payload).await
}

/// Touches the live stamps of the projects at both ends of a link.
async fn touch(state: &AppState, from: &ProjectPath, to: &Reference) {
    state.live.touch(from.as_str()).await;
    if to.path != *from {
        state.live.touch(to.path.as_str()).await;
    }
}
