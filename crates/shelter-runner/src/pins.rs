//! Validated source pin extraction for `shelter-runner`, delegating to [`shelter_proto::pins`].

use std::path::Path;

use shelter_proto::pins::{
    self as shared, ExtraFetchHost, GitPin, GitlabPin, ShelterPin, SourcehutPin,
};

use crate::backend::{SourcePin, TarballSourcePin};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtractedPins {
    pub github: Vec<SourcePin>,
    pub tarballs: Vec<TarballSourcePin>,
    pub git: Vec<GitPin>,
    pub gitlab: Vec<GitlabPin>,
    pub sourcehut: Vec<SourcehutPin>,
    pub shelter: Vec<ShelterPin>,
    /// Sentences about the inputs that the locks have, but that this can't fetch.
    pub unsupported: Vec<String>,
}

/// Extracts and validates deduplicated GitHub, tarball, Git, GitLab, and SourceHut pins from a
/// checkout root. Those of the server at `shelter_origin` are apart, as it sends their trees, and the
/// project may allow `extra_hosts`.
pub fn extract_pins(
    source: &Path,
    shelter_origin: Option<&str>,
    extra_hosts: &[ExtraFetchHost],
) -> anyhow::Result<ExtractedPins> {
    let extracted =
        shared::extract_source_pins_with_options(source, None, shelter_origin, extra_hosts)?;
    Ok(ExtractedPins {
        github: extracted
            .github
            .into_iter()
            .map(|p| SourcePin {
                owner: p.owner,
                repo: p.repo,
                rev: p.rev,
                nar_hash: p.nar_hash,
            })
            .collect(),
        tarballs: extracted
            .tarballs
            .into_iter()
            .map(|t| TarballSourcePin {
                url: t.url,
                nar_hash: t.nar_hash,
            })
            .collect(),
        git: extracted.git,
        gitlab: extracted.gitlab,
        sourcehut: extracted.sourcehut,
        shelter: extracted.shelter,
        unsupported: extracted.unsupported,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_flake_and_tack_pins_and_names_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let hash = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        let rev = "0123456789abcdef0123456789abcdef01234567";
        std::fs::write(
            dir.path().join("flake.lock"),
            serde_json::json!({
                "version": 7,
                "root": "root",
                "nodes": {
                    "root": { "inputs": { "nixpkgs": "nixpkgs" } },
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
                "good-tar": {
                    "type": "tarball",
                    "url": "https://releases.nixos.org/nixpkgs/nixpkgs-25.05/nixexprs.tar.xz",
                    "narHash": hash
                }
            })
            .to_string(),
        )
        .unwrap();

        let pins = extract_pins(dir.path(), None, &[]).unwrap();
        assert_eq!(pins.github.len(), 1);
        assert_eq!(pins.github[0].owner, "NixOS");
        assert_eq!(pins.tarballs.len(), 1);
        assert!(
            pins.tarballs[0]
                .url
                .starts_with("https://releases.nixos.org/")
        );

        // The log of the job names it.
        std::fs::write(
            dir.path().join(".tack/pins.lock.json"),
            serde_json::json!({
                "other-tar": {
                    "type": "tarball",
                    "url": "https://tar.example/payload.tar.gz",
                    "narHash": hash
                }
            })
            .to_string(),
        )
        .unwrap();
        let pins = extract_pins(dir.path(), None, &[]).unwrap();
        assert!(pins.tarballs.is_empty());
        assert!(pins.unsupported[0].contains("tar.example"), "{pins:?}");
    }
}
