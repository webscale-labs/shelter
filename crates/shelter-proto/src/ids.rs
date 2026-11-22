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

    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Commit),
            2 => Some(Self::Tree),
            3 => Some(Self::File),
            4 => Some(Self::Symlink),
            _ => None,
        }
    }

    pub fn from_u32(value: u32) -> Option<Self> {
        u8::try_from(value).ok().and_then(Self::from_u8)
    }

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

impl fmt::Display for ObjectKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Formats an object ID as lower-case hex.
pub fn to_hex(id: &[u8]) -> String {
    hex::encode(id)
}

/// Formats a short (12 hex digit) prefix of an object ID for messages.
pub fn short_hex(id: &[u8]) -> String {
    let mut hex = hex::encode(id);
    hex.truncate(12);
    hex
}
