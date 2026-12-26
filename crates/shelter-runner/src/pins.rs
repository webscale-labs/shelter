//! Validated source pin extraction from `flake.lock` and `.tack/pins.lock.json`.
//!
//! Only exact, immutable GitHub pins (40-hex commit + sha256 SRI hash) and allowlisted HTTPS
//! tarball pins (exact HTTPS URL + sha256 SRI hash) are extracted for the sandbox's network fetch
//! VM, matching Shelter's host-side policy.

use std::collections::{BTreeMap, HashSet};
use std::io::Read as _;
use std::path::Path;

use anyhow::{Context as _, ensure};
use base64::Engine as _;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use serde::Deserialize;
use shelter_proto::ids::is_lower_hex;

use crate::backend::{SourcePin, TarballSourcePin};

const MAX_LOCK_FILE_BYTES: u64 = 2 << 20;
const MAX_TOTAL_PINS: usize = 256;
const MAX_TARBALL_URL: usize = 2048;

const SRI_BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

const ALLOWED_TARBALL_HOSTS: &[&str] = &[
    "releases.nixos.org",
    "channels.nixos.org",
    "github.com",
    "codeload.github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtractedPins {
    pub github: Vec<SourcePin>,
    pub tarballs: Vec<TarballSourcePin>,
}

/// Extracts and validates deduplicated GitHub and allowlisted tarball pins from a checkout root.
pub fn extract_pins(source: &Path) -> anyhow::Result<ExtractedPins> {
    let mut github: BTreeMap<(String, String, String), String> = BTreeMap::new();
    let mut tarballs: BTreeMap<String, String> = BTreeMap::new();

    collect_flake_lock(source, &mut github)?;
    collect_tack_lock(source, &mut github, &mut tarballs)?;

    let total = github.len().saturating_add(tarballs.len());
    ensure!(
        total <= MAX_TOTAL_PINS,
        "lock files declare {total} source pins, exceeding limit of {MAX_TOTAL_PINS}"
    );

    Ok(ExtractedPins {
        github: github
            .into_iter()
            .map(|((owner, repo, rev), nar_hash)| SourcePin {
                owner,
                repo,
                rev,
                nar_hash,
            })
            .collect(),
        tarballs: tarballs
            .into_iter()
            .map(|(url, nar_hash)| TarballSourcePin { url, nar_hash })
            .collect(),
    })
}

fn read_regular_text(path: &Path) -> anyhow::Result<Option<String>> {
    let meta = match path.symlink_metadata() {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("inspect {}", path.display())),
    };
    ensure!(
        meta.is_file() && !meta.file_type().is_symlink(),
        "{} must be a regular file",
        path.display()
    );
    ensure!(
        meta.len() <= MAX_LOCK_FILE_BYTES,
        "{} exceeds {} bytes",
        path.display(),
        MAX_LOCK_FILE_BYTES
    );
    let mut buf = String::new();
    std::fs::File::open(path)?
        .take(MAX_LOCK_FILE_BYTES + 1)
        .read_to_string(&mut buf)?;
    Ok(Some(buf))
}

#[derive(Deserialize)]
struct RawFlakeLock {
    version: u64,
    #[serde(default)]
    root: String,
    #[serde(default)]
    nodes: BTreeMap<String, RawFlakeNode>,
}

#[derive(Deserialize)]
struct RawFlakeNode {
    #[serde(default)]
    locked: Option<RawLockedRef>,
}

#[derive(Deserialize)]
struct RawLockedRef {
    #[serde(rename = "type")]
    kind: Option<String>,
    owner: Option<String>,
    repo: Option<String>,
    rev: Option<String>,
    #[serde(rename = "narHash")]
    nar_hash: Option<String>,
    host: Option<String>,
    dir: Option<String>,
}

fn collect_flake_lock(
    source: &Path,
    github: &mut BTreeMap<(String, String, String), String>,
) -> anyhow::Result<()> {
    let path = source.join("flake.lock");
    let Some(text) = read_regular_text(&path)? else {
        return Ok(());
    };
    let lock: RawFlakeLock =
        serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    ensure!(
        (5..=7).contains(&lock.version),
        "unsupported flake.lock version {}",
        lock.version
    );
    for (key, node) in lock.nodes {
        if key == lock.root {
            continue;
        }
        let Some(locked) = node.locked else { continue };
        if locked.kind.as_deref() != Some("github") {
            continue;
        }
        if locked.host.is_some() || locked.dir.is_some() {
            continue;
        }
        let (Some(owner), Some(repo), Some(rev), Some(nar_hash)) =
            (locked.owner, locked.repo, locked.rev, locked.nar_hash)
        else {
            continue;
        };
        if !valid_owner(&owner) || !valid_repo(&repo) || !valid_rev(&rev) || !valid_sri(&nar_hash) {
            continue;
        }
        let nar_hash = normalize_sri(&nar_hash);
        insert_github(github, owner, repo, rev, nar_hash)?;
    }
    Ok(())
}

#[derive(Deserialize)]
struct RawTackConfig {
    #[serde(default)]
    omit_inputs: Vec<String>,
}

#[derive(Deserialize)]
struct RawTackLock {
    #[serde(default)]
    pins: BTreeMap<String, RawTackPin>,
}

#[derive(Deserialize)]
struct RawTackPin {
    #[serde(rename = "type")]
    kind: Option<String>,
    owner: Option<String>,
    repo: Option<String>,
    rev: Option<String>,
    url: Option<String>,
    #[serde(rename = "narHash")]
    nar_hash: Option<String>,
    host: Option<String>,
}

fn collect_tack_lock(
    source: &Path,
    github: &mut BTreeMap<(String, String, String), String>,
    tarballs: &mut BTreeMap<String, String>,
) -> anyhow::Result<()> {
    let tack_dir = source.join(".tack");
    match tack_dir.symlink_metadata() {
        Ok(meta) => {
            ensure!(!meta.file_type().is_symlink(), ".tack cannot be a symlink");
            if !meta.is_dir() {
                return Ok(());
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    }
    let Some(lock_text) = read_regular_text(&tack_dir.join("pins.lock.json"))? else {
        return Ok(());
    };
    let omitted: HashSet<String> = read_regular_text(&tack_dir.join("pins.toml"))?
        .and_then(|t| toml::from_str::<RawTackConfig>(&t).ok())
        .map(|cfg| cfg.omit_inputs.into_iter().collect())
        .unwrap_or_default();

    let lock: RawTackLock = serde_json::from_str(&lock_text)
        .context("parse .tack/pins.lock.json")?;
    for (name, pin) in lock.pins {
        if omitted.contains(&name) {
            continue;
        }
        match pin.kind.as_deref() {
            Some("github") => {
                if pin.host.is_some() || pin.url.is_some() {
                    continue;
                }
                let (Some(owner), Some(repo), Some(rev), Some(nar_hash)) =
                    (pin.owner, pin.repo, pin.rev, pin.nar_hash)
                else {
                    continue;
                };
                if valid_owner(&owner)
                    && valid_repo(&repo)
                    && valid_rev(&rev)
                    && valid_sri(&nar_hash)
                {
                    insert_github(github, owner, repo, rev, normalize_sri(&nar_hash))?;
                }
            }
            Some("tarball") => {
                let (Some(url), Some(nar_hash)) = (pin.url, pin.nar_hash) else {
                    continue;
                };
                if valid_tarball_url(&url) && valid_sri(&nar_hash) {
                    insert_tarball(tarballs, url, normalize_sri(&nar_hash))?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn insert_github(
    map: &mut BTreeMap<(String, String, String), String>,
    owner: String,
    repo: String,
    rev: String,
    nar_hash: String,
) -> anyhow::Result<()> {
    if let Some(prev) = map.get(&(owner.clone(), repo.clone(), rev.clone())) {
        ensure!(
            prev == &nar_hash,
            "conflicting narHash for github:{owner}/{repo}/{rev}"
        );
    } else {
        map.insert((owner, repo, rev), nar_hash);
    }
    Ok(())
}

fn insert_tarball(
    map: &mut BTreeMap<String, String>,
    url: String,
    nar_hash: String,
) -> anyhow::Result<()> {
    if let Some(prev) = map.get(&url) {
        ensure!(prev == &nar_hash, "conflicting narHash for tarball {url}");
    } else {
        map.insert(url, nar_hash);
    }
    Ok(())
}

fn valid_owner(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn valid_repo(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 100
        && s != "."
        && s != ".."
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn valid_rev(s: &str) -> bool {
    s.len() == 40 && is_lower_hex(s)
}

fn valid_sri(s: &str) -> bool {
    let Some(b64) = s.strip_prefix("sha256-") else {
        return false;
    };
    SRI_BASE64
        .decode(b64)
        .is_ok_and(|bytes| bytes.len() == 32)
}

fn normalize_sri(s: &str) -> String {
    if s.ends_with('=') {
        s.to_owned()
    } else {
        format!("{s}=")
    }
}

fn valid_tarball_url(url: &str) -> bool {
    if url.len() > MAX_TARBALL_URL {
        return false;
    }
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let Some((host, path)) = rest.split_once('/') else {
        return false;
    };
    if host.contains('@') || host.contains(':') || path.is_empty() {
        return false;
    }
    if url
        .bytes()
        .any(|b| b.is_ascii_control() || b.is_ascii_whitespace() || b == b'#')
    {
        return false;
    }
    ALLOWED_TARBALL_HOSTS.contains(&host)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_flake_and_tack_pins_and_filters_disallowed_tarballs() {
        let dir = tempfile::tempdir().unwrap();
        let hash = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        let rev = "0123456789abcdef0123456789abcdef01234567";
        std::fs::write(
            dir.path().join("flake.lock"),
            serde_json::json!({
                "version": 7,
                "root": "root",
                "nodes": {
                    "root": {},
                    "nixpkgs": {
                        "locked": {
                            "type": "github",
                            "owner": "NixOS",
                            "repo": "nixpkgs",
                            "rev": rev,
                            "narHash": hash
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::create_dir(dir.path().join(".tack")).unwrap();
        std::fs::write(
            dir.path().join(".tack/pins.lock.json"),
            serde_json::json!({
                "pins": {
                    "good-tar": {
                        "type": "tarball",
                        "url": "https://releases.nixos.org/nixpkgs/nixpkgs-25.05/nixexprs.tar.xz",
                        "narHash": hash
                    },
                    "evil-tar": {
                        "type": "tarball",
                        "url": "https://evil.example/payload.tar.gz",
                        "narHash": hash
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let pins = extract_pins(dir.path()).unwrap();
        assert_eq!(pins.github.len(), 1);
        assert_eq!(pins.github[0].owner, "NixOS");
        assert_eq!(pins.tarballs.len(), 1);
        assert!(pins.tarballs[0].url.starts_with("https://releases.nixos.org/"));
    }
}
