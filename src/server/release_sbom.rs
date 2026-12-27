//! SBOMs of releases (SPDX 2.3 and CycloneDX 1.5) and server-signed reproducibility attestations
//! (`agent-docs/releases.md`).
//!
//! An SBOM lists every store path of the runtime closure of each package that a release pins, as
//! CI recorded it when it built the package; nothing is guessed by scanning files. It is written
//! once, when the release is published, and stored beside the source archive. A release whose
//! closures aren't recorded completely gets none, with the reason, rather than one with gaps.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use chrono::{DateTime, SecondsFormat, Utc};
use sea_orm::{DatabaseConnection, FromQueryResult};
use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json};
use sha2::{Digest as _, Sha256};
use shelter_proto::runner::ReproOutput;

use crate::server::error::{ApiError, ApiResult};
use crate::server::nix_diff::{self, ClosureSnapshot};
use crate::server::nix_drv_diff::DrvSnapshot;
use crate::server::query::statement;
use crate::server::server_signing::ServerSigner;
use crate::server::storage::ProjectPath;
use crate::server::typeid::ProjectId;

/// SSHSIG namespace for Shelter release reproducibility attestations.
pub const ATTESTATION_NAMESPACE: &str = "shelter-reproducibility-attestation";

/// How many of a release's packages were rebuilt with the same result.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseReproducibilitySummary {
    /// Packages of the release whose newest rebuild gave the same bytes.
    pub verified_count: i32,
    /// All packages of the release.
    pub total_count: i32,
    pub all_reproducible: bool,
    pub attestation_name: String,
    pub key_fingerprint: String,
    pub checked_at: DateTime<Utc>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SbomFormat {
    Spdx,
    Cyclonedx,
}

impl SbomFormat {
    pub(crate) const ALL: [Self; 2] = [Self::Spdx, Self::Cyclonedx];

    pub(crate) fn filename(self, path: &ProjectPath, tag: &str) -> String {
        let extension = match self {
            Self::Spdx => "spdx.json",
            Self::Cyclonedx => "cdx.json",
        };
        format!("{}.{extension}", release_stem(path, tag))
    }

    pub(crate) fn content_type(self) -> &'static str {
        match self {
            Self::Spdx => "application/spdx+json",
            Self::Cyclonedx => "application/vnd.cyclonedx+json",
        }
    }
}

/// What publishing recorded about a release's SBOMs (`releases.sboms`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReleaseSboms {
    /// The stored documents.
    Files(Vec<SbomFile>),
    /// The release has none, for this reason.
    Missing(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SbomFile {
    pub format: SbomFormat,
    pub sha256: String,
    pub size: i64,
}

impl ReleaseSboms {
    pub(crate) fn file(&self, format: SbomFormat) -> Option<&SbomFile> {
        match self {
            Self::Files(files) => files.iter().find(|file| file.format == format),
            Self::Missing(_) => None,
        }
    }
}

/// A package that a release pins, with its closure.
#[derive(Clone, Debug)]
pub(crate) struct SbomArtifact {
    pub attr: String,
    pub system: String,
    pub sha256: String,
    /// Complete: see [`complete_closure`].
    pub closure: ClosureSnapshot,
    /// The derivation that built it, if its contents were recorded.
    pub derivation: Option<DrvSnapshot>,
}

/// The project, tag, and commit that a document is about.
#[derive(Clone, Copy)]
pub(crate) struct Subject<'a> {
    /// Of the server, for IDs that must be unique in the world.
    pub origin: &'a str,
    pub path: &'a ProjectPath,
    pub tag: &'a str,
    pub commit: &'a str,
    pub created: DateTime<Utc>,
}

impl Subject<'_> {
    fn created(&self) -> String {
        // SPDX takes only this form of a time.
        self.created.to_rfc3339_opts(SecondsFormat::Secs, true)
    }
}

/// Reads the closure recorded for the package at `store_path`, or says why it can't stand in an
/// SBOM: it is of another path, or references lead out of it.
pub(crate) fn complete_closure(json: &str, store_path: &str) -> Result<ClosureSnapshot, String> {
    let closure = ClosureSnapshot::parse(json).map_err(|error| format!("{error:#}"))?;
    if closure.path != store_path {
        return Err(format!("the recorded closure is of {}", closure.path));
    }
    let references: HashMap<&str, &[String]> = closure
        .closure
        .iter()
        .map(|entry| (entry.path.as_str(), entry.references.as_slice()))
        .collect();
    let mut reached = HashSet::from([store_path]);
    let mut open = vec![store_path];
    while let Some(path) = open.pop() {
        let Some(next) = references.get(path) else {
            return Err(format!("{path} is missing from the recorded closure"));
        };
        open.extend(
            next.iter()
                .map(String::as_str)
                .filter(|path| reached.insert(path)),
        );
    }
    if reached.len() != references.len() {
        // Closures from before references were recorded.
        return Err("the recorded closure lacks references".to_owned());
    }
    Ok(closure)
}

/// Rebuild result of an output of a release's commit.
#[derive(Clone, Debug)]
pub(crate) struct ReproRow {
    /// The kind of the flake output, such as `packages`.
    pub kind: String,
    pub system: String,
    pub output_name: String,
    pub drv_path: String,
    pub status: String,
    /// Every output of the derivation with the hashes of both builds. Empty for a rebuild that
    /// failed, and for one from before hashes were recorded, which proves nothing about any bytes.
    pub outputs: Vec<ReproOutput>,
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

pub(crate) fn attestation_filename(path: &ProjectPath, tag: &str) -> String {
    format!("{}.repro-attestation.json", release_stem(path, tag))
}

/// The hash of a store path, which alone identifies it.
fn store_hash(store_path: &str) -> &str {
    store_path
        .strip_prefix("/nix/store/")
        .and_then(|rest| rest.get(..32))
        .unwrap_or(store_path)
}

fn spdx_id(store_path: &str) -> String {
    let kind = if store_path.ends_with(".drv") {
        "drv"
    } else {
        "nix"
    };
    format!("SPDXRef-{kind}-{}", store_hash(store_path))
}

fn name_and_version(store_path: &str) -> (String, Option<String>) {
    let path = store_path.strip_suffix(".drv").unwrap_or(store_path);
    let (name, version) = nix_diff::split_drv_name(path);
    let version = (!version.is_empty()).then(|| version.to_owned());
    (name.to_owned(), version)
}

fn purl(name: &str, version: Option<&str>, store_path: &str) -> String {
    let encode = |text: &str| {
        percent_encoding::utf8_percent_encode(text, percent_encoding::NON_ALPHANUMERIC)
            .to_string()
            .replace("%2E", ".")
            .replace("%2D", "-")
            .replace("%5F", "_")
    };
    let version = version.map_or(String::new(), |version| format!("@{}", encode(version)));
    let hash = store_hash(store_path);
    format!("pkg:nix/{}{version}?store_hash={hash}", encode(name))
}

/// The packages of the release at each store path: two attributes can be the same build.
fn roots(artifacts: &[SbomArtifact]) -> BTreeMap<&str, Vec<&SbomArtifact>> {
    let mut roots: BTreeMap<&str, Vec<&SbomArtifact>> = BTreeMap::new();
    for artifact in artifacts {
        roots
            .entry(artifact.closure.path.as_str())
            .or_default()
            .push(artifact);
    }
    roots
}

/// An SPDX 2.3 or CycloneDX 1.5 JSON document of `artifacts`.
pub(crate) fn generate(
    format: SbomFormat,
    subject: Subject<'_>,
    artifacts: &[SbomArtifact],
) -> ApiResult<Vec<u8>> {
    let document = match format {
        SbomFormat::Spdx => spdx(subject, artifacts),
        SbomFormat::Cyclonedx => cyclonedx(subject, artifacts),
    };
    serde_json::to_vec_pretty(&document).map_err(ApiError::internal)
}

fn spdx(subject: Subject<'_>, artifacts: &[SbomArtifact]) -> JsonValue {
    let Subject {
        path, tag, commit, ..
    } = subject;
    let roots = roots(artifacts);
    let mut packages: BTreeMap<String, JsonValue> = BTreeMap::new();
    let mut relationships: BTreeSet<(String, &str, String)> = BTreeSet::new();
    let package = |store_path: &str, comment: String| {
        let (name, version) = name_and_version(store_path);
        let mut package = json!({
            "SPDXID": spdx_id(store_path),
            "name": name,
            "downloadLocation": "NOASSERTION",
            "filesAnalyzed": false,
            // Nix records no license for a store path.
            "licenseConcluded": "NOASSERTION",
            "licenseDeclared": "NOASSERTION",
            "copyrightText": "NOASSERTION",
            "comment": comment,
            "externalRefs": [{
                "referenceCategory": "PACKAGE-MANAGER",
                "referenceType": "purl",
                "referenceLocator": purl(&name, version.as_deref(), store_path),
            }],
        });
        if let Some(version) = version {
            package["versionInfo"] = version.into();
        }
        package
    };
    for artifact in artifacts {
        let root = spdx_id(&artifact.closure.path);
        relationships.insert(("SPDXRef-DOCUMENT".to_owned(), "DESCRIBES", root.clone()));
        for entry in &artifact.closure.closure {
            let id = spdx_id(&entry.path);
            for reference in &entry.references {
                relationships.insert((id.clone(), "DEPENDS_ON", spdx_id(reference)));
            }
            packages.entry(id).or_insert_with(|| {
                let size = entry.nar_size;
                let mut comment = format!("Nix store path {} (NAR of {size} bytes)", entry.path);
                let pinned = roots.get(entry.path.as_str());
                for artifact in pinned.into_iter().flatten() {
                    let SbomArtifact { system, attr, .. } = artifact;
                    comment.push_str(&format!("; flake output packages.{system}.{attr}"));
                }
                let mut package = package(&entry.path, comment);
                if let Some(artifact) = pinned.and_then(|pinned| pinned.first()) {
                    package["checksums"] = json!([
                        { "algorithm": "SHA256", "checksumValue": artifact.sha256 }
                    ]);
                }
                package
            });
        }
        let inputs = artifact
            .derivation
            .iter()
            .flat_map(|drv| drv.input_drvs.keys());
        for input in inputs {
            let id = spdx_id(input);
            relationships.insert((id.clone(), "BUILD_DEPENDENCY_OF", root.clone()));
            packages
                .entry(id)
                .or_insert_with(|| package(input, format!("Nix derivation {input}")));
        }
    }
    let id = hex::encode(Sha256::digest(
        json!([path.as_str(), tag, commit, subject.created()]).to_string(),
    ));
    let relationships: Vec<JsonValue> = relationships
        .into_iter()
        .map(|(from, kind, to)| {
            json!({ "spdxElementId": from, "relationshipType": kind, "relatedSpdxElement": to })
        })
        .collect();
    json!({
        "spdxVersion": "SPDX-2.3",
        "dataLicense": "CC0-1.0",
        "SPDXID": "SPDXRef-DOCUMENT",
        "name": format!("{path}@{tag}"),
        "documentNamespace": format!("{}/spdx/{id}", subject.origin.trim_end_matches('/')),
        "creationInfo": {
            "created": subject.created(),
            "creators": [concat!("Tool: shelter-server-", env!("CARGO_PKG_VERSION"))],
            "comment": format!("Runtime closures of the packages of {path}@{tag}, commit {commit}"),
        },
        "documentDescribes": roots.keys().map(|path| spdx_id(path)).collect::<Vec<_>>(),
        "packages": packages.into_values().collect::<Vec<_>>(),
        "relationships": relationships,
    })
}

fn cyclonedx(subject: Subject<'_>, artifacts: &[SbomArtifact]) -> JsonValue {
    let Subject {
        path, tag, commit, ..
    } = subject;
    let roots = roots(artifacts);
    let mut components: BTreeMap<&str, JsonValue> = BTreeMap::new();
    let mut dependencies: BTreeMap<&str, &[String]> = BTreeMap::new();
    for entry in artifacts
        .iter()
        .flat_map(|artifact| &artifact.closure.closure)
    {
        dependencies.insert(&entry.path, &entry.references);
        components.entry(&entry.path).or_insert_with(|| {
            let property = |name: &str, value: &str| json!({ "name": name, "value": value });
            let mut properties = vec![
                property("nix:store_path", &entry.path),
                property("nix:nar_size", &entry.nar_size.to_string()),
            ];
            let pinned = roots.get(entry.path.as_str());
            for artifact in pinned.into_iter().flatten() {
                let output = format!("packages.{}.{}", artifact.system, artifact.attr);
                properties.push(property("nix:flake_output", &output));
            }
            let first = pinned.and_then(|pinned| pinned.first());
            if let Some(drv) = first.and_then(|artifact| artifact.derivation.as_ref()) {
                properties.push(property("nix:derivation", &drv.drv_path));
                let inputs = drv.input_drvs.keys();
                properties.extend(inputs.map(|input| property("nix:build_input", input)));
            }
            let (name, version) = name_and_version(&entry.path);
            let mut component = json!({
                "bom-ref": entry.path,
                "type": "library",
                "name": name,
                "purl": purl(&name, version.as_deref(), &entry.path),
                "properties": properties,
            });
            if let Some(version) = version {
                component["version"] = version.into();
            }
            if let Some(artifact) = first {
                component["hashes"] = json!([{ "alg": "SHA-256", "content": artifact.sha256 }]);
            }
            component
        });
    }
    let release = format!("{path}@{tag}");
    let dependencies: Vec<JsonValue> = std::iter::once(json!({
        "ref": release,
        "dependsOn": roots.keys().collect::<Vec<_>>(),
    }))
    .chain(
        dependencies
            .into_iter()
            .map(|(path, references)| json!({ "ref": path, "dependsOn": references })),
    )
    .collect();
    json!({
        "bomFormat": "CycloneDX",
        "specVersion": "1.5",
        "version": 1,
        "metadata": {
            "timestamp": subject.created(),
            "tools": [{
                "vendor": "Shelter", "name": "shelter-server", "version": env!("CARGO_PKG_VERSION")
            }],
            "component": {
                "bom-ref": release,
                "type": "application",
                "name": path.as_str(),
                "version": tag,
                "properties": [{ "name": "shelter:commit_id", "value": commit }],
            },
        },
        "components": components.into_values().collect::<Vec<_>>(),
        "dependencies": dependencies,
    })
}

/// All rebuild results of `commit`, newest first.
pub(crate) async fn repro_rows(
    db: &DatabaseConnection,
    project: &ProjectId,
    commit: &str,
) -> ApiResult<Vec<ReproRow>> {
    #[derive(FromQueryResult)]
    struct Row {
        system: String,
        output_name: String,
        output_kind: String,
        drv_path: String,
        outputs_json: Option<String>,
        status: String,
        checked_at: i64,
    }
    let rows = Row::find_by_statement(statement(
        "SELECT system, output_name, output_kind, drv_path, outputs_json, status, checked_at
         FROM shelter_reproducibility_results
         WHERE project_id = ? AND commit_id = ? ORDER BY id DESC",
        [project.as_str().into(), commit.into()],
    ))
    .all(db)
    .await?;
    rows.into_iter()
        .map(|row| {
            let outputs = row.outputs_json.as_deref().map(serde_json::from_str);
            Ok(ReproRow {
                kind: row.output_kind,
                system: row.system,
                output_name: row.output_name,
                drv_path: row.drv_path,
                status: row.status,
                outputs: outputs
                    .transpose()
                    .map_err(ApiError::internal)?
                    .unwrap_or_default(),
                checked_at: DateTime::from_timestamp_millis(row.checked_at).unwrap_or_default(),
            })
        })
        .collect()
}

/// A build of a package that a release ships.
#[derive(Clone, Copy)]
pub(crate) struct Shipped<'a> {
    pub system: &'a str,
    pub attr: &'a str,
    pub store_path: &'a str,
    /// Of its NAR, in Nix's base32.
    pub nar_hash: &'a str,
}

/// The rebuild that proves `shipped` reproducible: the newest one of the derivation that built it,
/// if both of its builds gave the bytes that the release ships. A check with the same name is
/// another kind of output. `rows` are newest first.
pub(crate) fn proof<'a>(rows: &'a [ReproRow], shipped: Shipped<'_>) -> Option<&'a ReproRow> {
    let output = |row: &'a ReproRow| {
        row.outputs
            .iter()
            .find(|output| output.store_path == shipped.store_path)
    };
    let of_package = |row: &&ReproRow| {
        row.kind == "packages" && row.system == shipped.system && row.output_name == shipped.attr
    };
    let derivation = &rows
        .iter()
        .filter(of_package)
        .find(|row| output(row).is_some())?
        .drv_path;
    // Also one that failed counts, and it has no outputs.
    let newest = rows
        .iter()
        .filter(of_package)
        .find(|row| row.drv_path == *derivation)?;
    let built = output(newest)?;
    let same = built.original_hash == shipped.nar_hash && built.rebuilt_hash == shipped.nar_hash;
    (newest.status == "reproducible" && same).then_some(newest)
}

/// The badge of a release with `total` packages, of which `proofs` were rebuilt with the same
/// result; `None` if none was.
pub(crate) fn summarize_reproducibility(
    signer: &ServerSigner,
    path: &ProjectPath,
    tag: &str,
    proofs: &[&ReproRow],
    total: usize,
) -> Option<ReleaseReproducibilitySummary> {
    let checked_at = proofs.iter().map(|row| row.checked_at).max()?;
    Some(ReleaseReproducibilitySummary {
        verified_count: proofs.len() as i32,
        total_count: total as i32,
        all_reproducible: proofs.len() == total,
        attestation_name: attestation_filename(path, tag),
        key_fingerprint: signer.fingerprint(),
        checked_at,
    })
}

/// A file of a release that was proven reproducible.
pub(crate) struct ProvenArtifact<'a> {
    pub file: String,
    pub sha256: String,
    pub store_path: String,
    pub proof: &'a ReproRow,
}

/// Signs an in-toto Statement v1 that `artifacts`, and nothing else of the release, are
/// reproducible. The caller has checked [`ServerSigner::ensure_current`].
pub(crate) fn sign_attestation(
    signer: &ServerSigner,
    path: &ProjectPath,
    tag: &str,
    commit: &str,
    artifacts: &[ProvenArtifact<'_>],
) -> anyhow::Result<JsonValue> {
    let subjects: Vec<JsonValue> = artifacts
        .iter()
        .map(|artifact| json!({ "name": artifact.file, "digest": { "sha256": artifact.sha256 } }))
        .collect();
    let outputs: Vec<JsonValue> = artifacts
        .iter()
        .map(|artifact| {
            let ProvenArtifact {
                file,
                proof,
                store_path,
                ..
            } = artifact;
            json!({
                "subject": file,
                "system": proof.system,
                "outputName": proof.output_name,
                "drvPath": proof.drv_path,
                "storePath": store_path,
                "status": proof.status,
                "checkedAt": proof.checked_at.to_rfc3339_opts(SecondsFormat::Secs, true),
            })
        })
        .collect();
    let statement = json!({
        "_type": "https://in-toto.io/Statement/v1",
        "subject": subjects,
        "predicateType": "https://shelter.dev/attestation/reproducibility/v1",
        "predicate": {
            "project": path.as_str(),
            "tag": tag,
            "commitId": commit,
            "verifiedOutputs": outputs,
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

    fn store_path(digit: char, name: &str) -> String {
        format!("/nix/store/{}-{name}", digit.to_string().repeat(32))
    }

    fn closure(entries: &[(&str, &[&str])]) -> ClosureSnapshot {
        ClosureSnapshot {
            version: 1,
            path: entries[0].0.to_owned(),
            closure: entries
                .iter()
                .map(|(path, references)| ClosureEntry {
                    path: (*path).to_owned(),
                    nar_size: 4096,
                    references: references.iter().map(|r| (*r).to_owned()).collect(),
                })
                .collect(),
            selected: vec![],
        }
    }

    #[test]
    fn closures_with_gaps_are_refused() {
        let (app, ssl, glibc) = (
            store_path('a', "app-1.2.3"),
            store_path('b', "openssl-3.4.0"),
            store_path('c', "glibc-2.40"),
        );
        let read =
            |snapshot: &ClosureSnapshot| complete_closure(&snapshot.to_json().unwrap(), &app);
        let whole = closure(&[(&app, &[&ssl]), (&ssl, &[&glibc]), (&glibc, &[])]);
        assert_eq!(read(&whole).unwrap(), whole);
        let gap = closure(&[(&app, &[&ssl]), (&ssl, &[&glibc])]);
        assert!(read(&gap).unwrap_err().contains("glibc-2.40 is missing"));
        let without_references = closure(&[(&app, &[]), (&ssl, &[])]);
        assert!(
            read(&without_references)
                .unwrap_err()
                .contains("lacks references")
        );
        let other = closure(&[(&ssl, &[])]);
        assert!(read(&other).unwrap_err().contains("is of /nix/store/bbb"));
    }

    #[test]
    fn a_dependency_that_is_also_a_package_keeps_its_attribute_and_checksum() {
        let (app, lib) = (store_path('a', "app-1.0"), store_path('b', "lib-2.0"));
        let artifact = |attr: &str, sha256: &str, closure| SbomArtifact {
            attr: attr.into(),
            system: "x86_64-linux".into(),
            sha256: sha256.repeat(32),
            closure,
            derivation: None,
        };
        let artifacts = [
            artifact("app", "aa", closure(&[(&app, &[&lib]), (&lib, &[])])),
            artifact("lib", "bb", closure(&[(&lib, &[])])),
        ];
        let path = ProjectPath::parse("alice/tool").unwrap();
        let subject = Subject {
            origin: "https://shelter.example",
            path: &path,
            tag: "v1",
            commit: "0123",
            created: DateTime::from_timestamp_millis(1_700_000_000_123).unwrap(),
        };
        let spdx = spdx(subject, &artifacts);
        assert_eq!(spdx["creationInfo"]["created"], "2023-11-14T22:13:20Z");
        let packages = spdx["packages"].as_array().unwrap();
        assert_eq!(packages.len(), 2);
        assert_eq!(
            packages[1]["checksums"][0]["checksumValue"],
            "bb".repeat(32)
        );
        assert!(
            packages[1]["comment"]
                .as_str()
                .unwrap()
                .ends_with("packages.x86_64-linux.lib")
        );
        let cyclonedx = cyclonedx(subject, &artifacts);
        assert_eq!(
            cyclonedx["components"][1]["hashes"][0]["content"],
            "bb".repeat(32)
        );
        assert_eq!(cyclonedx["dependencies"][0]["dependsOn"], json!([app, lib]));
    }

    #[test]
    fn only_the_newest_rebuild_of_the_shipped_bytes_proves_them() {
        let app = store_path('a', "app");
        let row = |kind: &str, drv: char, hashes: Option<(&str, &str)>, status: &str| ReproRow {
            kind: kind.into(),
            system: "x86_64-linux".into(),
            output_name: "app".into(),
            drv_path: store_path(drv, "app.drv"),
            status: status.into(),
            outputs: hashes
                .map(|(original, rebuilt)| ReproOutput {
                    name: "out".into(),
                    store_path: app.clone(),
                    original_hash: original.into(),
                    rebuilt_hash: rebuilt.into(),
                    has_nars: false,
                })
                .into_iter()
                .collect(),
            checked_at: Utc::now(),
        };
        let shipped = |system| Shipped {
            system,
            attr: "app",
            store_path: &app,
            nar_hash: "one",
        };
        let proven = |rows: &[ReproRow]| proof(rows, shipped("x86_64-linux")).is_some();
        let same = row("packages", '1', Some(("one", "one")), "reproducible");
        assert!(proven(std::slice::from_ref(&same)));
        assert!(proof(std::slice::from_ref(&same), shipped("aarch64-linux")).is_none());
        // The newest row is of a check with the same name.
        let check = |status| row("checks", '2', Some(("two", "two")), status);
        assert!(proven(&[check("differs"), same.clone()]));
        let check = row("checks", '1', Some(("one", "one")), "reproducible");
        assert!(!proven(&[check]));
        // The same path with other bytes than the release has.
        let other = row("packages", '1', Some(("two", "two")), "reproducible");
        assert!(!proven(&[other]));
        for newer in [
            row("packages", '1', Some(("one", "two")), "differs"),
            row("packages", '1', None, "failed"),
        ] {
            assert!(!proven(&[newer.clone(), same.clone()]));
            assert!(proven(&[same.clone(), newer]));
        }
        assert!(!proven(&[row("packages", '1', None, "reproducible")]));
    }
}
