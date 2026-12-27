//! Helpers for [`pb::RefTarget`](crate::pb::RefTarget).
//!
//! An absent ref is encoded only by leaving the optional `RefTarget` field
//! unset; [`validate_ref_target`] rejects every other encoding of "absent".

use bytes::Bytes;
use thiserror::Error;

use crate::ids::is_valid_term_count;
use crate::pb;

impl pb::RefTarget {
    /// A ref pointing at a single commit.
    pub fn normal(id: Bytes) -> Self {
        Self { terms: vec![id] }
    }

    /// The commit ID if this target is resolved.
    pub fn as_normal(&self) -> Option<&Bytes> {
        match self.terms.as_slice() {
            [id] if !id.is_empty() => Some(id),
            _ => None,
        }
    }

    /// Commit IDs added by this target (the non-empty "positive" terms).
    pub fn added_ids(&self) -> impl Iterator<Item = &Bytes> {
        self.terms.iter().step_by(2).filter(|id| !id.is_empty())
    }
}

/// Why [`validate_ref_target`] rejected a target.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum RefTargetError {
    #[error("ref target has no terms")]
    NoTerms,
    #[error("ref target has {0} terms")]
    EvenTermCount(usize),
    #[error("absent ref target must be encoded as an unset field")]
    AllTermsEmpty,
    #[error("ref target term has {len} bytes, expected {expected}")]
    BadTermLength { len: usize, expected: usize },
}

/// Checks that a present target is well formed: an odd number of terms,
/// each either empty (absent inside a conflict) or an `id_len`-byte commit
/// ID, and not every term empty.
pub fn validate_ref_target(target: &pb::RefTarget, id_len: usize) -> Result<(), RefTargetError> {
    let terms = &target.terms;
    if terms.is_empty() {
        return Err(RefTargetError::NoTerms);
    }
    if !is_valid_term_count(terms.len()) {
        return Err(RefTargetError::EvenTermCount(terms.len()));
    }
    if terms.iter().all(|term| term.is_empty()) {
        return Err(RefTargetError::AllTermsEmpty);
    }
    if let Some(term) = terms
        .iter()
        .find(|term| !term.is_empty() && term.len() != id_len)
    {
        return Err(RefTargetError::BadTermLength {
            len: term.len(),
            expected: id_len,
        });
    }
    Ok(())
}

impl pb::RefKind {
    /// The kind as a lower-case noun: `bookmark`, `tag` or `proposal`.
    pub fn noun(self) -> &'static str {
        match self {
            Self::Bookmark => "bookmark",
            Self::Tag => "tag",
            Self::Proposal => "proposal",
        }
    }
}

/// The name of proposal `#n`'s ref: `pr-{n}`.
pub fn proposal_ref_name(n: u64) -> String {
    format!("pr-{n}")
}

/// Whether `name` has the form of a proposal ref, `^pr-[1-9][0-9]*$`.
/// Bookmarks can't be created with such a name ([`is_reserved_bookmark_name`]).
pub fn is_proposal_ref_name(name: &str) -> bool {
    name.strip_prefix("pr-").is_some_and(|number| {
        number.starts_with(|c: char| matches!(c, '1'..='9'))
            && number.bytes().all(|b| b.is_ascii_digit())
    })
}

/// The number of the proposal ref `name` (`pr-N` → `N`), the inverse of [`proposal_ref_name`].
pub fn proposal_number(name: &str) -> Option<u64> {
    if !is_proposal_ref_name(name) {
        return None;
    }
    name.strip_prefix("pr-")?.parse().ok()
}

/// Whether a new bookmark may not have `name`: a proposal ref name, or a
/// name whose first `/` component is one (`pr-N/...`). Clients keep
/// bookmarks and proposals in one Git ref namespace, where `pr-N` and
/// `pr-N/x` can't coexist.
pub fn is_reserved_bookmark_name(name: &str) -> bool {
    is_proposal_ref_name(name.split_once('/').map_or(name, |(first, _)| first))
}

/// Whether `name` looks like a full commit ID: 40 hex digits. No new bookmark or tag may have such a
/// name, which jj would read as the ref and not as the commit.
pub fn is_commit_id_name(name: &str) -> bool {
    name.len() == 40 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Looks up a ref by name in a list sorted by name.
pub fn find_ref<'a>(refs: &'a [pb::Ref], name: &str) -> Option<&'a pb::Ref> {
    refs.binary_search_by(|r| r.name.as_str().cmp(name))
        .ok()
        .map(|index| &refs[index])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(terms: &[&'static [u8]]) -> pb::RefTarget {
        pb::RefTarget {
            terms: terms.iter().map(|t| Bytes::from_static(t)).collect(),
        }
    }

    #[test]
    fn numbers_of_proposal_refs() {
        assert_eq!(proposal_number("pr-42"), Some(42));
        assert_eq!(proposal_number(&proposal_ref_name(7)), Some(7));
        assert_eq!(proposal_number("pr-0"), None);
        assert_eq!(proposal_number("pr-x"), None);
        assert_eq!(proposal_number("main"), None);
    }

    #[test]
    fn validation() {
        let validate = |terms: &[&'static [u8]]| validate_ref_target(&target(terms), 2);
        assert_eq!(validate(&[b"aa"]), Ok(()));
        assert_eq!(validate(&[b"aa", b"", b"bb"]), Ok(()));
        assert_eq!(validate(&[]), Err(RefTargetError::NoTerms));
        assert_eq!(validate(&[b""]), Err(RefTargetError::AllTermsEmpty));
        assert_eq!(
            validate(&[b"", b"", b""]),
            Err(RefTargetError::AllTermsEmpty)
        );
        assert_eq!(
            validate(&[b"aa", b"bb"]),
            Err(RefTargetError::EvenTermCount(2))
        );
        let bad_length = |len| Err(RefTargetError::BadTermLength { len, expected: 2 });
        assert_eq!(validate(&[b"aaa"]), bad_length(3));
        assert_eq!(validate(&[b"aa", b"b", b"cc"]), bad_length(1));
    }

    #[test]
    fn conflicted_target() {
        let conflicted = target(&[b"a", b"base", b"b"]);
        assert!(conflicted.as_normal().is_none());
        assert_eq!(conflicted.added_ids().count(), 2);
        assert_eq!(target(&[b"a", b"base", b""]).added_ids().count(), 1);
    }

    #[test]
    fn lookup() {
        let refs = vec![
            pb::Ref {
                name: "a".into(),
                target: None,
            },
            pb::Ref {
                name: "b".into(),
                target: None,
            },
        ];
        assert_eq!(find_ref(&refs, "b").unwrap().name, "b");
        assert!(find_ref(&refs, "c").is_none());
    }

    #[test]
    fn proposal_names() {
        assert_eq!(proposal_ref_name(42), "pr-42");
        assert!(is_proposal_ref_name(&proposal_ref_name(1)));
        for name in ["pr-1", "pr-42", "pr-10", "pr-18446744073709551615"] {
            assert!(is_proposal_ref_name(name), "{name:?}");
        }
        for name in [
            "pr-", "pr-0", "pr-01", "pr-1a", "pr-+1", "pr--1", "pr-1/x", "x/pr-1", "PR-1", "pr1",
        ] {
            assert!(!is_proposal_ref_name(name), "{name:?}");
        }
    }

    #[test]
    fn reserved_bookmark_names() {
        for name in ["pr-1", "pr-42/x", "pr-7/a/b"] {
            assert!(is_reserved_bookmark_name(name), "{name:?}");
        }
        for name in ["pr-0/x", "x/pr-1", "pr-1a/x", "PR-1/x", "main", "pr-"] {
            assert!(!is_reserved_bookmark_name(name), "{name:?}");
        }
    }

    /// `RefKind` took over field 2 from `bool is_tag`, so old and new peers
    /// read each other's messages.
    #[test]
    fn ref_kind_is_wire_compatible_with_is_tag() {
        use prost::Message as _;

        #[derive(Clone, PartialEq, prost::Message)]
        struct OldRefChange {
            #[prost(string, tag = "1")]
            name: String,
            #[prost(bool, tag = "2")]
            is_tag: bool,
        }

        for (is_tag, kind) in [(false, pb::RefKind::Bookmark), (true, pb::RefKind::Tag)] {
            let old = OldRefChange {
                name: "v1".into(),
                is_tag,
            };
            let new = pb::RefChange::decode(old.encode_to_vec().as_slice()).unwrap();
            assert_eq!(new.kind(), kind);
            let result = pb::RefUpdateResult::decode(old.encode_to_vec().as_slice()).unwrap();
            assert_eq!(result.kind(), kind);

            let new = pb::RefChange {
                name: "v1".into(),
                kind: kind as i32,
                ..Default::default()
            };
            assert_eq!(
                OldRefChange::decode(new.encode_to_vec().as_slice()).unwrap(),
                old
            );
        }
    }
}
