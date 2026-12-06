//! Domain enums shared across SeaORM entities (`DeriveActiveEnum`) and generated TypeScript
//! wire unions (`#[treat::schema]` -> `$/enums`).

use sea_orm::entity::prelude::*;

/// Collaborator or merge-gate role for a project.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
pub enum ProjectRole {
    Admin,
    Maintainer,
    Contributor,
}

impl ProjectRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Maintainer => "maintainer",
            Self::Contributor => "contributor",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "admin" => Some(Self::Admin),
            "maintainer" => Some(Self::Maintainer),
            "contributor" => Some(Self::Contributor),
            _ => None,
        }
    }
}

/// Discriminator for a [`crate::server::entities::work_item::Model`].
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
pub enum WorkItemKind {
    Issue,
    Proposal,
}

impl WorkItemKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Issue => "issue",
            Self::Proposal => "proposal",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "issue" => Some(Self::Issue),
            "proposal" => Some(Self::Proposal),
            _ => None,
        }
    }
}

/// Lifecycle state of an [`crate::server::entities::issue::Model`].
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
pub enum IssueState {
    Open,
    Closed,
}

impl IssueState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "open" => Some(Self::Open),
            "closed" => Some(Self::Closed),
            _ => None,
        }
    }
}

/// Lifecycle state of a [`crate::server::entities::proposal::Model`].
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
pub enum ProposalState {
    Draft,
    Open,
    Merged,
    Closed,
}

impl ProposalState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Open => "open",
            Self::Merged => "merged",
            Self::Closed => "closed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "draft" => Some(Self::Draft),
            "open" => Some(Self::Open),
            "merged" => Some(Self::Merged),
            "closed" => Some(Self::Closed),
            _ => None,
        }
    }
}

/// Outcome of a [`crate::server::entities::proposal_review::Model`].
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
pub enum ProposalReviewState {
    Approved,
    ChangesRequested,
    Commented,
}

impl ProposalReviewState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::ChangesRequested => "changes_requested",
            Self::Commented => "commented",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "approved" => Some(Self::Approved),
            "changes_requested" => Some(Self::ChangesRequested),
            "commented" => Some(Self::Commented),
            _ => None,
        }
    }
}

/// Where the head of a [`crate::server::entities::proposal::Model`] lives: a bookmark, or the
/// hidden `pr-N` proposal ref of an anonymous proposal.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
pub enum ProposalSourceKind {
    Bookmark,
    Anonymous,
}

impl ProposalSourceKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bookmark => "bookmark",
            Self::Anonymous => "anonymous",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "bookmark" => Some(Self::Bookmark),
            "anonymous" => Some(Self::Anonymous),
            _ => None,
        }
    }
}

/// State of a [`crate::server::entities::proposal_merge_group::Model`].
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
pub enum ProposalGroupState {
    Open,
    Draft,
    Merged,
}

impl ProposalGroupState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Draft => "draft",
            Self::Merged => "merged",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "open" => Some(Self::Open),
            "draft" => Some(Self::Draft),
            "merged" => Some(Self::Merged),
            _ => None,
        }
    }
}

/// How a merged [`crate::server::entities::proposal_merge_group::Model`] landed on its target.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
pub enum ProposalMergeStrategy {
    Rebase,
    Squash,
}

impl ProposalMergeStrategy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rebase => "rebase",
            Self::Squash => "squash",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "rebase" => Some(Self::Rebase),
            "squash" => Some(Self::Squash),
            _ => None,
        }
    }
}

/// What recorded a [`crate::server::entities::proposal_revision::Model`].
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
pub enum ProposalRevisionTrigger {
    Opened,
    Pushed,
    AutoRebased,
    GroupMerged,
}

impl ProposalRevisionTrigger {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Opened => "opened",
            Self::Pushed => "pushed",
            Self::AutoRebased => "auto_rebased",
            Self::GroupMerged => "group_merged",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "opened" => Some(Self::Opened),
            "pushed" => Some(Self::Pushed),
            "auto_rebased" => Some(Self::AutoRebased),
            "group_merged" => Some(Self::GroupMerged),
            _ => None,
        }
    }
}

/// Kind of a [`crate::server::entities::proposal_event::Model`] in a proposal's activity timeline.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
pub enum ProposalEventKind {
    CutAdded,
    CutMoved,
    CutRemoved,
    CutReconciled,
    GroupUpdated,
    GroupMerged,
    StateChanged,
}

impl ProposalEventKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CutAdded => "cut_added",
            Self::CutMoved => "cut_moved",
            Self::CutRemoved => "cut_removed",
            Self::CutReconciled => "cut_reconciled",
            Self::GroupUpdated => "group_updated",
            Self::GroupMerged => "group_merged",
            Self::StateChanged => "state_changed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "cut_added" => Some(Self::CutAdded),
            "cut_moved" => Some(Self::CutMoved),
            "cut_removed" => Some(Self::CutRemoved),
            "cut_reconciled" => Some(Self::CutReconciled),
            "group_updated" => Some(Self::GroupUpdated),
            "group_merged" => Some(Self::GroupMerged),
            "state_changed" => Some(Self::StateChanged),
            _ => None,
        }
    }
}

/// Side of a diff a [`crate::server::entities::proposal_diff_thread::Model`] is anchored to.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
pub enum DiffSide {
    Old,
    New,
}

impl DiffSide {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Old => "old",
            Self::New => "new",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "old" => Some(Self::Old),
            "new" => Some(Self::New),
            _ => None,
        }
    }
}

/// Input control kind of an [`crate::server::entities::issue_type_form_field::Model`].
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
pub enum FormFieldType {
    ShortText,
    LongText,
    Select,
    Checkbox,
}

impl FormFieldType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ShortText => "short_text",
            Self::LongText => "long_text",
            Self::Select => "select",
            Self::Checkbox => "checkbox",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "short_text" => Some(Self::ShortText),
            "long_text" => Some(Self::LongText),
            "select" => Some(Self::Select),
            "checkbox" => Some(Self::Checkbox),
            _ => None,
        }
    }
}

/// State of a [`crate::server::entities::release::Model`]: a draft has no tag or downloads yet.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
pub enum ReleaseState {
    Draft,
    Published,
}

impl ReleaseState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Published => "published",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "draft" => Some(Self::Draft),
            "published" => Some(Self::Published),
            _ => None,
        }
    }
}
