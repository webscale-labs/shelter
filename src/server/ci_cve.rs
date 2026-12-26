//! Offline CVE scanning over Nix runtime closures, `vulnix`-compatible TOML whitelists,
//! daily vulnerability-feed refresh (OSV / NVD API v2 JSON), and head-minus-base proposal CVE
//! diffing (`agent-docs/nix-forge-plan.md` §9).

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, ensure};
use chrono::{NaiveDate, Utc};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPathBuf;
use sea_orm::{ConnectionTrait as _, DatabaseConnection, DbErr, FromQueryResult};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::Visitor;
use crate::server::nix_diff::{ClosureSnapshot, split_drv_name};
use crate::server::projects;
use crate::server::query::statement;
use crate::server::repo::files::{EntryKind, PathRead};
use crate::server::storage::{ProjectPath, now_millis};
use crate::server::typeid::ProjectId;

const MAX_VULN_FEED_BYTES: usize = 64 << 20;
const MAX_WHITELIST_BYTES: usize = 256 << 10;
const VULN_DB_DIR: &str = "vuln-db";
const VULN_DB_FILE: &str = "advisories.json";

/// Creates the `shelter_cve_reports` table beside `shelter_closure_snapshots`.
pub(crate) async fn sync_schema(db: &DatabaseConnection) -> Result<(), DbErr> {
    db.execute_raw(statement(
        "CREATE TABLE IF NOT EXISTS shelter_cve_reports (
             project_id TEXT NOT NULL,
             commit_id TEXT NOT NULL,
             system TEXT NOT NULL,
             attr TEXT NOT NULL,
             findings_json TEXT NOT NULL,
             scanned_at INTEGER NOT NULL,
             PRIMARY KEY (project_id, commit_id, system, attr)
         ) WITHOUT ROWID",
        [],
    ))
    .await?;
    Ok(())
}

/// One normalized vulnerability advisory record in Shelter's shared local vulnerability DB.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Advisory {
    pub id: String,
    /// Normalized lowercase package name (hyphens normalized to underscores on lookup).
    pub package: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub introduced: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixed: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_affected: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exact_versions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// One CVE finding matched against a store path in an output's runtime closure.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct CveFinding {
    pub cve_id: String,
    pub package: String,
    pub version: String,
    pub severity: Option<String>,
    pub summary: Option<String>,
    pub store_path: String,
}

/// Head-minus-base CVE diff for one changed output on a proposal (`ProposalNixImpact`).
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputCveDiff {
    pub system: String,
    pub attr: String,
    pub added: Vec<CveFinding>,
    pub removed: Vec<CveFinding>,
    pub whitelisted_count: i64,
}

/// Full CVE findings for one trunk output.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputCveReport {
    pub system: String,
    pub attr: String,
    pub findings: Vec<CveFinding>,
    pub whitelisted_count: i64,
}

/// Full trunk CVE report across all built outputs of `trunk()`.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrunkCveReport {
    pub commit_id: Option<String>,
    pub outputs: Vec<OutputCveReport>,
    pub total_cves: i64,
}

/// In-memory index of vulnerability advisories keyed by normalized package name.
#[derive(Clone, Debug, Default)]
pub struct VulnDb {
    by_package: HashMap<String, Vec<Advisory>>,
}

impl VulnDb {
    pub fn from_advisories(advisories: Vec<Advisory>) -> Self {
        let mut by_package: HashMap<String, Vec<Advisory>> = HashMap::new();
        for adv in advisories {
            let key = normalize_pkg_name(&adv.package);
            if !key.is_empty() && !adv.id.is_empty() {
                by_package.entry(key).or_default().push(adv);
            }
        }
        Self { by_package }
    }

    pub fn is_empty(&self) -> bool {
        self.by_package.is_empty()
    }

    pub fn db_path(data_dir: &Path) -> PathBuf {
        data_dir.join(VULN_DB_DIR).join(VULN_DB_FILE)
    }

    /// Loads `<data_dir>/vuln-db/advisories.json` if present; returns an empty DB if absent.
    pub fn load_from_data_dir(data_dir: &Path) -> Self {
        let path = Self::db_path(data_dir);
        let Ok(bytes) = std::fs::read(&path) else {
            return Self::default();
        };
        if bytes.len() > MAX_VULN_FEED_BYTES {
            tracing::warn!(path = %path.display(), "vuln DB exceeds max size; ignoring");
            return Self::default();
        }
        parse_vuln_feed_bytes(&bytes).unwrap_or_else(|err| {
            tracing::warn!(path = %path.display(), %err, "failed parsing local vuln DB");
            Self::default()
        })
    }

    /// Parses advisories from either Shelter's compact JSON array, OSV JSON records, or NVD API v2
    /// response payloads and persists them atomically to `<data_dir>/vuln-db/advisories.json`.
    pub fn save_to_data_dir(data_dir: &Path, advisories: &[Advisory]) -> anyhow::Result<()> {
        let dir = data_dir.join(VULN_DB_DIR);
        std::fs::create_dir_all(&dir)?;
        let tmp = dir.join(format!("advisories.tmp.{}", now_millis()));
        let bytes = serde_json::to_vec(advisories)?;
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, dir.join(VULN_DB_FILE))?;
        Ok(())
    }

    /// Matches a `(package_name, version)` pair against all advisories in the database.
    pub fn matching_advisories(&self, package: &str, version: &str) -> Vec<&Advisory> {
        let mut keys = vec![normalize_pkg_name(package)];
        for suffix in ["_bin", "_lib", "_dev", "_out", "_man", "_doc"] {
            if let Some(stripped) = keys[0].strip_suffix(suffix)
                && !stripped.is_empty()
            {
                keys.push(stripped.to_owned());
            }
        }
        let mut matched = Vec::new();
        let mut seen_ids = BTreeSet::new();
        for key in keys {
            if let Some(list) = self.by_package.get(&key) {
                for adv in list {
                    if advisory_matches_version(adv, version) && seen_ids.insert(adv.id.as_str()) {
                        matched.push(adv);
                    }
                }
            }
        }
        matched
    }
}

/// Parses Shelter's compact `Vec<Advisory>`, an OSV JSON record/array, or an NVD API v2 document.
pub fn parse_vuln_feed_bytes(bytes: &[u8]) -> anyhow::Result<VulnDb> {
    let json: JsonValue = serde_json::from_slice(bytes).context("invalid vulnerability JSON")?;
    // 1. NVD API v2 format (`{ "vulnerabilities": [ { "cve": { ... } } ] }`)
    if let Some(vulns) = json.get("vulnerabilities").and_then(JsonValue::as_array) {
        return Ok(VulnDb::from_advisories(ingest_nvd_v2_array(vulns)));
    }
    // 2. Compact Advisory array (`[ { "id": ..., "package": ... } ]`)
    if let Ok(list) = serde_json::from_value::<Vec<Advisory>>(json.clone()) {
        return Ok(VulnDb::from_advisories(list));
    }
    // 3. OSV JSON object or array of OSV records (`{ "id": ..., "affected": [...] }`)
    let mut advisories = Vec::new();
    match &json {
        JsonValue::Array(items) => {
            for item in items {
                advisories.extend(ingest_osv_record(item));
            }
        }
        JsonValue::Object(_) => {
            advisories.extend(ingest_osv_record(&json));
        }
        _ => {}
    }
    Ok(VulnDb::from_advisories(advisories))
}

fn ingest_osv_record(rec: &JsonValue) -> Vec<Advisory> {
    let mut out = Vec::new();
    let Some(id) = rec.get("id").and_then(JsonValue::as_str) else {
        return out;
    };
    let cve_id = rec
        .get("aliases")
        .and_then(JsonValue::as_array)
        .and_then(|arr| {
            arr.iter()
                .filter_map(JsonValue::as_str)
                .find(|a| a.starts_with("CVE-"))
        })
        .unwrap_or(id)
        .to_owned();
    let summary = rec
        .get("summary")
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    let severity = rec
        .get("database_specific")
        .and_then(|d| d.get("severity"))
        .and_then(JsonValue::as_str)
        .map(|s| s.to_ascii_lowercase());
    let Some(affected) = rec.get("affected").and_then(JsonValue::as_array) else {
        return out;
    };
    for aff in affected {
        let Some(pkg_name) = aff
            .get("package")
            .and_then(|p| p.get("name"))
            .and_then(JsonValue::as_str)
        else {
            continue;
        };
        let exact_versions: Vec<String> = aff
            .get("versions")
            .and_then(JsonValue::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(JsonValue::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        if let Some(ranges) = aff.get("ranges").and_then(JsonValue::as_array) {
            for range in ranges {
                let mut introduced = None;
                let mut fixed = None;
                let mut last_affected = None;
                if let Some(events) = range.get("events").and_then(JsonValue::as_array) {
                    for ev in events {
                        if let Some(v) = ev.get("introduced").and_then(JsonValue::as_str) {
                            introduced = (v != "0").then(|| v.to_owned());
                        }
                        if let Some(v) = ev.get("fixed").and_then(JsonValue::as_str) {
                            fixed = Some(v.to_owned());
                        }
                        if let Some(v) = ev.get("last_affected").and_then(JsonValue::as_str) {
                            last_affected = Some(v.to_owned());
                        }
                    }
                }
                out.push(Advisory {
                    id: cve_id.clone(),
                    package: pkg_name.to_owned(),
                    introduced,
                    fixed,
                    last_affected,
                    exact_versions: exact_versions.clone(),
                    severity: severity.clone(),
                    summary: summary.clone(),
                });
            }
        } else if !exact_versions.is_empty() {
            out.push(Advisory {
                id: cve_id.clone(),
                package: pkg_name.to_owned(),
                introduced: None,
                fixed: None,
                last_affected: None,
                exact_versions,
                severity: severity.clone(),
                summary: summary.clone(),
            });
        }
    }
    out
}

fn ingest_nvd_v2_array(vulns: &[JsonValue]) -> Vec<Advisory> {
    let mut out = Vec::new();
    for entry in vulns {
        let Some(cve) = entry.get("cve") else {
            continue;
        };
        let Some(id) = cve.get("id").and_then(JsonValue::as_str) else {
            continue;
        };
        let summary = cve
            .get("descriptions")
            .and_then(JsonValue::as_array)
            .and_then(|arr| {
                arr.iter()
                    .find(|d| d.get("lang").and_then(JsonValue::as_str) == Some("en"))
                    .and_then(|d| d.get("value").and_then(JsonValue::as_str))
            })
            .map(str::to_owned);
        let severity = cve
            .pointer("/metrics/cvssMetricV31/0/cvssData/baseSeverity")
            .or_else(|| cve.pointer("/metrics/cvssMetricV30/0/cvssData/baseSeverity"))
            .and_then(JsonValue::as_str)
            .map(|s| s.to_ascii_lowercase());
        let Some(configs) = cve.get("configurations").and_then(JsonValue::as_array) else {
            continue;
        };
        for cfg in configs {
            let Some(nodes) = cfg.get("nodes").and_then(JsonValue::as_array) else {
                continue;
            };
            for node in nodes {
                let Some(matches) = node.get("cpeMatch").and_then(JsonValue::as_array) else {
                    continue;
                };
                for m in matches {
                    if m.get("vulnerable").and_then(JsonValue::as_bool) != Some(true) {
                        continue;
                    }
                    let Some(criteria) = m.get("criteria").and_then(JsonValue::as_str) else {
                        continue;
                    };
                    // cpe:2.3:a:vendor:product:version:...
                    let parts: Vec<&str> = criteria.split(':').collect();
                    let Some(&product) = parts.get(4) else {
                        continue;
                    };
                    if product.is_empty() || product == "*" {
                        continue;
                    }
                    let cpe_ver = parts
                        .get(5)
                        .copied()
                        .filter(|v| !v.is_empty() && *v != "*" && *v != "-");
                    let introduced = m
                        .get("versionStartIncluding")
                        .and_then(JsonValue::as_str)
                        .map(str::to_owned);
                    let fixed = m
                        .get("versionEndExcluding")
                        .and_then(JsonValue::as_str)
                        .map(str::to_owned);
                    let last_affected = m
                        .get("versionEndIncluding")
                        .and_then(JsonValue::as_str)
                        .map(str::to_owned);
                    let exact_versions = cpe_ver.map(|v| vec![v.to_owned()]).unwrap_or_default();
                    out.push(Advisory {
                        id: id.to_owned(),
                        package: product.to_owned(),
                        introduced,
                        fixed,
                        last_affected,
                        exact_versions,
                        severity: severity.clone(),
                        summary: summary.clone(),
                    });
                }
            }
        }
    }
    out
}

/// `vulnix`-compatible TOML whitelist (`.vulnix.toml` or `vulnix-whitelist.toml`).
#[derive(Clone, Debug, Default)]
pub struct CveWhitelist {
    rules: Vec<WhitelistRule>,
}

#[derive(Clone, Debug)]
struct WhitelistRule {
    package: String,
    version: Option<String>,
    cves: BTreeSet<String>,
    until: Option<NaiveDate>,
}

impl CveWhitelist {
    /// Parses a `vulnix`-compatible TOML whitelist file.
    ///
    /// Table headers are either `"<pname>"` (any version) or `"<pname>-<version>"` (exact version).
    /// Each table may specify `cve = ["CVE-..."]`, `comment = "..."`, and `until = "YYYY-MM-DD"`.
    pub fn parse_toml(text: &str) -> anyhow::Result<Self> {
        ensure!(
            text.len() <= MAX_WHITELIST_BYTES,
            "CVE whitelist exceeds {MAX_WHITELIST_BYTES} bytes"
        );
        let root: toml::Value = toml::from_str(text).context("invalid vulnix TOML whitelist")?;
        let Some(table) = root.as_table() else {
            return Ok(Self::default());
        };
        let mut rules = Vec::new();
        for (header, val) in table {
            let Some(entry) = val.as_table() else {
                continue;
            };
            let cves: BTreeSet<String> = entry
                .get("cve")
                .and_then(toml::Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(toml::Value::as_str)
                        .map(|s| s.trim().to_ascii_uppercase())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let until = entry
                .get("until")
                .and_then(toml::Value::as_str)
                .and_then(|s| NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d").ok());
            let (pkg, ver) = split_whitelist_header(header);
            rules.push(WhitelistRule {
                package: normalize_pkg_name(&pkg),
                version: ver,
                cves,
                until,
            });
        }
        Ok(Self { rules })
    }

    pub fn is_whitelisted(
        &self,
        package: &str,
        version: &str,
        cve_id: &str,
        today: NaiveDate,
    ) -> bool {
        let norm_pkg = normalize_pkg_name(package);
        let upper_cve = cve_id.to_ascii_uppercase();
        self.rules.iter().any(|rule| {
            if rule.package != norm_pkg {
                return false;
            }
            if let Some(until) = rule.until
                && today > until
            {
                return false;
            }
            if let Some(ref want_ver) = rule.version
                && want_ver != version
            {
                return false;
            }
            rule.cves.is_empty() || rule.cves.contains(&upper_cve)
        })
    }
}

fn split_whitelist_header(header: &str) -> (String, Option<String>) {
    // Same convention as vulnix: split at the first `-<digit>` boundary.
    let bytes = header.as_bytes();
    for i in 0..bytes.len().saturating_sub(1) {
        if bytes[i] == b'-' && bytes[i + 1].is_ascii_digit() {
            return (header[..i].to_owned(), Some(header[i + 1..].to_owned()));
        }
    }
    (header.to_owned(), None)
}

fn normalize_pkg_name(raw: &str) -> String {
    raw.trim().to_ascii_lowercase().replace('-', "_")
}

fn advisory_matches_version(adv: &Advisory, version: &str) -> bool {
    if version.is_empty() {
        return false;
    }
    if !adv.exact_versions.is_empty() {
        if adv.exact_versions.iter().any(|v| v == version) {
            return true;
        }
        if adv.introduced.is_none() && adv.fixed.is_none() && adv.last_affected.is_none() {
            return false;
        }
    }
    if let Some(intro) = adv.introduced.as_deref()
        && compare_nix_versions(version, intro) == Ordering::Less
    {
        return false;
    }
    if let Some(fixed) = adv.fixed.as_deref()
        && compare_nix_versions(version, fixed) != Ordering::Less
    {
        return false;
    }
    if let Some(last) = adv.last_affected.as_deref()
        && compare_nix_versions(version, last) == Ordering::Greater
    {
        return false;
    }
    adv.introduced.is_some() || adv.fixed.is_some() || adv.last_affected.is_some()
}

/// Compares two Nix package version strings following `builtins.compareVersions` semantics.
pub fn compare_nix_versions(a: &str, b: &str) -> Ordering {
    let mut it_a = version_components(a);
    let mut it_b = version_components(b);
    loop {
        match (it_a.next(), it_b.next()) {
            (None, None) => return Ordering::Equal,
            (Some(ca), None) => {
                return if ca == "pre" {
                    Ordering::Less
                } else {
                    Ordering::Greater
                };
            }
            (None, Some(cb)) => {
                return if cb == "pre" {
                    Ordering::Greater
                } else {
                    Ordering::Less
                };
            }
            (Some(ca), Some(cb)) => {
                if ca == cb {
                    continue;
                }
                if ca == "pre" {
                    return Ordering::Less;
                }
                if cb == "pre" {
                    return Ordering::Greater;
                }
                let ord = match (ca.parse::<u128>(), cb.parse::<u128>()) {
                    (Ok(na), Ok(nb)) => na.cmp(&nb),
                    _ => ca.cmp(cb),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

fn version_components(s: &str) -> impl Iterator<Item = &str> {
    let mut parts = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && matches!(bytes[i], b'.' | b'-' | b'_' | b'+') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        let is_digit = bytes[i].is_ascii_digit();
        while i < bytes.len()
            && !matches!(bytes[i], b'.' | b'-' | b'_' | b'+')
            && bytes[i].is_ascii_digit() == is_digit
        {
            i += 1;
        }
        parts.push(&s[start..i]);
    }
    parts.into_iter()
}

/// Scans every store path in `snapshot` against `db`, filtering out entries whitelisted by
/// `whitelist` (returning `(findings, whitelisted_count)`).
pub fn scan_closure_snapshot(
    db: &VulnDb,
    snapshot: &ClosureSnapshot,
    whitelist: Option<&CveWhitelist>,
    today: NaiveDate,
) -> (Vec<CveFinding>, i64) {
    if db.is_empty() {
        return (Vec::new(), 0);
    }
    let mut findings = BTreeSet::new();
    let mut whitelisted = 0i64;
    for entry in &snapshot.closure {
        let (pkg, raw_ver) = split_drv_name(&entry.path);
        let ver = strip_output_suffix(raw_ver);
        if pkg.is_empty() || ver.is_empty() {
            continue;
        }
        for adv in db.matching_advisories(pkg, ver) {
            if whitelist.is_some_and(|wl| wl.is_whitelisted(pkg, ver, &adv.id, today)) {
                whitelisted += 1;
                continue;
            }
            findings.insert(CveFinding {
                cve_id: adv.id.clone(),
                package: pkg.to_owned(),
                version: ver.to_owned(),
                severity: adv.severity.clone(),
                summary: adv.summary.clone(),
                store_path: entry.path.clone(),
            });
        }
    }
    (findings.into_iter().collect(), whitelisted)
}

fn strip_output_suffix(ver: &str) -> &str {
    for suffix in ["-bin", "-lib", "-dev", "-out", "-man", "-doc", "-debug"] {
        if let Some(stripped) = ver.strip_suffix(suffix)
            && !stripped.is_empty()
        {
            return stripped;
        }
    }
    ver
}

/// Computes head-minus-base CVE diff (`(added, removed)`) by `(cve_id, package, version)`.
pub fn diff_findings(
    base: &[CveFinding],
    head: &[CveFinding],
) -> (Vec<CveFinding>, Vec<CveFinding>) {
    let base_keys: BTreeSet<(&str, &str, &str)> = base
        .iter()
        .map(|f| (f.cve_id.as_str(), f.package.as_str(), f.version.as_str()))
        .collect();
    let head_keys: BTreeSet<(&str, &str, &str)> = head
        .iter()
        .map(|f| (f.cve_id.as_str(), f.package.as_str(), f.version.as_str()))
        .collect();
    let added = head
        .iter()
        .filter(|f| {
            !base_keys.contains(&(f.cve_id.as_str(), f.package.as_str(), f.version.as_str()))
        })
        .cloned()
        .collect();
    let removed = base
        .iter()
        .filter(|f| {
            !head_keys.contains(&(f.cve_id.as_str(), f.package.as_str(), f.version.as_str()))
        })
        .cloned()
        .collect();
    (added, removed)
}

/// Persists scanned CVE findings for `(project_id, commit_id, system, attr)`.
pub(crate) async fn store_cve_findings(
    db: &DatabaseConnection,
    project_id: &ProjectId,
    commit_id: &str,
    system: &str,
    attr: &str,
    findings: &[CveFinding],
) -> Result<(), DbErr> {
    let json = serde_json::to_string(findings).unwrap_or_else(|_| "[]".to_owned());
    db.execute_raw(statement(
        "INSERT INTO shelter_cve_reports (project_id, commit_id, system, attr, findings_json, scanned_at)
         VALUES (?, ?, ?, ?, ?, ?)
         ON CONFLICT (project_id, commit_id, system, attr) DO UPDATE SET
             findings_json = excluded.findings_json,
             scanned_at = excluded.scanned_at",
        [
            project_id.as_str().into(),
            commit_id.into(),
            system.into(),
            attr.into(),
            json.into(),
            now_millis().into(),
        ],
    ))
    .await?;
    Ok(())
}

/// Reads stored CVE findings for `(project_id, commit_id)` keyed by `(system, attr)`.
pub(crate) async fn read_cve_findings(
    db: &DatabaseConnection,
    project_id: &ProjectId,
    commit_id: &str,
) -> Result<BTreeMap<(String, String), Vec<CveFinding>>, DbErr> {
    #[derive(FromQueryResult)]
    struct Row {
        system: String,
        attr: String,
        findings_json: String,
    }
    let rows = Row::find_by_statement(statement(
        "SELECT system, attr, findings_json FROM shelter_cve_reports
         WHERE project_id = ? AND commit_id = ?
         ORDER BY system, attr",
        [project_id.as_str().into(), commit_id.into()],
    ))
    .all(db)
    .await?;
    let mut out = BTreeMap::new();
    for row in rows {
        if let Ok(findings) = serde_json::from_str::<Vec<CveFinding>>(&row.findings_json) {
            out.insert((row.system, row.attr), findings);
        }
    }
    Ok(out)
}

/// Reads `.vulnix.toml` or `vulnix-whitelist.toml` from a repository commit, if present.
pub(crate) async fn load_repo_whitelist(
    state: &AppState,
    path: &ProjectPath,
    commit_hex: &str,
) -> Option<CveWhitelist> {
    let snap = state.registry.snapshot(path).await.ok()?;
    let cid = jj_lib::backend::CommitId::try_from_hex(commit_hex)?;
    for candidate in [".vulnix.toml", "vulnix-whitelist.toml"] {
        let Ok(rp) = RepoPathBuf::from_internal_string(candidate) else {
            continue;
        };
        if let Ok(PathRead::File(file)) = snap.read_path(&cid, &rp, Some(MAX_WHITELIST_BYTES)).await
            && file.kind == EntryKind::File
            && !file.truncated
            && let Some(text) = crate::server::repo::files::text(&file.bytes)
            && let Ok(wl) = CveWhitelist::parse_toml(text)
        {
            return Some(wl);
        }
    }
    None
}

/// Scans a set of closure snapshots `(attr, system, snapshot_json)` against the local vulnerability
/// database and persists the results into `shelter_cve_reports`.
pub(crate) async fn scan_and_store_snapshots(
    state: &AppState,
    project_id: &ProjectId,
    commit_id: &str,
    snapshots: &[(String, String, String)],
) {
    let db = VulnDb::load_from_data_dir(&state.data_dir);
    if db.is_empty() {
        return;
    }
    let today = Utc::now().date_naive();
    for (attr, system, snap_json) in snapshots {
        if let Ok(snap) = ClosureSnapshot::parse(snap_json) {
            let (findings, _) = scan_closure_snapshot(&db, &snap, None, today);
            let _ =
                store_cve_findings(&state.db, project_id, commit_id, system, attr, &findings).await;
        }
    }
}

/// Computes head-minus-base CVE diffs for every output that has both base and head closure
/// snapshots, applying the repository's `.vulnix.toml` / `vulnix-whitelist.toml` at `head_commit`.
pub(crate) async fn compute_proposal_cve_diffs(
    state: &AppState,
    path: &ProjectPath,
    project_id: &ProjectId,
    base_commit: &str,
    head_commit: &str,
    old_snaps: &BTreeMap<(String, String), String>,
    new_snaps: &BTreeMap<(String, String), String>,
) -> Vec<OutputCveDiff> {
    let db = VulnDb::load_from_data_dir(&state.data_dir);
    let stored_base = read_cve_findings(&state.db, project_id, base_commit)
        .await
        .unwrap_or_default();
    let stored_head = read_cve_findings(&state.db, project_id, head_commit)
        .await
        .unwrap_or_default();
    if db.is_empty() && stored_head.is_empty() && stored_base.is_empty() {
        return Vec::new();
    }
    let whitelist = load_repo_whitelist(state, path, head_commit).await;
    let today = Utc::now().date_naive();

    let mut keys: BTreeSet<(String, String)> = BTreeSet::new();
    keys.extend(new_snaps.keys().cloned());
    keys.extend(stored_head.keys().cloned());

    let mut diffs = Vec::new();
    for (system, attr) in keys {
        let key = (system.clone(), attr.clone());
        let (head_findings, wl_count) = if let Some(new_json) = new_snaps.get(&key)
            && !db.is_empty()
            && let Ok(snap) = ClosureSnapshot::parse(new_json)
        {
            scan_closure_snapshot(&db, &snap, whitelist.as_ref(), today)
        } else if let Some(stored) = stored_head.get(&key) {
            let mut wl_hits = 0i64;
            let filtered = stored
                .iter()
                .filter(|f| {
                    if whitelist.as_ref().is_some_and(|wl| {
                        wl.is_whitelisted(&f.package, &f.version, &f.cve_id, today)
                    }) {
                        wl_hits += 1;
                        false
                    } else {
                        true
                    }
                })
                .cloned()
                .collect();
            (filtered, wl_hits)
        } else {
            continue;
        };

        let base_findings = if let Some(old_json) = old_snaps.get(&key)
            && !db.is_empty()
            && let Ok(snap) = ClosureSnapshot::parse(old_json)
        {
            scan_closure_snapshot(&db, &snap, whitelist.as_ref(), today).0
        } else {
            stored_base.get(&key).cloned().unwrap_or_default()
        };

        let (added, removed) = diff_findings(&base_findings, &head_findings);
        if !added.is_empty() || !removed.is_empty() || wl_count > 0 {
            diffs.push(OutputCveDiff {
                system,
                attr,
                added,
                removed,
                whitelisted_count: wl_count,
            });
        }
    }
    diffs
}

/// Computes the full CVE report for `trunk()` of `path`.
pub(crate) async fn trunk_cves_inner(
    state: &AppState,
    path: &ProjectPath,
) -> crate::server::error::ApiResult<TrunkCveReport> {
    let snapshot = state.registry.snapshot(path).await?;
    let Ok(trunk_id) = snapshot.resolve("trunk()").await else {
        return Ok(TrunkCveReport {
            commit_id: None,
            outputs: Vec::new(),
            total_cves: 0,
        });
    };
    let trunk_hex = trunk_id.hex();
    let project = snapshot.project();
    let project_id = crate::server::proposals::rows::project_id(project);
    let snaps = project
        .storage
        .read_closure_snapshots(project.id, &trunk_hex)
        .await
        .unwrap_or_default();
    let stored = read_cve_findings(&state.db, &project_id, &trunk_hex)
        .await
        .unwrap_or_default();
    let db = VulnDb::load_from_data_dir(&state.data_dir);
    let whitelist = load_repo_whitelist(state, path, &trunk_hex).await;
    let today = Utc::now().date_naive();

    let mut keys: BTreeSet<(String, String)> = BTreeSet::new();
    keys.extend(snaps.keys().cloned());
    keys.extend(stored.keys().cloned());

    let mut outputs = Vec::new();
    let mut total_cves = 0i64;
    for (system, attr) in keys {
        let key = (system.clone(), attr.clone());
        let (findings, wl_count) = if let Some(snap_json) = snaps.get(&key)
            && !db.is_empty()
            && let Ok(snap) = ClosureSnapshot::parse(snap_json)
        {
            scan_closure_snapshot(&db, &snap, whitelist.as_ref(), today)
        } else {
            let list = stored.get(&key).cloned().unwrap_or_default();
            (list, 0)
        };
        total_cves += findings.len() as i64;
        outputs.push(OutputCveReport {
            system,
            attr,
            findings,
            whitelisted_count: wl_count,
        });
    }

    Ok(TrunkCveReport {
        commit_id: Some(trunk_hex),
        outputs,
        total_cves,
    })
}

/// Refreshes the shared local vulnerability DB from `feed_url` (OSV / NVD API v2 / compact JSON).
pub async fn refresh_vuln_db_from_url(data_dir: &Path, feed_url: &str) -> anyhow::Result<usize> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .build()?;
    let resp = client.get(feed_url).send().await?.error_for_status()?;
    let bytes = resp.bytes().await?;
    ensure!(
        bytes.len() <= MAX_VULN_FEED_BYTES,
        "vulnerability feed exceeds {MAX_VULN_FEED_BYTES} bytes"
    );
    let db = parse_vuln_feed_bytes(&bytes)?;
    let all: Vec<Advisory> = db.by_package.values().flatten().cloned().collect();
    let count = all.len();
    VulnDb::save_to_data_dir(data_dir, &all)?;
    Ok(count)
}

/// Spawns a daily background refresh task for `<data_dir>/vuln-db/advisories.json` when
/// `SHELTER_VULN_FEED_URL` is configured.
pub fn spawn_daily_refresh(data_dir: PathBuf) {
    let Ok(feed_url) = std::env::var("SHELTER_VULN_FEED_URL") else {
        return;
    };
    let feed_url = feed_url.trim().to_owned();
    if feed_url.is_empty() {
        return;
    }
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(24 * 3600));
        loop {
            interval.tick().await;
            match refresh_vuln_db_from_url(&data_dir, &feed_url).await {
                Ok(count) => tracing::info!(count, "refreshed local vulnerability DB"),
                Err(err) => tracing::warn!(%err, "daily vulnerability DB refresh failed"),
            }
        }
    });
}

#[treat::rpc(browser)]
pub async fn trunk_cve_report(
    state: &AppState,
    viewer: Extract<Visitor>,
    path: String,
) -> crate::server::error::ApiResult<TrunkCveReport> {
    let pp = match viewer.user() {
        Some(u) => access::project_path(state, &u.id, &path).await?,
        None => {
            let pp = ProjectPath::parse(&path).ok_or_else(|| {
                crate::server::error::ApiError::bad_request("bad_path", "Invalid project path")
            })?;
            let proj = projects::find_by_path(&state.db, pp.as_str())
                .await?
                .ok_or_else(|| {
                    crate::server::error::ApiError::not_found(
                        "project_not_found",
                        "project not found",
                    )
                })?;
            if proj.visibility != crate::server::enums::ProjectVisibility::Public {
                return Err(crate::server::error::ApiError::not_found(
                    "project_not_found",
                    "project not found",
                ));
            }
            pp
        }
    };
    trunk_cves_inner(state, &pp).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::nix_diff::ClosureEntry;

    #[test]
    fn nix_version_comparison_handles_numeric_and_pre() {
        assert_eq!(compare_nix_versions("3.4.1", "3.4.2"), Ordering::Less);
        assert_eq!(compare_nix_versions("3.4.10", "3.4.2"), Ordering::Greater);
        assert_eq!(compare_nix_versions("1.0-pre1", "1.0"), Ordering::Less);
        assert_eq!(compare_nix_versions("1.0", "1.0"), Ordering::Equal);
    }

    #[test]
    fn scans_closures_diffs_head_minus_base_and_respects_vulnix_whitelist() {
        let osv = serde_json::json!([
            {
                "id": "OSV-2026-1",
                "aliases": ["CVE-2026-1234"],
                "summary": "OpenSSL buffer issue",
                "database_specific": { "severity": "HIGH" },
                "affected": [{
                    "package": { "name": "openssl" },
                    "ranges": [{
                        "events": [
                            { "introduced": "3.4.0" },
                            { "fixed": "3.4.2" }
                        ]
                    }]
                }]
            },
            {
                "id": "CVE-2025-9999",
                "summary": "Pre-existing zlib issue",
                "affected": [{
                    "package": { "name": "zlib" },
                    "versions": ["1.3.1"]
                }]
            }
        ]);
        let db = parse_vuln_feed_bytes(osv.to_string().as_bytes()).unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 26).unwrap();

        let base_snap = ClosureSnapshot {
            version: 1,
            path: "/nix/store/00000000000000000000000000000000-app-1.0".into(),
            closure: vec![
                ClosureEntry {
                    path: "/nix/store/11111111111111111111111111111111-zlib-1.3.1".into(),
                    nar_size: 100,
                    references: vec![],
                },
                ClosureEntry {
                    path: "/nix/store/22222222222222222222222222222222-openssl-3.4.2".into(),
                    nar_size: 200,
                    references: vec![],
                },
            ],
            selected: vec![],
        };
        let head_snap = ClosureSnapshot {
            version: 1,
            path: "/nix/store/33333333333333333333333333333333-app-1.1".into(),
            closure: vec![
                ClosureEntry {
                    path: "/nix/store/11111111111111111111111111111111-zlib-1.3.1".into(),
                    nar_size: 100,
                    references: vec![],
                },
                ClosureEntry {
                    path: "/nix/store/44444444444444444444444444444444-openssl-3.4.1".into(),
                    nar_size: 200,
                    references: vec![],
                },
            ],
            selected: vec![],
        };

        let (base_cves, _) = scan_closure_snapshot(&db, &base_snap, None, today);
        let (head_cves, _) = scan_closure_snapshot(&db, &head_snap, None, today);
        let (added, removed) = diff_findings(&base_cves, &head_cves);
        // Only the newly introduced openssl CVE appears; pre-existing zlib CVE is omitted!
        assert_eq!(added.len(), 1);
        assert_eq!(added[0].cve_id, "CVE-2026-1234");
        assert_eq!(added[0].package, "openssl");
        assert_eq!(added[0].version, "3.4.1");
        assert!(removed.is_empty());

        // Vulnix-compatible TOML whitelist suppresses active entries and ignores expired ones.
        let wl_active = CveWhitelist::parse_toml(
            r#"
["openssl-3.4.1"]
cve = ["CVE-2026-1234"]
comment = "Not reachable"
until = "2027-01-01"
"#,
        )
        .unwrap();
        let (filtered, wl_count) = scan_closure_snapshot(&db, &head_snap, Some(&wl_active), today);
        assert_eq!(wl_count, 1);
        assert!(filtered.iter().all(|f| f.cve_id != "CVE-2026-1234"));

        let wl_expired = CveWhitelist::parse_toml(
            r#"
["openssl-3.4.1"]
cve = ["CVE-2026-1234"]
until = "2026-01-01"
"#,
        )
        .unwrap();
        let (unfiltered, wl_count2) =
            scan_closure_snapshot(&db, &head_snap, Some(&wl_expired), today);
        assert_eq!(wl_count2, 0);
        assert!(unfiltered.iter().any(|f| f.cve_id == "CVE-2026-1234"));
    }

    #[test]
    fn parses_nvd_api_v2_feed_payloads() {
        let nvd = serde_json::json!({
            "vulnerabilities": [{
                "cve": {
                    "id": "CVE-2026-5555",
                    "descriptions": [{ "lang": "en", "value": "curl issue" }],
                    "metrics": {
                        "cvssMetricV31": [{ "cvssData": { "baseSeverity": "CRITICAL" } }]
                    },
                    "configurations": [{
                        "nodes": [{
                            "cpeMatch": [{
                                "vulnerable": true,
                                "criteria": "cpe:2.3:a:haxx:curl:*:*:*:*:*:*:*:*",
                                "versionStartIncluding": "8.0.0",
                                "versionEndExcluding": "8.11.0"
                            }]
                        }]
                    }]
                }
            }]
        });
        let db = parse_vuln_feed_bytes(nvd.to_string().as_bytes()).unwrap();
        assert_eq!(db.matching_advisories("curl", "8.10.1").len(), 1);
        assert_eq!(db.matching_advisories("curl", "8.11.0").len(), 0);
    }
}
