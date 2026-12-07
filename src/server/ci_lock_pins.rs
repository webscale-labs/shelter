//! The GitHub inputs of a project's `flake.lock`: the exact commits a network VM may fetch.
//!
//! The lock file is read from the exported source tree on the host, never through a symbolic
//! link, and only the nodes reachable from its root are considered. A GitHub input becomes a
//! pin only when its locked reference names an exact 40-character lowercase commit and carries
//! its SRI SHA-256 `narHash`. Every other input kind is left to the existing offline support:
//! no URL is copied into a network argument, and an input this module cannot represent exactly
//! is an error instead of an ambiguous fetch.
//!
//! [`crate::server::flake::parse_lock`] does the graph work (versions 5 to 7, `info` merging,
//! and `follows` resolution); this module validates the locked references of the reachable
//! nodes it returns.

// The dependency fetch runs only in the Linux x86_64 sandbox; elsewhere nothing reads this.
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::collections::BTreeSet;
use std::io::Read as _;
use std::path::Path;

use anyhow::{Context as _, bail, ensure};

use crate::server::flake;

/// Most bytes of `flake.lock` this module reads, as the Flake page reads it.
const MAX_LOCK_BYTES: usize = 1 << 20;

/// Most distinct GitHub pins one lock file may need. A real flake has a few dozen at most.
const MAX_GITHUB_PINS: usize = 128;

/// A GitHub input that can be fetched exactly: the repository and commit, with the SHA-256 of
/// the source Nix recorded when it locked the input.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct GithubPin {
    pub(super) owner: String,
    pub(super) repo: String,
    pub(super) rev: String,
    pub(super) nar_hash: String,
}

/// The distinct GitHub pins of `source/flake.lock`, sorted by owner, repository, revision, and
/// hash. No lock file is no pins. A lock file that is unreadable, unsupported, or holds a
/// GitHub input that is not exactly pinned is an error.
pub(super) fn github_pins(source: &Path) -> anyhow::Result<Vec<GithubPin>> {
    let path = source.join("flake.lock");
    let Some(text) = read_lock(&path)? else {
        return Ok(Vec::new());
    };
    let (lock, problems) = flake::parse_lock(&text).map_err(|problem| {
        anyhow::anyhow!(
            "{} is not a supported flake lock file: {problem}",
            path.display()
        )
    })?;
    ensure!(
        problems.is_empty(),
        "{} has a lock graph Nix cannot use: {}",
        path.display(),
        problems.join("; ")
    );
    let mut pins = BTreeSet::new();
    for node in &lock.nodes {
        if node.key == lock.root {
            continue;
        }
        ensure!(
            node.inputs
                .iter()
                .all(|input| input.node.as_deref() != Some(lock.root.as_str())),
            "flake.lock input {:?} refers back to the root node",
            node.key
        );
        let Some(locked) = &node.locked else {
            bail!("flake.lock input {:?} has no locked reference", node.key);
        };
        if let Some(pin) = github_pin(&node.key, locked)? {
            pins.insert(pin);
        }
    }
    ensure!(
        pins.len() <= MAX_GITHUB_PINS,
        "flake.lock has {} GitHub inputs, more than the {} supported",
        pins.len(),
        MAX_GITHUB_PINS
    );
    let pins: Vec<GithubPin> = pins.into_iter().collect();
    for pair in pins.windows(2) {
        let (left, right) = (&pair[0], &pair[1]);
        ensure!(
            (left.owner.as_str(), left.repo.as_str(), left.rev.as_str())
                != (
                    right.owner.as_str(),
                    right.repo.as_str(),
                    right.rev.as_str()
                ),
            "flake.lock locks {} {} at {} with two different hashes",
            left.owner,
            left.repo,
            left.rev
        );
    }
    Ok(pins)
}

/// The pin of one reachable locked reference, if it is a GitHub input. Kinds this module does
/// not support are ignored; a GitHub input that is not exactly representable is an error.
fn github_pin(node: &str, locked: &flake::LockRef) -> anyhow::Result<Option<GithubPin>> {
    let Some(kind) = locked.kind.as_deref() else {
        bail!("flake.lock input {node:?} has a locked reference without a type");
    };
    if kind != "github" {
        return Ok(None);
    }
    ensure!(
        locked.url.is_none(),
        "flake.lock input {node:?} is a GitHub input with a URL"
    );
    ensure!(
        locked.ref_name.is_none(),
        "flake.lock input {node:?} is a GitHub input with a ref"
    );
    let owner = locked
        .owner
        .as_deref()
        .filter(|owner| valid_owner(owner))
        .with_context(|| format!("flake.lock input {node:?} has no usable GitHub owner"))?;
    let repo = locked
        .repo
        .as_deref()
        .filter(|repo| valid_repo(repo))
        .with_context(|| format!("flake.lock input {node:?} has no usable GitHub repository"))?;
    let rev = locked
        .rev
        .as_deref()
        .filter(|rev| valid_rev(rev))
        .with_context(|| {
            format!("flake.lock input {node:?} is not locked to an exact 40-character commit")
        })?;
    let nar_hash = locked
        .nar_hash
        .as_deref()
        .filter(|hash| valid_sha256_sri(hash))
        .with_context(|| format!("flake.lock input {node:?} has no SRI SHA-256 narHash"))?;
    for attr in &locked.attrs {
        match attr.name.as_str() {
            // A subdirectory of the repository changes neither the commit nor the NAR hash.
            "dir" => ensure!(
                valid_dir(&attr.value),
                "flake.lock input {node:?} has an unsafe directory"
            ),
            // Nix may record the Git tree hash, which `rev` already determines.
            "treeHash" => ensure!(
                valid_rev(&attr.value),
                "flake.lock input {node:?} has an invalid tree hash"
            ),
            other => bail!(
                "flake.lock input {node:?} is a GitHub input with an unsupported attribute \
                 {other:?}"
            ),
        }
    }
    Ok(Some(GithubPin {
        owner: owner.to_owned(),
        repo: repo.to_owned(),
        rev: rev.to_owned(),
        nar_hash: if nar_hash.ends_with('=') {
            nar_hash.to_owned()
        } else {
            format!("{nar_hash}=")
        },
    }))
}

/// The lock file's text, or `None` when it does not exist. A symbolic link is not followed, and
/// the file must be regular UTF-8 text of at most [`MAX_LOCK_BYTES`].
fn read_lock(path: &Path) -> anyhow::Result<Option<String>> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("could not read metadata of {}", path.display()));
        }
    };
    ensure!(
        !meta.file_type().is_symlink(),
        "{} is a symbolic link, which is not followed",
        path.display()
    );
    ensure!(meta.is_file(), "{} is not a regular file", path.display());
    ensure!(
        meta.len() <= MAX_LOCK_BYTES as u64,
        "{} is larger than 1 MiB",
        path.display()
    );
    let file = open_lock(path).with_context(|| format!("could not open {}", path.display()))?;
    // The path may have been swapped for another file since the metadata read.
    let opened = file
        .metadata()
        .with_context(|| format!("could not inspect {}", path.display()))?;
    ensure!(opened.is_file(), "{} is not a regular file", path.display());
    {
        use std::os::unix::fs::MetadataExt as _;
        ensure!(
            (meta.dev(), meta.ino()) == (opened.dev(), opened.ino()),
            "{} changed while it was being read",
            path.display()
        );
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_LOCK_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("could not read {}", path.display()))?;
    ensure!(
        bytes.len() <= MAX_LOCK_BYTES,
        "{} is larger than 1 MiB",
        path.display()
    );
    let text = String::from_utf8(bytes)
        .map_err(|_| anyhow::anyhow!("{} is not UTF-8 text", path.display()))?;
    Ok(Some(text))
}

/// Opens `path` for reading without following a symbolic link at it.
fn open_lock(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    const O_NOFOLLOW: i32 = 0o400000;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW)
        .open(path)
}

/// A GitHub account name: one URL path segment that starts with a letter or digit.
fn valid_owner(value: &str) -> bool {
    value.len() <= 100
        && value
            .bytes()
            .next()
            .is_some_and(|first| first.is_ascii_alphanumeric())
        && valid_segment(value)
}

/// A GitHub repository name: one URL path segment, which may start with `.` or `_`.
fn valid_repo(value: &str) -> bool {
    value.len() <= 100
        && value
            .bytes()
            .next()
            .is_some_and(|first| first.is_ascii_alphanumeric() || matches!(first, b'.' | b'_'))
        && valid_segment(value)
}

fn valid_segment(value: &str) -> bool {
    value != "."
        && value != ".."
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

/// An exact Git commit as GitHub's fetcher takes it.
fn valid_rev(rev: &str) -> bool {
    rev.len() == 40
        && rev
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// An SRI SHA-256 hash, such as `sha256-5AIVFLRcx8YAwbFTVPTs7YhwJH7JyHfAQsvXmpovcXI=`.
fn valid_sha256_sri(value: &str) -> bool {
    let Some(encoded) = value.strip_prefix("sha256-") else {
        return false;
    };
    let unpadded = encoded.strip_suffix('=').unwrap_or(encoded);
    if unpadded.len() != 43 || unpadded.contains('=') {
        return false;
    }
    let mut hash = [0_u8; 32];
    let mut index = 0;
    let mut bits = 0_u32;
    let mut count = 0_u32;
    for byte in unpadded.bytes() {
        let digit = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return false,
        };
        bits = (bits << 6) | u32::from(digit);
        count += 6;
        if count >= 8 {
            count -= 8;
            if index == hash.len() {
                return false;
            }
            hash[index] = (bits >> count) as u8;
            index += 1;
            bits &= (1 << count) - 1;
        }
    }
    // 32 bytes are 256 bits; 43 base64 characters carry 258, so the last two must be zero.
    index == hash.len() && count == 2 && bits == 0
}

/// A relative subdirectory of the repository: no empty, `.`, or `..` components, and nothing
/// that would escape it.
fn valid_dir(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && !value.starts_with('/')
        && !value.contains('\\')
        && value.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && !part.bytes().any(|byte| byte.is_ascii_control())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    const REV_A: &str = "c9fe7d12cd78d1adcd12dd15e24432dde5b155a0";
    const REV_B: &str = "f4a03c008967841f2a0b3cb7c436fc6fc31671f6";
    const HASH_A: &str = "sha256-5AIVFLRcx8YAwbFTVPTs7YhwJH7JyHfAQsvXmpovcXI=";
    const HASH_B: &str = "sha256-ziZn2PvCJE5JEEpqTdxXwJpPB+L3YqoCpTAMCzyaP3U=";

    fn tree(lock: Option<&str>) -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        fs::create_dir(&source).unwrap();
        if let Some(lock) = lock {
            fs::write(source.join("flake.lock"), lock).unwrap();
        }
        (temp, source)
    }

    fn node(key: &str, locked: &str) -> String {
        format!(r#""{key}": {{"locked": {locked}, "original": {{"type": "github"}}}}"#)
    }

    fn lock(nodes: &[String], root_inputs: &str) -> String {
        let mut entries = vec![format!(r#""root": {{"inputs": {{{root_inputs}}}}}"#)];
        entries.extend(nodes.iter().cloned());
        format!(
            r#"{{"version": 7, "root": "root", "nodes": {{{}}}}}"#,
            entries.join(", ")
        )
    }

    fn github(owner: &str, repo: &str, rev: &str, hash: &str) -> String {
        format!(
            r#"{{"type": "github", "owner": "{owner}", "repo": "{repo}", "rev": "{rev}", "narHash": "{hash}"}}"#
        )
    }

    /// A GitHub locked reference with `extra` attributes, whose values are JSON literals.
    fn github_with(owner: &str, repo: &str, extra: &[(&str, &str)]) -> String {
        let mut attrs = format!(
            r#""type": "github", "owner": "{owner}", "repo": "{repo}", "rev": "{REV_A}", "narHash": "{HASH_A}""#
        );
        for (name, value) in extra {
            let value = if *name == "lastModified" {
                (*value).to_owned()
            } else {
                serde_json::to_string(value).unwrap()
            };
            attrs.push_str(&format!(r#", "{name}": {value}"#));
        }
        format!("{{{attrs}}}")
    }

    #[test]
    fn absent_lock_is_no_pins() {
        let (_temp, source) = tree(None);
        assert_eq!(github_pins(&source).unwrap(), []);
    }

    #[test]
    fn reachable_github_pins_are_deduplicated_and_sorted() {
        let lock = lock(
            &[
                node("a", &github("NixOS", "nixpkgs", REV_A, HASH_A)),
                node("b", &github("NixOS", "nixpkgs", REV_B, HASH_B)),
                // The same commit under another node key: one pin.
                node("c", &github("NixOS", "nixpkgs", REV_B, HASH_B)),
            ],
            r#""a": "a", "b": "b", "c": "c""#,
        );
        let (_temp, source) = tree(Some(&lock));
        assert_eq!(
            github_pins(&source).unwrap(),
            [
                GithubPin {
                    owner: "NixOS".into(),
                    repo: "nixpkgs".into(),
                    rev: REV_A.into(),
                    nar_hash: HASH_A.into(),
                },
                GithubPin {
                    owner: "NixOS".into(),
                    repo: "nixpkgs".into(),
                    rev: REV_B.into(),
                    nar_hash: HASH_B.into(),
                },
            ]
        );
    }

    #[test]
    fn unreachable_and_unsupported_inputs_are_ignored() {
        let lock = format!(
            r#"{{"version": 7, "root": "root", "nodes": {{
                "root": {{"inputs": {{"a": "a", "git": "g", "path": "p"}}}},
                "a": {{"locked": {a}, "original": {{"type": "github"}}}},
                "g": {{"locked": {{"type": "git", "url": "https://example.com/x.git", "rev": "{REV_A}", "narHash": "sha256-dead"}}}},
                "p": {{"locked": {{"type": "path", "path": "/x"}}}},
                "orphan": {{"locked": {{"type": "github", "owner": "evil owner", "repo": "r", "rev": "main"}}}},
                "orphan2": {{"locked": {{"type": "tarball", "url": "https://example.com/x.tar.gz"}}}}
            }}}}"#,
            a = github("o", "r", REV_A, HASH_A)
        );
        let (_temp, source) = tree(Some(&lock));
        let pins = github_pins(&source).unwrap();
        assert_eq!(pins.len(), 1);
        assert_eq!(pins[0].repo, "r");
    }

    #[test]
    fn follows_and_non_flake_inputs_are_handled() {
        let lock = format!(
            r#"{{"version": 7, "root": "root", "nodes": {{
                "root": {{"inputs": {{"pkgs": "pkgs", "util": ["pkgs", "util"], "local": "local"}}}},
                "pkgs": {{"inputs": {{"util": "util"}}, "locked": {pkgs}}},
                "util": {{"locked": {util}}},
                "local": {{"flake": false, "locked": {{"type": "path", "path": "./nix"}}}}
            }}}}"#,
            pkgs = github("NixOS", "nixpkgs", REV_A, HASH_A),
            util = github("numtide", "flake-utils", REV_B, HASH_B),
        );
        let (_temp, source) = tree(Some(&lock));
        let pins = github_pins(&source).unwrap();
        assert_eq!(pins.len(), 2);
        assert_eq!(pins[0].repo, "nixpkgs");
        assert_eq!(pins[1].repo, "flake-utils");
    }

    #[test]
    fn symbolic_links_and_non_files_are_refused() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        fs::create_dir(&source).unwrap();
        let outside = temp.path().join("outside.lock");
        fs::write(&outside, lock(&[], "")).unwrap();
        std::os::unix::fs::symlink(&outside, source.join("flake.lock")).unwrap();
        let error = github_pins(&source).unwrap_err().to_string();
        assert!(error.contains("symbolic link"), "{error}");

        fs::remove_file(source.join("flake.lock")).unwrap();
        fs::create_dir(source.join("flake.lock")).unwrap();
        let error = github_pins(&source).unwrap_err().to_string();
        assert!(error.contains("not a regular file"), "{error}");
    }

    #[test]
    fn oversized_and_binary_locks_are_refused() {
        let (_temp, source) = tree(Some(&" ".repeat(MAX_LOCK_BYTES + 1)));
        let error = github_pins(&source).unwrap_err().to_string();
        assert!(error.contains("larger than 1 MiB"), "{error}");

        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("flake.lock"), [0xff, 0xfe, b'{']).unwrap();
        let error = github_pins(&source).unwrap_err().to_string();
        assert!(error.contains("not UTF-8"), "{error}");
    }

    #[test]
    fn malformed_lock_files_are_refused() {
        let (_temp, source) = tree(Some(r#"{"version": 4, "root": "root", "nodes": {}}"#));
        let error = github_pins(&source).unwrap_err().to_string();
        assert!(error.contains("not a supported flake lock file"), "{error}");

        // A `follows` path with no target is a graph Nix cannot resolve.
        let broken = lock(&[], r#""a": ["missing"]"#);
        let (_temp, source) = tree(Some(&broken));
        let error = github_pins(&source).unwrap_err().to_string();
        assert!(error.contains("lock graph Nix cannot use"), "{error}");
    }

    #[test]
    fn malformed_github_pins_are_refused() {
        let cases = [
            github("o", "r", "main", HASH_A),
            github("o", "r", &REV_A.to_uppercase(), HASH_A),
            format!(r#"{{"type": "github", "owner": "o", "repo": "r", "rev": "{REV_A}"}}"#),
            format!(
                r#"{{"type": "github", "owner": "o", "repo": "r", "rev": "{REV_A}", "narHash": "sha256-dead"}}"#
            ),
            format!(
                r#"{{"type": "github", "owner": "o", "repo": "r", "rev": "{REV_A}", "narHash": "{HASH_A}", "url": "https://evil.example/x"}}"#
            ),
            format!(
                r#"{{"type": "github", "owner": "o", "repo": "r", "rev": "{REV_A}", "narHash": "{HASH_A}", "ref": "main"}}"#
            ),
            format!(
                r#"{{"type": "github", "owner": "o", "repo": "r", "rev": "{REV_A}", "narHash": "{HASH_A}", "dir": "../x"}}"#
            ),
            format!(
                r#"{{"type": "github", "owner": "o", "repo": "r", "rev": "{REV_A}", "narHash": "{HASH_A}", "host": "evil"}}"#
            ),
        ];
        for locked in &cases {
            let text = lock(&[node("a", locked)], r#""a": "a""#);
            let (_temp, source) = tree(Some(&text));
            assert!(github_pins(&source).is_err(), "{locked} was accepted");
        }
        for owner in ["", ".", "..", "a/b", "a b", "a\\b"] {
            let text = lock(
                &[node("a", &github(owner, "r", REV_A, HASH_A))],
                r#""a": "a""#,
            );
            let (_temp, source) = tree(Some(&text));
            assert!(
                github_pins(&source).is_err(),
                "owner {owner:?} was accepted"
            );
        }
    }

    #[test]
    fn exact_pins_with_a_dir_or_tree_hash_are_accepted() {
        let locked = github_with(
            "o",
            ".github",
            &[
                ("dir", "nix/pkgs"),
                ("lastModified", "3"),
                ("treeHash", REV_B),
            ],
        );
        let text = lock(&[node("a", &locked)], r#""a": "a""#);
        let (_temp, source) = tree(Some(&text));
        let pins = github_pins(&source).unwrap();
        assert_eq!(pins.len(), 1);
        assert_eq!(pins[0].repo, ".github");

        for dir in ["", "/nix", "nix/../x", "nix//x", "nix\\x"] {
            let locked = github_with("o", "r", &[("dir", dir)]);
            let text = lock(&[node("a", &locked)], r#""a": "a""#);
            let (_temp, source) = tree(Some(&text));
            assert!(github_pins(&source).is_err(), "dir {dir:?} was accepted");
        }
    }

    #[test]
    fn a_node_that_points_back_at_the_root_is_refused() {
        let text = format!(
            r#"{{"version": 7, "root": "root", "nodes": {{
                "root": {{"inputs": {{"a": "a"}}}},
                "a": {{"inputs": {{"root": "root"}}, "locked": {a}}}
            }}}}"#,
            a = github("o", "r", REV_A, HASH_A)
        );
        let (_temp, source) = tree(Some(&text));
        let error = github_pins(&source).unwrap_err().to_string();
        assert!(error.contains("refers back to the root node"), "{error}");
    }

    #[test]
    fn conflicting_hashes_and_too_many_pins_are_refused() {
        let text = lock(
            &[
                node("a", &github("o", "r", REV_A, HASH_A)),
                node("b", &github("o", "r", REV_A, HASH_B)),
            ],
            r#""a": "a", "b": "b""#,
        );
        let (_temp, source) = tree(Some(&text));
        let error = github_pins(&source).unwrap_err().to_string();
        assert!(error.contains("two different hashes"), "{error}");

        let mut nodes = Vec::new();
        let mut inputs = Vec::new();
        for index in 0..=MAX_GITHUB_PINS {
            let rev = format!("{index:040x}");
            nodes.push(node(&format!("n{index}"), &github("o", "r", &rev, HASH_A)));
            inputs.push(format!(r#""n{index}": "n{index}""#));
        }
        let text = lock(&nodes, &inputs.join(", "));
        let (_temp, source) = tree(Some(&text));
        let error = github_pins(&source).unwrap_err().to_string();
        assert!(error.contains("more than the 128"), "{error}");
    }

    #[test]
    fn hashes_must_be_exact_sha256_sri() {
        assert!(valid_sha256_sri(HASH_A));
        assert!(valid_sha256_sri(HASH_B));
        // Unpadded SRI is what Nix writes; the canonical 44-character form is also accepted.
        assert!(valid_sha256_sri(HASH_A.trim_end_matches('=')));
        assert!(!valid_sha256_sri(&format!("{HASH_A}=")));
        assert!(!valid_sha256_sri("sha256-"));
        assert!(!valid_sha256_sri(&format!("sha512-{}", &HASH_A[7..])));
        assert!(!valid_sha256_sri(&format!("sha256-{}", "A".repeat(44))));
        // 43 base64 characters carry two bits more than 32 bytes; they must be zero.
        assert!(valid_sha256_sri(&format!("sha256-{}", "A".repeat(43))));
        assert!(!valid_sha256_sri(&format!(
            "sha256-{}==",
            "A".repeat(42) + "B"
        )));
    }
}
