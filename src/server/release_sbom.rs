//! Exact Nix Release SBOMs (SPDX 2.3 & CycloneDX 1.5) and server-signed reproducibility
//! attestations (`agent-docs/nix-forge-ux-plan.md` §8.5).
//!
//! Generates exact software bills of materials directly from recorded `ClosureSnapshot` store
//! paths and reference graphs (zero heuristic scanning), and signs in-toto reproducibility
//! statements using Shelter's [`ServerSigner`] ed25519 key.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use sea_orm::FromQueryResult;
use serde_json::{Value as JsonValue, json};
use sha2::{Digest as _, Sha256};

use crate::AppState;
use crate::server::nix_diff::{self, ClosureSnapshot};
use crate::server::query::statement;
use crate::server::server_signing::ServerSigner;
use crate::server::storage::ProjectPath;
use crate::server::typeid::ProjectId;

/// SSHSIG namespace for Shelter release reproducibility attestations.
pub const ATTESTATION_NAMESPACE: &str = "shelter-reproducibility-attestation";

/// Summary of verified reproducibility checks attached to a published release.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseReproducibilitySummary {
    pub verified_count: i32,
    pub total_count: i32,
    pub all_reproducible: bool,
    pub attestation_name: String,
    pub key_fingerprint: String,
    pub checked_at: DateTime<Utc>,
}

/// One closure-backed output contributing to a release SBOM.
#[derive(Clone, Debug)]
pub(crate) struct SbomArtifact {
    pub attr: String,
    pub system: String,
    pub store_path: String,
    pub sha256: Option<String>,
    pub closure: ClosureSnapshot,
}

/// Verified reproducibility row for a release commit.
#[derive(Clone, Debug)]
pub(crate) struct VerifiedReproOutput {
    pub system: String,
    pub output_name: String,
    pub drv_path: String,
    pub store_path: Option<String>,
    pub status: String,
    pub checked_at: DateTime<Utc>,
}

fn release_stem(path: &ProjectPath, tag: &str) -> String {
    let name = path.name();
    let version = match tag.strip_prefix('v') {
        Some(rest) if rest.starts_with(|c: char| c.is_ascii_digit()) => rest,
        _ => tag,
    };
    format!("{name}-{}", version.replace('/', "-"))
}

pub(crate) fn spdx_filename(path: &ProjectPath, tag: &str) -> String {
    format!("{}.spdx.json", release_stem(path, tag))
}

pub(crate) fn cyclonedx_filename(path: &ProjectPath, tag: &str) -> String {
    format!("{}.cdx.json", release_stem(path, tag))
}

pub(crate) fn attestation_filename(path: &ProjectPath, tag: &str) -> String {
    format!("{}.repro-attestation.json", release_stem(path, tag))
}

fn spdx_id_for_store_path(store_path: &str) -> String {
    let hash = store_path
        .strip_prefix("/nix/store/")
        .and_then(|rest| rest.split('-').next())
        .unwrap_or("unknown");
    let clean: String = hash
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    format!("SPDXRef-nix-{clean}")
}

fn parse_store_name_version(store_path: &str) -> (String, Option<String>) {
    let (name, version) = nix_diff::split_drv_name(store_path);
    let ver = (!version.is_empty()).then(|| version.to_owned());
    (name.to_owned(), ver)
}

fn nix_purl(name: &str, version: Option<&str>, store_path: &str) -> String {
    let base = match version {
        Some(v) if !v.is_empty() => format!("pkg:nix/{name}@{v}"),
        _ => format!("pkg:nix/{name}"),
    };
    if let Some(hash) = store_path
        .strip_prefix("/nix/store/")
        .and_then(|rest| rest.get(..32))
    {
        format!("{base}?store_hash={hash}")
    } else {
        base
    }
}

/// Generates an exact **SPDX 2.3** JSON SBOM from recorded Nix runtime closures.
pub(crate) fn generate_spdx_json(
    project_path: &ProjectPath,
    tag: &str,
    commit_id: &str,
    created_at: DateTime<Utc>,
    artifacts: &[SbomArtifact],
) -> JsonValue {
    let mut packages: BTreeMap<String, JsonValue> = BTreeMap::new();
    let mut relationships: BTreeSet<(String, String, String)> = BTreeSet::new();
    let mut described: Vec<String> = Vec::new();

    for artifact in artifacts {
        let root_spdx_id = spdx_id_for_store_path(&artifact.store_path);
        if !described.contains(&root_spdx_id) {
            described.push(root_spdx_id.clone());
        }
        relationships.insert((
            "SPDXRef-DOCUMENT".to_owned(),
            "DESCRIBES".to_owned(),
            root_spdx_id,
        ));

        for entry in &artifact.closure.closure {
            let pkg_id = spdx_id_for_store_path(&entry.path);
            let (name, version) = parse_store_name_version(&entry.path);
            let purl = nix_purl(&name, version.as_deref(), &entry.path);
            packages.entry(pkg_id.clone()).or_insert_with(|| {
                let mut obj = json!({
                    "SPDXID": pkg_id,
                    "name": name,
                    "downloadLocation": "NOASSERTION",
                    "filesAnalyzed": false,
                    "comment": format!("Nix store path: {} (narSize={} bytes)", entry.path, entry.nar_size),
                    "externalRefs": [
                        {
                            "referenceCategory": "PACKAGE-MANAGER",
                            "referenceType": "purl",
                            "referenceLocator": purl,
                        }
                    ]
                });
                if let Some(v) = version {
                    obj["versionInfo"] = JsonValue::String(v);
                }
                if entry.path == artifact.store_path {
                    obj["comment"] = JsonValue::String(format!(
                        "Flake output packages.{}.{} — Nix store path: {} (narSize={} bytes)",
                        artifact.system, artifact.attr, entry.path, entry.nar_size
                    ));
                    if let Some(sha) = &artifact.sha256 {
                        obj["checksums"] = json!([
                            { "algorithm": "SHA256", "checksumValue": sha }
                        ]);
                    }
                }
                obj
            });

            for reference in &entry.references {
                let ref_id = spdx_id_for_store_path(reference);
                relationships.insert((pkg_id.clone(), "DEPENDS_ON".to_owned(), ref_id));
            }
        }
    }

    let rel_json: Vec<JsonValue> = relationships
        .into_iter()
        .map(|(a, kind, b)| {
            json!({
                "spdxElementId": a,
                "relationshipType": kind,
                "relatedSpdxElement": b,
            })
        })
        .collect();

    let ns_hash =
        hex::encode(&Sha256::digest(format!("{project_path}:{tag}:{commit_id}").as_bytes())[..8]);
    json!({
        "spdxVersion": "SPDX-2.3",
        "dataLicense": "CC0-1.0",
        "SPDXID": "SPDXRef-DOCUMENT",
        "name": format!("{project_path}@{tag}"),
        "documentNamespace": format!("https://shelter.local/spdx/{project_path}/{tag}/{ns_hash}"),
        "creationInfo": {
            "created": created_at.to_rfc3339(),
            "creators": ["Tool: Shelter Nix Forge"],
            "comment": format!("Exact Nix runtime closure SBOM for commit {commit_id}"),
        },
        "documentDescribes": described,
        "packages": packages.into_values().collect::<Vec<_>>(),
        "relationships": rel_json,
    })
}

/// Generates an exact **CycloneDX 1.5** JSON SBOM from recorded Nix runtime closures.
pub(crate) fn generate_cyclonedx_json(
    project_path: &ProjectPath,
    tag: &str,
    commit_id: &str,
    created_at: DateTime<Utc>,
    artifacts: &[SbomArtifact],
) -> JsonValue {
    let mut components: BTreeMap<String, JsonValue> = BTreeMap::new();
    let mut deps_map: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    for artifact in artifacts {
        for entry in &artifact.closure.closure {
            let (name, version) = parse_store_name_version(&entry.path);
            let purl = nix_purl(&name, version.as_deref(), &entry.path);
            components.entry(entry.path.clone()).or_insert_with(|| {
                let mut obj = json!({
                    "bom-ref": entry.path,
                    "type": "library",
                    "name": name,
                    "purl": purl,
                    "properties": [
                        { "name": "nix:store_path", "value": entry.path },
                        { "name": "nix:nar_size", "value": entry.nar_size.to_string() },
                    ]
                });
                if let Some(v) = version {
                    obj["version"] = JsonValue::String(v);
                }
                if entry.path == artifact.store_path {
                    if let Some(props) = obj.get_mut("properties").and_then(JsonValue::as_array_mut)
                    {
                        props.push(json!({ "name": "nix:flake_attr", "value": artifact.attr }));
                        props.push(json!({ "name": "nix:system", "value": artifact.system }));
                    }
                    if let Some(sha) = &artifact.sha256 {
                        obj["hashes"] = json!([
                            { "alg": "SHA-256", "content": sha }
                        ]);
                    }
                }
                obj
            });

            let dep_set = deps_map.entry(entry.path.clone()).or_default();
            for reference in &entry.references {
                dep_set.insert(reference.clone());
            }
        }
    }

    let dependencies: Vec<JsonValue> = deps_map
        .into_iter()
        .map(|(bom_ref, depends_on)| {
            json!({
                "ref": bom_ref,
                "dependsOn": depends_on.into_iter().collect::<Vec<_>>(),
            })
        })
        .collect();

    json!({
        "bomFormat": "CycloneDX",
        "specVersion": "1.5",
        "version": 1,
        "metadata": {
            "timestamp": created_at.to_rfc3339(),
            "tools": [
                { "vendor": "Shelter", "name": "shelter-server" }
            ],
            "component": {
                "type": "application",
                "name": project_path.as_str(),
                "version": tag,
                "properties": [
                    { "name": "shelter:commit_id", "value": commit_id },
                ]
            }
        },
        "components": components.into_values().collect::<Vec<_>>(),
        "dependencies": dependencies,
    })
}

/// Reads recorded reproducibility results for `(project_id, commit_id)` from SQLite.
pub(crate) async fn reproducibility_results_for_commit(
    state: &AppState,
    project_id: &ProjectId,
    commit_id: &str,
) -> Vec<VerifiedReproOutput> {
    #[derive(FromQueryResult)]
    struct Row {
        system: String,
        output_name: String,
        drv_path: String,
        store_path: Option<String>,
        status: String,
        checked_at: i64,
    }
    let rows = Row::find_by_statement(statement(
        "SELECT r.system, r.output_name, r.drv_path, r.store_path, r.status, r.checked_at
         FROM shelter_reproducibility_results r
         WHERE r.project_id = ? AND r.commit_id = ?
           AND r.id = (
               SELECT MAX(r2.id) FROM shelter_reproducibility_results r2
               WHERE r2.project_id = r.project_id AND r2.commit_id = r.commit_id
                 AND r2.system = r.system AND r2.output_name = r.output_name
           )
         ORDER BY r.system, r.output_name",
        [project_id.as_str().into(), commit_id.into()],
    ))
    .all(&state.db)
    .await
    .unwrap_or_default();

    rows.into_iter()
        .map(|r| VerifiedReproOutput {
            system: r.system,
            output_name: r.output_name,
            drv_path: r.drv_path,
            store_path: r.store_path,
            status: r.status,
            checked_at: DateTime::from_timestamp_millis(r.checked_at).unwrap_or_else(Utc::now),
        })
        .collect()
}

/// Summarizes verified reproducibility checks for a published release (returns `None` if no
/// passing reproducibility results exist for this release commit).
pub(crate) fn summarize_reproducibility(
    signer: &ServerSigner,
    project_path: &ProjectPath,
    tag: &str,
    rows: &[VerifiedReproOutput],
    expected_outputs: usize,
) -> Option<ReleaseReproducibilitySummary> {
    let verified: Vec<&VerifiedReproOutput> =
        rows.iter().filter(|r| r.status == "reproducible").collect();
    if verified.is_empty() {
        return None;
    }
    let total = expected_outputs.max(rows.len());
    let latest_checked = verified
        .iter()
        .map(|r| r.checked_at)
        .max()
        .unwrap_or_else(Utc::now);
    Some(ReleaseReproducibilitySummary {
        verified_count: verified.len() as i32,
        total_count: total as i32,
        all_reproducible: verified.len() >= total
            && rows.iter().all(|r| r.status == "reproducible"),
        attestation_name: attestation_filename(project_path, tag),
        key_fingerprint: signer.fingerprint(),
        checked_at: latest_checked,
    })
}

/// Builds and cryptographically signs an in-toto Statement v1 reproducibility attestation envelope
/// using Shelter's [`ServerSigner`].
pub(crate) fn build_signed_repro_attestation(
    signer: &ServerSigner,
    project_path: &ProjectPath,
    tag: &str,
    commit_id: &str,
    subjects: &[(String, String)],
    verified_outputs: &[VerifiedReproOutput],
) -> anyhow::Result<JsonValue> {
    let subject_json: Vec<JsonValue> = subjects
        .iter()
        .map(|(name, sha256)| {
            json!({
                "name": name,
                "digest": { "sha256": sha256 },
            })
        })
        .collect();

    let outputs_json: Vec<JsonValue> = verified_outputs
        .iter()
        .filter(|r| r.status == "reproducible")
        .map(|r| {
            json!({
                "system": r.system,
                "outputName": r.output_name,
                "drvPath": r.drv_path,
                "storePath": r.store_path,
                "status": r.status,
                "checkedAt": r.checked_at.to_rfc3339(),
            })
        })
        .collect();

    let statement = json!({
        "_type": "https://in-toto.io/Statement/v1",
        "subject": subject_json,
        "predicateType": "https://shelter.dev/attestation/reproducibility/v1",
        "predicate": {
            "project": project_path.as_str(),
            "tag": tag,
            "commitId": commit_id,
            "verifiedOutputs": outputs_json,
        }
    });
    let statement_json = serde_json::to_string(&statement)?;
    let signature = signer
        .sign_namespace(ATTESTATION_NAMESPACE, statement_json.as_bytes())
        .map_err(|err| anyhow::anyhow!("failed to sign attestation: {err}"))?;
    let public_key = signer
        .public_key_openssh()
        .map_err(|err| anyhow::anyhow!("failed to encode server public key: {err}"))?;

    Ok(json!({
        "format": "shelter-repro-attestation-v1",
        "namespace": ATTESTATION_NAMESPACE,
        "keyFingerprint": signer.fingerprint(),
        "publicKey": public_key,
        "signature": signature,
        "statementJson": statement_json,
        "statement": statement,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::nix_diff::ClosureEntry;
    use crate::server::server_signing::verify_namespace;

    fn sample_artifact() -> SbomArtifact {
        let root = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-myapp-1.2.3".to_owned();
        let dep = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-openssl-3.4.0".to_owned();
        SbomArtifact {
            attr: "default".to_owned(),
            system: "x86_64-linux".to_owned(),
            store_path: root.clone(),
            sha256: Some("deadbeef".repeat(8)),
            closure: ClosureSnapshot {
                version: 1,
                path: root.clone(),
                closure: vec![
                    ClosureEntry {
                        path: root,
                        nar_size: 4096,
                        references: vec![dep.clone()],
                    },
                    ClosureEntry {
                        path: dep,
                        nar_size: 8192,
                        references: vec![],
                    },
                ],
                selected: vec![],
            },
        }
    }

    #[test]
    fn generates_valid_spdx_and_cyclonedx_sboms_from_closures() {
        let path = ProjectPath::parse("alice/myapp").unwrap();
        let artifact = sample_artifact();
        let now = Utc::now();

        let spdx = generate_spdx_json(
            &path,
            "v1.2.3",
            "0123456789abcdef",
            now,
            &[artifact.clone()],
        );
        assert_eq!(spdx["spdxVersion"], "SPDX-2.3");
        assert_eq!(spdx["packages"].as_array().unwrap().len(), 2);
        let rels = spdx["relationships"].as_array().unwrap();
        assert!(rels.iter().any(|r| r["relationshipType"] == "DEPENDS_ON"));

        let cdx = generate_cyclonedx_json(&path, "v1.2.3", "0123456789abcdef", now, &[artifact]);
        assert_eq!(cdx["bomFormat"], "CycloneDX");
        assert_eq!(cdx["specVersion"], "1.5");
        assert_eq!(cdx["components"].as_array().unwrap().len(), 2);
        let deps = cdx["dependencies"].as_array().unwrap();
        assert!(
            deps.iter()
                .any(|d| d["dependsOn"].as_array().is_some_and(|a| a.len() == 1))
        );
    }

    #[test]
    fn signed_reproducibility_attestation_verifies_cryptographically() {
        let signer = ServerSigner::from_seed([42u8; 32]);
        let path = ProjectPath::parse("alice/myapp").unwrap();
        let verified = vec![VerifiedReproOutput {
            system: "x86_64-linux".into(),
            output_name: "default".into(),
            drv_path: "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-myapp-1.2.3.drv".into(),
            store_path: Some("/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-myapp-1.2.3".into()),
            status: "reproducible".into(),
            checked_at: Utc::now(),
        }];

        let envelope = build_signed_repro_attestation(
            &signer,
            &path,
            "v1.2.3",
            "0123456789abcdef",
            &[("default-x86_64-linux.nar".into(), "deadbeef".repeat(8))],
            &verified,
        )
        .unwrap();

        let pubkey = envelope["publicKey"].as_str().unwrap();
        let sig = envelope["signature"].as_str().unwrap();
        let payload = envelope["statementJson"].as_str().unwrap();

        assert!(verify_namespace(
            pubkey,
            ATTESTATION_NAMESPACE,
            payload.as_bytes(),
            sig
        ));
        assert!(!verify_namespace(
            pubkey,
            ATTESTATION_NAMESPACE,
            b"tampered",
            sig
        ));
    }
}
