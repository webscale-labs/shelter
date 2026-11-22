//! Conversions between jj-lib ref targets / IDs and their protobuf forms.

use anyhow::bail;
use bytes::Bytes;
use jj_lib::backend::CommitId;
use jj_lib::merge::Merge;
use jj_lib::object_id::ObjectId;
use jj_lib::op_store::RefTarget;
use shelter_proto::pb;
use shelter_proto::refs::validate_ref_target;

/// Encodes a ref target; absent is an unset field.
pub fn ref_target_to_pb(target: &RefTarget) -> Option<pb::RefTarget> {
    if target.is_absent() {
        return None;
    }
    Some(pb::RefTarget {
        terms: target
            .as_merge()
            .iter()
            .map(|term| term.as_ref().map(id_bytes).unwrap_or_default())
            .collect(),
    })
}

/// Decodes a ref target received from a server with `id_len`-byte IDs.
pub fn ref_target_from_pb(
    target: Option<&pb::RefTarget>,
    id_len: usize,
) -> anyhow::Result<RefTarget> {
    let Some(target) = target else {
        return Ok(RefTarget::absent());
    };
    if let Err(message) = validate_ref_target(target, id_len) {
        bail!("the server sent an invalid ref target: {message}");
    }
    let terms: Vec<Option<CommitId>> = target
        .terms
        .iter()
        .map(|term| (!term.is_empty()).then(|| CommitId::from_bytes(term)))
        .collect();
    Ok(RefTarget::from_merge(Merge::from_vec(terms)))
}

pub fn id_bytes(id: &impl ObjectId) -> Bytes {
    Bytes::from(id.to_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ref_target_round_trip() {
        let normal = RefTarget::normal(CommitId::from_bytes(&[1; 20]));
        let encoded = ref_target_to_pb(&normal).unwrap();
        assert_eq!(ref_target_from_pb(Some(&encoded), 20).unwrap(), normal);

        let conflicted = RefTarget::from_merge(Merge::from_vec(vec![
            Some(CommitId::from_bytes(&[1; 20])),
            None,
            Some(CommitId::from_bytes(&[2; 20])),
        ]));
        let encoded = ref_target_to_pb(&conflicted).unwrap();
        assert_eq!(encoded.terms[1], Bytes::new());
        assert_eq!(ref_target_from_pb(Some(&encoded), 20).unwrap(), conflicted);

        assert!(ref_target_to_pb(&RefTarget::absent()).is_none());
        assert_eq!(ref_target_from_pb(None, 20).unwrap(), RefTarget::absent());
    }

    #[test]
    fn rejects_malformed_targets() {
        let empty = pb::RefTarget {
            terms: vec![Bytes::new()],
        };
        assert!(ref_target_from_pb(Some(&empty), 20).is_err());
        let short = pb::RefTarget::normal(Bytes::from_static(&[1; 4]));
        assert!(ref_target_from_pb(Some(&short), 20).is_err());
    }
}
