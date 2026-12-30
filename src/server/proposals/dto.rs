//! Wire DTOs of proposals, shared by the REST API
//! (`/api/v1/projects/{owner}/{name}/proposals…`) and the Treat RPCs ([`super::rpc`]). Names are
//! snake_case on the wire; change IDs are jj's reverse hex unless a field says otherwise, commit
//! IDs hex.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use shelter_proto::http::{SubprojectKind, split_subproject_path};

use super::stack::{CutProblem, MergeGates};
use crate::server::entities::{proposal_merge_group, proposal_revision};
use crate::server::enums::{
    IssueState, ProposalGroupState, ProposalMergeStrategy, ProposalRevisionTrigger,
    ProposalSourceKind, ProposalState,
};
use crate::server::server_signing::ServerSignature;
use crate::server::sites::SiteApp;
use crate::server::typeid::UserId;
use crate::server::work_item_search::SearchSnippet;

/// Why the merge gates of a draft or open proposal cannot be evaluated.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateError {
    /// The target bookmark does not exist (or is conflicted); the stack shown is the latest
    /// revision's.
    TargetMissing,
    /// The source ref does not exist (or is conflicted); the stack shown is the latest
    /// revision's.
    SourceMissing,
    /// The stack cannot be read: too large, or its commits were pruned.
    StackUnavailable,
}

/// The repository of a project that a proposal belongs to: the project's own or that of a
/// subproject, as its slug names it.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProposalRepo {
    Code,
    Wiki,
}

impl ProposalRepo {
    /// The repository at the project path `path`.
    pub fn of(path: &str) -> Self {
        let kind =
            split_subproject_path(path).and_then(|(_, slug)| SubprojectKind::from_slug(slug));
        match kind {
            None => Self::Code,
            Some(SubprojectKind::Wiki) => Self::Wiki,
        }
    }
}

/// A proposal in a list, and the head of its detail.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposalSummary {
    pub id: String,
    /// The number (`#N`), which a project and its subprojects share.
    pub number: i64,
    pub repo: ProposalRepo,
    pub title: String,
    pub state: ProposalState,
    pub source_kind: ProposalSourceKind,
    /// The source bookmark, or `pr-N` for an anonymous proposal.
    pub source_ref: String,
    pub to_bookmark: String,
    /// The author's username.
    pub author: String,
    /// The head of the stack: the source ref's commit for a draft or open proposal whose ref
    /// exists, else the latest revision's.
    pub head_commit_id: Option<String>,
    /// The change ID of `head_commit_id`, when the stack could be read.
    pub head_change_id: Option<String>,
    /// The base of the stack: the target bookmark's commit for a draft or open proposal whose
    /// bookmark exists, else the latest revision's.
    pub base_commit_id: Option<String>,
    /// The latest revision's version; none before the indexer recorded the first.
    pub revision: Option<i64>,
    /// Commits of the stack `base..head`, when it could be read.
    pub change_count: Option<i64>,
    /// Merge groups: the merged ones plus the unmerged ones of the stack.
    pub group_count: i64,
    pub merged_groups: i64,
    /// The next group to merge passes every gate for the caller.
    pub next_group_mergeable: bool,
    /// Its repository requires checks to pass before merging.
    pub checks_required: bool,
    pub gate_error: Option<GateError>,
    /// Numbers of the issues the proposal closes.
    pub closes: Vec<i64>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub merged_at: Option<DateTime<Utc>>,
    pub closed_at: Option<DateTime<Utc>>,
    pub snippet: Option<SearchSnippet>,
}

/// One page of a proposal list, in the requested order.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProposalPage {
    pub proposals: Vec<ProposalSummary>,
    /// More proposals follow this page.
    pub more: bool,
}

/// An issue a proposal closes.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkedIssue {
    pub number: i64,
    pub title: String,
    pub state: IssueState,
}

/// A revision of a proposal's stack, recorded by the operation-log indexer.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposalRevisionView {
    pub version: i64,
    pub op_seq: i64,
    pub head_commit_id: String,
    pub base_commit_id: String,
    pub trigger: ProposalRevisionTrigger,
    /// Username of who pushed it, when known.
    pub actor: Option<String>,
    pub created_at: DateTime<Utc>,
}

impl ProposalRevisionView {
    /// The view of `revision`, its actor named from `names`.
    pub fn of(revision: &proposal_revision::Model, names: &HashMap<UserId, String>) -> Self {
        Self {
            version: i64::from(revision.version),
            op_seq: revision.op_seq,
            head_commit_id: revision.head_commit_id.clone(),
            base_commit_id: revision.base_commit_id.clone(),
            trigger: revision.trigger,
            actor: revision
                .actor_id
                .as_ref()
                .and_then(|id| names.get(id).cloned()),
            created_at: revision.created_at,
        }
    }
}

/// A commit of a proposal's stack.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposalCommit {
    pub commit_id: String,
    /// Reverse hex.
    pub change_id: String,
    /// The same change ID in hex.
    pub change_id_hex: String,
    /// The first line of the description.
    pub description: String,
    pub conflicted: bool,
    /// The commit carries a signature, verified or not.
    pub signed: bool,
    /// The project counts the commit as signed: by a user, or by this server if it accepts that.
    pub verified: bool,
    /// The username whose registered SSH key made a valid signature of the commit; `None` when
    /// the commit is unsigned, its signature does not verify, or this server signed it.
    pub verified_signer: Option<String>,
    /// Set when this server signed the commit and everyone whose work it is still counts
    /// ([`settle`](crate::server::server_signing::settle)). A project that takes only users' keys
    /// doesn't accept it, and `verified` is false there.
    pub server_signature: Option<ServerSignature>,
}

/// A merge group: a frozen merged one, or an unmerged one of the current stack.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposalGroup {
    pub id: String,
    pub state: ProposalGroupState,
    /// The cut point that ends the group; none for the tail group.
    pub boundary_change_id: Option<String>,
    /// The group's changes, oldest first.
    pub change_ids: Vec<String>,
    /// The group's last commit, which checks and merges target.
    pub tip_commit_id: Option<String>,
    /// Usernames whose latest reviews approve exactly the group's commits (the author excluded).
    pub approved_by: Vec<String>,
    /// The gates of an unmerged group of a draft or open proposal whose stack could be read.
    pub gates: Option<MergeGates>,
    pub merge_order: Option<i64>,
    pub merge_strategy: Option<ProposalMergeStrategy>,
    pub merged_by: Option<String>,
    pub merged_base_commit_id: Option<String>,
    pub merged_head_commit_id: Option<String>,
    pub merged_at: Option<DateTime<Utc>>,
}

impl ProposalGroup {
    /// What the row of a group says by itself, before its changes, approvals, and gates are known.
    pub fn of(row: &proposal_merge_group::Model) -> Self {
        Self {
            id: row.id.to_string(),
            state: row.state,
            boundary_change_id: row.boundary_change_id.clone(),
            change_ids: Vec::new(),
            tip_commit_id: None,
            approved_by: Vec::new(),
            gates: None,
            merge_order: None,
            merge_strategy: None,
            merged_by: None,
            merged_base_commit_id: None,
            merged_head_commit_id: None,
            merged_at: None,
        }
    }
}

/// A stored cut point that does not apply to the current stack.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposalCutIssue {
    pub change_id: String,
    pub problem: CutProblem,
}

/// Everything the proposal page shows about a proposal.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposalDetail {
    pub proposal: ProposalSummary,
    /// The commit where the proposal starts, which its combined diff is against: the merge base of
    /// `base_commit_id` and `head_commit_id`, however far the target has moved on since, or for a
    /// merged proposal the target before its first group landed. `None` when there are several
    /// merge bases, or the stack could not be read.
    pub fork_commit_id: Option<String>,
    pub body: String,
    pub issues: Vec<LinkedIssue>,
    pub latest_revision: Option<ProposalRevisionView>,
    /// The stack `base..head`, oldest first; empty when it could not be read.
    pub commits: Vec<ProposalCommit>,
    /// Merged groups in merge order, then the unmerged groups in merge order.
    pub groups: Vec<ProposalGroup>,
    pub cut_issues: Vec<ProposalCutIssue>,
    /// Change IDs after which an editor can add a cut in the current stack.
    pub valid_cuts: Vec<String>,
    /// The caller may edit the proposal: its author or a maintainer.
    pub can_edit: bool,
    /// The caller wrote the proposal, so a review of theirs can only comment.
    pub viewer_is_author: bool,
    /// The hosted preview of a draft or open proposal, if there is one.
    pub site_preview: Option<SitePreview>,
}

/// The hosted preview of a proposal ([`site_previews`](crate::server::site_previews)).
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SitePreview {
    /// What is online, if the caller may open it.
    pub online: Option<OnlinePreview>,
    /// What became of the head, if that isn't online.
    pub next: Option<NextPreview>,
    pub can_maintain: bool,
}

#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OnlinePreview {
    pub url: String,
    pub commit_id: String,
    /// If it is an app that this server runs.
    pub app: Option<SiteApp>,
    pub data: Option<PreviewData>,
}

/// A host that previews may reach.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq, sea_orm::FromQueryResult)]
pub struct PreviewHost {
    pub host: String,
    /// Whether it may lead to a private address.
    pub allow_private: bool,
}

/// The preview data of a commit, for maintainers: the secrets and hosts that its app needs and that it doesn't
/// get without their word.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviewData {
    /// The names of the secrets that the app needs and that previews have.
    pub names: Vec<String>,
    /// The hosts that the app needs and that previews may reach.
    pub hosts: Vec<PreviewHost>,
    /// Those of `names` that a maintainer allowed this commit.
    pub allowed: Vec<String>,
    /// Those of `hosts` that a maintainer allowed this commit.
    pub allowed_hosts: Vec<String>,
    /// The users without a role now who pushed to the proposal.
    pub outsiders: Vec<String>,
    /// Whether it has changes that this server made, or of which nobody knows who pushed them.
    pub unknown_changes: bool,
    /// The private inputs that not everyone may read and that the caller can, as in [`NextPreview`].
    pub private_inputs: Vec<String>,
    /// Whether there are others. Then the caller can't allow it.
    pub hidden_inputs: bool,
    /// A runner built it that may have no secrets. Then nobody can allow it.
    pub untrusted_build: bool,
    /// Whether this server gives apps a network. Without one, they reach none of the `hosts`.
    pub network: bool,
}

/// A preview of the head that waits for a maintainer, or failed.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NextPreview {
    pub deployment: i64,
    pub commit_id: String,
    pub waiting: bool,
    /// It waits as no collaborator pushed the commit. Otherwise only its private inputs are in the way.
    pub needs_approval: bool,
    /// Why it failed, or why the caller can't see that. Visitors without an account get neither.
    pub reason: Option<String>,
    /// The private inputs that keep it from everyone and that the caller can read: projects, and
    /// `source_fetch` for what the project's credentials fetched.
    pub private_inputs: Vec<String>,
    /// Whether there are others.
    pub hidden_inputs: bool,
    /// If it waits.
    pub data: Option<PreviewData>,
}
