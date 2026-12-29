//! What the evaluation of a flake gives: its outputs, how two of them differ, and which packages to build.

use std::collections::{BTreeMap, HashSet};

use anyhow::{Context as _, ensure};

use crate::server::ci_automation::{DEV_SHELLS, EFFECTS, PACKAGES, SCIP};
use crate::server::nix_diff::ClosureDiff;
use crate::server::nix_drv_diff::{DrvDiff, DrvGraph, DrvSnapshot};
use crate::server::nix_nixos_diff::{NixosHostDiff, NixosSummary};
use crate::server::nix_store;
use crate::server::text::truncated;

const MAX_OUTPUTS: usize = 1024;
/// The outputs of one derivation.
const MAX_DRV_OUTPUTS: usize = 64;
/// The JSON of all derivation diffs of one [`compare`].
const MAX_DRV_DIFF_BYTES: usize = 1 << 20;
const MAX_DESCRIPTION_BYTES: usize = 4096;
const MAX_OUTPUT_ERROR_BYTES: usize = 512;

#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EvalStatus {
    #[default]
    Complete,
    Partial,
}

#[treat::schema]
#[derive(Default)]
pub struct FlakeOutput {
    pub kind: String,
    pub system: Option<String>,
    pub name: String,
    pub derivation: Option<String>,
    /// Apps do not have a derivation; their evaluated program identifies the output.
    pub fingerprint: Option<String>,
    /// Per-output evaluation error when partial evaluation recorded a failure for this cell.
    pub error: Option<String>,
    /// Store path published to the project's binary cache for this exact commit, if built.
    pub cached_store_path: Option<String>,
    /// NAR size in bytes of the cached top-level output, if published.
    pub cached_nar_size: Option<i64>,
    /// Total runtime closure size in bytes, when a closure snapshot was recorded.
    pub closure_size: Option<i64>,
    /// Number of store paths in the runtime closure, when recorded.
    pub closure_paths: Option<i64>,
    /// Why the project's binary cache lacks it, when the last try to add it failed.
    pub cache_error: Option<String>,
}

#[treat::schema(rename_all = "snake_case")]
#[derive(Debug, PartialEq, Eq)]
pub enum Change {
    Added,
    Modified,
    Removed,
}

#[treat::schema]
pub struct FlakeChange {
    pub kind: String,
    pub system: Option<String>,
    pub name: String,
    pub change: Change,
    pub closure_diff: Option<ClosureDiff>,
    pub drv_diff: Option<DrvDiff>,
    /// Why there is no `drv_diff` although the derivation changed: another output has the same one,
    /// or there are too many.
    pub drv_diff_note: Option<String>,
}

/// What Nix did to evaluate a revision.
#[treat::schema]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EvalStats {
    pub allocated_bytes: i64,
    pub thunks: i64,
    pub function_calls: i64,
    pub duration_ms: Option<i64>,
    pub peak_rss_bytes: Option<i64>,
}

impl EvalStats {
    /// The stats a guest reported. The guest ran project code, so anything but counts that a browser
    /// can represent is dropped.
    fn from_guest(stats: &serde_json::Value) -> Option<Self> {
        const MAX: i64 = (1 << 53) - 1;
        let count = |name| {
            let count = stats.get(name)?.as_i64()?;
            (0..=MAX).contains(&count).then_some(count)
        };
        Some(Self {
            allocated_bytes: count("allocated_bytes")?,
            thunks: count("thunks")?,
            function_calls: count("function_calls")?,
            duration_ms: count("duration_ms"),
            peak_rss_bytes: count("peak_rss_bytes"),
        })
    }
}

/// What an evaluation gave, as `sandbox_jobs.manifest` has it.
#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct Manifest {
    pub(super) description: Option<String>,
    pub(super) eval_status: EvalStatus,
    pub(super) outputs: Vec<FlakeOutput>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) drvs: BTreeMap<String, DrvSnapshot>,
    /// The names and store paths of the outputs of each package and dev shell, by derivation. A path is
    /// `None` if Nix doesn't know it before the build.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) drv_outputs: BTreeMap<String, BTreeMap<String, Option<String>>>,
    /// What the outputs are built from, to explain a rebuild.
    #[serde(skip_serializing_if = "DrvGraph::is_empty")]
    pub(super) graph: DrvGraph,
    /// Bounded semantic NixOS summaries keyed by `nixosConfigurations.<host>` name.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) nixos_summaries: BTreeMap<String, NixosSummary>,
    /// Stored in `sandbox_jobs.eval_stats`, not in the manifest. `None` for a partial evaluation: it
    /// did less work, which would look like an improvement.
    #[serde(skip)]
    stats: Option<EvalStats>,
}

impl Manifest {
    /// The derivation, name and system of every package.
    pub(super) fn packages(&self) -> Vec<(String, String, String)> {
        let packages = self.outputs.iter().filter(|output| output.kind == PACKAGES);
        packages
            .filter_map(|output| {
                let derivation = output.derivation.clone()?;
                Some((derivation, output.name.clone(), output.system.clone()?))
            })
            .collect()
    }

    /// The store paths of all outputs of `derivation`, if the manifest says them.
    pub(super) fn outputs_of(&self, derivation: &str) -> Option<Vec<String>> {
        self.drv_outputs
            .get(derivation)?
            .values()
            .cloned()
            .collect()
    }

    /// The store path of `derivation` that stands for the package: `out`, or the first by name if it has
    /// none. `None` if the manifest doesn't say.
    pub(super) fn main_output(&self, derivation: &str) -> Option<&str> {
        self.main_output_name(derivation)?.1
    }

    /// The name of that output, too. Its path is `None` if Nix doesn't know it before the build.
    pub(super) fn main_output_name(&self, derivation: &str) -> Option<(&str, Option<&str>)> {
        let outputs = self.drv_outputs.get(derivation)?;
        let (name, path) = outputs
            .get_key_value("out")
            .or_else(|| outputs.first_key_value())?;
        Some((name, path.as_deref()))
    }

    /// Adds what the host measured of the evaluation.
    pub(super) fn set_cost(&mut self, duration_ms: Option<u64>, peak_rss_bytes: Option<u64>) {
        if let Some(stats) = &mut self.stats {
            stats.duration_ms = duration_ms.and_then(|ms| i64::try_from(ms).ok());
            stats.peak_rss_bytes = peak_rss_bytes.and_then(|bytes| i64::try_from(bytes).ok());
        }
    }

    /// The value of `sandbox_jobs.eval_stats`.
    pub(super) fn stats_json(&self) -> Option<String> {
        self.stats
            .and_then(|stats| serde_json::to_string(&stats).ok())
    }
}

/// The manifest that a guest printed.
#[derive(serde::Deserialize)]
struct GuestManifest {
    description: Option<String>,
    #[serde(default)]
    eval_status: EvalStatus,
    #[serde(default)]
    outputs: Vec<GuestOutput>,
    #[serde(default)]
    drvs: BTreeMap<String, DrvSnapshot>,
    #[serde(default)]
    drv_outputs: BTreeMap<String, BTreeMap<String, Option<String>>>,
    #[serde(default)]
    graph: DrvGraph,
    stats: Option<serde_json::Value>,
}

#[derive(serde::Deserialize)]
struct GuestOutput {
    kind: String,
    system: Option<String>,
    name: String,
    derivation: Option<String>,
    fingerprint: Option<String>,
    error: Option<String>,
    #[serde(rename = "nixosSummary")]
    nixos_summary: Option<NixosSummary>,
}

pub(super) fn decode_stored_manifest(json: &str) -> Result<Manifest, serde_json::Error> {
    serde_json::from_str(json)
}

/// Whether evaluating an output of `system`, or of all systems, failed. That fails a job, except for a
/// code index, which is an extra.
pub(super) fn has_eval_error(manifest: &Manifest, system: &str) -> bool {
    manifest.outputs.iter().any(|output| {
        output.error.is_some()
            && output.kind != SCIP
            && output.system.as_deref().is_none_or(|own| own == system)
    })
}

/// The derivations of the effects of `manifest` for `system`.
pub(super) fn effects_of<'a>(
    manifest: &'a Manifest,
    system: &'a str,
) -> impl Iterator<Item = &'a str> {
    manifest
        .outputs
        .iter()
        .filter(move |output| {
            output.kind == EFFECTS && output.system.as_deref().is_none_or(|own| own == system)
        })
        .filter_map(|output| output.derivation.as_deref())
}

pub(super) fn compute_nixos_diffs(before: &Manifest, after: &Manifest) -> Vec<NixosHostDiff> {
    let mut diffs = Vec::new();
    for (host, after_summary) in &after.nixos_summaries {
        let Some(before_summary) = before.nixos_summaries.get(host) else {
            continue;
        };
        let system = after
            .outputs
            .iter()
            .find(|o| o.kind == "nixosConfigurations" && o.name == *host)
            .and_then(|o| o.system.as_deref());
        if let Some(diff) = NixosHostDiff::between(host, system, before_summary, after_summary) {
            diffs.push(diff);
        }
    }
    diffs
}

fn output_key(output: &FlakeOutput) -> (&str, Option<&str>, &str) {
    (&output.kind, output.system.as_deref(), &output.name)
}

pub(crate) fn parse_manifest(bytes: &[u8]) -> anyhow::Result<Manifest> {
    let guest: GuestManifest =
        serde_json::from_slice(bytes).context("Invalid flake output manifest")?;
    let mut manifest = Manifest {
        description: guest.description,
        eval_status: guest.eval_status,
        drvs: guest.drvs,
        drv_outputs: guest.drv_outputs,
        graph: guest.graph,
        ..Manifest::default()
    };
    if guest.outputs.iter().any(|output| output.error.is_some()) {
        manifest.eval_status = EvalStatus::Partial;
    }
    if manifest.eval_status == EvalStatus::Complete {
        manifest.stats = guest.stats.as_ref().and_then(EvalStats::from_guest);
    }
    for output in guest.outputs {
        if output.kind == "nixosConfigurations"
            && let Some(summary) = output.nixos_summary
        {
            let host = output.name.clone();
            manifest.nixos_summaries.insert(host, summary);
        }
        // Nothing else of an output is the guest's to say.
        manifest.outputs.push(FlakeOutput {
            kind: output.kind,
            system: output.system,
            name: output.name,
            derivation: output.derivation,
            fingerprint: output.fingerprint,
            error: output.error,
            ..FlakeOutput::default()
        });
    }
    // Bound both the DOM size and the later argv. Never pass arbitrary guest strings as options.
    ensure!(
        manifest.outputs.len() <= MAX_OUTPUTS,
        "Flake exposes more than {MAX_OUTPUTS} outputs"
    );
    for output in &mut manifest.outputs {
        ensure!(
            output.kind.len() <= 64
                && output.name.len() <= 256
                && output.system.as_ref().is_none_or(|s| s.len() <= 64),
            "Invalid flake output name"
        );
        if let Some(error) = &mut output.error {
            let trimmed = error.trim();
            if trimmed.is_empty() {
                output.error = None;
            } else {
                *error = truncated(trimmed.to_owned(), MAX_OUTPUT_ERROR_BYTES);
            }
        }
        if output.error.is_some() {
            ensure!(
                output.derivation.is_none() && output.fingerprint.is_none(),
                "Errored flake output cannot also carry a derivation or fingerprint"
            );
        } else if let Some(drv) = output.derivation.as_deref() {
            ensure!(
                nix_store::is_drv_path(drv),
                "Invalid derivation path in flake output"
            );
        } else {
            ensure!(
                output.kind != PACKAGES,
                "Flake package has no derivation path"
            );
        }
    }
    ensure!(
        manifest
            .description
            .as_ref()
            .is_none_or(|s| s.len() <= MAX_DESCRIPTION_BYTES),
        "Flake description exceeds {MAX_DESCRIPTION_BYTES} bytes"
    );
    manifest
        .outputs
        .sort_unstable_by(|a, b| output_key(a).cmp(&output_key(b)));
    ensure!(
        !manifest
            .outputs
            .windows(2)
            .any(|pair| output_key(&pair[0]) == output_key(&pair[1])),
        "Duplicate flake output"
    );
    let named: HashSet<&str> = manifest
        .outputs
        .iter()
        .filter_map(|output| output.derivation.as_deref())
        .collect();
    manifest.drv_outputs.retain(|derivation, outputs| {
        named.contains(derivation.as_str())
            && (1..=MAX_DRV_OUTPUTS).contains(&outputs.len())
            && outputs.iter().all(|(name, path)| {
                name.len() <= 64 && path.as_deref().is_none_or(nix_store::is_store_path)
            })
    });
    manifest.drvs.retain(|path, _| nix_store::is_drv_path(path));
    if manifest.drvs.len() > 64 {
        manifest.drvs = manifest.drvs.into_iter().take(64).collect();
    }
    Ok(manifest)
}

/// Each output of `manifest` by its key, with its derivation (or fingerprint) as its identity.
pub(super) fn identities(
    manifest: &Manifest,
) -> BTreeMap<(&str, Option<&str>, &str), Option<&str>> {
    manifest
        .outputs
        .iter()
        .map(|o| {
            (
                output_key(o),
                o.derivation.as_deref().or(o.fingerprint.as_deref()),
            )
        })
        .collect()
}

pub(super) fn compare(old: &Manifest, new: &Manifest) -> Vec<FlakeChange> {
    let before = identities(old);
    let after = identities(new);
    let entry = |(kind, system, name): (&str, Option<&str>, &str), change| FlakeChange {
        kind: kind.to_owned(),
        system: system.map(str::to_owned),
        name: name.to_owned(),
        change,
        closure_diff: None,
        drv_diff: None,
        drv_diff_note: None,
    };
    // Many outputs can name the same derivation. Only the first one gets its diff.
    let mut diffs: BTreeMap<(&str, &str), String> = BTreeMap::new();
    let mut room = MAX_DRV_DIFF_BYTES;
    let mut result = Vec::new();
    for (&key, drv) in &after {
        match before.get(&key) {
            None => result.push(entry(key, Change::Added)),
            Some(previous) if previous != drv => {
                let mut change = entry(key, Change::Modified);
                if let (Some(old_drv), Some(new_drv)) = (*previous, *drv)
                    && let Some((a, b)) = old.drvs.get(old_drv).zip(new.drvs.get(new_drv))
                {
                    if let Some(note) = diffs.get(&(old_drv, new_drv)) {
                        change.drv_diff_note = Some(note.clone());
                    } else {
                        let diff = DrvDiff::between(a, b);
                        let size = serde_json::to_vec(&diff).map_or(usize::MAX, |json| json.len());
                        let note = if size <= room {
                            room -= size;
                            change.drv_diff = Some(diff);
                            let system = key.1.map(|system| format!(".{system}"));
                            let system = system.unwrap_or_default();
                            format!(
                                "The derivation changed as that of {}{system}.{}.",
                                key.0, key.2
                            )
                        } else {
                            let note =
                                "Too much changed to show how the derivation did.".to_owned();
                            change.drv_diff_note = Some(note.clone());
                            note
                        };
                        diffs.insert((old_drv, new_drv), note);
                    }
                }
                result.push(change);
            }
            Some(_) => (),
        }
    }
    result.extend(
        before
            .keys()
            .filter(|key| !after.contains_key(*key))
            .map(|&key| entry(key, Change::Removed)),
    );
    result
        .sort_unstable_by(|a, b| (&a.kind, &a.system, &a.name).cmp(&(&b.kind, &b.system, &b.name)));
    result
}

pub(super) fn packages_to_build<'a>(
    manifest: &'a Manifest,
    changes: Option<&[FlakeChange]>,
    target_system: &str,
    cache_dev_shells: bool,
) -> Vec<&'a str> {
    let changed: Option<HashSet<(&str, &str)>> = changes.map(|changes| {
        changes
            .iter()
            .filter(|change| {
                is_built(
                    &change.kind,
                    &change.name,
                    change.system.as_deref(),
                    target_system,
                    cache_dev_shells,
                ) && change.change != Change::Removed
            })
            .map(|change| (change.kind.as_str(), change.name.as_str()))
            .collect()
    });
    let mut packages: Vec<_> = manifest
        .outputs
        .iter()
        .filter(|output| {
            is_built(
                &output.kind,
                &output.name,
                output.system.as_deref(),
                target_system,
                cache_dev_shells,
            ) && changed
                .as_ref()
                .is_none_or(|names| names.contains(&(output.kind.as_str(), output.name.as_str())))
        })
        .filter_map(|output| output.derivation.as_deref())
        .collect();
    packages.sort_unstable();
    packages.dedup();
    packages
}

/// Whether CI builds the output `kind` for `target_system`.
fn is_built(
    kind: &str,
    name: &str,
    system: Option<&str>,
    target_system: &str,
    cache_dev_shells: bool,
) -> bool {
    system == Some(target_system)
        && (kind == PACKAGES || (cache_dev_shells && kind == DEV_SHELLS && name == "default"))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::server::ci_automation::BUILD_SYSTEM;

    pub(in crate::server) fn manifest(packages: &[(&str, &str, &str)]) -> Manifest {
        Manifest {
            stats: None,
            description: None,
            eval_status: EvalStatus::Complete,
            drv_outputs: BTreeMap::new(),
            drvs: BTreeMap::new(),
            graph: DrvGraph::default(),
            nixos_summaries: BTreeMap::new(),
            outputs: packages
                .iter()
                .map(|(system, name, derivation)| FlakeOutput {
                    kind: PACKAGES.into(),
                    system: Some((*system).into()),
                    name: (*name).into(),
                    derivation: Some((*derivation).into()),
                    fingerprint: None,
                    error: None,
                    cached_store_path: None,
                    cached_nar_size: None,
                    closure_size: None,
                    closure_paths: None,
                    cache_error: None,
                })
                .collect(),
        }
    }

    #[test]
    fn changes_use_derivation_identity_and_build_only_added_or_changed_local_packages() {
        let linux = BUILD_SYSTEM;
        let old = manifest(&[
            (linux, "tool", "old"),
            (linux, "stable", "same"),
            (linux, "removed", "gone"),
        ]);
        let new = manifest(&[
            (linux, "tool", "new"),
            (linux, "stable", "same"),
            (linux, "alias", "new"),
            ("aarch64-linux", "cross", "cross"),
        ]);
        let changes = compare(&old, &new);
        assert_eq!(
            changes
                .iter()
                .map(|change| (&*change.name, &change.change))
                .collect::<Vec<_>>(),
            vec![
                ("cross", &Change::Added),
                ("alias", &Change::Added),
                ("removed", &Change::Removed),
                ("tool", &Change::Modified),
            ]
        );
        assert_eq!(
            packages_to_build(&new, Some(&changes), BUILD_SYSTEM, false),
            ["new"]
        );
        assert_eq!(
            packages_to_build(&new, Some(&compare(&new, &new)), BUILD_SYSTEM, false),
            Vec::<&str>::new()
        );
        assert_eq!(
            packages_to_build(&new, None, BUILD_SYSTEM, false),
            ["new", "same"]
        );
        assert_eq!(
            packages_to_build(&new, Some(&changes), "aarch64-linux", false),
            ["cross"]
        );
    }

    #[test]
    fn caches_default_dev_shell_only_when_enabled() {
        let data = br#"{"description":null,"outputs":[
            {"kind":"packages","system":"x86_64-linux","name":"default",
             "derivation":"/nix/store/00000000000000000000000000000000-pkg.drv","fingerprint":null},
            {"kind":"devShells","system":"x86_64-linux","name":"default",
             "derivation":"/nix/store/11111111111111111111111111111111-shell.drv","fingerprint":null},
            {"kind":"devShells","system":"x86_64-linux","name":"extra",
             "derivation":"/nix/store/22222222222222222222222222222222-extra.drv","fingerprint":null}
        ]}"#;
        let manifest = parse_manifest(data).unwrap();
        assert_eq!(
            packages_to_build(&manifest, None, BUILD_SYSTEM, true),
            [
                "/nix/store/00000000000000000000000000000000-pkg.drv",
                "/nix/store/11111111111111111111111111111111-shell.drv",
            ]
        );
        assert_eq!(
            packages_to_build(&manifest, None, BUILD_SYSTEM, false),
            ["/nix/store/00000000000000000000000000000000-pkg.drv"]
        );
    }

    #[test]
    fn decodes_the_guest_manifest_with_nullable_fields() {
        let data = br#"{"description":null,"outputs":[
            {"kind":"packages","system":"x86_64-linux","name":"default",
             "derivation":"/nix/store/00000000000000000000000000000000-demo.drv","fingerprint":null},
            {"kind":"apps","system":"x86_64-linux","name":"default","derivation":null,
             "fingerprint":"/nix/store/00000000000000000000000000000000-demo/bin/demo"}
        ]}"#;
        let manifest = parse_manifest(data).unwrap();
        assert_eq!(
            packages_to_build(&manifest, None, BUILD_SYSTEM, false),
            ["/nix/store/00000000000000000000000000000000-demo.drv"]
        );
        assert_eq!(
            manifest.outputs[0].fingerprint.as_deref(),
            Some("/nix/store/00000000000000000000000000000000-demo/bin/demo")
        );
        assert_eq!(manifest.eval_status, EvalStatus::Complete);
    }

    #[test]
    fn parses_partial_failure_manifest_and_skips_errored_packages_from_builds() {
        let data = br#"{"description":"partial","eval_status":"partial","outputs":[
            {"kind":"packages","system":"x86_64-linux","name":"good",
             "derivation":"/nix/store/00000000000000000000000000000000-good.drv","fingerprint":null,"error":null},
            {"kind":"packages","system":"x86_64-linux","name":"broken",
             "derivation":null,"fingerprint":null,"error":"attribute missing foo"},
            {"kind":"checks","system":"aarch64-darwin","name":"*",
             "derivation":null,"fingerprint":null,"error":"darwin unavailable"}
        ]}"#;
        let parsed = parse_manifest(data).unwrap();
        assert_eq!(parsed.eval_status, EvalStatus::Partial);
        assert_eq!(parsed.outputs.len(), 3);
        assert_eq!(
            packages_to_build(&parsed, None, BUILD_SYSTEM, false),
            ["/nix/store/00000000000000000000000000000000-good.drv"]
        );
        let broken = parsed.outputs.iter().find(|o| o.name == "broken").unwrap();
        assert_eq!(broken.error.as_deref(), Some("attribute missing foo"));
        assert!(broken.derivation.is_none());
    }

    #[test]
    fn only_a_complete_evaluation_with_sound_counts_has_stats() {
        let stats = |stats: serde_json::Value, error: Option<&str>| {
            let manifest = serde_json::json!({
                "stats": stats,
                "outputs": [{ "kind": "checks", "system": BUILD_SYSTEM, "name": "a", "error": error }],
            });
            let manifest = parse_manifest(manifest.to_string().as_bytes()).unwrap();
            // The column holds them, so that the manifest does not depend on them.
            assert!(!serde_json::to_string(&manifest).unwrap().contains("thunks"));
            manifest.stats_json()
        };
        let good =
            serde_json::json!({ "allocated_bytes": 3, "thunks": 0, "function_calls": 1_i64 << 40 });
        let stored: EvalStats = serde_json::from_str(&stats(good.clone(), None).unwrap()).unwrap();
        assert_eq!(
            stored,
            EvalStats {
                allocated_bytes: 3,
                thunks: 0,
                function_calls: 1 << 40,
                duration_ms: None,
                peak_rss_bytes: None,
            }
        );
        assert_eq!(stats(good, Some("boom")), None);
        for bad in [
            serde_json::json!(null),
            serde_json::json!("x"),
            serde_json::json!({ "thunks": 1 }),
            serde_json::json!({ "allocated_bytes": -1, "thunks": 0, "function_calls": 0 }),
            serde_json::json!({ "allocated_bytes": 1_i64 << 53, "thunks": 0, "function_calls": 0 }),
            serde_json::json!({ "allocated_bytes": 1.5, "thunks": 0, "function_calls": 0 }),
        ] {
            assert_eq!(stats(bad.clone(), None), None, "{bad}");
        }
    }

    #[test]
    fn guest_output_cannot_inject_a_build_option_or_output_selector() {
        for path in [
            "--impure",
            "/nix/store/00000000000000000000000000000000-demo.drv^*",
            "/nix/store/00000000000000000000000000000000-../demo.drv",
        ] {
            let bytes = serde_json::to_vec(&manifest(&[(BUILD_SYSTEM, "invalid", path)])).unwrap();
            assert!(parse_manifest(&bytes).is_err(), "accepted {path}");
        }
    }

    #[test]
    fn compare_populates_drv_diff_from_manifest_snapshots() {
        let old_drv = "/nix/store/11111111111111111111111111111111-app-1.0.drv";
        let new_drv = "/nix/store/22222222222222222222222222222222-app-1.1.drv";
        let old_json = serde_json::json!({
            "description": null,
            "outputs": [{"kind":"packages","system":"x86_64-linux","name":"app","derivation":old_drv,"fingerprint":null}],
            "drvs": {
                old_drv: {
                    "drv_path": old_drv,
                    "name": "app-1.0",
                    "system": "x86_64-linux",
                    "builder": "/bin/sh",
                    "args": ["-e", "build.sh"],
                    "env": {"version": "1.0"},
                    "input_drvs": {},
                    "input_srcs": []
                }
            }
        });
        let new_json = serde_json::json!({
            "description": null,
            "outputs": [{"kind":"packages","system":"x86_64-linux","name":"app","derivation":new_drv,"fingerprint":null}],
            "drvs": {
                new_drv: {
                    "drv_path": new_drv,
                    "name": "app-1.1",
                    "system": "x86_64-linux",
                    "builder": "/bin/sh",
                    "args": ["-e", "build.sh"],
                    "env": {"version": "1.1"},
                    "input_drvs": {},
                    "input_srcs": []
                }
            }
        });
        let old = parse_manifest(&serde_json::to_vec(&old_json).unwrap()).unwrap();
        let new = parse_manifest(&serde_json::to_vec(&new_json).unwrap()).unwrap();
        let changes = compare(&old, &new);
        assert_eq!(changes.len(), 1);
        let diff = changes[0].drv_diff.as_ref().expect("expected drv_diff");
        assert_eq!(diff.env_changes.len(), 1);
        assert_eq!(diff.env_changes[0].key, "version");
        assert_eq!(diff.env_changes[0].old_value.as_deref(), Some("1.0"));
        assert_eq!(diff.env_changes[0].new_value.as_deref(), Some("1.1"));

        // A job stores the changes and the Flake page reads them back.
        let stored = serde_json::to_string(&changes).unwrap();
        let read = serde_json::from_str::<Vec<FlakeChange>>(&stored).unwrap();
        assert_eq!(serde_json::to_string(&read).unwrap(), stored);
        assert_eq!(read[0].drv_diff.as_ref().unwrap().env_changes.len(), 1);
    }

    pub(in crate::server) fn hash_of(name: &str) -> String {
        let hash = blake3::hash(name.as_bytes()).to_hex();
        hash[..32].replace('e', "0")
    }

    pub(in crate::server) fn path_of(name: &str) -> String {
        format!("/nix/store/{}-{name}", hash_of(name))
    }

    #[test]
    fn outputs_with_the_same_derivation_share_one_diff() {
        let snapshot = |drv: &str| DrvSnapshot {
            drv_path: drv.to_owned(),
            env: (0..64).map(|n| (n.to_string(), drv.repeat(8))).collect(),
            ..Default::default()
        };
        let flake = |version: &str, derivations: usize| {
            let mut result = Manifest::default();
            for at in 0..1024 {
                let drv = path_of(&format!("{version}-{}.drv", at % derivations));
                let outputs = manifest(&[(BUILD_SYSTEM, &format!("app{at:04}"), &drv)]).outputs;
                result.outputs.extend(outputs);
                result.drvs.insert(drv.clone(), snapshot(&drv));
            }
            result
        };
        let changes = compare(&flake("old", 1), &flake("new", 1));
        assert_eq!(changes.len(), 1024);
        assert!(changes[0].drv_diff.is_some() && changes[0].drv_diff_note.is_none());
        for change in &changes[1..] {
            assert!(change.drv_diff.is_none());
            let note = change.drv_diff_note.as_deref().unwrap();
            assert!(note.contains("packages.x86_64-linux.app0000"), "{note}");
        }
        // Too many different ones.
        let changes = compare(&flake("old", 1024), &flake("new", 1024));
        let shown = changes.iter().filter(|change| change.drv_diff.is_some());
        assert!((1..1024).contains(&shown.count()));
        let stored = serde_json::to_string(&changes).unwrap();
        assert!(stored.len() < 2 * MAX_DRV_DIFF_BYTES, "{}", stored.len());
        assert_eq!(
            serde_json::from_str::<Vec<FlakeChange>>(&stored)
                .unwrap()
                .len(),
            1024
        );
    }
}
