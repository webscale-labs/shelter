//! Jetify TypeID v0.3.0 encoding/decoding and SeaORM `DeriveValueType` newtypes.
//!
//! Entities with single primary keys store TypeIDs (`<prefix>_<26-char Crockford base32>`)
//! directly as validated `String`-backed columns via SeaORM's `DeriveValueType`.

use std::fmt;
use std::str::FromStr;

use sea_orm::DeriveValueType;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::server::storage;

/// Crockford-style lowercase base32 alphabet specified by TypeID v0.3.0.
pub(super) const ALPHABET: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";

/// Total length of the base32 suffix encoding 130 bits (2 zero padding bits + 128-bit UUID).
const SUFFIX_LEN: usize = 26;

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

/// Formats `id` as a TypeID string with `prefix` (or bare 26-char suffix when `prefix` is empty).
pub fn format(prefix: &str, id: Uuid) -> String {
    let value = id.as_u128();
    let suffix: String = (0..SUFFIX_LEN)
        .map(|i| {
            let shift = (SUFFIX_LEN - 1 - i) * 5;
            char::from(ALPHABET[((value >> shift) & 0x1f) as usize])
        })
        .collect();
    if prefix.is_empty() {
        suffix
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

/// Declares a TypeID newtype with the prefix `$prefix`. Every constructor validates, including
/// serde and database reads (`DeriveValueType` with `value_type = "String"` goes through
/// `FromStr`), so a value always holds a well-formed TypeID.
macro_rules! define_typeid {
    ($name:ident, $prefix:literal) => {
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
        #[serde(try_from = "String")]
        #[sea_orm(value_type = "String")]
        pub struct $name(String);

        impl $name {
            pub const PREFIX: &'static str = $prefix;

            /// A new time-ordered TypeID backed by UUIDv7.
            pub fn new() -> Self {
                Self::from_uuid(Uuid::now_v7())
            }

            pub fn from_uuid(uuid: Uuid) -> Self {
                Self(format(Self::PREFIX, uuid))
            }

            pub fn parse(text: &str) -> Result<Self, TypeIdError> {
                parse(Self::PREFIX, text)?;
                Ok(Self(text.to_owned()))
            }

            pub fn uuid(&self) -> Uuid {
                parse(Self::PREFIX, &self.0).expect("TypeID newtype holds a validated TypeID")
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }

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

        impl TryFrom<String> for $name {
            type Error = TypeIdError;

            fn try_from(text: String) -> Result<Self, Self::Error> {
                parse(Self::PREFIX, &text)?;
                Ok(Self(text))
            }
        }

        impl From<$name> for String {
            fn from(id: $name) -> Self {
                id.0
            }
        }

        impl sea_orm::TryFromU64 for $name {
            fn try_from_u64(_: u64) -> Result<Self, sea_orm::DbErr> {
                Err(sea_orm::DbErr::ConvertFromU64(stringify!($name)))
            }
        }
    };
}

impl ProjectId {
    /// The ID of the project in the storage: both stores key a project by the same UUID.
    pub fn storage_id(&self) -> storage::ProjectId {
        storage::ProjectId::new(self.uuid().into_bytes())
    }
}

define_typeid!(UserId, "user");
define_typeid!(ProjectId, "project");
define_typeid!(ProjectCollaboratorId, "project_collaborator");
define_typeid!(WorkItemId, "work_item");
define_typeid!(IssueId, "issue");
define_typeid!(LabelId, "label");
define_typeid!(ProposalId, "proposal");
define_typeid!(ProposalReviewId, "proposal_review");
define_typeid!(ProposalMergeGroupId, "proposal_merge_group");
define_typeid!(ProposalRevisionId, "proposal_revision");
define_typeid!(ProposalEventId, "proposal_event");
define_typeid!(ProposalDiffThreadId, "proposal_diff_thread");
define_typeid!(ProposalDiffCommentId, "proposal_diff_comment");
define_typeid!(ThreadCommentId, "thread_comment");
define_typeid!(IssueTypeId, "issue_type");
define_typeid!(ServerInviteId, "server_invite");
define_typeid!(SigningKeyId, "signing_key");
define_typeid!(ReleaseId, "release");
define_typeid!(CiRunnerId, "ci_runner");
define_typeid!(ProjectSecretId, "psec");
define_typeid!(ProjectAppSecretId, "asec");
define_typeid!(ProjectAppHostId, "ahost");
define_typeid!(SecretAuditId, "saud");
define_typeid!(ProjectAppBackupId, "abak");
