//! Links between proposals of any two projects (`agent-docs/linked-proposals.md`): `depends_on`
//! (the `from` proposal needs the `to` proposal to merge first) and `related` (for context only).
//!
//! - A link belongs to its `from` proposal: only that proposal's author and its project's
//!   maintainers add and remove it (`403 not_allowed`), and only while the proposal is a draft or
//!   open (`409 proposal_merged` / `proposal_closed`). The `to` proposal may be in any state, and
//!   its project has no say. [`list`] shows a link from both ends.
//! - A [`Reference`] names a proposal as `owner/name#N`, or `#N` in the `from` project
//!   (`400 bad_reference` or `bad_project_path`; `404 project_not_found` or `proposal_not_found`).
//!   A project and its subprojects share their numbers, so a reference to any of them finds the
//!   proposal in the one that has it ([`subprojects::locate`]).
//! - [`add`] refuses a link of a proposal to itself (`400 self_link`), a second link between the
//!   same two proposals in the same direction, whatever its kind (`409 link_exists`), and a
//!   `depends_on` link that closes a cycle (`409 link_cycle`). A proposal has at most [`MAX_LINKS`]
//!   links of its own (`409 too_many_links`). [`remove`] of a link that does not
//!   exist is `404 link_not_found`.
//! - A write holds the [`indexer::lock`](super::indexer::lock) of the `from` project only
//!   ([`service::lock_writable`]), so no link appears in the middle of a merge. The locks of two
//!   projects don't exclude each other, so the cycle check and the insert share one immediate
//!   write transaction: of two opposite links added at once, the second sees the first.
//! - Each write records `link_added` or `link_removed` on the `from` proposal's timeline (payload
//!   `kind`, `path`, `number`) and touches the live stamps of both projects.
//! - A `depends_on` link blocks every merge group of its `from` proposal until the whole `to`
//!   proposal has merged ([`dependency_gates`]). A closed one keeps blocking until the link is
//!   removed.
//! - What changes the state or the title of a proposal calls [`touch_linked`] after its commit,
//!   since the pages of the proposals at the other ends of its links show it. A project that moves
//!   or is deleted does the same for all its proposals ([`linked_projects`], [`touch_projects`]).
//!
//! # Projects the caller may not read
//!
//! A linked proposal may be in a project that the caller may not read ([`access`]), also when the
//! link is older than that.
//!
//! - A [`Reference`] into such a project is `project_not_found`, before any check that tells
//!   whether the proposal, a link to it, or a cycle exists.
//! - [`list`] counts the outgoing links to one ([`HiddenLinks`]), and leaves out the incoming ones,
//!   which concern only the other project.
//! - A dependency in one still blocks the merge, and the gate counts it
//!   ([`DependencyGate::hidden`]). Since nobody without access can name it, [`remove_hidden`]
//!   removes all links of a kind to such proposals.
//! - A set ends at one: [`plan`] shows neither it nor what is reached only through it, and the
//!   proposal that depends on it isn't ready.
//!
//! # Merging a set
//!
//! A set is a draft or open proposal with every unmerged proposal it depends on, directly or
//! through others. [`plan`] puts it in merge order, and [`merge_set`] merges it.
//!
//! - The order has dependencies first, and otherwise goes by project and number, so the same
//!   set always gets the same order. Each proposal is in it once. More than [`MAX_SET`] are
//!   `422 set_too_large`.
//! - Each proposal is planned as a dry run ([`merge::check`]) of all its unmerged groups with the
//!   `rebase` strategy. Its dependencies that come earlier in the plan count as merged. All other
//!   gates are those of now, so a proposal can pass the plan and still conflict once an earlier one
//!   moved its target. A closed dependency can't merge, so neither it nor the proposals that depend
//!   on it are ready.
//! - A proposal isn't ready either when an earlier one is certain to spoil it by moving the target
//!   they share ([`spoiled_by`]): its check no longer counts, or its commits would be rewritten in
//!   a project that accepts only the signatures of users.
//! - [`merge_set`] plans again. If the proposals or their order differ from what the caller
//!   confirmed, it is `409 stale_state` before any of them is evaluated, and so it is for another
//!   head after that; if one isn't ready, `409 not_mergeable` with the plan's proposals as
//!   `details.proposals`. All of it comes before anything merges.
//! - It then merges one proposal after the other ([`merge::land`]), each at its confirmed head,
//!   so a push in between stops the set (`stale_state`), also a push by the set itself when a
//!   proposal's source is the target of an earlier one. A proposal that someone else merged
//!   meanwhile counts as merged if it landed at that head, and stops the set if not.
//! - The merges run in one task ([`merge::uninterrupted`]), so a dropped request doesn't stop
//!   them. It does stop the planning. The caller's rights are read again for each merge ([`merge::land`]).
//! - It also stops before a proposal whose `flake.lock` pins an earlier one at another commit than the
//!   one that landed ([`pins::pins_unmerged`]). Its failure is `pin_update_needed`, which the plan
//!   tells in advance ([`PlannedMerge::pin_update_after`]): the updated pin has to be checked first.
//! - It stops at the first failure. When nothing merged yet, that failure is the error of the
//!   call, as for a single merge, so a `409` always means that nothing merged. Once a proposal
//!   merged, the call succeeds with a [`MergeSetResult`] that names what merged, what failed, and
//!   what was not tried.
//! - No two project locks are ever held at once: planning takes and releases each project's lock
//!   to settle interrupted merges ([`indexer::index_locked`]), and each merge takes its own. An
//!   interrupted set needs nothing else: the next plan has what is left of it.

use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap, HashSet};

use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, DbErr, EntityTrait,
    FromQueryResult, PaginatorTrait, QueryFilter,
};
use serde::Deserialize;
use serde_json::json;
use treat::axum::http::StatusCode;

use super::indexer;
use super::merge;
use super::merge::MergeRequest;
use super::pins::{self, Earlier};
use super::rows;
use super::service;
use super::stack;
use super::stack::Stack;
use super::stack::{DependencyGate, MergeGates, UnmergedDependency};
use crate::AppState;
use crate::server::access;
use crate::server::ci::{self, CheckStatus};
use crate::server::db::write_txn;
use crate::server::entities::{project, proposal, proposal_link, user};
use crate::server::enums::{ProposalEventKind, ProposalLinkKind, ProposalState};
use crate::server::error::{ApiError, ApiResult};
use crate::server::num::saturating_i64;
use crate::server::projects::{self, MergeRules};
use crate::server::query::statement;
use crate::server::reads;
use crate::server::storage::ProjectPath;
use crate::server::subprojects;
use crate::server::typeid::{ProjectId, ProposalId, UserId};

/// Most links of one proposal to others.
pub const MAX_LINKS: u64 = 50;

/// Most proposals that merge together.
pub const MAX_SET: usize = 50;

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

    /// The proposal this names, and the reference with the path of the project that holds it. If
    /// `caller` may not read the project, it is `project_not_found`; its subprojects follow it.
    async fn find<C: ConnectionTrait>(
        &self,
        db: &C,
        caller: &UserId,
    ) -> ApiResult<(Self, ProposalId)> {
        let project = access::readable(db, caller, self.path.as_str()).await?;
        let missing = || service::not_found(self.path.as_str(), self.number, None);
        let holder = subprojects::locate(db, &project, self.number)
            .await?
            .ok_or_else(missing)?;
        let row = rows::by_number(db, &holder.id, self.number)
            .await?
            .ok_or_else(missing)?;
        let found = Self {
            path: reads::project_path(&holder.path)?,
            number: self.number,
        };
        Ok((found, row.proposal.id))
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
    /// Its own links that `outgoing` leaves out.
    pub hidden: HiddenLinks,
}

/// How many links of each kind a proposal has to proposals in projects that the viewer may not
/// read.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq, FromQueryResult)]
pub struct HiddenLinks {
    pub depends_on: i64,
    pub related: i64,
}

/// The links of proposal `#number` of the project at `path` that `caller` may see, in both
/// directions.
pub async fn list<'a>(
    state: &AppState,
    caller: impl Into<Option<&'a user::Model>>,
    path: &ProjectPath,
    number: i32,
) -> ApiResult<ProposalLinks> {
    let caller = caller.into();
    let row = service::find_row(state, path, number).await?;
    Ok(links_of(state, caller.map(|caller| &caller.id), &row.proposal.id).await?)
}

async fn links_of(
    state: &AppState,
    caller: Option<&UserId>,
    proposal_id: &ProposalId,
) -> Result<ProposalLinks, DbErr> {
    let caller = caller.map(|caller| caller.as_str().to_owned());
    let readable = access::readable_sql("p", "?3");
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
                 WHERE l.{own} = ?1 AND {readable} ORDER BY l.kind, p.path, w.scoped_id"
            ),
            [
                proposal_id.as_str().into(),
                state.ci.is_some().into(),
                caller.clone().into(),
            ],
        ))
        .all(&state.db)
        .await
    };
    let hidden = HiddenLinks::find_by_statement(statement(
        format!(
            "SELECT count(CASE WHEN l.kind = 'depends_on' THEN 1 END) AS depends_on,
                 count(CASE WHEN l.kind = 'related' THEN 1 END) AS related
             FROM proposal_links l JOIN proposals q ON q.id = l.to_proposal_id
             JOIN work_items w ON w.id = q.work_item_id JOIN projects p ON p.id = w.project_id
             WHERE l.from_proposal_id = ?1 AND NOT {}",
            access::readable_sql("p", "?2")
        ),
        [proposal_id.as_str().into(), caller.clone().into()],
    ))
    .one(&state.db)
    .await?
    .ok_or_else(|| DbErr::RecordNotFound("the count of hidden links".into()))?;
    Ok(ProposalLinks {
        outgoing: ends("from_proposal_id", "to_proposal_id").await?,
        incoming: ends("to_proposal_id", "from_proposal_id").await?,
        hidden,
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
    let (from_id, to) = {
        let (_target, _guard, from) =
            service::lock_writable(state, caller, path, number, true).await?;
        let from_id = from.proposal.id;
        let txn = write_txn(&state.db).await?;
        let (to, to_id) = to.find(&txn, &caller.id).await?;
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
        let links = proposal_link::Entity::find()
            .filter(proposal_link::Column::FromProposalId.eq(from_id.clone()))
            .count(&txn)
            .await?;
        if links >= MAX_LINKS {
            return Err(ApiError::conflict(
                "too_many_links",
                format!(
                    "proposal #{number} has {links} links already, and {MAX_LINKS} are allowed"
                ),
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
        (from_id, to)
    };
    touch(state, path, &to).await;
    Ok(links_of(state, Some(&caller.id), &from_id).await?)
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
    let (from_id, to) = {
        let (_target, _guard, from) =
            service::lock_writable(state, caller, path, number, true).await?;
        let from_id = from.proposal.id;
        let txn = write_txn(&state.db).await?;
        let (to, to_id) = to.find(&txn, &caller.id).await?;
        let id = (from_id.clone(), to_id);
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
            &to,
        )
        .await?;
        txn.commit().await?;
        (from_id, to)
    };
    touch(state, path, &to).await;
    Ok(links_of(state, Some(&caller.id), &from_id).await?)
}

/// Removes the links of `kind` from proposal `#number` of the project at `path` to every proposal
/// that `caller` may not read; gives the proposal's links. Without one, it is `link_not_found`.
pub async fn remove_hidden(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    number: i32,
    kind: ProposalLinkKind,
) -> ApiResult<ProposalLinks> {
    #[derive(FromQueryResult)]
    struct Hidden {
        id: ProposalId,
        path: String,
        number: i32,
    }
    let (from_id, removed) = {
        let (_target, _guard, from) =
            service::lock_writable(state, caller, path, number, true).await?;
        let from_id = from.proposal.id;
        let txn = write_txn(&state.db).await?;
        let hidden = Hidden::find_by_statement(statement(
            format!(
                "SELECT q.id, p.path, w.scoped_id AS number
                 FROM proposal_links l JOIN proposals q ON q.id = l.to_proposal_id
                 JOIN work_items w ON w.id = q.work_item_id JOIN projects p ON p.id = w.project_id
                 WHERE l.from_proposal_id = ?1 AND l.kind = ?2 AND NOT {}
                 ORDER BY p.path, w.scoped_id",
                access::readable_sql("p", "?3")
            ),
            [
                from_id.as_str().into(),
                kind.as_str().into(),
                caller.id.as_str().into(),
            ],
        ))
        .all(&txn)
        .await?;
        if hidden.is_empty() {
            return Err(ApiError::not_found(
                "link_not_found",
                format!("proposal #{number} has no such link to a proposal you can't see"),
            ));
        }
        let mut removed = Vec::with_capacity(hidden.len());
        for Hidden { id, path, number } in hidden {
            let to = Reference {
                path: reads::project_path(&path)?,
                number,
            };
            proposal_link::Entity::delete_by_id((from_id.clone(), id))
                .exec(&txn)
                .await?;
            record(
                &txn,
                caller,
                &from_id,
                ProposalEventKind::LinkRemoved,
                kind,
                &to,
            )
            .await?;
            removed.push(to);
        }
        txn.commit().await?;
        (from_id, removed)
    };
    for to in &removed {
        touch(state, path, to).await;
    }
    Ok(links_of(state, Some(&caller.id), &from_id).await?)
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

/// [`dependency_gates`] of one proposal.
pub(super) async fn dependency_gate<C: ConnectionTrait>(
    db: &C,
    caller: Option<&UserId>,
    proposal: &proposal::Model,
) -> Result<DependencyGate, DbErr> {
    let mut gates = dependency_gates(db, caller, [proposal]).await?;
    Ok(gates.remove(&proposal.id).unwrap_or_default())
}

/// The gate of the unmerged proposals that each draft or open one of `proposals` depends on, as
/// `caller` may see them, in one query. The others merge no more, and those without an unmerged
/// dependency have the default gate, so both are left out.
pub(super) async fn dependency_gates<'a, C: ConnectionTrait>(
    db: &C,
    caller: Option<&UserId>,
    proposals: impl IntoIterator<Item = &'a proposal::Model>,
) -> Result<HashMap<ProposalId, DependencyGate>, DbErr> {
    #[derive(FromQueryResult)]
    struct Found {
        from_id: ProposalId,
        readable: bool,
        #[sea_orm(nested)]
        dependency: UnmergedDependency,
    }
    let ids: Vec<&str> = proposals
        .into_iter()
        .filter(|proposal| rows::ACTIVE.contains(&proposal.state))
        .map(|proposal| proposal.id.as_str())
        .collect();
    let mut unmerged: HashMap<ProposalId, (Vec<UnmergedDependency>, i64)> = HashMap::new();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let found = Found::find_by_statement(statement(
        format!(
            "SELECT l.from_proposal_id AS from_id, p.path, w.scoped_id AS number, q.name AS title,
                 q.state, {} AS readable, (SELECT count(*) FROM proposal_merge_groups g
                     WHERE g.proposal_id = q.id AND g.state = 'merged') AS merged_groups
             FROM json_each(?1) dependent
             CROSS JOIN proposal_links l ON l.from_proposal_id = dependent.value
             JOIN proposals q ON q.id = l.to_proposal_id
             JOIN work_items w ON w.id = q.work_item_id JOIN projects p ON p.id = w.project_id
             WHERE l.kind = 'depends_on' AND q.state <> 'merged' ORDER BY p.path, w.scoped_id",
            access::readable_sql("p", "?2")
        ),
        [
            json!(ids).to_string().into(),
            caller.map(|caller| caller.as_str().to_owned()).into(),
        ],
    ))
    .all(db)
    .await?;
    for Found {
        from_id,
        readable,
        dependency,
    } in found
    {
        let (visible, hidden) = unmerged.entry(from_id).or_default();
        if readable {
            visible.push(dependency);
        } else {
            *hidden += 1;
        }
    }
    Ok(unmerged
        .into_iter()
        .map(|(id, (visible, hidden))| (id, DependencyGate::of(visible, hidden)))
        .collect())
}

/// Touches the live stamps of the projects with a proposal at the other end of a link of
/// `proposal_id`, whose merge gates and links show its state and title. Call after the commit that
/// changed them.
pub(super) async fn touch_linked(state: &AppState, proposal_id: &ProposalId) {
    let linked = linked_paths(&state.db, "SELECT ?1", proposal_id.as_str().to_owned()).await;
    touch_projects(state, linked).await;
}

/// The paths of the projects with a proposal at the other end of a link of any proposal of
/// `projects` and their subprojects, for [`touch_projects`].
pub(crate) async fn linked_projects<C: ConnectionTrait>(
    db: &C,
    projects: &[ProjectId],
) -> Result<Vec<String>, DbErr> {
    let ids: Vec<&str> = projects.iter().map(ProjectId::as_str).collect();
    let own = "SELECT q.id FROM json_each(?1) j
        JOIN projects p ON p.id = j.value OR p.parent_id = j.value
        JOIN work_items w ON w.project_id = p.id JOIN proposals q ON q.work_item_id = w.id";
    linked_paths(db, own, json!(ids).to_string()).await
}

/// The paths of the projects with a proposal at the other end of a link of one of those that the
/// SQL query `own` gives, whose only parameter is `value`.
async fn linked_paths<C: ConnectionTrait>(
    db: &C,
    own: &str,
    value: String,
) -> Result<Vec<String>, DbErr> {
    #[derive(FromQueryResult)]
    struct Linked {
        path: String,
    }
    let linked = Linked::find_by_statement(statement(
        format!(
            "WITH own (id) AS ({own})
             SELECT p.path FROM projects p JOIN work_items w ON w.project_id = p.id
             JOIN proposals q ON q.work_item_id = w.id WHERE q.id IN (
                 SELECT from_proposal_id FROM proposal_links WHERE to_proposal_id IN own UNION
                 SELECT to_proposal_id FROM proposal_links WHERE from_proposal_id IN own
             ) GROUP BY p.path"
        ),
        [value.into()],
    ))
    .all(db)
    .await?;
    Ok(linked.into_iter().map(|linked| linked.path).collect())
}

/// Touches the live stamps of the projects at the paths `linked`, whose pages show a proposal that
/// changed. A failed read of them is logged, since that change is done.
pub(crate) async fn touch_projects(state: &AppState, linked: Result<Vec<String>, DbErr>) {
    match linked {
        Ok(linked) => {
            for path in linked {
                state.live.touch(&path).await;
            }
        }
        Err(err) => tracing::warn!("the pages of linked proposals missed an update: {err}"),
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

/// The merge of a proposal with everything it depends on, in merge order.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeSetPlan {
    /// The dependencies first, the proposal itself last.
    pub proposals: Vec<PlannedMerge>,
    /// Every one of them can merge.
    pub ready: bool,
}

/// A proposal of a [`MergeSetPlan`].
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedMerge {
    /// The path of its project.
    pub path: String,
    pub number: i64,
    pub title: String,
    /// `draft`, `open`, or `closed`.
    pub state: ProposalState,
    pub to_bookmark: String,
    /// The head the merge lands, for [`ConfirmedMerge`]; none when no revision is recorded.
    pub head_commit_id: Option<String>,
    /// How many of its merge groups landed already.
    pub merged_groups: i64,
    /// The gates of its unmerged groups in merge order, with the dependencies earlier in the
    /// plan counted as merged; empty when they cannot be evaluated.
    pub gates: Vec<MergeGates>,
    /// Merge status note when this proposal pins an earlier proposal in the set and must stop for
    /// a pin update after that dependency merges (P3 of `agent-docs/combined-checks.md`).
    pub pin_update_after: Option<String>,
    /// Why it cannot merge; none when it is ready.
    pub error: Option<MergeFailure>,
}

/// Why a proposal of a set cannot merge or did not: the error of a single merge.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeFailure {
    pub code: String,
    pub message: String,
}

impl From<ApiError> for MergeFailure {
    fn from(err: ApiError) -> Self {
        let message = if err.status.is_server_error() {
            tracing::error!(code = err.code, "{}", err.message);
            "the server failed to merge it; try again".to_owned()
        } else {
            err.message
        };
        Self {
            code: err.code.to_owned(),
            message,
        }
    }
}

/// The body of `POST …/proposals/{n}/merge-set`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergeSetRequest {
    /// The proposals of the plan the caller confirmed, in its order.
    pub proposals: Vec<ConfirmedMerge>,
}

/// A proposal of a [`MergeSetPlan`], at the head the caller saw there.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfirmedMerge {
    pub path: String,
    pub number: i64,
    pub head_commit_id: String,
}

impl ConfirmedMerge {
    /// Whether `planned`, the same proposal, still has the head that the caller saw.
    fn confirms(&self, planned: &PlannedMerge) -> bool {
        (planned.head_commit_id.as_ref())
            .is_some_and(|head| head.eq_ignore_ascii_case(&self.head_commit_id))
    }
}

/// What a merge of a set did.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeSetResult {
    /// The proposals that merged, in that order. They stay merged, whatever failed later.
    pub merged: Vec<SetProposal>,
    /// The merge that failed and stopped the set; none when the whole set merged.
    pub failed: Option<FailedMerge>,
    /// The proposals after the failed one.
    pub not_tried: Vec<SetProposal>,
}

/// A proposal in a [`MergeSetResult`].
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetProposal {
    /// The path of its project.
    pub path: String,
    pub number: i64,
    pub title: String,
}

impl From<PlannedMerge> for SetProposal {
    fn from(planned: PlannedMerge) -> Self {
        Self {
            path: planned.path,
            number: planned.number,
            title: planned.title,
        }
    }
}

#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailedMerge {
    pub proposal: SetProposal,
    pub error: MergeFailure,
}

/// Plans the merge of proposal `#number` of the project at `path` with everything it depends
/// on, as `caller` (see the module documentation). It merges nothing.
pub async fn plan(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    number: i32,
) -> ApiResult<MergeSetPlan> {
    Ok(plan_with_ids(state, caller, path, number, None).await?.0)
}

/// The refusal of a merge whose set isn't the one that the caller confirmed.
fn changed() -> ApiError {
    ApiError::conflict(
        "stale_state",
        "the proposals to merge changed, so nothing merged; review them again",
    )
}

/// [`plan`] with the IDs of its proposals. With `confirmed`, it fails if the plan is another one
/// ([`changed`]), as soon as that shows.
async fn plan_with_ids(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    number: i32,
    confirmed: Option<&[ConfirmedMerge]>,
) -> ApiResult<(MergeSetPlan, Vec<ProposalId>)> {
    let root = service::find_row(state, path, number).await?.proposal.id;
    // A merge that was interrupted may have landed while its proposal still counts as open.
    let paths: BTreeSet<String> = (set_of(&state.db, &caller.id, &root).await?.into_iter())
        .map(|member| member.path)
        .collect();
    for path in paths {
        let (target, _guard) = service::locked(state, &reads::project_path(&path)?).await?;
        indexer::index_locked(state, &target.project, &target.row.id, None).await?;
    }
    service::ensure_mutable(&service::find_row(state, path, number).await?, true)?;
    let members = in_merge_order(set_of(&state.db, &caller.id, &root).await?)?;
    if let Some(confirmed) = confirmed {
        let expected = (confirmed.iter()).map(|merge| (merge.path.as_str(), merge.number));
        let found = (members.iter()).map(|member| (member.path.as_str(), i64::from(member.number)));
        if !found.eq(expected) {
            return Err(changed());
        }
    }

    let mut projects: HashMap<String, (service::Target, service::Inputs)> = HashMap::new();
    let mut proposals: Vec<PlannedMerge> = Vec::new();
    let mut earlier: Vec<Earlier> = Vec::new();
    for member in members {
        let path = reads::project_path(&member.path)?;
        let (target, inputs) = match projects.entry(member.path) {
            Entry::Occupied(found) => found.into_mut(),
            Entry::Vacant(free) => {
                let target = service::target(state, &reads::project_path(free.key())?).await?;
                let inputs = service::Inputs::load(state, &target, caller).await?;
                free.insert((target, inputs))
            }
        };
        let row = service::find(state, target, member.number).await?;
        let mut gate = dependency_gate(&state.db, Some(&caller.id), &row.proposal).await?;
        gate.unmerged.retain(|dependency| {
            dependency.state == ProposalState::Closed
                || !proposals.iter().any(|earlier| {
                    earlier.path == dependency.path && earlier.number == dependency.number
                })
        });
        let gate = DependencyGate::of(gate.unmerged, gate.hidden);
        let loaded = service::load_with(state, target, inputs, row, gate).await?;
        // An earlier one of the same bookmark moves it, so that this one is rewritten.
        let keeps_commits = (loaded.evaluation.stack.as_ref()).is_some_and(Stack::keeps_commits)
            && !(proposals.iter()).any(|earlier| {
                earlier.path == path.as_str()
                    && earlier.to_bookmark == loaded.row.proposal.to_bookmark
            });
        let mut planned = planned(state, caller, target, inputs, loaded).await?;
        if let Some((dependency, number)) =
            pins::pins_unmerged(state, &path, member.number, &earlier).await?
        {
            let next = if updates_pins(&target.row, &inputs.rules) {
                "Then the pin is updated."
            } else {
                "Then update the pin."
            };
            planned.pin_update_after = Some(format!("Merges after {dependency}#{number}. {next}"));
        }
        if planned.error.is_none() {
            planned.error = spoiled_by(inputs, &proposals, &planned)
                .await?
                .map(Into::into);
        }
        earlier.push(Earlier {
            id: member.id,
            path: path.as_str().to_owned(),
            number: member.number,
            keeps_commits,
        });
        proposals.push(planned);
    }
    let plan = MergeSetPlan {
        ready: proposals.iter().all(|proposal| proposal.error.is_none()),
        proposals,
    };
    if let Some(confirmed) = confirmed
        && !(plan.proposals.iter().zip(confirmed)).all(|(planned, merge)| merge.confirms(planned))
    {
        return Err(changed());
    }
    Ok((
        plan,
        earlier.into_iter().map(|earlier| earlier.id).collect(),
    ))
}

/// Whether the server updates the pins of proposals of `project` by itself.
fn updates_pins(project: &project::Model, rules: &MergeRules) -> bool {
    !project.pin_updates_manual_only && rules.web_commits()
}

/// What a plan tells of the proposal `loaded` of the project `target`. Everything a set shows of
/// a proposal, the results of its merge too, is read here.
async fn planned(
    state: &AppState,
    caller: &user::Model,
    target: &service::Target,
    inputs: &service::Inputs,
    loaded: service::Loaded,
) -> ApiResult<PlannedMerge> {
    let head = loaded.evaluation.head.clone();
    let request = MergeRequest::whole(head.clone().unwrap_or_default());
    let error = match merge::check(state, caller, target, inputs, &loaded, &request).await {
        Ok(()) => None,
        Err(err) if err.status.is_server_error() => return Err(err),
        Err(err) => Some(err.into()),
    };
    let merged_groups = rows::merged(&loaded.groups).len();
    let proposal = loaded.row.proposal;
    Ok(PlannedMerge {
        path: target.row.path.clone(),
        number: i64::from(loaded.row.number),
        title: proposal.name,
        state: proposal.state,
        to_bookmark: proposal.to_bookmark,
        head_commit_id: head,
        merged_groups: saturating_i64(merged_groups),
        gates: loaded.evaluation.gates,
        pin_update_after: None,
        error,
    })
}

/// Why `planned`, which could merge now, is certain to fail after the `earlier` proposals of its
/// plan, if one of them moves the same bookmark:
///
/// - A check covers a candidate on the target of its time ([`service::Inputs::checks`]), so any
///   move of the target outdates it, also when the candidate keeps its commits.
/// - Where only the signatures of users count, nothing may be rewritten. The earlier ones thus land
///   as they are, and the target is then the head of the last one. `planned` keeps its commits too
///   if it is stacked on that.
async fn spoiled_by(
    inputs: &service::Inputs,
    earlier: &[PlannedMerge],
    planned: &PlannedMerge,
) -> ApiResult<Option<ApiError>> {
    let last = earlier.iter().rev().find(|earlier| {
        earlier.path == planned.path
            && earlier.to_bookmark == planned.to_bookmark
            && earlier.state != ProposalState::Closed
    });
    let Some(last) = last else { return Ok(None) };
    let (number, first, bookmark) = (planned.number, last.number, &planned.to_bookmark);
    if inputs.checks {
        return Ok(Some(ApiError::conflict(
            "not_mergeable",
            format!(
                "proposal #{first} moves {bookmark} first, and the check of proposal #{number} \
                 doesn't cover that; merge #{first} by itself, check #{number} again, then merge \
                 the rest"
            ),
        )));
    }
    let rules = &inputs.rules;
    if rules.changes_signed
        && !rules.server_signed
        && let (Some(target), Some(head)) = (&last.head_commit_id, &planned.head_commit_id)
    {
        let (target, head) = (rows::commit_id(target)?, rows::commit_id(head)?);
        let stack = stack::load(&inputs.snapshot, &target, &head).await?;
        if !stack.keeps_commits() {
            return Ok(Some(ApiError::conflict(
                "signature_required",
                format!(
                    "proposal #{first} moves {bookmark} first, so merging proposal #{number} \
                     would rewrite its changes, and the project requires them signed with users' \
                     own keys; rebase #{number} onto #{first} and push it again"
                ),
            )));
        }
    }
    Ok(None)
}

/// Merges proposal `#number` of the project at `path` with everything it depends on, as
/// `caller`, if [`plan`] still gives the proposals and heads of `confirmed` (see the module
/// documentation).
pub async fn merge_set(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    number: i32,
    confirmed: Vec<ConfirmedMerge>,
) -> ApiResult<MergeSetResult> {
    let (plan, ids) = plan_with_ids(state, caller, path, number, Some(&confirmed)).await?;
    if !plan.ready {
        let reasons: Vec<String> = (plan.proposals.iter())
            .filter_map(|planned| {
                let error = planned.error.as_ref()?;
                Some(format!(
                    "{}#{}: {}",
                    planned.path, planned.number, error.message
                ))
            })
            .collect();
        return Err(ApiError::conflict("not_mergeable", reasons.join("; "))
            .with_details(json!({ "proposals": plan.proposals })));
    }

    let steps = (ids.into_iter().zip(plan.proposals).zip(confirmed))
        .map(|((id, planned), confirmed)| {
            let to = Reference {
                path: reads::project_path(&planned.path)?,
                number: i32::try_from(planned.number).map_err(ApiError::internal)?,
            };
            let request = MergeRequest::whole(confirmed.head_commit_id);
            Ok((id, to, request, SetProposal::from(planned)))
        })
        .collect::<ApiResult<Vec<_>>>()?;
    let (state, caller) = (state.clone(), caller.clone());
    merge::uninterrupted(async move { merge_steps(&state, &caller, steps).await }).await
}

/// A merge of a set: the proposal by ID and by name, what to land, and how a result shows it.
type Step = (ProposalId, Reference, MergeRequest, SetProposal);

/// Merges one proposal of a set after the other.
async fn merge_steps(
    state: &AppState,
    caller: &user::Model,
    steps: Vec<Step>,
) -> ApiResult<MergeSetResult> {
    let mut steps = steps.into_iter();
    let mut merged = Vec::with_capacity(steps.len());
    let mut landed_ones: Vec<Earlier> = Vec::new();
    while let Some((id, to, request, proposal)) = steps.next() {
        let landed = match pin_to_update(state, &to, &landed_ones).await {
            Ok(None) => match merge::land(state, caller, &to.path, to.number, &request).await {
                Ok(_) => Ok(()),
                Err(err) if err.code == "proposal_merged" => {
                    merged_meanwhile(state, &to, &request.head_commit_id).await
                }
                Err(err) => Err(err),
            },
            Ok(Some(stop)) => Err(stop),
            Err(err) => Err(err),
        };
        match landed {
            Ok(()) => {
                landed_ones.push(Earlier {
                    id,
                    path: to.path.as_str().to_owned(),
                    number: to.number,
                    keeps_commits: false,
                });
                merged.push(proposal);
            }
            Err(mut err) if merged.is_empty() => {
                err.message = format!("{to}: {}", err.message);
                return Err(err);
            }
            Err(err) => {
                return Ok(MergeSetResult {
                    merged,
                    failed: Some(FailedMerge {
                        proposal,
                        error: err.into(),
                    }),
                    not_tried: steps.map(|(_, _, _, proposal)| proposal).collect(),
                });
            }
        }
    }
    Ok(MergeSetResult {
        merged,
        failed: None,
        not_tried: Vec::new(),
    })
}

/// The stop before the proposal `to`, if it pins one of those that `landed` at a commit that isn't
/// the one on the target now.
async fn pin_to_update(
    state: &AppState,
    to: &Reference,
    landed: &[Earlier],
) -> ApiResult<Option<ApiError>> {
    let pinned = pins::pins_unmerged(state, &to.path, to.number, landed).await?;
    let Some((dependency, number)) = pinned else {
        return Ok(None);
    };
    let target = service::target(state, &to.path).await?;
    let rules = projects::merge_rules(&state.db, &target.row).await?;
    let next = if updates_pins(&target.row, &rules) {
        "Shelter is updating the pin; merge the rest once the check of that passed"
    } else {
        "update the pin, then merge the rest once its check passed"
    };
    Ok(Some(ApiError::conflict(
        "pin_update_needed",
        format!("{to} pins {dependency}#{number}, which just merged: {next}"),
    )))
}

/// Whether the proposal `to`, which someone else merged while its set ran, landed at the head that
/// the caller `confirmed`; else `409 stale_state`.
async fn merged_meanwhile(state: &AppState, to: &Reference, confirmed: &str) -> ApiResult<()> {
    let row = service::find_row(state, &to.path, to.number).await?;
    let head = rows::merged_head(&state.db, &row.proposal).await?;
    if head.is_some_and(|head| head.eq_ignore_ascii_case(confirmed)) {
        return Ok(());
    }
    Err(ApiError::conflict(
        "stale_state",
        format!(
            "someone else merged proposal #{} with other changes than those you confirmed; \
             review it, then merge the rest",
            to.number
        ),
    ))
}

/// A proposal of a set.
struct Member {
    id: ProposalId,
    /// The path of its project.
    path: String,
    number: i32,
    /// The unmerged proposals it depends on, which are members too.
    needs: Vec<ProposalId>,
}

/// The proposal `root` and every unmerged proposal it depends on, directly or through others, by
/// project and number. It leaves out those that `caller` may not read, and what only they need.
/// More than [`MAX_SET`] are `422 set_too_large`.
async fn set_of<C: ConnectionTrait>(
    db: &C,
    caller: &UserId,
    root: &ProposalId,
) -> ApiResult<Vec<Member>> {
    #[derive(FromQueryResult)]
    struct Found {
        id: ProposalId,
        path: String,
        number: i32,
        needs: Option<ProposalId>,
    }
    let found = Found::find_by_statement(statement(
        format!(
            "WITH RECURSIVE unmerged (from_id, to_id) AS (
                 SELECT l.from_proposal_id, l.to_proposal_id FROM proposal_links l
                 JOIN proposals q ON q.id = l.to_proposal_id
                 JOIN work_items w ON w.id = q.work_item_id JOIN projects p ON p.id = w.project_id
                 WHERE l.kind = 'depends_on' AND q.state <> 'merged' AND {}
             ), needed (id) AS (
                 SELECT ?1 UNION
                 SELECT u.to_id FROM needed JOIN unmerged u ON u.from_id = needed.id
                 LIMIT {}
             )
             SELECT q.id, p.path, w.scoped_id AS number, u.to_id AS needs
             FROM needed JOIN proposals q ON q.id = needed.id
             JOIN work_items w ON w.id = q.work_item_id JOIN projects p ON p.id = w.project_id
             LEFT JOIN unmerged u ON u.from_id = q.id ORDER BY p.path, w.scoped_id",
            access::readable_sql("p", "?2"),
            MAX_SET + 1
        ),
        [root.as_str().into(), caller.as_str().into()],
    ))
    .all(db)
    .await?;
    let mut members: Vec<Member> = Vec::new();
    for Found {
        id,
        path,
        number,
        needs,
    } in found
    {
        match members.last_mut() {
            Some(last) if last.id == id => last.needs.extend(needs),
            _ => members.push(Member {
                id,
                path,
                number,
                needs: needs.into_iter().collect(),
            }),
        }
    }
    if members.len() > MAX_SET {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "set_too_large",
            format!(
                "the proposal and what it depends on are more than the {MAX_SET} proposals that can \
                 merge together; merge some of them first"
            ),
        ));
    }
    Ok(members)
}

/// Orders `members` so that each comes after those it needs, and otherwise stays in its place:
/// the next one is always the first whose needs are met. [`add`] refuses cycles, so members that
/// need each other are an internal error.
fn in_merge_order(mut members: Vec<Member>) -> ApiResult<Vec<Member>> {
    let mut placed: HashSet<ProposalId> = HashSet::with_capacity(members.len());
    let mut ordered = Vec::with_capacity(members.len());
    while let Some(next) = (members.iter())
        .position(|member| member.needs.iter().all(|needed| placed.contains(needed)))
    {
        let member = members.remove(next);
        placed.insert(member.id.clone());
        ordered.push(member);
    }
    if members.is_empty() {
        return Ok(ordered);
    }
    let left: Vec<String> = (members.iter())
        .map(|member| format!("{}#{}", member.path, member.number))
        .collect();
    Err(ApiError::internal(format!(
        "proposals depend on each other in a cycle: {}",
        left.join(", ")
    )))
}
