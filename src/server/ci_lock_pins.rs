//! The GitHub and allowlisted tarball inputs of a project's `flake.lock` and
//! `.tack/pins.lock.json`: the exact sources a network VM may fetch.
//!
//! An input becomes a pin only when it is exactly representable; every other input kind
//! is left to the existing offline support, so no arbitrary URL is copied into a network argument.
//!
//! [`crate::server::flake::parse_lock`] does the flake graph work (versions 5 to 7, `info`
//! merging, and `follows` resolution) and [`crate::server::tack::parse_pins_lock`] parses Tack's
//! lockfile; this module validates the locked references they return.

// The dependency fetch runs only in the Linux x86_64/aarch64 sandbox; elsewhere nothing reads this.
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, HashSet};
use std::io::Read as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

use anyhow::{Context as _, bail, ensure};
use base64::Engine as _;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use playpen_nix::{GithubPin, TarballPin};
use shelter_proto::ids::is_lower_hex;

use crate::server::flake;
use crate::server::reads::MAX_FLAKE_FILE;
use crate::server::tack;

/// Standard base64 that accepts the unpadded SRI hashes Nix writes and the padded form.
const SRI_BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// Most distinct source pins (GitHub and tarball together) one checkout may need.
const MAX_GITHUB_PINS: usize = 256;
const MAX_TARBALL_URL: usize = 2048;

const ALLOWED_TARBALL_HOSTS: &[&str] = &[
    "releases.nixos.org",
    "channels.nixos.org",
    "github.com",
    "codeload.github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// Validated, deduplicated source pins extracted from `flake.lock` and `.tack/pins.lock.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct SourcePins {
    pub(super) github: Vec<GithubPin>,
    pub(super) tarballs: Vec<TarballPin>,
}

/// The distinct GitHub and allowlisted tarball pins of `source/flake.lock` and
/// `source/.tack/pins.lock.json`, sorted and deduplicated. Missing lock files yield no pins.
pub(super) fn source_pins(source: &Path) -> anyhow::Result<SourcePins> {
    source_pins_for_groups(source, None)
}

/// Like [`source_pins`], optionally restricting Tack pins to ungrouped inputs plus inputs
/// belonging to `groups` (when `Some`). Omitted or undeclared Tack lock entries are skipped
/// whenever `.tack/pins.toml` is present and valid.
pub(super) fn source_pins_for_groups(
    source: &Path,
    groups: Option<&HashSet<String>>,
) -> anyhow::Result<SourcePins> {
    let mut github = BTreeMap::new();
    let mut tarballs = BTreeMap::new();
    collect_flake_lock(source, &mut github)?;
    collect_tack_lock(source, groups, &mut github, &mut tarballs)?;
    let total = github.len().saturating_add(tarballs.len());
    ensure!(
        total <= MAX_GITHUB_PINS,
        "lock files have {total} pinned source inputs, more than the {MAX_GITHUB_PINS} supported"
    );
    Ok(SourcePins {
        github: github
            .into_iter()
            .map(|((owner, repo, rev), nar_hash)| GithubPin {
                owner,
                repo,
                rev,
                nar_hash,
            })
            .collect(),
        tarballs: tarballs
            .into_iter()
            .map(|(url, nar_hash)| TarballPin { url, nar_hash })
            .collect(),
    })
}

fn collect_flake_lock(
    source: &Path,
    pins: &mut BTreeMap<(String, String, String), String>,
) -> anyhow::Result<()> {
    let path = source.join("flake.lock");
    let Some(text) = read_lock(&path)? else {
        return Ok(());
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
        let Some(pin) = github_pin(&node.key, locked)? else {
            continue;
        };
        insert_github_pin(pins, pin, "flake.lock")?;
    }
    Ok(())
}

fn collect_tack_lock(
    source: &Path,
    groups: Option<&HashSet<String>>,
    github: &mut BTreeMap<(String, String, String), String>,
    tarballs: &mut BTreeMap<String, String>,
) -> anyhow::Result<()> {
    let tack_dir = source.join(".tack");
    match tack_dir.symlink_metadata() {
        Ok(meta) => {
            ensure!(
                !meta.file_type().is_symlink(),
                "{} is a symbolic link, which is not followed",
                tack_dir.display()
            );
            if !meta.is_dir() {
                return Ok(());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| format!("could not inspect {}", tack_dir.display()));
        }
    }
    let path = tack_dir.join("pins.lock.json");
    let Some(text) = read_lock(&path)? else {
        return Ok(());
    };
    let config = read_lock(&tack_dir.join("pins.toml"))?
        .and_then(|toml_text| tack::parse_pins_toml(&toml_text).ok())
        .filter(|(_, problems)| problems.is_empty())
        .map(|(config, _)| config);
    let omitted: HashSet<&str> = config
        .as_ref()
        .map(|cfg| cfg.omit_inputs.iter().map(String::as_str).collect())
        .unwrap_or_default();
    let declared_groups: Option<BTreeMap<&str, Option<&str>>> = config.as_ref().map(|cfg| {
        cfg.inputs
            .iter()
            .map(|input| (input.name.as_str(), input.group.as_deref()))
            .collect()
    });
    let (lock, problems) = tack::parse_pins_lock(&text).map_err(|problem| {
        anyhow::anyhow!(
            "{} is not a supported tack lock file: {problem}",
            path.display()
        )
    })?;
    ensure!(
        problems.is_empty(),
        "{} has lock entries Tack cannot use: {}",
        path.display(),
        problems.join("; ")
    );
    for entry in &lock.entries {
        if omitted.contains(entry.name.as_str()) {
            continue;
        }
        if let Some(declared) = &declared_groups {
            let Some(&pin_group) = declared.get(entry.name.as_str()) else {
                continue;
            };
            if let (Some(allowed_groups), Some(group)) = (groups, pin_group)
                && !allowed_groups.contains(group)
            {
                continue;
            }
        }
        match entry.kind.as_deref() {
            Some("github") => {
                let pin = tack_github_pin(entry)?;
                insert_github_pin(github, pin, ".tack/pins.lock.json")?;
            }
            Some("tarball") => {
                let pin = tack_tarball_pin(entry)?;
                insert_tarball_pin(tarballs, pin)?;
            }
            Some(_) => continue,
            None => bail!(
                ".tack/pins.lock.json input {:?} has a locked reference without a type",
                entry.name
            ),
        }
    }
    Ok(())
}

fn insert_github_pin(
    pins: &mut BTreeMap<(String, String, String), String>,
    GithubPin {
        owner,
        repo,
        rev,
        nar_hash,
    }: GithubPin,
    origin: &str,
) -> anyhow::Result<()> {
    match pins.entry((owner, repo, rev)) {
        Entry::Vacant(entry) => {
            entry.insert(nar_hash);
        }
        Entry::Occupied(entry) => {
            let (owner, repo, rev) = entry.key();
            ensure!(
                *entry.get() == nar_hash,
                "{origin} locks {owner} {repo} at {rev} with two different hashes"
            );
        }
    }
    Ok(())
}

fn insert_tarball_pin(
    tarballs: &mut BTreeMap<String, String>,
    TarballPin { url, nar_hash }: TarballPin,
) -> anyhow::Result<()> {
    match tarballs.entry(url) {
        Entry::Vacant(entry) => {
            entry.insert(nar_hash);
        }
        Entry::Occupied(entry) => {
            let url = entry.key();
            ensure!(
                *entry.get() == nar_hash,
                ".tack/pins.lock.json locks {url} with two different hashes"
            );
        }
    }
    Ok(())
}

fn normalize_sha256_sri(nar_hash: &str) -> String {
    if nar_hash.ends_with('=') {
        nar_hash.to_owned()
    } else {
        format!("{nar_hash}=")
    }
}

fn tack_github_pin(entry: &tack::TackLockEntry) -> anyhow::Result<GithubPin> {
    let name = &entry.name;
    ensure!(
        entry.host.is_none(),
        ".tack/pins.lock.json input {name:?} is a GitHub input with a custom host"
    );
    ensure!(
        entry.url.is_none(),
        ".tack/pins.lock.json input {name:?} is a GitHub input with a URL"
    );
    ensure!(
        entry.ref_name.is_none(),
        ".tack/pins.lock.json input {name:?} is a GitHub input with a ref"
    );
    let owner = entry
        .owner
        .as_deref()
        .filter(|owner| valid_owner(owner))
        .with_context(|| {
            format!(".tack/pins.lock.json input {name:?} has no usable GitHub owner")
        })?;
    let repo = entry
        .repo
        .as_deref()
        .filter(|repo| valid_repo(repo))
        .with_context(|| {
            format!(".tack/pins.lock.json input {name:?} has no usable GitHub repository")
        })?;
    let rev = entry
        .rev
        .as_deref()
        .filter(|rev| valid_rev(rev))
        .with_context(|| {
            format!(
                ".tack/pins.lock.json input {name:?} is not locked to an exact 40-character commit"
            )
        })?;
    let nar_hash = entry
        .nar_hash
        .as_deref()
        .filter(|hash| valid_sha256_sri(hash))
        .with_context(|| {
            format!(".tack/pins.lock.json input {name:?} has no SRI SHA-256 narHash")
        })?;
    for attr in &entry.attrs {
        match attr.key.as_str() {
            "dir" => ensure!(
                valid_dir(&attr.value),
                ".tack/pins.lock.json input {name:?} has an unsafe directory"
            ),
            "treeHash" => ensure!(
                valid_rev(&attr.value),
                ".tack/pins.lock.json input {name:?} has an invalid tree hash"
            ),
            other => bail!(
                ".tack/pins.lock.json input {name:?} is a GitHub input with an unsupported \
                 attribute {other:?}"
            ),
        }
    }
    Ok(GithubPin {
        owner: owner.to_owned(),
        repo: repo.to_owned(),
        rev: rev.to_owned(),
        nar_hash: normalize_sha256_sri(nar_hash),
    })
}

fn tack_tarball_pin(entry: &tack::TackLockEntry) -> anyhow::Result<TarballPin> {
    let name = &entry.name;
    let url = entry
        .url
        .as_deref()
        .filter(|url| valid_tarball_url(url))
        .with_context(|| {
            format!(
                ".tack/pins.lock.json input {name:?} is a tarball input with an unsupported or \
                 unallowlisted URL"
            )
        })?;
    let nar_hash = entry
        .nar_hash
        .as_deref()
        .filter(|hash| valid_sha256_sri(hash))
        .with_context(|| {
            format!(".tack/pins.lock.json input {name:?} has no SRI SHA-256 narHash")
        })?;
    Ok(TarballPin {
        url: url.to_owned(),
        nar_hash: normalize_sha256_sri(nar_hash),
    })
}

/// Validates an HTTPS tarball URL on an allowlisted public host (matching `playpen_nix::TarballPin`).
fn valid_tarball_url(url: &str) -> bool {
    if url.len() > MAX_TARBALL_URL {
        return false;
    }
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    if rest
        .bytes()
        .any(|b| !b.is_ascii() || b.is_ascii_control() || b == b' ')
    {
        return false;
    }
    if rest.contains(['#', '\\', '"', '\'', '$', '`', ';', '|', '<', '>']) {
        return false;
    }
    let Some((authority, path_and_query)) = rest.split_once('/') else {
        return false;
    };
    let mut parts = authority.split(':');
    let Some(host) = parts.next() else {
        return false;
    };
    if parts.next().is_some_and(|port| port != "443") || parts.next().is_some() {
        return false;
    }
    let host = host.to_ascii_lowercase();
    if !ALLOWED_TARBALL_HOSTS.contains(&host.as_str()) {
        return false;
    }
    let (path, query) = match path_and_query.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (path_and_query, None),
    };
    if path.is_empty()
        || path.starts_with('/')
        || path.contains("//")
        || path
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
        || path.bytes().any(|b| {
            !matches!(
                b,
                b'A'..=b'Z'
                    | b'a'..=b'z'
                    | b'0'..=b'9'
                    | b'.'
                    | b'_'
                    | b'~'
                    | b'!'
                    | b'&'
                    | b'('
                    | b')'
                    | b'*'
                    | b'+'
                    | b','
                    | b':'
                    | b'@'
                    | b'/'
                    | b'-'
            )
        })
    {
        return false;
    }
    if let Some(query) = query {
        if query.is_empty()
            || query.bytes().any(|b| {
                !matches!(
                    b,
                    b'A'..=b'Z'
                        | b'a'..=b'z'
                        | b'0'..=b'9'
                        | b'.'
                        | b'_'
                        | b'~'
                        | b':'
                        | b'/'
                        | b'?'
                        | b'&'
                        | b'='
                        | b'+'
                        | b'-'
                )
            })
        {
            return false;
        }
    }
    true
}

#[cfg(test)]
fn github_pins(source: &Path) -> anyhow::Result<Vec<GithubPin>> {
    Ok(source_pins(source)?.github)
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
/// the file must be regular UTF-8 text of at most [`MAX_FLAKE_FILE`] bytes.
fn read_lock(path: &Path) -> anyhow::Result<Option<String>> {
    // `O_NONBLOCK` keeps a FIFO at the path from blocking the open; a regular file reads as usual.
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            bail!(
                "{} is a symbolic link, which is not followed",
                path.display()
            )
        }
        Err(error) => {
            return Err(error).with_context(|| format!("could not open {}", path.display()));
        }
    };
    let meta = file
        .metadata()
        .with_context(|| format!("could not inspect {}", path.display()))?;
    ensure!(meta.is_file(), "{} is not a regular file", path.display());
    let mut bytes = Vec::new();
    file.take(MAX_FLAKE_FILE as u64 + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("could not read {}", path.display()))?;
    ensure!(
        bytes.len() <= MAX_FLAKE_FILE,
        "{} is larger than {MAX_FLAKE_FILE} bytes",
        path.display()
    );
    String::from_utf8(bytes)
        .map(Some)
        .with_context(|| format!("{} is not UTF-8 text", path.display()))
}

/// A GitHub account name: one URL path segment that starts with a letter or digit.
fn valid_owner(value: &str) -> bool {
    value.len() <= 100
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && valid_segment(value)
}

/// A GitHub repository name: one URL path segment, which may start with `.` or `_`.
fn valid_repo(value: &str) -> bool {
    value.len() <= 100
        && value
            .as_bytes()
            .first()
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
    rev.len() == 40 && is_lower_hex(rev)
}

/// An SRI SHA-256 hash, such as `sha256-5AIVFLRcx8YAwbFTVPTs7YhwJH7JyHfAQsvXmpovcXI=`.
fn valid_sha256_sri(value: &str) -> bool {
    value.strip_prefix("sha256-").is_some_and(|encoded| {
        SRI_BASE64
            .decode(encoded)
            .is_ok_and(|hash| hash.len() == 32)
    })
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
        let (_temp, source) = tree(Some(&" ".repeat(MAX_FLAKE_FILE + 1)));
        let error = github_pins(&source).unwrap_err().to_string();
        assert!(
            error.contains(&format!("larger than {MAX_FLAKE_FILE} bytes")),
            "{error}"
        );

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
        assert!(error.contains("more than the 256"), "{error}");
    }

    #[test]
    fn tack_lock_respects_omit_inputs_stale_entries_and_group_filter() {
        let (_temp, source) = tree(None);
        fs::create_dir(source.join(".tack")).unwrap();
        let pins_toml = r#"
[omit_inputs]
names = ["omitted_pin"]

[inputs.core]
url = "github:org/core"

[inputs.omitted_pin]
url = "github:org/omitted"

[inputs.ci.builder]
url = "github:org/builder"

[inputs.desktop.niri]
url = "github:org/niri"
"#;
        let tack_lock = format!(
            r#"{{
              "core": {{ "type": "github", "owner": "org", "repo": "core", "rev": "{REV_A}", "narHash": "{HASH_A}" }},
              "omitted_pin": {{ "type": "github", "owner": "org", "repo": "omitted", "rev": "{REV_A}", "narHash": "{HASH_A}" }},
              "stale_pin": {{ "type": "github", "owner": "org", "repo": "stale", "rev": "{REV_A}", "narHash": "{HASH_A}" }},
              "builder": {{ "type": "github", "owner": "org", "repo": "builder", "rev": "{REV_B}", "narHash": "{HASH_B}" }},
              "niri": {{ "type": "github", "owner": "org", "repo": "niri", "rev": "{REV_B}", "narHash": "{HASH_B}" }}
            }}"#
        );
        fs::write(source.join(".tack/pins.toml"), pins_toml).unwrap();
        fs::write(source.join(".tack/pins.lock.json"), tack_lock).unwrap();

        // Without group filter: skips omitted_pin and stale_pin, keeps core + builder + niri.
        let all = source_pins(&source).unwrap();
        let repos: Vec<&str> = all.github.iter().map(|p| p.repo.as_str()).collect();
        assert_eq!(repos, ["builder", "core", "niri"]);

        // With group filter {"ci"}: keeps ungrouped core + ci group builder, skips desktop niri.
        let ci_only: HashSet<String> = ["ci".to_owned()].into_iter().collect();
        let filtered = source_pins_for_groups(&source, Some(&ci_only)).unwrap();
        let repos: Vec<&str> = filtered.github.iter().map(|p| p.repo.as_str()).collect();
        assert_eq!(repos, ["builder", "core"]);
    }

    #[test]
    fn tack_lock_extracts_github_and_tarball_pins_and_merges_with_flake_lock() {
        let flake_lock = lock(
            &[node(
                "fenix",
                &github("nix-community", "fenix", REV_A, HASH_A),
            )],
            r#""fenix": "fenix""#,
        );
        let (_temp, source) = tree(Some(&flake_lock));
        fs::create_dir(source.join(".tack")).unwrap();
        let tack_lock = format!(
            r#"{{
              "$declared": {{
                "fenix": "github:nix-community/fenix",
                "nixpkgs": "https://channels.nixos.org/nixpkgs-unstable/nixexprs.tar.zst"
              }},
              "fenix": {{
                "type": "github",
                "owner": "nix-community",
                "repo": "fenix",
                "rev": "{REV_A}",
                "narHash": "{HASH_A}",
                "lastModified": 1797864182,
                "public": true
              }},
              "other": {{
                "type": "github",
                "owner": "manic-systems",
                "repo": "tack",
                "rev": "{REV_B}",
                "narHash": "{HASH_B}",
                "signedBy": {{ "signer": "alice" }}
              }},
              "nixpkgs": {{
                "type": "tarball",
                "url": "https://releases.nixos.org/nixpkgs/nixpkgs-27.05/nixexprs.tar.zst?lastModified=1&rev={REV_B}",
                "rev": "{REV_B}",
                "narHash": "{HASH_B}",
                "lastModified": 1797493581
              }},
              "local": {{
                "type": "path",
                "path": "./vendor"
              }}
            }}"#
        );
        fs::write(source.join(".tack/pins.lock.json"), tack_lock).unwrap();

        let pins = source_pins(&source).unwrap();
        assert_eq!(pins.github.len(), 2);
        assert_eq!(pins.github[0].owner, "manic-systems");
        assert_eq!(pins.github[1].owner, "nix-community");
        assert_eq!(pins.tarballs.len(), 1);
        assert!(
            pins.tarballs[0]
                .url
                .starts_with("https://releases.nixos.org/")
        );
        assert_eq!(pins.tarballs[0].nar_hash, HASH_B);
    }

    #[test]
    fn tack_lock_refuses_symlinks_unallowlisted_tarballs_and_hash_conflicts() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        fs::create_dir(&source).unwrap();
        let outside = temp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, source.join(".tack")).unwrap();
        let err = source_pins(&source).unwrap_err().to_string();
        assert!(err.contains("symbolic link"), "{err}");

        let (_temp, source) = tree(None);
        fs::create_dir(source.join(".tack")).unwrap();
        fs::write(
            source.join(".tack/pins.lock.json"),
            format!(
                r#"{{"bad": {{"type": "tarball", "url": "https://evil.example/a.tar.gz", "narHash": "{HASH_A}"}}}}"#
            ),
        )
        .unwrap();
        let err = source_pins(&source).unwrap_err().to_string();
        assert!(err.contains("unallowlisted URL"), "{err}");

        let flake_lock = lock(
            &[node("a", &github("o", "r", REV_A, HASH_A))],
            r#""a": "a""#,
        );
        let (_temp, source) = tree(Some(&flake_lock));
        fs::create_dir(source.join(".tack")).unwrap();
        fs::write(
            source.join(".tack/pins.lock.json"),
            format!(
                r#"{{"a": {{"type": "github", "owner": "o", "repo": "r", "rev": "{REV_A}", "narHash": "{HASH_B}"}}}}"#
            ),
        )
        .unwrap();
        let err = source_pins(&source).unwrap_err().to_string();
        assert!(err.contains("two different hashes"), "{err}");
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
        assert!(!valid_sha256_sri(&format!("sha256-{}B", "A".repeat(42))));
        assert!(!valid_sha256_sri(&format!("sha256-{}==", "A".repeat(43))));
    }
}
