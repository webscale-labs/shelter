//! Unsigned LEB128 varints, as used by the pack format.
//!
//! This is the same encoding protobuf uses for `uint64`: 7 bits per byte,
//! least significant group first, high bit set on every byte except the last.
//! Encodings longer than necessary are rejected so that every value has
//! exactly one representation.

/// Maximum encoded length of a `u64`.
pub const MAX_LEN: usize = 10;

pub fn encode(mut value: u64, out: &mut Vec<u8>) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

pub fn encoded_len(value: u64) -> usize {
    let bits = 64 - (value | 1).leading_zeros() as usize;
    bits.div_ceil(7)
}

/// Decodes a varint from the start of `buf`, returning the value and the
/// number of bytes consumed. Returns `None` if `buf` is truncated, the value
/// overflows 64 bits, or the encoding is not minimal.
pub fn decode(buf: &[u8]) -> Option<(u64, usize)> {
    let mut value: u64 = 0;
    for (i, &byte) in buf.iter().enumerate().take(MAX_LEN) {
        let group = u64::from(byte & 0x7f);
        if i == MAX_LEN - 1 && group > 1 {
            return None; // overflow
        }
        value |= group << (7 * i);
        if byte & 0x80 == 0 {
            if i > 0 && byte == 0 {
                return None; // non-minimal encoding
            }
            return Some((value, i + 1));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        for value in [
            0,
            1,
            127,
            128,
            300,
            16_383,
            16_384,
            u32::MAX as u64,
            u64::MAX,
        ] {
            let mut buf = Vec::new();
            encode(value, &mut buf);
            assert_eq!(buf.len(), encoded_len(value), "{value}");
            assert_eq!(decode(&buf), Some((value, buf.len())), "{value}");
        }
    }

    #[test]
    fn rejects_bad_encodings() {
        assert_eq!(decode(&[]), None);
        assert_eq!(decode(&[0x80]), None); // truncated
        assert_eq!(decode(&[0x80, 0x00]), None); // non-minimal
        assert_eq!(decode(&[0xff; 11]), None); // too long
        assert_eq!(
            decode(&[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x02]),
            None
        ); // overflow
    }
}
