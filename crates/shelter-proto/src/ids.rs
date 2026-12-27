//! Object kinds and ID helpers.

use std::fmt;

/// The kinds of objects that make up a jj repository.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum ObjectKind {
    Commit = 1,
    Tree = 2,
    File = 3,
    Symlink = 4,
}

impl ObjectKind {
    pub const ALL: [Self; 4] = [Self::Commit, Self::Tree, Self::File, Self::Symlink];

    /// Lower-case name used in URLs and messages.
    pub fn name(self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::Tree => "tree",
            Self::File => "file",
            Self::Symlink => "symlink",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.name() == name)
    }
}

impl TryFrom<u8> for ObjectKind {
    /// The rejected value.
    type Error = u8;

    fn try_from(value: u8) -> Result<Self, u8> {
        Self::ALL
            .into_iter()
            .find(|kind| *kind as u8 == value)
            .ok_or(value)
    }
}

impl fmt::Display for ObjectKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Formats a short (12 hex digit) prefix of an object ID for messages.
pub fn short_hex(id: &[u8]) -> String {
    hex::encode(&id[..id.len().min(6)])
}

/// Whether `text` is all lower-case hex digits, as object, pack and commit IDs are written.
pub fn is_lower_hex(text: &str) -> bool {
    text.bytes()
        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether `n` terms can form a jj merge (a conflicted tree or ref target):
/// one more added term than removed terms, so an odd number.
pub fn is_valid_term_count(n: usize) -> bool {
    !n.is_multiple_of(2)
}
