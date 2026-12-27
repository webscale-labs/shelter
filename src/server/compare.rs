//! The Compare page's changes between two revisions: the commits of `from..to`, grouped by the
//! merged proposal group that landed them, with line counts, the tree diff's totals, and what
//! the range merged (proposals, closed issues, contributors).
//!
//! Both ends resolve to one commit each, and the revset is evaluated on those pinned commit IDs
//! (`commit_id(F)..commit_id(T)`), at most [`MAX_COMPARE_CHANGES`] of it, in jj's order. A listed
//! commit belongs to a merged group of this project when it is in the group's
//! `merged_base_commit_id..merged_head_commit_id`: walking from each listed group head down its
//! listed parents, stopping at the history of the group's base (older groups first; a commit keeps
//! the first group that reaches it). The line counts come from one stats job ([`Snapshot::diff_stats`]).

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use jj_lib::backend::{CommitId, SecureSig};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::entities::{
    issue, project, proposal, proposal_issue, proposal_merge_group, work_item,
};
use crate::server::enums::{IssueState, ProposalGroupState};
use crate::server::error::{ApiError, ApiResult};
use crate::server::num::saturating_i64;
use crate::server::projects;
use crate::server::proposals::rows::project_id;
use crate::server::proposals::service::usernames;
use crate::server::reads::CommitSummary;
use crate::server::repo::jj_repo::backend_err;
use crate::server::repo::job;
use crate::server::repo::snapshot::{CommitInfo, Snapshot};
use crate::server::server_signing;
use crate::server::signing::{self, CommitSignature, KeyRing};
use crate::server::storage::ProjectPath;
use crate::server::typeid::{ProposalId, UserId};

/// Most changes a comparison lists.
pub const MAX_COMPARE_CHANGES: usize = 500;

/// The changes from one revision to another.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompareChanges {
    pub op_seq: i64,
    pub from: CommitSummary,
    pub to: CommitSummary,
    /// The verified signer of each end (see [`signers`]), `None` when unsigned or unverified.
    pub from_signer: Option<String>,
    pub to_signer: Option<String>,
    /// The revset evaluated: `commit_id(F)..commit_id(T)`.
    pub revset: String,
    /// Changes of the revset, at most [`MAX_COMPARE_CHANGES`], grouped into sections in the order
    /// of each section's first change.
    pub sections: Vec<CompareSection>,
    /// Number of changes listed across sections.
    pub change_count: i64,
    /// The revset has more changes than were listed.
    pub more: bool,
    /// Tree diff from→to stats (as `jj diff --from --to --stat`): changed paths, line counts.
    pub files_changed: i64,
    pub additions: i64,
    pub deletions: i64,
    /// The stats stopped early (time budget); counts cover what was diffed.
    pub stats_truncated: bool,
    /// The two trees are too complex to compare ([`merges`](crate::server::repo::merges)), so
    /// that their counts are 0.
    pub too_complex: bool,
    /// Distinct proposals of the sections' merged groups.
    pub proposals_merged: i64,
    /// Issues linked to those proposals that are closed now.
    pub issues_closed: i64,
    /// Distinct author names (name, else email) of the listed changes, sorted
    /// case-insensitively.
    pub contributors: Vec<String>,
}

/// Changes that one merged group landed, or a run of adjacent changes that none did.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompareSection {
    /// The merged proposal group that put these changes on its target; `None` for changes no
    /// merged group landed (pushed directly).
    pub group: Option<MergedGroupRef>,
    /// In jj's order.
    pub changes: Vec<CompareChange>,
}

/// A merged proposal group.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergedGroupRef {
    /// The proposal's `#N`.
    pub proposal_number: i64,
    pub proposal_title: String,
    /// The proposal's bookmark name, or `pr-N`.
    pub source_ref: String,
    pub merge_order: Option<i64>,
    /// Username of the merger.
    pub merged_by: Option<String>,
    pub merged_at: Option<DateTime<Utc>>,
}

/// One listed change.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompareChange {
    pub commit: CommitSummary,
    /// Line counts of the commit's own diff (`jj diff -r`); `None` when that is too complex, or
    /// the stats time budget ran out first.
    pub additions: Option<i64>,
    pub deletions: Option<i64>,
}

/// A merged group whose head is listed.
struct Landed {
    head: CommitId,
    base: Option<CommitId>,
    proposal_id: ProposalId,
    merged_by_id: Option<UserId>,
    reference: MergedGroupRef,
}

/// The changes from `from` to `to` in the project at `path`.
pub async fn changes(
    state: &AppState,
    path: &ProjectPath,
    from: &str,
    to: &str,
) -> ApiResult<CompareChanges> {
    let snapshot = state.registry.snapshot(path).await?;
    let from_id = snapshot.resolve(from).await?;
    let to_id = snapshot.resolve(to).await?;
    let from_info = snapshot.commit(&from_id).await?;
    let to_info = snapshot.commit(&to_id).await?;
    let revset = format!("commit_id({})..commit_id({})", from_id.hex(), to_id.hex());
    let page = snapshot.evaluate(&revset, 0, MAX_COMPARE_CHANGES).await?;
    let commits = page.items;

    let ids: Vec<CommitId> = commits.iter().map(|info| info.id.clone()).collect();
    let stats = snapshot.diff_stats(&ids, &from_id, &to_id).await?;
    let mut ends = signers(state, &snapshot, &[&from_info, &to_info])
        .await?
        .into_iter();
    let (from_signer, to_signer) = (ends.next().flatten(), ends.next().flatten());

    let mut groups = landed(state, &snapshot, &commits).await?;
    let owners = owners(&commits, &groups);
    let merger_ids = groups.iter().filter_map(|group| group.merged_by_id.clone());
    let names = usernames(state, merger_ids).await?;
    for group in &mut groups {
        group.reference.merged_by = group
            .merged_by_id
            .as_ref()
            .and_then(|id| names.get(id).cloned());
    }

    let mut sections: Vec<CompareSection> = Vec::new();
    let mut group_sections: HashMap<usize, usize> = HashMap::new();
    let mut direct_section: Option<usize> = None;
    for ((info, owner), &counts) in commits.iter().zip(&owners).zip(&stats.commits) {
        let at = match *owner {
            Some(group) => {
                direct_section = None;
                *group_sections.entry(group).or_insert_with(|| {
                    sections.push(CompareSection {
                        group: Some(groups[group].reference.clone()),
                        changes: Vec::new(),
                    });
                    sections.len() - 1
                })
            }
            None => *direct_section.get_or_insert_with(|| {
                sections.push(CompareSection {
                    group: None,
                    changes: Vec::new(),
                });
                sections.len() - 1
            }),
        };
        sections[at].changes.push(CompareChange {
            commit: CommitSummary::from(info),
            additions: counts.map(|counts| saturating_i64(counts.additions)),
            deletions: counts.map(|counts| saturating_i64(counts.deletions)),
        });
    }

    let proposal_ids: HashSet<ProposalId> = group_sections
        .keys()
        .map(|&group| groups[group].proposal_id.clone())
        .collect();
    let issues_closed = closed_issues(state, &proposal_ids).await?;

    let mut contributors: Vec<String> = commits
        .iter()
        .map(|info| {
            let author = &info.author;
            if author.name.is_empty() {
                author.email.clone()
            } else {
                author.name.clone()
            }
        })
        .collect();
    contributors.sort_by_cached_key(|name| (name.to_lowercase(), name.clone()));
    contributors.dedup();

    let too_complex = stats.compare.is_none();
    let compare = stats.compare.unwrap_or_default();
    Ok(CompareChanges {
        op_seq: saturating_i64(snapshot.op_seq()),
        from: CommitSummary::from(&from_info),
        to: CommitSummary::from(&to_info),
        from_signer,
        to_signer,
        revset,
        sections,
        change_count: saturating_i64(commits.len()),
        more: page.more,
        files_changed: saturating_i64(compare.changed),
        additions: saturating_i64(compare.additions),
        deletions: saturating_i64(compare.deletions),
        stats_truncated: compare.truncated,
        too_complex,
        proposals_merged: saturating_i64(proposal_ids.len()),
        issues_closed,
        contributors,
    })
}

/// Who made the verified signature of each of `commits`, in order, to follow "signed by": the
/// username whose registered key it was, or [`ServerSignature::label`] for a commit this server
/// signed. `None` for one that is unsigned or whose signature the project does not accept.
///
/// [`ServerSignature::label`]: server_signing::ServerSignature::label
pub(crate) async fn signers(
    state: &AppState,
    snapshot: &Snapshot,
    commits: &[&CommitInfo],
) -> ApiResult<Vec<Option<String>>> {
    let signed: Vec<CommitId> = commits
        .iter()
        .filter(|info| info.signed)
        .map(|info| info.id.clone())
        .collect();
    if signed.is_empty() {
        return Ok(vec![None; commits.len()]);
    }
    let repo = snapshot.repo().clone();
    let sigs: HashMap<CommitId, Option<SecureSig>> =
        job::run(snapshot.project(), None, move || {
            futures::executor::block_on(async {
                let mut sigs = HashMap::new();
                for id in signed {
                    let commit = repo
                        .store()
                        .get_commit_async(&id)
                        .await
                        .map_err(backend_err)?;
                    sigs.insert(id, commit.store_commit().secure_sig.clone());
                }
                Ok::<_, ApiError>(sigs)
            })
        })
        .await?;
    let keys = KeyRing::load(&state.db).await?;
    let made = signing::verify_commits(&keys, sigs.values().map(Option::as_ref)).await?;
    let mut verified: HashMap<CommitId, CommitSignature> = sigs.into_keys().zip(made).collect();
    let project_id = project_id(snapshot.project());
    let made = verified.iter_mut().map(|(id, sig)| (id.hex(), sig));
    server_signing::settle(&state.db, &keys, &project_id, made).await?;
    let server_signed = match project::Entity::find_by_id(project_id)
        .one(&state.db)
        .await?
    {
        Some(row) => projects::merge_rules(&state.db, &row).await?.server_signed,
        // A missing row has the defaults of a new one.
        None => true,
    };
    Ok(commits
        .iter()
        .map(|info| {
            let signature = verified
                .get(&info.id)
                .filter(|signature| signature.is_accepted(server_signed))?;
            match signature.by_server() {
                Some(signed) => Some(signed.names.label()),
                None => signature.signer().map(str::to_owned),
            }
        })
        .collect())
}

/// The merged groups of this project whose heads are among `commits`, oldest first.
async fn landed(
    state: &AppState,
    snapshot: &Snapshot,
    commits: &[CommitInfo],
) -> ApiResult<Vec<Landed>> {
    if commits.is_empty() {
        return Ok(Vec::new());
    }
    let heads: Vec<String> = commits.iter().map(|info| info.id.hex()).collect();
    let mut found: Vec<(proposal_merge_group::Model, proposal::Model)> =
        proposal_merge_group::Entity::find()
            .find_also_related(proposal::Entity)
            .filter(proposal_merge_group::Column::State.eq(ProposalGroupState::Merged))
            .filter(proposal_merge_group::Column::MergedHeadCommitId.is_in(heads))
            .all(&state.db)
            .await?
            .into_iter()
            .filter_map(|(group, proposal)| Some((group, proposal?)))
            .collect();
    if found.is_empty() {
        return Ok(Vec::new());
    }
    let items: Vec<_> = found
        .iter()
        .map(|(_, proposal)| proposal.work_item_id.clone())
        .collect();
    let numbers: HashMap<_, i32> = work_item::Entity::find()
        .filter(work_item::Column::Id.is_in(items))
        .filter(work_item::Column::ProjectId.eq(project_id(snapshot.project())))
        .all(&state.db)
        .await?
        .into_iter()
        .map(|item| (item.id, item.scoped_id))
        .collect();
    found.sort_by_key(|(group, _)| (group.merged_at, group.merge_order));
    Ok(found
        .into_iter()
        .filter_map(|(group, proposal)| {
            let number = *numbers.get(&proposal.work_item_id)?;
            let head = CommitId::try_from_hex(group.merged_head_commit_id.as_deref()?)?;
            let base = group
                .merged_base_commit_id
                .as_deref()
                .and_then(CommitId::try_from_hex);
            Some(Landed {
                head,
                base,
                proposal_id: proposal.id,
                merged_by_id: group.merged_by_id,
                reference: MergedGroupRef {
                    proposal_number: i64::from(number),
                    proposal_title: proposal.name,
                    source_ref: proposal.source_ref,
                    merge_order: group.merge_order.map(i64::from),
                    merged_by: None,
                    merged_at: group.merged_at,
                },
            })
        })
        .collect())
}

/// The group (index into `groups`) of each of `commits`: walking from each listed group head
/// down its listed parents, stopping at the history of the group's base and at commits an older
/// group took.
fn owners(commits: &[CommitInfo], groups: &[Landed]) -> Vec<Option<usize>> {
    let index: HashMap<&CommitId, usize> = commits
        .iter()
        .enumerate()
        .map(|(at, info)| (&info.id, at))
        .collect();
    let parents = |at: usize| {
        let parents = commits[at].parents.iter();
        parents.filter_map(|parent| index.get(parent).copied())
    };
    let mut owners = vec![None; commits.len()];
    let mut stack = Vec::new();
    for (group_at, group) in groups.iter().enumerate() {
        let Some(&head) = index.get(&group.head) else {
            continue;
        };
        // What the target had before, which a merge commit in the group can reach on another way.
        // Without a listed base, none of that is listed.
        let mut before = vec![false; commits.len()];
        stack.extend(group.base.as_ref().and_then(|base| index.get(base)));
        while let Some(at) = stack.pop() {
            if !std::mem::replace(&mut before[at], true) {
                stack.extend(parents(at));
            }
        }
        stack.push(head);
        while let Some(at) = stack.pop() {
            if owners[at].is_none() && !before[at] {
                owners[at] = Some(group_at);
                stack.extend(parents(at));
            }
        }
    }
    owners
}

/// The distinct issues linked to `proposals` that are closed.
async fn closed_issues(state: &AppState, proposals: &HashSet<ProposalId>) -> ApiResult<i64> {
    if proposals.is_empty() {
        return Ok(0);
    }
    let issues: HashSet<_> = proposal_issue::Entity::find()
        .filter(proposal_issue::Column::ProposalId.is_in(proposals.iter().cloned()))
        .all(&state.db)
        .await?
        .into_iter()
        .map(|link| link.issue_id)
        .collect();
    if issues.is_empty() {
        return Ok(0);
    }
    let closed = issue::Entity::find()
        .filter(issue::Column::Id.is_in(issues))
        .filter(issue::Column::State.eq(IssueState::Closed))
        .count(&state.db)
        .await?;
    Ok(saturating_i64(closed))
}

/// The changes from `from` to `to` in the project at `path`: the commits of
/// `commit_id(F)..commit_id(T)` grouped by the merged proposal group that landed them, with
/// line counts and what the range merged.
#[treat::rpc]
pub async fn compare_changes(
    state: &AppState,
    signed_in: treat::extract::Extract<SignedIn>,
    path: String,
    from: String,
    to: String,
) -> ApiResult<CompareChanges> {
    changes(
        state,
        &access::project_path(state, &signed_in.user().id, &path).await?,
        &from,
        &to,
    )
    .await
}

#[cfg(test)]
mod tests {
    use jj_lib::backend::{ChangeId, MillisSinceEpoch, Signature, Timestamp};

    use super::*;

    fn id(name: &str) -> CommitId {
        CommitId::from_bytes(name.as_bytes())
    }

    fn commit(name: &str, parents: &[&str]) -> CommitInfo {
        let signature = Signature {
            name: String::new(),
            email: String::new(),
            timestamp: Timestamp {
                timestamp: MillisSinceEpoch(0),
                tz_offset: 0,
            },
        };
        CommitInfo {
            id: id(name),
            change_id: ChangeId::from_bytes(name.as_bytes()),
            commit_prefix_len: 1,
            change_prefix_len: 1,
            parents: parents.iter().map(|parent| id(parent)).collect(),
            description: String::new(),
            author: signature.clone(),
            committer: signature,
            conflicted: false,
            divergent: false,
            signed: false,
        }
    }

    fn landed(head: &str, base: &str) -> Landed {
        Landed {
            head: id(head),
            base: Some(id(base)),
            proposal_id: ProposalId::new(),
            merged_by_id: None,
            reference: MergedGroupRef {
                proposal_number: 1,
                proposal_title: String::new(),
                source_ref: String::new(),
                merge_order: None,
                merged_by: None,
                merged_at: None,
            },
        }
    }

    /// `jj new main feature` with `feature` right on `main`: once `feature` has landed, the merge lands
    /// on it, and reaches what was on `main` before through its other parent.
    #[test]
    fn a_landed_merge_commit_takes_nothing_that_was_there_before() {
        let commits = [
            commit("merge", &["pushed", "feature"]),
            commit("feature", &["pushed"]),
            commit("pushed", &["earlier"]),
            commit("earlier", &["from"]),
        ];
        let groups = [landed("feature", "pushed"), landed("merge", "feature")];
        assert_eq!(owners(&commits, &groups), [Some(1), Some(0), None, None]);
        // A side that the target didn't have belongs to the merge.
        let commits = [
            commit("merge", &["base", "side"]),
            commit("side", &["earlier"]),
            commit("base", &["earlier"]),
            commit("earlier", &["from"]),
        ];
        let groups = [landed("merge", "base")];
        assert_eq!(owners(&commits, &groups), [Some(0), Some(0), None, None]);
    }
}
