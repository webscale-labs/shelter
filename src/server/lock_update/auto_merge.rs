//! What happens to the proposal of an update once its checks end: its text gets a summary of the
//! impact, and it may merge without a person.
//!
//! With the `auto_merge` of the schedule, [`on_proposal_checks_finished`] merges the proposal in the
//! name of the maintainer who saved it. Nobody looked at it, so everything has to be known: each check
//! and the evaluation of the commit passed, the scan for vulnerabilities ran and found no new one,
//! and the updater wrote every commit of the stack (`lock_update_commits`). A commit of anyone else
//! would land with the rights of that maintainer.
//!
//! The settings of a Tack pin can change after its update was proposed, so [`merge_refusal`] looks
//! at them again.
//!
//! After a restore of the server, no update merges before an admin has looked ([`restore::is_held`]): it
//! may have merged and deployed in the time that is lost, and something newer after it.

use std::collections::HashSet;

use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPath;
use sea_orm::{ConnectionTrait as _, DatabaseConnection, DbErr, EntityTrait as _, FromQueryResult};
use serde_json::{Map as JsonMap, Value as JsonValue};

use super::impact;
use super::inputs::{TACK_LOCK, tack_config, tack_hold};
use super::schedule::{Schedule, read_schedule};
use crate::AppState;
use crate::server::auth;
use crate::server::ci::{CheckStatus, recorded_run};
use crate::server::ci_evaluations::{ProposalNixImpact, proposal_nix_impact_inner};
use crate::server::ci_shelter_pins::OutputAudience;
use crate::server::entities::proposal;
use crate::server::enums::ProposalMergeStrategy;
use crate::server::error::{ApiError, ApiResult};
use crate::server::flake_lock;
use crate::server::projects;
use crate::server::proposals::file_edit;
use crate::server::proposals::merge;
use crate::server::proposals::rows as proposal_rows;
use crate::server::query::{column, statement};
use crate::server::repo::snapshot::Snapshot;
use crate::server::restore;
use crate::server::storage::ProjectPath;
use crate::server::text::truncated;
use crate::server::typeid::{ProjectId, ProposalId, UserId};

/// Most commits of a proposal that is merged without a person.
const MAX_AUTO_MERGE_COMMITS: usize = 128;

/// Why none merges after a restore.
const RESTORED: &str = "the server was restored from a backup, and no admin has looked at it since";

/// Records that the updater wrote `commit`: see [`only_updates`].
pub(crate) async fn record_update(
    db: &DatabaseConnection,
    project: &ProjectId,
    commit: &CommitId,
) -> Result<(), DbErr> {
    let sql = "INSERT INTO lock_update_commits (project_id, commit_id) VALUES (?, ?)
               ON CONFLICT DO NOTHING";
    let row = [project.as_str().into(), commit.hex().into()];
    db.execute_raw(statement(sql, row)).await?;
    Ok(())
}

/// Records the proposal of an edit that Shelter computed, and gives its number. Its text shows the
/// impact once the checks end.
pub(crate) async fn record_proposal(
    db: &DatabaseConnection,
    project: &ProjectId,
    saved: &file_edit::Saved,
) -> ApiResult<i32> {
    let missing = || ApiError::internal("a saved update has no proposal");
    let number = saved.proposal.ok_or_else(missing)?;
    let row = proposal_rows::by_number(db, project, number).await?;
    let id = row.ok_or_else(missing)?.proposal.id;
    let sql = "INSERT INTO lock_update_proposals (proposal_id) VALUES (?) ON CONFLICT DO NOTHING";
    db.execute_raw(statement(sql, [id.as_str().into()])).await?;
    Ok(number)
}

/// Call this whenever a check or an evaluation of the commit `commit_id` ended, whatever its result:
/// `proposal_id` is the proposal of a check, or `None` for an evaluation.
///
/// A run of the updater that finds nothing new calls it too, for the proposal that is still open.
///
/// Once all of them ended, a proposal that Shelter wrote to update or clean up inputs gets a summary
/// of their impact in its text, and an update is merged if the project wants that (see the module
/// documentation).
pub(crate) async fn on_proposal_checks_finished(
    state: &AppState,
    project_id: &ProjectId,
    proposal_id: Option<&str>,
    commit_id: &str,
) {
    if let Err(err) = checks_finished(state, project_id, proposal_id, commit_id).await {
        tracing::warn!(project = %project_id, commit = commit_id, "the checks of a lockfile update ended, but its proposal could not be updated: {err}");
    }
}

/// The checks of a commit, once none of them is left to run.
struct Finished {
    /// There is a check, and each of them passed.
    passed: bool,
    /// The evaluation of the commit passed, and its result is there.
    evaluated: bool,
}

/// The results of the checks of `commit`, by the rule of the merge gate, and of its newest evaluation
/// for each system; `None` while one of them is queued or runs.
async fn finished_checks(
    state: &AppState,
    project_id: &ProjectId,
    proposal_id: &ProposalId,
    commit: &str,
) -> Result<Option<Finished>, DbErr> {
    #[derive(FromQueryResult)]
    struct Newest {
        status: String,
        evaluated: bool,
    }
    let local = state.ci.is_some();
    let checks = recorded_run(&state.db, proposal_id.as_str(), commit, local).await?;
    let checks = checks.map(|run| run.status);
    if matches!(checks, Some(CheckStatus::Queued | CheckStatus::Running)) {
        return Ok(None);
    }
    let jobs = Newest::find_by_statement(statement(
        "SELECT status, manifest IS NOT NULL AS evaluated FROM sandbox_jobs WHERE id IN (
             SELECT max(id) FROM sandbox_jobs
             WHERE project_id = ?1 AND commit_id = ?2 AND kind = 'eval' AND effects_ready = 0 GROUP BY target_system
         )",
        [project_id.as_str().into(), commit.into()],
    ))
    .all(&state.db)
    .await?;
    if (jobs.iter()).any(|job| matches!(&*job.status, "queued" | "running")) {
        return Ok(None);
    }
    let evaluated = |job: &Newest| job.status == "passed" && job.evaluated;
    Ok(Some(Finished {
        passed: checks == Some(CheckStatus::Passed),
        evaluated: !jobs.is_empty() && jobs.iter().all(evaluated),
    }))
}

/// Whether the checks of the head `commit` of the project's first proposal passed; `None` while the
/// merge of lockfile updates would wait for them.
#[cfg(test)]
pub(crate) async fn finished_checks_passed(
    state: &AppState,
    project_id: &ProjectId,
    commit: &str,
) -> Option<bool> {
    let row = proposal_rows::by_number(&state.db, project_id, 1).await;
    let proposal = row.unwrap().unwrap().proposal.id;
    let finished = finished_checks(state, project_id, &proposal, commit).await;
    finished.unwrap().map(|finished| finished.passed)
}

async fn checks_finished(
    state: &AppState,
    project_id: &ProjectId,
    proposal_id: Option<&str>,
    commit_id: &str,
) -> ApiResult<()> {
    #[derive(FromQueryResult)]
    struct Found {
        id: ProposalId,
        number: i32,
        author_id: UserId,
        path: String,
    }
    // Only a proposal whose head the commit still is.
    let found = Found::find_by_statement(statement(
        "SELECT q.id, w.scoped_id AS number, q.author_id, p.path
         FROM proposals q JOIN work_items w ON w.id = q.work_item_id
         JOIN projects p ON p.id = w.project_id
         JOIN proposal_revisions r ON r.proposal_id = q.id AND r.version =
             (SELECT max(version) FROM proposal_revisions WHERE proposal_id = q.id)
         WHERE w.project_id = ?1 AND q.state = 'open' AND r.head_commit_id = ?2
         AND (?3 IS NULL OR q.id = ?3)
         AND q.id IN (SELECT proposal_id FROM lock_update_proposals)
         LIMIT 1",
        [
            project_id.as_str().into(),
            commit_id.into(),
            proposal_id.map(str::to_owned).into(),
        ],
    ))
    .one(&state.db)
    .await?;
    let Some(proposal) = found else {
        return Ok(());
    };
    let Some(finished) = finished_checks(state, project_id, &proposal.id, commit_id).await? else {
        return Ok(());
    };
    let Some(path) = ProjectPath::parse(&proposal.path) else {
        return Ok(());
    };
    let impact = proposal_nix_impact_inner(state, &proposal.author_id, path.as_str(), commit_id);
    let impact = impact.await?;
    // Whoever can read the project reads the text, so it can't say more than each of them may know.
    let mut public = impact.output_hidden.is_none();
    for commit in std::iter::once(&impact.head_commit).chain(&impact.base_commit) {
        public = public
            && OutputAudience::of(state, project_id, commit)
                .await?
                .is_every_reader(state)
                .await?;
    }
    let section = impact::section(public.then_some(&impact), finished.passed);
    if write_impact(&state.db, &proposal.id, &section).await? {
        state.live.touch(path.as_str()).await;
    }

    let schedule = read_schedule(&state.db, project_id).await?;
    if !schedule.auto_merge || schedule.proposal_number != Some(proposal.number) || !finished.passed
    {
        return Ok(());
    }
    let number = proposal.number;
    let refusal = match restore::is_held(&state.db).await? {
        true => Some(RESTORED.to_owned()),
        false => merge_refusal(state, &path, project_id, &finished, &impact).await?,
    };
    let refusal = match refusal {
        Some(refusal) => refusal,
        None => match auto_merge(state, &schedule, &path, project_id, number, commit_id).await {
            Ok(()) => {
                tracing::info!(project = %path, proposal = number, "merged a lockfile update");
                return Ok(());
            }
            Err(err) => err.message,
        },
    };
    tracing::info!(project = %path, proposal = number, "a lockfile update waits for a person: {refusal}");
    let message = format!("Proposal #{number} was not merged automatically: {refusal}");
    state
        .db
        .execute_raw(statement(
            "UPDATE lock_update_schedules SET last_message = ? WHERE project_id = ?",
            [truncated(message, 300).into(), project_id.as_str().into()],
        ))
        .await?;
    Ok(())
}

/// Puts the summary `section` into the text of a proposal, which someone may be editing. Returns
/// whether the text changed.
async fn write_impact(
    db: &DatabaseConnection,
    proposal_id: &ProposalId,
    section: &str,
) -> ApiResult<bool> {
    for _ in 0..5 {
        let found = proposal::Entity::find_by_id(proposal_id.clone())
            .one(db)
            .await?;
        let Some(body) = found.map(|row| row.body) else {
            return Ok(false);
        };
        let new = impact::with_section(&body, section);
        if new == body {
            return Ok(false);
        }
        let written = db
            .execute_raw(statement(
                "UPDATE proposals SET body = ?, updated_at = ? WHERE id = ? AND body = ?",
                [
                    new.into(),
                    chrono::Utc::now().into(),
                    proposal_id.as_str().into(),
                    body.into(),
                ],
            ))
            .await?;
        if written.rows_affected() > 0 {
            return Ok(true);
        }
    }
    Err(ApiError::conflict(
        "stale_state",
        "the text of the proposal kept changing",
    ))
}

/// Why the update at the head of `impact`, whose checks passed, needs a person; `None` if it can
/// merge without one.
async fn merge_refusal(
    state: &AppState,
    path: &ProjectPath,
    project_id: &ProjectId,
    finished: &Finished,
    impact: &ProposalNixImpact,
) -> ApiResult<Option<String>> {
    let refusal = |reason: &str| Ok(Some(reason.to_owned()));
    // Without the output, what the evaluation found isn't known here.
    if !finished.evaluated || impact.output_hidden.is_some() {
        return refusal("its flake was not evaluated");
    }
    if impact.head_eval_errors > 0 {
        return refusal("some of its outputs don't evaluate");
    }
    // The setting promises this much: hosts and other outputs that CI doesn't build aren't scanned.
    if !impact.cve_built_scanned {
        let note = impact.cve_note.as_deref();
        return Ok(Some(format!(
            "its packages were not scanned for vulnerabilities: {}",
            note.unwrap_or("nothing was compared")
        )));
    }
    let added: usize = impact.cve_diffs.iter().map(|diff| diff.added.len()).sum();
    if added > 0 {
        return Ok(Some(format!("it brings {added} new vulnerabilities")));
    }
    let snapshot = state.registry.snapshot(path).await?;
    if !only_updates(state, &snapshot, project_id, &impact.head_commit).await? {
        return refusal("someone else added a commit to it");
    }
    moves_held_pin(&snapshot, impact).await
}

/// Why the changes of the Tack lock file in `impact` need `tack update`, by the settings of the
/// proposal and by those that trunk has now ([`tack_hold`]).
async fn moves_held_pin(
    snapshot: &Snapshot,
    impact: &ProposalNixImpact,
) -> ApiResult<Option<String>> {
    let head = snapshot.resolve(&impact.head_commit).await?;
    let trunk = snapshot.resolve("trunk()").await?;
    let base = match &impact.base_commit {
        Some(base) => snapshot.resolve(base).await?,
        None => trunk.clone(),
    };
    let entries = async |commit: &CommitId| -> ApiResult<JsonMap<String, JsonValue>> {
        let text = flake_lock::read_file(snapshot, commit, TACK_LOCK).await?;
        let Some(text) = text else {
            return Ok(JsonMap::new());
        };
        serde_json::from_str(&text)
            .map_err(|err| ApiError::bad_request("unreadable_file", err.to_string()))
    };
    let (before, after) = (entries(&base).await?, entries(&head).await?);
    let moved: Vec<&String> = (before.keys().chain(after.keys()))
        .filter(|name| before.get(*name) != after.get(*name))
        .collect();
    if moved.is_empty() {
        return Ok(None);
    }
    for commit in [&trunk, &head] {
        let toml = flake_lock::read_file(snapshot, commit, ".tack/pins.toml").await?;
        let toml = toml.unwrap_or_default();
        let config = match tack_config(&toml).await {
            Ok(config) => config,
            Err(err) => return Ok(Some(format!("{err:#}"))),
        };
        for name in &moved {
            let input = config.inputs.iter().find(|input| input.name == **name);
            for pin in [&before, &after]
                .into_iter()
                .filter_map(|all| all.get(*name))
            {
                if let Some(reason) = tack_hold(input, pin) {
                    return Ok(Some(format!("it moves the input {name}: {reason}")));
                }
            }
        }
    }
    Ok(None)
}

/// The commits that a merge of `head` would land, each with whether someone else than the updater
/// wrote it; `None` if they are more than [`MAX_AUTO_MERGE_COMMITS`].
async fn landing(
    state: &AppState,
    snapshot: &Snapshot,
    project_id: &ProjectId,
    head: &str,
) -> ApiResult<Option<Vec<(CommitId, bool)>>> {
    let landing = format!("trunk()..commit_id({head})");
    let landing = snapshot
        .evaluate(&landing, 0, MAX_AUTO_MERGE_COMMITS + 1)
        .await?;
    if landing.items.len() > MAX_AUTO_MERGE_COMMITS {
        return Ok(None);
    }
    let ids: Vec<String> = landing.items.iter().map(|commit| commit.id.hex()).collect();
    let foreign: HashSet<String> = column(
        &state.db,
        "SELECT landing.value FROM json_each(?2) landing WHERE landing.value NOT IN
             (SELECT commit_id FROM lock_update_commits WHERE project_id = ?1)",
        [
            project_id.as_str().into(),
            serde_json::json!(ids).to_string().into(),
        ],
    )
    .await?;
    let commits = landing.items.into_iter().map(|commit| {
        let foreign = foreign.contains(&commit.id.hex());
        (commit.id, foreign)
    });
    Ok(Some(commits.collect()))
}

/// Whether someone else than the updater changed `file` in the proposal with this `head`, or may have.
pub(super) async fn edited_by_others(
    state: &AppState,
    snapshot: &Snapshot,
    project_id: &ProjectId,
    head: &CommitId,
    file: &RepoPath,
) -> ApiResult<bool> {
    let Some(commits) = landing(state, snapshot, project_id, &head.hex()).await? else {
        return Ok(true);
    };
    for (commit, _) in commits.iter().filter(|(_, foreign)| *foreign) {
        let before = snapshot.read_parents_path(commit, file, None).await?;
        if snapshot.read_path(commit, file, None).await? != before {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the updater wrote every commit that a merge of `head` would land.
pub(crate) async fn only_updates(
    state: &AppState,
    snapshot: &Snapshot,
    project_id: &ProjectId,
    head: &str,
) -> ApiResult<bool> {
    let landing = landing(state, snapshot, project_id, head).await?;
    Ok(landing.is_some_and(|all| !all.is_empty() && all.iter().all(|(_, foreign)| !foreign)))
}

/// Merges proposal `#number` at `head` as the maintainer who saved the schedule.
async fn auto_merge(
    state: &AppState,
    schedule: &Schedule,
    path: &ProjectPath,
    project_id: &ProjectId,
    number: i32,
    head: &str,
) -> ApiResult<()> {
    let actor = (schedule.actor_user_id.as_ref())
        .ok_or_else(|| ApiError::forbidden("the schedule has no maintainer"))?;
    let actor = auth::active_user(state, actor).await?;
    if !projects::can_maintain(&state.db, project_id, &actor).await? {
        return Err(ApiError::forbidden(
            "the user who saved the schedule doesn't maintain the project any more",
        ));
    }
    let mut request = merge::MergeRequest::default();
    request.head_commit_id = head.to_owned();
    request.groups = Some(1);
    request.strategy = Some(ProposalMergeStrategy::Rebase);
    request.close_issues = Some(true);
    merge::merge(state, &actor, path, number, request).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use jj_lib::repo_path::RepoPathBuf;

    use super::super::fixtures::{NIX, NewCommits, pinning, push, push_tack, row, tack_lock};
    use super::super::run::execute_lock_update;
    use super::super::schedule::LockUpdateTarget;
    use super::*;
    use crate::server::enums::ProposalState;
    use crate::server::proposals::file_edit::{FileEdit, SaveTo};
    use crate::tests::create_project;
    use crate::tests::execute;
    use crate::tests::fixture::ProjectFixture;

    /// Records a job of `kind` for `commit` that ended with `status`.
    async fn job(
        f: &ProjectFixture,
        kind: &str,
        commit: &str,
        proposal: Option<&str>,
        status: &str,
    ) {
        let id = row(f, f.path).await.id;
        let manifest = r#"{"outputs":[],"nixosSummaries":[]}"#;
        execute(
            &f.state.db,
            "INSERT INTO sandbox_jobs (project_id, kind, job_key, proposal_id, commit_id,
                 target_system, status, manifest)
             VALUES (?1, ?2, ?2 || ?3 || ?5, ?4, ?3, 'x86_64-linux', ?5,
                 CASE WHEN ?2 = 'eval' AND ?5 = 'passed' THEN ?6 END)",
            [
                id.as_str().into(),
                kind.into(),
                commit.into(),
                proposal.map(str::to_owned).into(),
                status.into(),
                manifest.into(),
            ],
        )
        .await;
    }

    /// The impact of a commit that is known to be harmless.
    fn harmless(commit: &str) -> ProposalNixImpact {
        ProposalNixImpact {
            base_commit: None,
            head_commit: commit.to_owned(),
            has_nix: true,
            lock_diffs: vec![],
            output_changes: None,
            head_eval_errors: 0,
            eval_cost: None,
            cve_diffs: vec![],
            cve_scanned: true,
            cve_built_scanned: true,
            cve_note: None,
            nixos_diffs: vec![],
            evaluating: false,
            output_hidden: None,
        }
    }

    #[tokio::test]
    async fn an_update_neither_undoes_an_edit_nor_merges_a_held_pin() {
        let f = ProjectFixture::new("alice/tack-merge").await;
        let toml = "[inputs.lib]\nurl = \"github:o/lib\"\n";
        let lock = tack_lock(&[("lib", serde_json::json!({}))]);
        let base = push_tack(&f, (1, None), toml, &lock).await;
        let project = row(&f, "alice/tack-merge").await;
        let path = f.project_path();
        let target = LockUpdateTarget::Tack;
        let github = NewCommits::new("2");
        let run = || execute_lock_update(&f.state, &f.alice.id, &project, target, "", &github);
        let number = run().await.unwrap().proposal_number.unwrap();
        let proposal = f.row(number.into()).await.unwrap().proposal.id;
        let head = async || {
            let latest = proposal_rows::latest_revision(&f.state.db, &proposal).await;
            latest.unwrap().unwrap().head_commit_id
        };
        let updated = head().await;
        let finished = Finished {
            passed: true,
            evaluated: true,
        };
        let refusal = async || {
            let impact = ProposalNixImpact {
                base_commit: Some(hex::encode(&base)),
                ..harmless(&updated)
            };
            merge_refusal(&f.state, &path, &project.id, &finished, &impact)
                .await
                .unwrap()
        };
        assert_eq!(refusal().await, None);

        // Whoever edits another file of the proposal doesn't stop its updates.
        let edit = async |file: &str, contents: &str| {
            let edit = FileEdit {
                file: RepoPathBuf::from_internal_string(file).unwrap(),
                base: CommitId::try_from_hex(&head().await).unwrap(),
                contents: contents.into(),
                more: vec![],
                message: "mine".into(),
                key: file.into(),
                updater: false,
                by_hand: true,
            };
            let to = SaveTo::Proposal {
                number,
                to: "main".into(),
            };
            file_edit::save(&f.state, &f.alice.user.id, &path, edit, to)
                .await
                .unwrap();
        };
        edit("README", "x").await;
        let again = run().await.unwrap();
        assert_eq!(again.proposal_number, Some(number));
        let mine = tack_lock(&[("lib", serde_json::json!({ "rev": "3".repeat(40) }))]);
        edit(".tack/pins.lock.json", &mine).await;
        let edited = head().await;
        let refused = run().await.unwrap_err();
        assert_eq!(refused.code, "edited_by_others");
        assert_eq!(head().await, edited);

        // Trunk asks for a signature by now.
        let signed = format!("[signers]\na = \"ssh-ed25519 A\"\n{toml}signers = [\"a\"]\n");
        push_tack(&f, (2, Some(&base)), &signed, &lock).await;
        let refused = refusal().await.unwrap();
        assert!(refused.contains("needs a signature of a"), "{refused}");
        // A tag with the name of the head doesn't stand for it.
        let trunk = f
            .target(shelter_proto::pb::RefKind::Bookmark, "main")
            .await
            .unwrap();
        let head = hex::decode(head().await).unwrap().into();
        f.decoy_tag(&head, &trunk).await;
        assert_eq!(refusal().await, Some(refused));
    }

    #[tokio::test]
    async fn an_update_merges_without_a_person_only_if_everything_is_known() {
        let f = ProjectFixture::new("alice/auto").await;
        create_project(&f.app, "alice/dep").await;
        crate::tests::set_owner(&f.state, "alice/dep", &f.alice).await;
        let c1 = push(&f, "alice/dep", (1, None), &[("flake.nix", NIX)], "main").await;
        let origin = f.state.auth_runtime.origin.clone();
        let lock = pinning(&origin, "alice/dep", &hex::encode(&c1));
        let files = [("flake.nix", NIX), ("flake.lock", &*lock)];
        push(&f, "alice/auto", (1, None), &files, "main").await;
        let files = [("flake.nix", NIX), ("a", "")];
        push(&f, "alice/dep", (2, Some(&c1)), &files, "main").await;
        f.configure(|row| {
            row.trunk_merge_approvals_required = sea_orm::Set(0);
            row.trunk_merge_checks_pass = sea_orm::Set(false);
        })
        .await;

        let path = f.project_path();
        let project = row(&f, "alice/auto").await;
        let id = project.id.clone();
        let github = NewCommits::default();
        let target = LockUpdateTarget::Flake;
        let run = execute_lock_update(&f.state, &f.alice.user.id, &project, target, "", &github);
        let number = run.await.unwrap().proposal_number.unwrap();
        let sql = "UPDATE lock_update_schedules SET auto_merge = 1, actor_user_id = ? WHERE project_id = ?";
        execute(
            &f.state.db,
            sql,
            [f.alice.id.as_str().into(), id.as_str().into()],
        )
        .await;
        let found = f.row(number.into()).await.unwrap();
        let proposal = found.proposal.id.clone();
        let head = async || {
            let latest = proposal_rows::latest_revision(&f.state.db, &proposal)
                .await
                .unwrap();
            latest.unwrap().head_commit_id
        };
        let commit = head().await;
        let finished = async |evaluated: bool| Finished {
            passed: true,
            evaluated,
        };
        let refusal = async |evaluated: bool, impact: ProposalNixImpact| {
            let finished = finished(evaluated).await;
            merge_refusal(&f.state, &path, &id, &finished, &impact)
                .await
                .unwrap()
        };
        assert_eq!(refusal(true, harmless(&commit)).await, None);
        assert!(
            refusal(false, harmless(&commit))
                .await
                .unwrap()
                .contains("not evaluated")
        );
        let unscanned = ProposalNixImpact {
            cve_scanned: false,
            cve_built_scanned: false,
            ..harmless(&commit)
        };
        assert!(
            refusal(true, unscanned)
                .await
                .unwrap()
                .contains("not scanned")
        );
        let broken = ProposalNixImpact {
            head_eval_errors: 1,
            ..harmless(&commit)
        };
        assert!(refusal(true, broken).await.is_some());

        // Nothing happens before the evaluation, and the text gets the result once it is there.
        let ended = async |proposal: Option<&str>| {
            on_proposal_checks_finished(&f.state, &id, proposal, &commit).await;
        };
        let body = async || f.row(number.into()).await.unwrap().proposal.body;
        job(&f, "proposal", &commit, Some(proposal.as_str()), "passed").await;
        job(&f, "eval", &commit, None, "queued").await;
        ended(Some(proposal.as_str())).await;
        assert!(!body().await.contains(impact::IMPACT_START_MARKER));
        job(&f, "eval", &commit, None, "passed").await;
        ended(None).await;
        assert!(
            body().await.contains("**Checks:** passed"),
            "{}",
            body().await
        );
        // There is no vulnerability database here, so a person has to merge it.
        let schedule = read_schedule(&f.state.db, &id).await.unwrap();
        let message = schedule.last_message.unwrap();
        assert!(message.contains("not scanned"), "{message}");
        // The next run finds nothing new, and tries the merge once more.
        let clear = "UPDATE lock_update_schedules SET last_message = NULL";
        execute(&f.state.db, clear, []).await;
        let run = execute_lock_update(&f.state, &f.alice.user.id, &project, target, "", &github);
        let again = run.await.unwrap();
        assert!(again.message.contains("already contains"), "{again:?}");
        let schedule = read_schedule(&f.state.db, &id).await.unwrap();
        let message = schedule.last_message.unwrap();
        assert!(message.contains("not scanned"), "{message}");
        assert_eq!(
            f.row(number.into()).await.unwrap().proposal.state,
            ProposalState::Open
        );
        // After a restore of the server, an admin has to look before anything else counts.
        let restored = "INSERT INTO shelter_restored (one, number, made_at, restored_at, restore)
                        VALUES (1, 1, 0, 0, 'r')";
        execute(&f.state.db, restored, []).await;
        ended(None).await;
        let schedule = read_schedule(&f.state.db, &id).await.unwrap();
        let message = schedule.last_message.unwrap();
        assert!(message.contains("no admin has looked"), "{message}");
        execute(&f.state.db, "DELETE FROM shelter_restored", []).await;

        // A maintainer adds a commit, which would land with the rights of alice.
        let source = found.proposal.source_ref.clone();
        let edit = FileEdit {
            file: RepoPathBuf::from_internal_string("evil").unwrap(),
            base: CommitId::try_from_hex(&commit).unwrap(),
            contents: "x".into(),
            more: vec![],
            message: "more".into(),
            key: "more".into(),
            updater: false,
            by_hand: true,
        };
        let to = SaveTo::Proposal {
            number,
            to: "main".into(),
        };
        assert!(source.starts_with("pr-"));
        file_edit::save(&f.state, &f.alice.user.id, &path, edit, to)
            .await
            .unwrap();
        let foreign = head().await;
        assert_ne!(foreign, commit);
        let refused = refusal(true, harmless(&foreign)).await.unwrap();
        assert!(refused.contains("someone else"), "{refused}");
        // The commit below it alone is still the updater's.
        let schedule = read_schedule(&f.state.db, &id).await.unwrap();
        let stale = auto_merge(&f.state, &schedule, &path, &id, number, &commit).await;
        assert_eq!(stale.unwrap_err().code, "stale_state");
    }

    #[tokio::test]
    async fn the_impact_does_not_overwrite_an_edit_of_the_text() {
        let f = ProjectFixture::new("alice/text").await;
        let base = push(&f, "alice/text", (1, None), &[("a", "")], "main").await;
        push(&f, "alice/text", (2, Some(&base)), &[("a", "1")], "feat").await;
        let input = crate::server::proposals::service::CreateProposal {
            title: "t".into(),
            body: "first".into(),
            source: crate::server::proposals::service::ProposalSource::Bookmark("feat".into()),
            to_bookmark: None,
            draft: false,
            closes: vec![],
            cuts: vec![],
        };
        let path = f.project_path();
        crate::server::proposals::service::create(&f.state, &f.alice.user, &path, input)
            .await
            .unwrap();
        let id = f.row(1).await.unwrap().proposal.id;
        let section = impact::section(None, true);
        let edits = async {
            for edit in 0..20 {
                let sql = "UPDATE proposals SET body = body || ? WHERE id = ?";
                let values = [format!(" {edit}").into(), id.as_str().into()];
                execute(&f.state.db, sql, values).await;
            }
        };
        let (written, ()) = tokio::join!(write_impact(&f.state.db, &id, &section), edits);
        // It may give up, but never lose text.
        if written.is_ok() {
            assert!(
                f.row(1)
                    .await
                    .unwrap()
                    .proposal
                    .body
                    .contains(impact::IMPACT_START_MARKER)
            );
        }
        let body = f.row(1).await.unwrap().proposal.body;
        for edit in 0..20 {
            assert!(body.contains(&format!(" {edit}")), "{body}");
        }
    }
}
