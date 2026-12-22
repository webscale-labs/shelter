//! Which names a new file or folder can have, so that it works in a URL and in a checkout with jj
//! or git on Linux, macOS, and Windows.
//!
//! [`refusal`] has the rules for one name:
//!
//! | Refused | Because |
//! | --- | --- |
//! | `.`, `..`, and names with a `\` | They are paths. `RepoPathComponent::to_fs_name` of jj and `verify_path` of git refuse them |
//! | `.git` in any spelling: `.GIT`, `.git.`, `.git::$DATA`, `git~1`, with an invisible character | git's `core.protectNTFS` and `core.protectHFS`, which are on by default. jj refuses to write a file that turns out to be `.git` |
//! | `.jj` in the same spellings | jj keeps its data there, and reserves it like `.git` (`RESERVED_DIR_NAMES`) |
//! | `CON`, `NUL`, `COM1`, and the like, also with an ending | They are devices on Windows (`is_valid_win32_path` of git) |
//! | `< > : " \| ? *`, control characters, and a `.` or a space at the end | Windows has no such names (the same function) |
//! | A space at the start, and more than 255 bytes | Forms and shells lose the space, and common file systems have no longer names |
//! | `%2F` and `%5C` | A URL would have a `/` or a `\` there |
//! | `..md` and `...md` | The address of a wiki page is its file without `.md`, and browsers drop the names `.` and `..` from a URL |
//!
//! The rules of git are those of `gix-validate`, which jj uses too. [`same`] compares two names as
//! macOS and Windows do, where only one of them can be in a folder.
//!
//! All of this is for new names only. Whatever was pushed can still be read and edited.

use bstr::ByteSlice as _;
use gix_validate::path::component::{Error, Options};
use unicase::UniCase;
use unicode_normalization::UnicodeNormalization as _;

/// Longest name that common file systems take.
const MAX_NAME_BYTES: usize = 255;

/// Whether a URL can have `name` as a segment of its path: browsers drop an empty one, `.`, and
/// `..`, also in the spelling `%2E`.
pub fn is_url_segment(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
}

/// Why a new file or folder can't have the name `name`.
pub fn refusal(name: &str) -> Option<&'static str> {
    let lower = name.to_ascii_lowercase();
    if !is_url_segment(name) || is_dot_jj(name) {
        return Some("is a name that no file or folder can have");
    }
    if name.contains('\\') || lower.contains("%2f") || lower.contains("%5c") {
        return Some("has a slash that isn't a folder");
    }
    if name.contains(char::is_control) {
        return Some("has a control character");
    }
    if name.trim() != name {
        return Some("starts or ends with a space");
    }
    if name.len() > MAX_NAME_BYTES {
        return Some("is too long");
    }
    if name
        .strip_suffix(".md")
        .is_some_and(|stem| !is_url_segment(stem) && !stem.is_empty())
    {
        return Some("has no address that a link could have");
    }
    let checked =
        gix_validate::path::component(name.as_bytes().as_bstr(), None, Options::default());
    Some(match checked.err()? {
        Error::DotGitDir => "is a name that git keeps for itself",
        Error::WindowsReservedName => "is the name of a device on Windows",
        _ if name.ends_with('.') => "ends with a period, which Windows drops",
        _ => "has a character that names can't have on Windows: one of < > : \" | ? *",
    })
}

/// Whether `name` may lead to `.jj`, by the rules that `gix-validate` has for `.git`.
fn is_dot_jj(name: &str) -> bool {
    // HFS+ skips these, and NTFS drops a stream (`:`) and what is at the end.
    let ignored = |c: char| matches!(c, '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}');
    let name: String = name.chars().filter(|c| !ignored(*c)).collect();
    let name = name.split(':').next().unwrap_or_default();
    let name = name.trim_end_matches(['.', ' ']);
    name.eq_ignore_ascii_case(".jj") || name.eq_ignore_ascii_case("jj~1")
}

/// Whether a folder of macOS or Windows can't hold both `a` and `b`: they differ at most in upper
/// and lower case, and in how Unicode writes their characters.
pub fn same(a: &str, b: &str) -> bool {
    let folded = |name: &str| UniCase::unicode(name.nfd().collect::<String>());
    a == b || folded(a) == folded(b)
}
