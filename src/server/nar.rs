//! Reads Nix archives (NARs): the files, folders and links of one store path. A guest writes them, so
//! memory is taken only after a length was checked, and a deep one doesn't recurse.

use std::io::Read;

use anyhow::{Context as _, bail, ensure};
use sha2::Digest as _;

/// How many folders a NAR may have inside one another. Real packages stay far below that.
const MAX_NAR_DEPTH: usize = 256;
/// Nix allows no longer names either, in bytes. Tokens of the format are shorter.
const MAX_NAR_NAME: u64 = 255;
/// The bytes of a link's target.
const MAX_NAR_TARGET: u64 = 4096;

/// A step through a NAR.
pub enum NarEvent {
    /// An entry of the innermost open folder. The first one is the NAR itself, without a name.
    Entry { name: Vec<u8>, node: NarNode },
    /// The innermost open folder has no more entries.
    FolderEnd,
}

pub enum NarNode {
    File {
        executable: bool,
        /// Where its bytes start in the NAR.
        offset: u64,
        size: u64,
        sha256: [u8; 32],
    },
    /// Its target.
    Link(Vec<u8>),
    /// Its entries follow, sorted by name, and then its [`NarEvent::FolderEnd`].
    Folder,
}

/// Reads a NAR front to back, holding one name for each open folder.
pub struct NarReader<R> {
    input: R,
    /// The bytes read so far.
    offset: u64,
    /// The last name in each open folder.
    open: Vec<Vec<u8>>,
    buffer: Vec<u8>,
}

impl<R: Read> NarReader<R> {
    pub fn new(input: R) -> Self {
        Self {
            input,
            offset: 0,
            open: Vec::new(),
            buffer: vec![0; 64 << 10],
        }
    }

    fn fill(&mut self, bytes: &mut [u8]) -> anyhow::Result<()> {
        self.input.read_exact(bytes).context("truncated NAR")?;
        self.offset += bytes.len() as u64;
        Ok(())
    }

    fn length(&mut self) -> anyhow::Result<u64> {
        let mut bytes = [0; 8];
        self.fill(&mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    }

    /// The zero bytes after `len` bytes, up to a multiple of 8.
    fn padding(&mut self, len: u64) -> anyhow::Result<()> {
        let mut bytes = [0; 8];
        let padding = &mut bytes[..len.wrapping_neg() as usize % 8];
        self.fill(padding)?;
        ensure!(padding.iter().all(|byte| *byte == 0), "bad NAR padding");
        Ok(())
    }

    fn bytes(&mut self, max: u64) -> anyhow::Result<Vec<u8>> {
        let len = self.length()?;
        ensure!(len <= max, "a NAR string has {len} bytes");
        let mut bytes = vec![0; usize::try_from(len)?];
        self.fill(&mut bytes)?;
        self.padding(len)?;
        Ok(bytes)
    }

    fn token(&mut self) -> anyhow::Result<Vec<u8>> {
        self.bytes(MAX_NAR_NAME)
    }

    fn expect(&mut self, expected: &str) -> anyhow::Result<()> {
        let token = self.token()?;
        ensure!(
            token == expected.as_bytes(),
            "expected {expected:?} in a NAR"
        );
        Ok(())
    }

    /// Where a file's contents start, their size and their hash.
    fn contents(&mut self) -> anyhow::Result<(u64, u64, [u8; 32])> {
        let len = self.length()?;
        let offset = self.offset;
        let mut hash = sha2::Sha256::new();
        let mut left = len;
        while left > 0 {
            let most = self.buffer.len();
            let part = usize::try_from(left).map_or(most, |left| left.min(most));
            let part = &mut self.buffer[..part];
            self.input.read_exact(part).context("truncated NAR")?;
            hash.update(&*part);
            left -= part.len() as u64;
        }
        self.offset += len;
        self.padding(len)?;
        Ok((offset, len, hash.finalize().into()))
    }

    /// The next step, or `None` at the end of the NAR.
    pub fn read_event(&mut self) -> anyhow::Result<Option<NarEvent>> {
        let mut name = Vec::new();
        if self.offset == 0 {
            self.expect("nix-archive-1")?;
        } else if self.open.is_empty() {
            let end = self.input.read(&mut [0])?;
            ensure!(end == 0, "a NAR has more after its end");
            return Ok(None);
        } else {
            match &*self.token()? {
                b"entry" => name = self.name()?,
                b")" => {
                    self.open.pop();
                    self.entry_end()?;
                    return Ok(Some(NarEvent::FolderEnd));
                }
                _ => bail!("expected an entry in a NAR"),
            }
        }
        let node = self.node()?;
        Ok(Some(NarEvent::Entry { name, node }))
    }

    /// The name of the next entry in the innermost open folder.
    fn name(&mut self) -> anyhow::Result<Vec<u8>> {
        self.expect("(")?;
        self.expect("name")?;
        let name = self.token()?;
        ensure!(
            !name.is_empty()
                && name != b"."
                && name != b".."
                && !name.contains(&b'/')
                && !name.contains(&0),
            "bad name in a NAR"
        );
        if let Some(last) = self.open.last_mut() {
            // As Nix writes them, so no two are equal.
            ensure!(*last < name, "the names in a NAR are not sorted");
            last.clone_from(&name);
        }
        self.expect("node")?;
        Ok(name)
    }

    fn node(&mut self) -> anyhow::Result<NarNode> {
        self.expect("(")?;
        self.expect("type")?;
        let node = match &*self.token()? {
            b"regular" => {
                let mut token = self.token()?;
                let executable = token == b"executable";
                if executable {
                    self.expect("")?;
                    token = self.token()?;
                }
                ensure!(token == b"contents", "a NAR file has no contents");
                let (offset, size, sha256) = self.contents()?;
                NarNode::File {
                    executable,
                    offset,
                    size,
                    sha256,
                }
            }
            b"symlink" => {
                self.expect("target")?;
                NarNode::Link(self.bytes(MAX_NAR_TARGET)?)
            }
            b"directory" => {
                self.open.push(Vec::new());
                ensure!(
                    self.open.len() <= MAX_NAR_DEPTH,
                    "a NAR is nested too deeply"
                );
                return Ok(NarNode::Folder);
            }
            _ => bail!("unknown kind of NAR entry"),
        };
        self.expect(")")?;
        self.entry_end()?;
        Ok(node)
    }

    /// What closes an entry of a folder after its node.
    fn entry_end(&mut self) -> anyhow::Result<()> {
        if self.open.is_empty() {
            return Ok(());
        }
        self.expect(")")
    }
}

/// Writes small NARs for tests.
#[cfg(test)]
pub(crate) mod testing {
    fn text(out: &mut Vec<u8>, bytes: &[u8]) {
        out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        out.extend_from_slice(bytes);
        out.resize(out.len().next_multiple_of(8), 0);
    }

    pub fn texts(items: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        items.iter().for_each(|item| text(&mut out, item));
        out
    }

    /// The tokens of a directory with `files`, whose names are sorted.
    pub fn directory<N: AsRef<[u8]>>(files: &[(N, Vec<u8>)]) -> Vec<u8> {
        let mut out = texts(&[b"(", b"type", b"directory"]);
        for (name, node) in files {
            out.extend(texts(&[b"entry", b"(", b"name", name.as_ref(), b"node"]));
            out.extend(node);
            text(&mut out, b")");
        }
        text(&mut out, b")");
        out
    }

    pub fn file(body: &[u8]) -> Vec<u8> {
        texts(&[b"(", b"type", b"regular", b"contents", body, b")"])
    }

    /// A file that can be run.
    pub fn program(body: &[u8]) -> Vec<u8> {
        let kind: [&[u8]; 5] = [b"(", b"type", b"regular", b"executable", b""];
        [&texts(&kind)[..], &texts(&[b"contents", body, b")"])].concat()
    }

    pub fn link(target: &[u8]) -> Vec<u8> {
        texts(&[b"(", b"type", b"symlink", b"target", target, b")"])
    }

    pub fn nar(node: Vec<u8>) -> Vec<u8> {
        let mut out = texts(&[b"nix-archive-1"]);
        out.extend(node);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{directory, file, nar, texts};
    use super::*;

    #[test]
    fn a_forged_nar_is_an_error_and_not_a_crash() {
        let good = nar(directory(&[("a", file(b"x"))]));
        let read = |nar: &[u8]| {
            let mut reader = NarReader::new(nar);
            let mut events = 0;
            while reader.read_event()?.is_some() {
                events += 1;
            }
            anyhow::Ok(events)
        };
        assert_eq!(read(&good).unwrap(), 3);
        for end in 0..good.len() {
            assert!(read(&good[..end]).is_err(), "cut at {end}");
        }
        let huge = {
            let mut nar = nar(texts(&[b"(", b"type", b"regular", b"contents"]));
            nar.extend(u64::MAX.to_le_bytes());
            nar
        };
        let long_token = [texts(&[b"nix-archive-1"]), u64::MAX.to_le_bytes().to_vec()].concat();
        let mut deep = texts(&[b"nix-archive-1"]);
        for _ in 0..100_000 {
            let open: &[&[u8]] = &[
                b"(",
                b"type",
                b"directory",
                b"entry",
                b"(",
                b"name",
                b"d",
                b"node",
            ];
            deep.extend(texts(open));
        }
        let mut padded = good.clone();
        let x = padded.iter().rposition(|byte| *byte == b'x').unwrap();
        padded[x + 1] = 1;
        let named = |name: &str| nar(directory(&[(name, file(b""))]));
        let twice = nar(directory(&[("a", file(b"")), ("a", file(b""))]));
        for (what, bad) in [
            ("huge", huge),
            ("long token", long_token),
            ("deep", deep),
            ("padding", padded),
            ("slash", named("a/b")),
            ("parent", named("..")),
            ("twice", twice),
            ("trailing", [good.clone(), vec![0; 8]].concat()),
        ] {
            assert!(read(&bad).is_err(), "{what}");
        }
    }
}
