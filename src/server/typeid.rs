//! Jetify TypeID v0.3.0 encoding/decoding and SeaORM `DeriveValueType` newtypes.
//!
//! Entities with single primary keys store TypeIDs (`<prefix>_<26-char Crockford base32>`)
//! directly as validated `String`-backed columns via SeaORM's `DeriveValueType`.

use std::fmt;
use std::str::FromStr;

use sea_orm::DeriveValueType;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Crockford-style lowercase base32 alphabet specified by TypeID v0.3.0.
const ALPHABET: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";

/// Total length of the base32 suffix encoding 130 bits (2 zero padding bits + 128-bit UUID).
const SUFFIX_LEN: usize = 26;

pub const PREFIX_USER: &str = "user";
pub const PREFIX_PROJECT: &str = "project";
pub const PREFIX_PROJECT_COLLABORATOR: &str = "project_collaborator";
pub const PREFIX_WORK_ITEM: &str = "work_item";
pub const PREFIX_ISSUE: &str = "issue";
pub const PREFIX_LABEL: &str = "label";
pub const PREFIX_PROPOSAL: &str = "proposal";
pub const PREFIX_PROPOSAL_REVIEW: &str = "proposal_review";
pub const PREFIX_PROPOSAL_MERGE_GROUP: &str = "proposal_merge_group";
pub const PREFIX_PROPOSAL_REVISION: &str = "proposal_revision";
pub const PREFIX_PROPOSAL_EVENT: &str = "proposal_event";
pub const PREFIX_PROPOSAL_DIFF_THREAD: &str = "proposal_diff_thread";
pub const PREFIX_PROPOSAL_DIFF_COMMENT: &str = "proposal_diff_comment";
pub const PREFIX_THREAD_COMMENT: &str = "thread_comment";
pub const PREFIX_THREAD_COMMENT_REVISION: &str = "thread_comment_revision";
pub const PREFIX_ISSUE_TYPE: &str = "issue_type";
pub const PREFIX_SERVER_INVITE: &str = "server_invite";
pub const PREFIX_SIGNING_KEY: &str = "signing_key";
pub const PREFIX_RELEASE: &str = "release";

/// Errors returned when parsing a TypeID string.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TypeIdError {
    #[error("typeid prefix mismatch: expected {expected:?}")]
    WrongPrefix { expected: String },
    #[error("typeid suffix must be {SUFFIX_LEN} characters, got {actual}")]
    BadLength { actual: usize },
    #[error("typeid contains invalid base32 character {0:?}")]
    InvalidCharacter(char),
    #[error("typeid suffix overflows 128 bits")]
    Overflow,
}

/// Generates a fresh time-ordered UUIDv7.
pub fn new_v7() -> Uuid {
    Uuid::now_v7()
}

/// Formats `id` as a TypeID string with `prefix` (or bare 26-char suffix when `prefix` is empty).
pub fn format(prefix: &str, id: Uuid) -> String {
    let value = id.as_u128();
    let mut suffix = [0u8; SUFFIX_LEN];
    for (i, slot) in suffix.iter_mut().enumerate() {
        let shift = (SUFFIX_LEN - 1 - i) * 5;
        let index = ((value >> shift) & 0x1f) as usize;
        *slot = ALPHABET[index];
    }
    let suffix = std::str::from_utf8(&suffix).expect("ALPHABET is valid ASCII");
    if prefix.is_empty() {
        suffix.to_owned()
    } else {
        format!("{prefix}_{suffix}")
    }
}

/// Parses a TypeID string whose prefix matches `expected_prefix` and returns its underlying `Uuid`.
pub fn parse(expected_prefix: &str, text: &str) -> Result<Uuid, TypeIdError> {
    let suffix = if expected_prefix.is_empty() {
        text
    } else {
        text.strip_prefix(expected_prefix)
            .and_then(|rest| rest.strip_prefix('_'))
            .ok_or_else(|| TypeIdError::WrongPrefix {
                expected: expected_prefix.to_owned(),
            })?
    };

    if suffix.len() != SUFFIX_LEN {
        return Err(TypeIdError::BadLength {
            actual: suffix.len(),
        });
    }

    let mut value: u128 = 0;
    for (i, ch) in suffix.chars().enumerate() {
        let digit = decode_char(ch).ok_or(TypeIdError::InvalidCharacter(ch))?;
        if i == 0 && digit > 7 {
            return Err(TypeIdError::Overflow);
        }
        value = (value << 5) | u128::from(digit);
    }

    Ok(Uuid::from_u128(value))
}

fn decode_char(ch: char) -> Option<u8> {
    if !ch.is_ascii() {
        return None;
    }
    let byte = ch as u8;
    ALPHABET
        .iter()
        .position(|&c| c == byte)
        .map(|idx| idx as u8)
}

macro_rules! define_typeid {
    ($name:ident, $prefix:expr, $doc:literal) => {
        #[doc = $doc]
        #[derive(
            Clone,
            Debug,
            PartialEq,
            Eq,
            PartialOrd,
            Ord,
            Hash,
            Serialize,
            Deserialize,
            DeriveValueType,
        )]
        #[sea_orm(value_type = "String")]
        pub struct $name(String);

        impl $name {
            /// Canonical Jetify TypeID prefix for this entity.
            pub const PREFIX: &'static str = $prefix;

            /// Generates a new time-ordered TypeID backed by UUIDv7.
            pub fn new() -> Self {
                Self::from_uuid(new_v7())
            }

            /// Wraps an existing UUID as a TypeID with [`Self::PREFIX`].
            pub fn from_uuid(uuid: Uuid) -> Self {
                Self(format(Self::PREFIX, uuid))
            }

            /// Validates and parses a TypeID string with [`Self::PREFIX`].
            pub fn parse(text: &str) -> Result<Self, TypeIdError> {
                parse(Self::PREFIX, text)?;
                Ok(Self(text.to_owned()))
            }

            /// Extracts the underlying 128-bit UUID.
            pub fn uuid(&self) -> Uuid {
                parse(Self::PREFIX, &self.0).expect("TypeID newtype holds a validated TypeID")
            }

            /// Borrows the canonical TypeID string (`<prefix>_<26-char base32>`).
            pub fn as_str(&self) -> &str {
                &self.0
            }

            /// Unwraps the inner canonical TypeID string.
            pub fn into_string(self) -> String {
                self.0
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl FromStr for $name {
            type Err = TypeIdError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Self::parse(s)
            }
        }

        impl sea_orm::TryFromU64 for $name {
            fn try_from_u64(_: u64) -> Result<Self, sea_orm::DbErr> {
                Err(sea_orm::DbErr::ConvertFromU64(stringify!($name)))
            }
        }
    };
}

define_typeid!(
    UserId,
    PREFIX_USER,
    "Typed TypeID (`user_...`) for `users`."
);
define_typeid!(
    ProjectId,
    PREFIX_PROJECT,
    "Typed TypeID (`project_...`) for `projects`."
);
define_typeid!(
    ProjectCollaboratorId,
    PREFIX_PROJECT_COLLABORATOR,
    "Typed TypeID (`project_collaborator_...`) for `project_collaborators`."
);
define_typeid!(
    WorkItemId,
    PREFIX_WORK_ITEM,
    "Typed TypeID (`work_item_...`) for `work_items`."
);
define_typeid!(
    IssueId,
    PREFIX_ISSUE,
    "Typed TypeID (`issue_...`) for `issues`."
);
define_typeid!(
    LabelId,
    PREFIX_LABEL,
    "Typed TypeID (`label_...`) for `labels`."
);
define_typeid!(
    ProposalId,
    PREFIX_PROPOSAL,
    "Typed TypeID (`proposal_...`) for `proposals`."
);
define_typeid!(
    ProposalReviewId,
    PREFIX_PROPOSAL_REVIEW,
    "Typed TypeID (`proposal_review_...`) for `proposal_reviews`."
);
define_typeid!(
    ProposalMergeGroupId,
    PREFIX_PROPOSAL_MERGE_GROUP,
    "Typed TypeID (`proposal_merge_group_...`) for `proposal_merge_groups`."
);
define_typeid!(
    ProposalRevisionId,
    PREFIX_PROPOSAL_REVISION,
    "Typed TypeID (`proposal_revision_...`) for `proposal_revisions`."
);
define_typeid!(
    ProposalEventId,
    PREFIX_PROPOSAL_EVENT,
    "Typed TypeID (`proposal_event_...`) for `proposal_events`."
);
define_typeid!(
    ProposalDiffThreadId,
    PREFIX_PROPOSAL_DIFF_THREAD,
    "Typed TypeID (`proposal_diff_thread_...`) for `proposal_diff_threads`."
);
define_typeid!(
    ProposalDiffCommentId,
    PREFIX_PROPOSAL_DIFF_COMMENT,
    "Typed TypeID (`proposal_diff_comment_...`) for `proposal_diff_comments`."
);
define_typeid!(
    ThreadCommentId,
    PREFIX_THREAD_COMMENT,
    "Typed TypeID (`thread_comment_...`) for `thread_comments`."
);
define_typeid!(
    ThreadCommentRevisionId,
    PREFIX_THREAD_COMMENT_REVISION,
    "Typed TypeID (`thread_comment_revision_...`) for `thread_comment_revisions`."
);
define_typeid!(
    IssueTypeId,
    PREFIX_ISSUE_TYPE,
    "Typed TypeID (`issue_type_...`) for `issue_types`."
);
define_typeid!(
    ServerInviteId,
    PREFIX_SERVER_INVITE,
    "Typed TypeID (`server_invite_...`) for `server_invites`."
);
define_typeid!(
    SigningKeyId,
    PREFIX_SIGNING_KEY,
    "Typed TypeID (`signing_key_...`) for `signing_keys`."
);
define_typeid!(
    ReleaseId,
    PREFIX_RELEASE,
    "Typed TypeID (`release_...`) for `releases`."
);
