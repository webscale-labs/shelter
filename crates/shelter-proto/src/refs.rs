//! Helpers for [`pb::RefTarget`](crate::pb::RefTarget).
//!
//! An absent ref is encoded only by leaving the optional `RefTarget` field
//! unset; [`validate_ref_target`] rejects every other encoding of "absent".

use bytes::Bytes;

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

/// Checks that a present target is well formed: an odd number of terms,
/// each either empty (absent inside a conflict) or an `id_len`-byte commit
/// ID, and not every term empty.
pub fn validate_ref_target(target: &pb::RefTarget, id_len: usize) -> Result<(), String> {
    let terms = &target.terms;
    if terms.is_empty() {
        return Err("ref target has no terms".into());
    }
    if terms.len().is_multiple_of(2) {
        return Err(format!("ref target has {} terms", terms.len()));
    }
    if terms.iter().all(|term| term.is_empty()) {
        return Err("absent ref target must be encoded as an unset field".into());
    }
    if let Some(term) = terms
        .iter()
        .find(|term| !term.is_empty() && term.len() != id_len)
    {
        return Err(format!(
            "ref target term has {} bytes, expected {id_len}",
            term.len()
        ));
    }
    Ok(())
}

/// Compares two optional targets (`None` = absent).
pub fn same_target(a: Option<&pb::RefTarget>, b: Option<&pb::RefTarget>) -> bool {
    a == b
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
    fn validation() {
        assert!(validate_ref_target(&target(&[b"aa"]), 2).is_ok());
        assert!(validate_ref_target(&target(&[b"aa", b"", b"bb"]), 2).is_ok());
        assert!(validate_ref_target(&target(&[]), 2).is_err());
        assert!(validate_ref_target(&target(&[b""]), 2).is_err());
        assert!(validate_ref_target(&target(&[b"", b"", b""]), 2).is_err());
        assert!(validate_ref_target(&target(&[b"aa", b"bb"]), 2).is_err());
        assert!(validate_ref_target(&target(&[b"aaa"]), 2).is_err());
        assert!(validate_ref_target(&target(&[b"aa", b"b", b"cc"]), 2).is_err());
    }

    #[test]
    fn comparison() {
        let a = pb::RefTarget::normal(Bytes::from_static(b"a"));
        assert!(same_target(None, None));
        assert!(same_target(Some(&a), Some(&a.clone())));
        assert!(!same_target(Some(&a), None));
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
}
