//! Validated source pin extraction for `shelter-server`, delegating to [`shelter_proto::pins`]
//! so the server and remote `shelter-runner` enforce identical lockfile rules.

// The dependency fetch runs only in the Linux x86_64/aarch64 sandbox; elsewhere nothing reads this.
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use std::collections::HashSet;
use std::path::Path;

use playpen_nix::{GitPin, GithubPin, GitlabPin, SourcehutPin, TarballPin};
use shelter_proto::pins::{self as shared, ExtraFetchHost, ShelterPin};

/// Validated, deduplicated source pins extracted from `flake.lock` and `.tack/pins.lock.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct SourcePins {
    pub(super) github: Vec<GithubPin>,
    pub(super) tarballs: Vec<TarballPin>,
    pub(super) git: Vec<GitPin>,
    pub(super) gitlab: Vec<GitlabPin>,
    pub(super) sourcehut: Vec<SourcehutPin>,
    pub(super) shelter: Vec<ShelterPin>,
}

/// The distinct GitHub, allowlisted tarball, public Git/GitLab/SourceHut, and (when
/// `shelter_origin` is set) Shelter pins of `source/flake.lock` and `source/.tack/pins.lock.json`,
/// sorted and deduplicated.
#[allow(dead_code)]
pub(super) fn source_pins(source: &Path) -> anyhow::Result<SourcePins> {
    source_pins_with_options(source, None, None, &[])
}

/// Like [`source_pins`], also extracting Shelter-hosted Git pins matching `shelter_origin` and
/// allowing project-configured `extra_hosts`.
pub(super) fn source_pins_for_origin(
    source: &Path,
    shelter_origin: Option<&str>,
    extra_hosts: &[ExtraFetchHost],
) -> anyhow::Result<SourcePins> {
    source_pins_with_options(source, None, shelter_origin, extra_hosts)
}

/// Like [`source_pins`], optionally restricting Tack pins to ungrouped inputs plus inputs
/// belonging to `groups` (when `Some`).
#[allow(dead_code)]
pub(super) fn source_pins_with_origin(
    source: &Path,
    groups: Option<&HashSet<String>>,
    shelter_origin: Option<&str>,
) -> anyhow::Result<SourcePins> {
    source_pins_with_options(source, groups, shelter_origin, &[])
}

/// Full pin extraction entry point with optional Tack group filtering, Shelter origin, and
/// project-configured extra fetch hosts.
pub(super) fn source_pins_with_options(
    source: &Path,
    groups: Option<&HashSet<String>>,
    shelter_origin: Option<&str>,
    extra_hosts: &[ExtraFetchHost],
) -> anyhow::Result<SourcePins> {
    let extracted =
        shared::extract_source_pins_with_options(source, groups, shelter_origin, extra_hosts)?;
    Ok(SourcePins {
        github: extracted
            .github
            .into_iter()
            .map(|p| GithubPin {
                owner: p.owner,
                repo: p.repo,
                rev: p.rev,
                nar_hash: p.nar_hash,
            })
            .collect(),
        tarballs: extracted
            .tarballs
            .into_iter()
            .map(|t| TarballPin {
                url: t.url,
                nar_hash: t.nar_hash,
            })
            .collect(),
        git: extracted
            .git
            .into_iter()
            .map(|g| GitPin {
                url: g.url,
                rev: g.rev,
                nar_hash: g.nar_hash,
                ref_name: g.ref_name,
            })
            .collect(),
        gitlab: extracted
            .gitlab
            .into_iter()
            .map(|g| GitlabPin {
                host: g.host,
                owner: g.owner,
                repo: g.repo,
                rev: g.rev,
                nar_hash: g.nar_hash,
            })
            .collect(),
        sourcehut: extracted
            .sourcehut
            .into_iter()
            .map(|s| SourcehutPin {
                host: s.host,
                owner: s.owner,
                repo: s.repo,
                rev: s.rev,
                nar_hash: s.nar_hash,
            })
            .collect(),
        shelter: extracted.shelter,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    use shelter_proto::pins::{MAX_LOCK_FILE_BYTES, MAX_SOURCE_PINS, valid_sha256_sri};

    const REV_A: &str = "c9fe7d12cd78d1adcd12dd15e24432dde5b155a0";
    const REV_B: &str = "f4a03c008967841f2a0b3cb7c436fc6fc31671f6";
    const HASH_A: &str = "sha256-5AIVFLRcx8YAwbFTVPTs7YhwJH7JyHfAQsvXmpovcXI=";
    const HASH_B: &str = "sha256-ziZn2PvCJE5JEEpqTdxXwJpPB+L3YqoCpTAMCzyaP3U=";

    fn github_pins(source: &Path) -> anyhow::Result<Vec<GithubPin>> {
        Ok(source_pins(source)?.github)
    }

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
        let (_temp, source) = tree(Some(&" ".repeat(MAX_LOCK_FILE_BYTES + 1)));
        let error = github_pins(&source).unwrap_err().to_string();
        assert!(
            error.contains(&format!("larger than {MAX_LOCK_FILE_BYTES} bytes")),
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
        for index in 0..=MAX_SOURCE_PINS {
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

        let all = source_pins(&source).unwrap();
        let repos: Vec<&str> = all.github.iter().map(|p| p.repo.as_str()).collect();
        assert_eq!(repos, ["builder", "core", "niri"]);

        let ci_only: HashSet<String> = ["ci".to_owned()].into_iter().collect();
        let filtered = source_pins_with_origin(&source, Some(&ci_only), None).unwrap();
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
        assert!(valid_sha256_sri(HASH_A.trim_end_matches('=')));
        assert!(!valid_sha256_sri(&format!("{HASH_A}=")));
        assert!(!valid_sha256_sri("sha256-"));
        assert!(!valid_sha256_sri(&format!("sha512-{}", &HASH_A[7..])));
        assert!(!valid_sha256_sri(&format!("sha256-{}", "A".repeat(44))));
        assert!(valid_sha256_sri(&format!("sha256-{}", "A".repeat(43))));
        assert!(!valid_sha256_sri(&format!("sha256-{}B", "A".repeat(42))));
        assert!(!valid_sha256_sri(&format!("sha256-{}==", "A".repeat(43))));
    }
}
