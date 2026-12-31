//! The previews of proposals: whose commits go online by themselves, and what a maintainer allows. How a
//! preview is built and served is the same as for production ([`sites`]).
//!
//! A preview shows the head of a draft or open proposal. The commit goes online by itself only if someone
//! who has a role in the project now pushed it by hand ([`note_pushes`]). Any other waits until a maintainer
//! approves exactly that commit ([`show_preview`]): `proposal_revisions.actor_id` is no such word, as it also
//! names who opened a proposal from someone else's bookmark, who merged a part of it, and for whom this
//! server wrote a commit.
//!
//! An app gets the secrets of previews only if someone with a role now made each push to the proposal so far
//! ([`all_pushed`]): on top of an outsider's commits, a push lets their program run, but gives it nothing. A
//! maintainer can allow that to exactly the commit that they were shown ([`allow_preview_data`]).
//!
//! A preview, like production, also waits if everyone could open it and it may hold the source of a private
//! input, until a maintainer who can read the input allows it by name ([`publish_site`]).

use std::time::Duration;

use chrono::Utc;
use sea_orm::{ConnectionTrait, DbErr, FromQueryResult};
use shelter_proto::pb;
use treat::assets::sqlx;
use treat::axum::http::StatusCode;
use treat::extract::Extract;

use crate::AppState;
use crate::server::app_access::{self, Allowed};
use crate::server::auth::SignedIn;
use crate::server::ci_automation::{BUILD_SYSTEM, local_system};
use crate::server::ci_shelter_pins::OutputAudience;
use crate::server::db::write_txn;
use crate::server::entities::{project, user};
use crate::server::enums::{AppEnvironment, ProposalSourceKind};
use crate::server::error::{ApiError, ApiResult};
use crate::server::num::saturating_i64;
use crate::server::projects::can_maintain;
use crate::server::proposals::dto::{
    NextPreview, OnlinePreview, PreviewData, PreviewHost, SitePreview,
};
use crate::server::query::{column, scalar, statement};
use crate::server::secrets::{self, AccessChange, Subject};
use crate::server::site_apps::{self, Apps};
use crate::server::sites::{
    self, Address, ClosingInputs, HostingSettings, NO_ROOM, OPEN, ProjectSites, SiteApp,
    SiteDeploymentState, closed_input, closes, maintained, no_site,
};
use crate::server::typeid::{ProjectId, ProposalId, UserId};

/// The previews of a project whose files are kept.
const MAX_PREVIEWS: i64 = 50;

/// How long the preview of a closed or merged proposal is kept, offline.
const ENDED_KEPT: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// How often [`clean_up`] runs.
const CLEAN_UP: Duration = Duration::from_secs(60 * 60);

/// Notes that `user` wrote the operation `op` of `project` by hand: they pushed the commits to which it moved
/// bookmarks and proposals, and vouch for all that these have. The next push may have recorded the revisions
/// first, without knowing whose they are.
pub(super) async fn note_pushes(
    db: &impl ConnectionTrait,
    project: &ProjectId,
    op: &pb::StoredOperation,
    user: &UserId,
) -> Result<(), DbErr> {
    let moves = op.changes.iter().filter_map(|change| {
        let source = match change.kind() {
            pb::RefKind::Bookmark => ProposalSourceKind::Bookmark,
            pb::RefKind::Proposal => ProposalSourceKind::Anonymous,
            _ => return None,
        };
        let commit = hex::encode(change.new_target.as_ref()?.as_normal()?);
        Some((source.as_str(), &change.name, commit))
    });
    let moves: Vec<(&str, &String, String)> = moves.collect();
    if moves.is_empty() {
        return Ok(());
    }
    let moves = serde_json::json!(moves).to_string();
    let sql = "INSERT INTO site_pushes (project_id, commit_id, user_id)
               SELECT ?, value ->> 2, ? FROM json_each(?) WHERE true ON CONFLICT DO NOTHING";
    let values = [project.as_str(), user.as_str(), &moves].map(Into::into);
    db.execute_raw(statement(sql, values)).await?;
    let sql = "UPDATE proposal_revisions SET actor_id = ?
               WHERE actor_id IS NULL AND op_seq = ? AND (proposal_id, head_commit_id) IN (
                   SELECT q.id, move.value ->> 2 FROM json_each(?) move JOIN proposals q
                       ON q.source_kind = move.value ->> 0 AND q.source_ref = move.value ->> 1
                   JOIN work_items w ON w.id = q.work_item_id AND w.project_id = ?)";
    let values = [
        user.as_str().into(),
        saturating_i64(op.seq).into(),
        moves.into(),
        project.as_str().into(),
    ];
    db.execute_raw(statement(sql, values)).await?;
    Ok(())
}

/// An SQL condition: the user whose ID is the expression `user` has a role in the project `p` now, as
/// [`role_of`](crate::server::projects::role_of) says, and no ban.
fn has_role(user: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM users WHERE users.id = {user}
            AND NOT EXISTS (SELECT 1 FROM treat_auth_accounts ban
                WHERE ban.user_id = users.id AND ban.banned)
            AND (users.is_admin OR users.id = p.owner_id
                OR EXISTS (SELECT 1 FROM project_collaborators role
                    WHERE role.project_id = p.id AND role.user_id = users.id
                        AND NOT role.pending_invite)))"
    )
}

/// An SQL condition: someone who has a role in the project `p` now pushed `commit`, an expression.
fn pushed(commit: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM site_pushes push WHERE push.project_id = p.id AND push.commit_id = {commit}
             AND {})",
        has_role("push.user_id")
    )
}

/// An SQL condition: [`pushed`], and no revision that the proposal of the environment `e` had so far is
/// [`from_outside`].
pub(super) fn all_pushed(commit: &str) -> String {
    format!(
        "({} AND NOT EXISTS (SELECT 1 FROM proposal_revisions had
             JOIN proposals opened ON opened.id = had.proposal_id
             WHERE had.proposal_id = e.proposal_id AND {}))",
        pushed(commit),
        from_outside()
    )
}

/// An SQL condition: nobody who has a role in the project `p` now moved the proposal `opened` to its revision
/// `had`, or nobody who has one pushed that. If nobody knows who it was, or if it was this server, nobody did.
/// Only a merge into trunk doesn't count, as it brings nothing but what is there: another bookmark can have the
/// commits of outsiders. After a failure, the next push records what someone else opened, so the first one has to
/// be of the author.
fn from_outside() -> String {
    format!(
        "(NOT (had.\"trigger\" = 'group_merged' AND opened.to_bookmark = p.default_bookmark)
             AND NOT ({} AND {} AND (had.version > 1 OR had.actor_id = opened.author_id)))",
        has_role("had.actor_id"),
        pushed("had.head_commit_id")
    )
}

/// Why the proposal of `deployment` is not [`all_pushed`]: the users without a role who pushed to it, and whether
/// there are changes that they didn't push.
pub(super) async fn outsiders(
    db: &impl ConnectionTrait,
    deployment: i64,
) -> Result<(Vec<String>, bool), DbErr> {
    let sql = format!(
        "SELECT DISTINCT outsider.username
         FROM site_deployments d JOIN site_environments e ON e.id = d.environment_id
             JOIN projects p ON p.id = e.project_id
             JOIN proposals opened ON opened.id = e.proposal_id
             JOIN proposal_revisions had ON had.proposal_id = opened.id AND {}
             LEFT JOIN users outsider ON outsider.id IN (
                 SELECT had.actor_id UNION ALL SELECT push.user_id FROM site_pushes push
                 WHERE push.project_id = p.id AND push.commit_id = had.head_commit_id) AND NOT {}
         WHERE d.id = ? ORDER BY outsider.username",
        from_outside(),
        has_role("outsider.id")
    );
    let found: Vec<Option<String>> = column(db, sql, [deployment.into()]).await?;
    let unknown = found.is_empty() || found.contains(&None);
    Ok((found.into_iter().flatten().collect(), unknown))
}

/// An SQL condition: a maintainer approved the commit of the deployment `d` for its environment, or it is
/// [`pushed`].
fn trusted() -> String {
    format!(
        "(EXISTS (SELECT 1 FROM site_deployments approved
              WHERE approved.environment_id = d.environment_id AND approved.commit_id = d.commit_id
                  AND approved.approved_by IS NOT NULL)
          OR {})",
        pushed("d.commit_id")
    )
}

/// An SQL condition: the deployment `d` of the environment `e` of the project `p` needs a maintainer.
pub(super) fn waits() -> String {
    format!(
        "((e.proposal_id IS NOT NULL AND NOT {}) OR {})",
        trusted(),
        closes("d.private_inputs")
    )
}

/// The SQL expression of the head of the proposal whose ID is the expression `proposal`.
fn head(proposal: &str) -> String {
    format!(
        "(SELECT head.head_commit_id FROM proposal_revisions head
          WHERE head.proposal_id = {proposal} ORDER BY head.version DESC LIMIT 1)"
    )
}

/// An SQL condition: the job whose ID is the expression `job` builds the preview of a proposal. Its project
/// has previews, the proposal is not merged (a closed one may open again), the commit is its head, and the job
/// is the one for the site among those that check the commit on several systems. `also` is another condition,
/// about its row `j`.
///
/// The site is that of production's system, else of this server's own, else of the first one.
pub(super) fn is_current(job: &str, also: &str) -> String {
    let run = format!(
        "CASE j.target_system WHEN '{BUILD_SYSTEM}' THEN j.job_key
         ELSE substr(j.job_key, 1, length(j.job_key) - length(j.target_system) - 1) END"
    );
    format!(
        "EXISTS (SELECT 1 FROM sandbox_jobs j
             JOIN projects site_p ON site_p.id = j.project_id AND site_p.site_previews
                 AND site_p.parent_id IS NULL
             JOIN proposals site_q ON site_q.id = j.proposal_id AND site_q.state <> 'merged'
             WHERE j.id = {job} AND j.kind = 'proposal' AND j.commit_id = {}
                 AND j.target_system = (SELECT o.target_system FROM sandbox_jobs o
                     LEFT JOIN site_environments site_e
                         ON site_e.project_id = o.project_id AND site_e.proposal_id IS NULL
                     WHERE o.kind = 'proposal' AND o.proposal_id = j.proposal_id
                         AND o.commit_id = j.commit_id
                         AND o.job_key IN ({run}, {run} || ':' || o.target_system)
                     ORDER BY o.target_system IS site_e.system DESC,
                         o.target_system = '{}' DESC, o.target_system LIMIT 1)
                 AND {also})",
        head("j.proposal_id"),
        local_system()
    )
}

/// Removes the files of the previews of `project` beyond [`MAX_PREVIEWS`], and keeps their addresses: first
/// those of previews that aren't online, then those built longest ago. If that takes `new`, a deployment
/// that waits, it says so.
pub(super) async fn limit(
    txn: &impl ConnectionTrait,
    project: &ProjectId,
    new: Option<i64>,
) -> Result<(), DbErr> {
    let sql = "SELECT e.id FROM site_environments e JOIN proposals q ON q.id = e.proposal_id
                   JOIN site_deployments d ON d.environment_id = e.id
               WHERE e.project_id = ? AND d.nar_id IS NOT NULL AND d.state <> 'pending'
               GROUP BY e.id
               ORDER BY e.active_id IS NOT NULL AND q.state IN ('draft', 'open') DESC, max(d.id) DESC
               LIMIT -1 OFFSET ?";
    let over = [project.as_str().into(), MAX_PREVIEWS.into()];
    let over: Vec<i64> = column(txn, sql, over).await?;
    if over.is_empty() {
        return Ok(());
    }
    let over = serde_json::json!(over).to_string();
    // The jobs of pending ones still run.
    let remove = "DELETE FROM site_deployments WHERE state <> 'pending' AND id IS NOT ?1
                      AND environment_id IN (SELECT value FROM json_each(?2))";
    txn.execute_raw(statement(remove, [new.into(), over.as_str().into()]))
        .await?;
    let refuse = "UPDATE site_deployments SET state = 'failed', nar_id = NULL, reason = ?
                  WHERE id = ? AND environment_id IN (SELECT value FROM json_each(?))";
    txn.execute_raw(statement(refuse, [NO_ROOM.into(), new.into(), over.into()]))
        .await?;
    Ok(())
}

/// Every hour, removes what is left of the previews of proposals that are over.
pub(crate) fn spawn_janitor(state: AppState) {
    if state.hosting.is_none() {
        return;
    }
    state.every(CLEAN_UP, |state| async move {
        if let Err(err) = clean_up(&state).await {
            tracing::warn!("could not remove old previews: {err}");
        }
    });
}

/// Removes the previews of the proposals that were closed or merged longer than [`ENDED_KEPT`] ago. An error
/// in one project leaves that one for the next time.
pub(crate) async fn clean_up(state: &AppState) -> ApiResult<()> {
    const ENDED: &str = "FROM site_environments e JOIN proposals q ON q.id = e.proposal_id
                         WHERE q.state IN ('merged', 'closed') AND coalesce(q.merged_at, q.closed_at) <= ?";
    let since = Utc::now() - ENDED_KEPT;
    let sql = format!("SELECT DISTINCT e.project_id {ENDED}");
    let projects: Vec<ProjectId> = column(&state.db, sql, [since.into()]).await?;
    for project in projects {
        let removed = async {
            let mut tx = state.registry.storage().write_tx().await?;
            let sql = format!(
                "DELETE FROM site_environments WHERE id IN (SELECT e.id {ENDED} AND e.project_id = ?)"
            );
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(since)
                .bind(project.as_str())
                .execute(&mut *tx)
                .await?;
            sites::commit_change(state, tx, &project).await
        };
        if let Err(err) = removed.await {
            tracing::warn!(%project, "could not remove old previews: {err}");
        }
    }
    Ok(())
}

/// The preview of the `proposal` of `project`, as `viewer` may see it, who may read the project. `None` if it
/// has none, or if the proposal is over.
pub(crate) async fn of_proposal(
    state: &AppState,
    viewer: Option<&user::Model>,
    project: &project::Model,
    proposal: &ProposalId,
) -> ApiResult<Option<SitePreview>> {
    let Some(domains) = &state.hosting else {
        return Ok(None);
    };
    #[derive(FromQueryResult)]
    struct Row {
        id: i64,
        label: String,
        commit_id: String,
        active: bool,
        is_app: bool,
        everyone: bool,
        waiting: bool,
        trusted: bool,
        closed: bool,
        reason: Option<String>,
        private_inputs: String,
        open_inputs: String,
    }
    // What waits or failed counts for the head alone: nobody can approve another commit.
    let sql = format!(
        "SELECT d.id, e.label, d.commit_id, d.id IS e.active_id AS active, d.app IS NOT NULL AS is_app,
             {OPEN} AND NOT {} AS everyone, d.state = 'waiting' AS waiting, {} AS trusted, {} AS closed,
             d.reason, d.private_inputs, e.open_inputs
         FROM site_deployments d JOIN site_environments e ON e.id = d.environment_id
             JOIN projects p ON p.id = e.project_id AND p.site_previews
             JOIN proposals q ON q.id = e.proposal_id AND q.state IN ('draft', 'open')
         WHERE e.proposal_id = ? AND (d.id IS e.active_id
             OR (d.state IN ('waiting', 'failed') AND d.commit_id = {}))",
        closed_input("d.private_inputs"),
        trusted(),
        closes("d.private_inputs"),
        head("q.id")
    );
    let rows = Row::find_by_statement(statement(sql, [proposal.as_str().into()]));
    let rows = rows.all(&state.db).await?;
    if rows.is_empty() {
        return Ok(None);
    }
    let can_maintain = match viewer {
        Some(viewer) => can_maintain(&state.db, &project.id, viewer).await?,
        None => false,
    };
    let network = site_apps::has_network(state.apps.as_ref());
    let data_of = async |deployment: i64, is_app: bool| -> ApiResult<Option<PreviewData>> {
        let Some(maintainer) = viewer.filter(|_| can_maintain && is_app) else {
            return Ok(None);
        };
        let data = app_access::preview_data(&state.db, maintainer, deployment, network).await?;
        Ok(data.map(|(data, _)| data))
    };
    let mut preview = SitePreview {
        online: None,
        next: None,
        can_maintain,
    };
    for row in rows {
        if row.active {
            let mut may_open = row.everyone;
            if !may_open && let Some(viewer) = viewer {
                let audience = OutputAudience::of(state, &project.id, &row.commit_id).await?;
                let refusal = audience.refusal(&state.db, Some(&viewer.id)).await?;
                may_open = refusal.is_none();
            }
            if may_open {
                let (deployment, commit) = (row.id, &row.commit_id);
                let app = match row.is_app {
                    true => {
                        sites::site_app(state, viewer, &project.id, deployment, commit, false)
                            .await?
                    }
                    false => None,
                };
                preview.online = Some(OnlinePreview {
                    url: domains.url(Address::Preview(&row.label)),
                    data: data_of(deployment, app.is_some()).await?,
                    commit_id: row.commit_id,
                    app,
                });
            }
            continue;
        }
        let inputs = if row.waiting {
            let (inputs, open) = (&row.private_inputs, &row.open_inputs);
            ClosingInputs::of(&state.db, viewer, &project.id, inputs, open).await?
        } else {
            ClosingInputs::default()
        };
        let commit = &row.commit_id;
        preview.next = Some(NextPreview {
            deployment: row.id,
            reason: sites::reason_for(state, viewer, &project.id, commit, row.is_app, row.reason)
                .await?,
            commit_id: row.commit_id,
            waiting: row.waiting,
            // Also if nothing is in the way any more: the inputs alone are no reason then.
            needs_approval: row.waiting && !(row.trusted && row.closed),
            private_inputs: inputs.named,
            hidden_inputs: inputs.hidden,
            data: data_of(row.id, row.waiting && row.is_app).await?,
        });
    }
    Ok(Some(preview))
}

/// The preview of a proposal, in the list of a project.
#[treat::schema]
pub struct ProposalSite {
    /// The number of the proposal.
    pub number: i64,
    /// The address and the commit of what is online, if the viewer may open it.
    pub url: Option<String>,
    pub commit_id: Option<String>,
    /// If that is an app that this server runs.
    pub app: Option<SiteApp>,
    /// What became of the head of the proposal, if that isn't online.
    pub next: Option<SiteDeploymentState>,
    /// Why that failed, or why the viewer can't see that.
    pub reason: Option<String>,
}

impl ProposalSite {
    fn new(number: i64, preview: SitePreview) -> Self {
        let (url, commit_id, app) = match preview.online {
            Some(online) => (Some(online.url), Some(online.commit_id), online.app),
            None => (None, None, None),
        };
        let next = preview.next.as_ref().map(|next| match next.waiting {
            true => SiteDeploymentState::Waiting,
            false => SiteDeploymentState::Failed,
        });
        Self {
            number,
            url,
            commit_id,
            app,
            next,
            reason: preview.next.and_then(|next| next.reason),
        }
    }
}

/// The previews of `project`, those of the newest proposals first, as `viewer` may see them.
pub(super) async fn all(
    state: &AppState,
    viewer: &user::Model,
    project: &project::Model,
) -> ApiResult<Vec<ProposalSite>> {
    #[derive(FromQueryResult)]
    struct Row {
        proposal_id: ProposalId,
        number: i64,
    }
    let sql = "SELECT e.proposal_id, w.scoped_id AS number FROM site_environments e
                   JOIN proposals q ON q.id = e.proposal_id JOIN work_items w ON w.id = q.work_item_id
               WHERE e.project_id = ? ORDER BY w.scoped_id DESC";
    let rows = Row::find_by_statement(statement(sql, [project.id.as_str().into()]));
    let mut previews = Vec::new();
    for Row {
        proposal_id,
        number,
    } in rows.all(&state.db).await?
    {
        let preview = of_proposal(state, Some(viewer), project, &proposal_id).await?;
        previews.extend(preview.map(|preview| ProposalSite::new(number, preview)));
    }
    Ok(previews)
}

/// A deployment that waits for a maintainer.
#[derive(FromQueryResult)]
struct Waiting {
    id: i64,
    environment: i64,
    private_inputs: String,
    open_inputs: String,
    /// Of production: the app, as `site_deployments` has it.
    app: Option<String>,
    /// Of a preview: the proposal is a draft or open.
    active: bool,
    /// Of a preview: its commit is the head of the proposal.
    is_head: bool,
}

impl Waiting {
    /// The one for which `condition` holds, about the deployment `d`, its environment `e` and its proposal `q`.
    async fn find(
        txn: &impl ConnectionTrait,
        project: &ProjectId,
        condition: &str,
        values: impl IntoIterator<Item = sea_orm::Value>,
    ) -> Result<Option<Self>, DbErr> {
        let sql = format!(
            "SELECT d.id, e.id AS environment, d.private_inputs, e.open_inputs,
                 CASE WHEN q.id IS NULL THEN d.app END AS app,
                 q.id IS NULL OR (q.state IN ('draft', 'open') AND p.site_previews) AS active,
                 q.id IS NULL OR d.commit_id IS {} AS is_head
             FROM site_deployments d JOIN site_environments e ON e.id = d.environment_id
                 JOIN projects p ON p.id = e.project_id LEFT JOIN proposals q ON q.id = e.proposal_id
             WHERE d.state = 'waiting' AND e.project_id = ? AND {condition}",
            head("q.id")
        );
        let values = std::iter::once(project.as_str().into()).chain(values);
        let found = Self::find_by_statement(statement(sql, values));
        found.one(txn).await
    }

    /// Refuses to show a preview of a proposal that is over or has another head.
    fn check(&self) -> ApiResult<()> {
        if !self.active {
            return Err(ended());
        }
        if !self.is_head {
            return Err(newer_commit());
        }
        Ok(())
    }

    /// Puts it online, unless it still waits for something else.
    async fn release(&self, txn: &impl ConnectionTrait) -> Result<(), DbErr> {
        let ready = format!(
            "UPDATE site_deployments SET state = 'ready'
             WHERE id = ? AND NOT (SELECT {} FROM site_deployments d
                 JOIN site_environments e ON e.id = d.environment_id
                 JOIN projects p ON p.id = e.project_id WHERE d.id = site_deployments.id)",
            waits()
        );
        let ready = txn.execute_raw(statement(ready, [self.id.into()])).await?;
        if ready.rows_affected() == 0 {
            return Ok(());
        }
        sites::put_online(txn, self.environment, self.id).await?;
        // A preview keeps no older ones.
        let older = "DELETE FROM site_deployments WHERE state = 'ready' AND id <> ? AND environment_id = (
                         SELECT id FROM site_environments WHERE id = ? AND proposal_id IS NOT NULL)";
        let of = [self.id.into(), self.environment.into()];
        txn.execute_raw(statement(older, of)).await?;
        Ok(())
    }
}

fn unreadable_inputs() -> ApiError {
    let text = "Contains private inputs that you can't read.";
    ApiError::new(StatusCode::FORBIDDEN, "private_inputs", text)
}

fn ended() -> ApiError {
    ApiError::conflict("preview_ended", "This preview has ended.")
}

fn no_longer_waits() -> ApiError {
    let text = "This site no longer waits. Look at the newest one.";
    ApiError::conflict("stale_state", text)
}

fn newer_commit() -> ApiError {
    let text = "The proposal has a newer commit. Look at it first.";
    ApiError::conflict("stale_state", text)
}

/// Approves `commit`, the head of proposal `#number` that the maintainer was shown, and no other one: its
/// preview goes online, unless it also waits for private inputs.
#[treat::rpc(browser)]
pub async fn show_preview(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    number: i32,
    commit: String,
) -> ApiResult<()> {
    approve(state, viewer.user(), &path, number, &commit).await
}

pub(crate) async fn approve(
    state: &AppState,
    user: &user::Model,
    path: &str,
    number: i32,
    commit: &str,
) -> ApiResult<()> {
    let project = maintained(state, user, path).await?;
    if state.hosting.is_none() {
        return Err(no_site());
    }
    let txn = write_txn(&state.db).await?;
    let of = "q.work_item_id = (SELECT w.id FROM work_items w
                  WHERE w.project_id = e.project_id AND w.scoped_id = ?) AND d.commit_id = ?";
    let values = [number.into(), commit.into()];
    let Some(waiting) = Waiting::find(&txn, &project.id, of, values).await? else {
        let sql = format!(
            "SELECT CASE WHEN EXISTS (
                     SELECT 1 FROM site_environments e JOIN site_deployments d ON d.id = e.active_id
                     WHERE e.proposal_id = q.id AND d.commit_id = ?1) THEN 1
                 WHEN {} = ?1 THEN 0 END
             FROM proposals q JOIN work_items w ON w.id = q.work_item_id
             WHERE w.project_id = ?2 AND w.scoped_id = ?3",
            head("q.id")
        );
        let of = [commit.into(), project.id.as_str().into(), number.into()];
        return match scalar::<Option<bool>>(&txn, sql, of).await?.flatten() {
            // Another maintainer was faster.
            Some(true) => Ok(()),
            // It had to make room, for example.
            Some(false) => Err(no_longer_waits()),
            None => Err(newer_commit()),
        };
    };
    waiting.check()?;
    let approve = "UPDATE site_deployments SET approved_by = ? WHERE id = ?";
    let of = [user.id.as_str().into(), waiting.id.into()];
    txn.execute_raw(statement(approve, of)).await?;
    waiting.release(&txn).await?;
    txn.commit().await?;
    tracing::info!(project = path, number, commit, user = %user.id, "approved a preview");
    sites::changed(state, &project.id).await
}

/// Lets everyone open the site of `deployment` although it has `inputs`, the private inputs that the maintainer
/// was shown. They have to be able to read all of them. For production, that also counts for later sites, as
/// people review what lands on trunk. The next commit of a proposal may be of someone who can't read them.
#[treat::rpc(browser)]
pub async fn publish_site(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    deployment: i64,
    inputs: Vec<String>,
) -> ApiResult<ProjectSites> {
    publish(state, viewer.user(), &path, deployment, &inputs).await
}

pub(crate) async fn publish(
    state: &AppState,
    user: &user::Model,
    path: &str,
    deployment: i64,
    inputs: &[String],
) -> ApiResult<ProjectSites> {
    let project = maintained(state, user, path).await?;
    if state.hosting.is_none() {
        return Err(no_site());
    }
    let txn = write_txn(&state.db).await?;
    let waiting = Waiting::find(&txn, &project.id, "d.id = ?", [deployment.into()]).await?;
    let waiting = waiting.ok_or_else(no_longer_waits)?;
    waiting.check()?;
    let network = site_apps::has_network(state.apps.as_ref());
    let disks = state.apps.as_ref().and_then(Apps::disks);
    sites::check_app(&txn, &project.id, waiting.app.as_deref(), network, disks).await?;
    let (private, open) = (&waiting.private_inputs, &waiting.open_inputs);
    let closing = ClosingInputs::of(&txn, Some(user), &project.id, private, open).await?;
    if closing.hidden {
        return Err(unreadable_inputs());
    }
    if closing.named != inputs {
        let text = "The private inputs of the site changed. Look at them again.";
        return Err(ApiError::conflict("stale_state", text));
    }
    let allowed = serde_json::json!(closing.ids).to_string();
    let production = "UPDATE site_environments SET open_inputs = (SELECT json_group_array(value) FROM (
                          SELECT value FROM json_each(open_inputs) UNION SELECT value FROM json_each(?)))
                      WHERE id = ? AND proposal_id IS NULL";
    let of = [allowed.as_str().into(), waiting.environment.into()];
    txn.execute_raw(statement(production, of)).await?;
    let preview = "UPDATE site_deployments SET
                       private_inputs = (SELECT json_group_array(value) FROM json_each(private_inputs)
                                         WHERE value NOT IN (SELECT value FROM json_each(?1))),
                       open_inputs = (SELECT json_group_array(value) FROM (
                           SELECT value FROM json_each(open_inputs) UNION SELECT value FROM json_each(?1)))
                   WHERE id = ?2 AND environment_id IN (
                       SELECT id FROM site_environments WHERE proposal_id IS NOT NULL)";
    let of = [allowed.into(), waiting.id.into()];
    txn.execute_raw(statement(preview, of)).await?;
    waiting.release(&txn).await?;
    txn.commit().await?;
    tracing::info!(project = path, deployment, ?inputs, user = %user.id, "published private inputs");
    sites::changed(state, &project.id).await?;
    sites::sites_of(state, user, &project).await
}

/// Lets the app of `commit`, a preview of proposal `#number`, use the secrets of previews and reach the hosts that
/// `shown` names, and no other. The maintainer was shown them with the private inputs, all of which they have to be
/// able to read. It says nothing of any other commit, and doesn't put this one online.
#[treat::rpc(browser)]
pub async fn allow_preview_data(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    number: i64,
    commit: String,
    shown: ShownData,
) -> ApiResult<()> {
    allow_data(state, viewer.user(), &path, number, &commit, &shown).await
}

/// What a maintainer was shown before they allowed it: these fields of [`PreviewData`].
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug)]
pub struct ShownData {
    pub names: Vec<String>,
    pub hosts: Vec<PreviewHost>,
    pub private_inputs: Vec<String>,
}

pub(crate) async fn allow_data(
    state: &AppState,
    user: &user::Model,
    path: &str,
    number: i64,
    commit: &str,
    shown: &ShownData,
) -> ApiResult<()> {
    #[derive(FromQueryResult)]
    struct Preview {
        id: i64,
        environment_id: i64,
    }
    let project = maintained(state, user, path).await?;
    if state.hosting.is_none() {
        return Err(no_site());
    }
    let txn = write_txn(&state.db).await?;
    // What is online may be older than the head.
    let sql = format!(
        "SELECT d.id, d.environment_id FROM site_deployments d
             JOIN site_environments e ON e.id = d.environment_id
             JOIN projects p ON p.id = e.project_id AND p.site_previews
             JOIN proposals q ON q.id = e.proposal_id AND q.state IN ('draft', 'open')
             JOIN work_items w ON w.id = q.work_item_id
         WHERE e.project_id = ? AND w.scoped_id = ? AND d.commit_id = ?
             AND (d.id IS e.active_id OR (d.state = 'waiting' AND d.commit_id = {}))
         ORDER BY d.id DESC LIMIT 1",
        head("q.id")
    );
    let of = [project.id.as_str().into(), number.into(), commit.into()];
    let preview = Preview::find_by_statement(statement(sql, of));
    let changed = || {
        let text = "What this preview can use changed. Look at it again.";
        ApiError::conflict("stale_state", text)
    };
    let preview = preview.one(&txn).await?.ok_or_else(changed)?;
    let network = site_apps::has_network(state.apps.as_ref());
    let data = app_access::preview_data(&txn, user, preview.id, network).await?;
    let (data, allowed) = data.ok_or_else(changed)?;
    if data.hidden_inputs {
        return Err(unreadable_inputs());
    }
    if data.untrusted_build {
        let text = "A runner built this preview that may not have secrets.";
        return Err(ApiError::conflict("untrusted_build", text));
    }
    if data.names != shown.names
        || data.hosts != shown.hosts
        || data.private_inputs != shown.private_inputs
    {
        return Err(changed());
    }
    // Another maintainer was faster.
    if data.allowed == data.names && data.allowed_hosts.len() == data.hosts.len() {
        return Ok(());
    }
    let allow =
        "UPDATE site_deployments SET allowed_access = ? WHERE environment_id = ? AND commit_id = ?";
    let of = [
        serde_json::json!(allowed).to_string().into(),
        preview.environment_id.into(),
        commit.into(),
    ];
    txn.execute_raw(statement(allow, of)).await?;
    let change = AccessChange::Allowed(commit);
    note_change(&txn, &project.id, &allowed, change, &user.id).await?;
    txn.commit().await?;
    tracing::info!(project = path, number, commit, ?shown, user = %user.id, "allowed preview data");
    sites::changed(state, &project.id).await
}

/// Takes back what a maintainer allowed `commit` of proposal `#number`. Its app stops.
#[treat::rpc(browser)]
pub async fn withdraw_preview_data(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    number: i64,
    commit: String,
) -> ApiResult<()> {
    withdraw_data(state, viewer.user(), &path, number, &commit).await
}

pub(crate) async fn withdraw_data(
    state: &AppState,
    user: &user::Model,
    path: &str,
    number: i64,
    commit: &str,
) -> ApiResult<()> {
    #[derive(FromQueryResult)]
    struct Word {
        environment_id: i64,
        allowed_access: String,
    }
    let project = maintained(state, user, path).await?;
    if state.hosting.is_none() {
        return Err(no_site());
    }
    let txn = write_txn(&state.db).await?;
    let sql = "SELECT d.environment_id, d.allowed_access FROM site_deployments d
                   JOIN site_environments e ON e.id = d.environment_id
                   JOIN proposals q ON q.id = e.proposal_id JOIN work_items w ON w.id = q.work_item_id
               WHERE e.project_id = ? AND w.scoped_id = ? AND d.commit_id = ?
                   AND d.allowed_access IS NOT NULL LIMIT 1";
    let of = [project.id.as_str().into(), number.into(), commit.into()];
    let word = Word::find_by_statement(statement(sql, of));
    let Some(word) = word.one(&txn).await? else {
        return Ok(());
    };
    let allowed: Allowed =
        serde_json::from_str(&word.allowed_access).map_err(ApiError::internal)?;
    let withdraw = "UPDATE site_deployments SET allowed_access = NULL
                    WHERE environment_id = ? AND commit_id = ?";
    let of = [word.environment_id.into(), commit.into()];
    txn.execute_raw(statement(withdraw, of)).await?;
    let change = AccessChange::Withdrawn(commit);
    note_change(&txn, &project.id, &allowed, change, &user.id).await?;
    txn.commit().await?;
    tracing::info!(project = path, number, commit, user = %user.id, "took preview data back");
    sites::changed(state, &project.id).await
}

/// Writes a row to the audit log for each secret and host of `allowed` that is still there.
async fn note_change(
    txn: &impl ConnectionTrait,
    project: &ProjectId,
    allowed: &Allowed,
    change: AccessChange<'_>,
    user: &UserId,
) -> Result<(), DbErr> {
    let names = "SELECT name FROM project_app_secrets
                 WHERE id IN (SELECT value FROM json_each(?)) ORDER BY name";
    let of = [serde_json::json!(allowed.secrets).to_string().into()];
    let names: Vec<String> = column(txn, names, of).await?;
    let hosts = "SELECT host FROM project_app_hosts
                 WHERE id IN (SELECT value ->> 'id' FROM json_each(?)) ORDER BY host";
    let of = [serde_json::json!(allowed.hosts).to_string().into()];
    let hosts: Vec<String> = column(txn, hosts, of).await?;
    let names = names.iter().map(|name| Subject::Secret(name));
    for subject in names.chain(hosts.iter().map(|host| Subject::Host(host))) {
        let of = Some(AppEnvironment::Preview);
        secrets::record_change(txn, project, of, subject, change, user).await?;
    }
    Ok(())
}

/// Switches the previews of the project at `path` on or off. Off gives their addresses up. On changes nothing
/// by itself: a proposal gets a preview with its next check.
#[treat::rpc(browser)]
pub async fn set_previews(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    on: bool,
) -> ApiResult<HostingSettings> {
    let user = viewer.user();
    let project = maintained(state, user, &path).await?;
    if state.hosting.is_none() || project.parent_id.is_some() {
        return Err(no_site());
    }
    let mut tx = state.registry.storage().write_tx().await?;
    sqlx::query("UPDATE projects SET site_previews = ? WHERE id = ?")
        .bind(on)
        .bind(project.id.as_str())
        .execute(&mut *tx)
        .await?;
    if !on {
        let previews =
            "DELETE FROM site_environments WHERE project_id = ? AND proposal_id IS NOT NULL";
        sqlx::query(previews)
            .bind(project.id.as_str())
            .execute(&mut *tx)
            .await?;
    }
    sites::commit_change(state, tx, &project.id).await?;
    tracing::info!(project = path, user = %user.id, on, "switched previews");
    sites::settings_of(state, user, &project).await
}
