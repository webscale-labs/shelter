//! Domain enums shared across SeaORM entities (`DeriveActiveEnum`) and generated TypeScript
//! wire unions (`#[treat::schema]` -> `$/enums`). Each stores, serializes, and parses
//! (`FromStr`) as its snake_case variant name.

use sea_orm::entity::prelude::*;
use strum::{EnumString, IntoStaticStr};

/// Collaborator or merge-gate role for a project.
#[treat::schema(rename_all = "snake_case")]
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum, EnumString, IntoStaticStr,
)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
#[strum(serialize_all = "snake_case")]
pub enum ProjectRole {
    Admin,
    Maintainer,
    Contributor,
}

impl ProjectRole {
    /// The role's place in the hierarchy: each role holds the rights of the lower ones.
    const fn rank(self) -> u8 {
        match self {
            Self::Contributor => 0,
            Self::Maintainer => 1,
            Self::Admin => 2,
        }
    }
}

impl Ord for ProjectRole {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.rank().cmp(&other.rank())
    }
}

impl PartialOrd for ProjectRole {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Who can read a project ([`crate::server::access`]).
#[treat::schema(rename_all = "snake_case")]
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum, EnumString, IntoStaticStr,
)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
#[strum(serialize_all = "snake_case")]
pub enum ProjectVisibility {
    /// Everyone. Until pages work without an account, that is every signed-in user.
    Public,
    /// Every signed-in user.
    Members,
    /// Server admins, the owner, and collaborators whose invite is accepted.
    Private,
}

/// How a stored per-project secret is delivered to a job (`agent-docs/nix-forge-plan.md` §1).
#[treat::schema(rename_all = "snake_case")]
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum, EnumString, IntoStaticStr,
)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
#[strum(serialize_all = "snake_case")]
pub enum ProjectSecretKind {
    /// Stays in host memory; substituted on matching hosts by Playpen's egress proxy.
    HttpHeader,
    /// Fallback raw SSH private key held in the host-side SSH agent (never inside the VM).
    SshKey,
    /// Written into the effect's secrets file inside the VM (flagged "enters the VM").
    File,
}

/// Which job contexts may access a stored per-project secret.
#[treat::schema(rename_all = "snake_case")]
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum, EnumString, IntoStaticStr,
)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
#[strum(serialize_all = "snake_case")]
pub enum SecretAvailability {
    /// Available to trunk/deploy-bookmark effects only.
    TrunkEffects,
    /// Available to trunk/deploy-bookmark effects and scheduled jobs.
    TrunkAndScheduled,
    /// Available to host-side proxy rules in source fetch VMs (private flake inputs, never enters VM).
    SourceFetch,
}

/// Discriminator for a [`crate::server::entities::work_item::Model`].
#[treat::schema(rename_all = "snake_case")]
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum, EnumString, IntoStaticStr,
)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
#[strum(serialize_all = "snake_case")]
pub enum WorkItemKind {
    Issue,
    Proposal,
}

/// Lifecycle state of an [`crate::server::entities::issue::Model`].
#[treat::schema(rename_all = "snake_case")]
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum, EnumString, IntoStaticStr,
)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
#[strum(serialize_all = "snake_case")]
pub enum IssueState {
    Open,
    Closed,
}

/// Lifecycle state of a [`crate::server::entities::proposal::Model`].
#[treat::schema(rename_all = "snake_case")]
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum, EnumString, IntoStaticStr,
)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
#[strum(serialize_all = "snake_case")]
pub enum ProposalState {
    Draft,
    Open,
    Merged,
    Closed,
}

/// Outcome of a [`crate::server::entities::proposal_review::Model`].
#[treat::schema(rename_all = "snake_case")]
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum, EnumString, IntoStaticStr,
)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
#[strum(serialize_all = "snake_case")]
pub enum ProposalReviewState {
    Approved,
    ChangesRequested,
    Commented,
}

/// Where the head of a [`crate::server::entities::proposal::Model`] lives: a bookmark, or the
/// hidden `pr-N` proposal ref of an anonymous proposal.
#[treat::schema(rename_all = "snake_case")]
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum, EnumString, IntoStaticStr,
)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
#[strum(serialize_all = "snake_case")]
pub enum ProposalSourceKind {
    Bookmark,
    Anonymous,
}

/// State of a [`crate::server::entities::proposal_merge_group::Model`].
#[treat::schema(rename_all = "snake_case")]
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum, EnumString, IntoStaticStr,
)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
#[strum(serialize_all = "snake_case")]
pub enum ProposalGroupState {
    Open,
    Draft,
    Merged,
}

/// How a merged [`crate::server::entities::proposal_merge_group::Model`] landed on its target.
#[treat::schema(rename_all = "snake_case")]
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum, EnumString, IntoStaticStr,
)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
#[strum(serialize_all = "snake_case")]
pub enum ProposalMergeStrategy {
    Rebase,
    Squash,
}

/// What recorded a [`crate::server::entities::proposal_revision::Model`].
#[treat::schema(rename_all = "snake_case")]
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum, EnumString, IntoStaticStr,
)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
#[strum(serialize_all = "snake_case")]
pub enum ProposalRevisionTrigger {
    Opened,
    Pushed,
    AutoRebased,
    GroupMerged,
}

/// What a [`crate::server::entities::proposal_link::Model`] says about its two proposals.
#[treat::schema(rename_all = "snake_case")]
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum, EnumString, IntoStaticStr,
)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
#[strum(serialize_all = "snake_case")]
pub enum ProposalLinkKind {
    /// The `from` proposal needs the `to` proposal to merge first.
    DependsOn,
    /// For context only.
    Related,
}

/// Kind of a [`crate::server::entities::proposal_event::Model`] in a proposal's activity timeline.
#[treat::schema(rename_all = "snake_case")]
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum, EnumString, IntoStaticStr,
)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
#[strum(serialize_all = "snake_case")]
pub enum ProposalEventKind {
    CutAdded,
    CutMoved,
    CutRemoved,
    CutReconciled,
    GroupUpdated,
    GroupMerged,
    StateChanged,
    LinkAdded,
    LinkRemoved,
}

/// Side of a diff a [`crate::server::entities::proposal_diff_thread::Model`] is anchored to.
#[treat::schema(rename_all = "snake_case")]
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum, EnumString, IntoStaticStr,
)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
#[strum(serialize_all = "snake_case")]
pub enum DiffSide {
    Old,
    New,
}

/// Input control kind of an [`crate::server::entities::issue_type_form_field::Model`].
#[treat::schema(rename_all = "snake_case")]
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum, EnumString, IntoStaticStr,
)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
#[strum(serialize_all = "snake_case")]
pub enum FormFieldType {
    ShortText,
    LongText,
    Select,
    Checkbox,
}

/// State of a [`crate::server::entities::release::Model`]: a draft has no tag or downloads yet.
#[treat::schema(rename_all = "snake_case")]
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum, EnumString, IntoStaticStr,
)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
#[strum(serialize_all = "snake_case")]
pub enum ReleaseState {
    Draft,
    Published,
}

macro_rules! as_str {
    ($($name:ident),+ $(,)?) => {$(
        impl $name {
            pub fn as_str(self) -> &'static str {
                self.into()
            }
        }
    )+};
}

as_str!(
    ProjectRole,
    WorkItemKind,
    IssueState,
    ProposalState,
    ProposalReviewState,
    ProposalSourceKind,
    ProposalGroupState,
    ProposalMergeStrategy,
    ProposalRevisionTrigger,
    ProposalLinkKind,
    ProposalEventKind,
    DiffSide,
    FormFieldType,
    ReleaseState,
);
