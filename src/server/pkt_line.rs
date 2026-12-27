//! Git's pkt-line framing (`gitprotocol-common(5)`): the packets of a Smart HTTP request and the
//! writers of a response, with side-band multiplexing.

use std::fmt;
use std::io::Write as _;

/// Largest pkt-line, length prefix included.
const MAX_PKT_LEN: usize = 65520;

#[derive(Debug, PartialEq, Eq)]
pub enum Pkt<'a> {
    Flush,
    Delim,
    ResponseEnd,
    Data(&'a [u8]),
}

/// A malformed pkt-line stream.
#[derive(Debug, thiserror::Error)]
pub enum PktError {
    #[error("truncated pkt-line length")]
    TruncatedLength,
    #[error("invalid pkt-line length {0:?}")]
    BadLength(String),
    #[error("truncated pkt-line payload")]
    TruncatedPayload,
    #[error("more than {0} pkt-lines")]
    TooMany(usize),
}

/// The packets of `input`, at most `most`: an empty one takes 4 bytes there, and 24 in memory.
pub fn parse(mut input: &[u8], most: usize) -> Result<Vec<Pkt<'_>>, PktError> {
    let mut packets = Vec::new();
    while !input.is_empty() {
        if packets.len() == most {
            return Err(PktError::TooMany(most));
        }
        let (len_hex, rest) = input
            .split_first_chunk::<4>()
            .ok_or(PktError::TruncatedLength)?;
        let bad_length = || PktError::BadLength(String::from_utf8_lossy(len_hex).into_owned());
        // `from_str_radix` alone would also take a leading `+`.
        if !len_hex.iter().all(u8::is_ascii_hexdigit) {
            return Err(bad_length());
        }
        let len = std::str::from_utf8(len_hex)
            .ok()
            .and_then(|hex| usize::from_str_radix(hex, 16).ok())
            .ok_or_else(bad_length)?;
        input = rest;
        match len {
            0 => packets.push(Pkt::Flush),
            1 => packets.push(Pkt::Delim),
            2 => packets.push(Pkt::ResponseEnd),
            4..=MAX_PKT_LEN => {
                let (data, rest) = input
                    .split_at_checked(len - 4)
                    .ok_or(PktError::TruncatedPayload)?;
                packets.push(Pkt::Data(data));
                input = rest;
            }
            _ => return Err(bad_length()),
        }
    }
    Ok(packets)
}

pub fn strip_lf(bytes: &[u8]) -> &[u8] {
    bytes.strip_suffix(b"\n").unwrap_or(bytes)
}

pub fn push_flush(out: &mut Vec<u8>) {
    out.extend_from_slice(b"0000");
}

pub fn push_delim(out: &mut Vec<u8>) {
    out.extend_from_slice(b"0001");
}

pub fn push_line(out: &mut Vec<u8>, data: impl AsRef<[u8]>) {
    let data = data.as_ref();
    push_len(out, data.len() + 4);
    out.extend_from_slice(data);
}

pub fn push_fmt(out: &mut Vec<u8>, args: fmt::Arguments<'_>) {
    let start = out.len();
    out.extend_from_slice(b"0000");
    out.write_fmt(args).expect("writing to a Vec cannot fail");
    let len = out.len() - start;
    debug_assert!(len <= MAX_PKT_LEN);
    write!(&mut out[start..start + 4], "{len:04x}").expect("the prefix has 4 bytes");
}

/// Writes `data` as packets of at most `max_chunk` bytes on side-band `channel`.
pub fn push_sideband(out: &mut Vec<u8>, channel: u8, data: &[u8], max_chunk: usize) {
    for chunk in data.chunks(max_chunk) {
        push_len(out, chunk.len() + 5);
        out.push(channel);
        out.extend_from_slice(chunk);
    }
}

fn push_len(out: &mut Vec<u8>, len: usize) {
    debug_assert!(len <= MAX_PKT_LEN);
    write!(out, "{len:04x}").expect("writing to a Vec cannot fail");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let mut buf = Vec::new();
        push_line(&mut buf, b"command=ls-refs\n");
        push_delim(&mut buf);
        push_fmt(&mut buf, format_args!("{}\n", "symrefs"));
        push_flush(&mut buf);
        assert_eq!(
            parse(&buf, 4).unwrap(),
            vec![
                Pkt::Data(b"command=ls-refs\n"),
                Pkt::Delim,
                Pkt::Data(b"symrefs\n"),
                Pkt::Flush,
            ]
        );
        assert!(matches!(parse(&buf, 3), Err(PktError::TooMany(3))));
        assert!(parse(b"0003", 4).is_err());
        assert!(parse(b"000", 4).is_err());
        assert!(parse(b"0010short", 4).is_err());
        assert!(parse(b"+005x", 4).is_err());
    }
}
