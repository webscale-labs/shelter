//! The server's vulnerability database: which versions of which packages an advisory affects, read
//! from OSV records and NVD API 2.0 responses, and one parsed copy shared by every request.
//!
//! Nix store paths name a package and a version, but not where it comes from. An advisory is
//! therefore matched only where the name can't mean another package ([`Scope`]).

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufReader, BufWriter, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::{Context as _, bail, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::server::nix_diff::compare_nix_versions;

/// The largest database file that is saved or loaded.
pub(crate) const MAX_DB_BYTES: u64 = 256 << 20;
const MAX_SUMMARY_CHARS: usize = 200;
/// Bump it when the stored advisories mean something else: a file of another format isn't loaded.
const FORMAT: u32 = 2;

/// What the package name of an advisory names. A language's package matches only a store path with
/// that language's prefix (`python3.12-urllib3`), and any other advisory only one without: the npm
/// or PyPI package `openssl` is not the C library.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Scope {
    #[default]
    System,
    Python,
    Ruby,
    Perl,
    Ocaml,
    R,
}

impl Scope {
    /// The scope of an OSV ecosystem, or `None` for one whose packages a store path can't be told
    /// to be. Distributions are left out because their fixed versions name their own patched
    /// builds (`3.0.11-1~deb12u2`), which says nothing about the upstream version.
    fn of_ecosystem(ecosystem: Option<&str>) -> Option<Self> {
        let Some(ecosystem) = ecosystem else {
            return Some(Self::System);
        };
        match ecosystem.split(':').next().unwrap_or(ecosystem) {
            "" | "OSS-Fuzz" | "Bitnami" | "Linux" => Some(Self::System),
            "PyPI" => Some(Self::Python),
            "RubyGems" => Some(Self::Ruby),
            "CPAN" => Some(Self::Perl),
            "opam" => Some(Self::Ocaml),
            "CRAN" => Some(Self::R),
            _ => None,
        }
    }

    /// The scope of a CPE's target software, or `None` for software that isn't part of a Linux
    /// closure under its own name (a WordPress plugin, a Windows build).
    fn of_target(target: &str) -> Option<Self> {
        match target {
            "" | "*" | "-" | "linux" | "linux_kernel" | "unix" | "nixos" => Some(Self::System),
            "python" => Some(Self::Python),
            "ruby" => Some(Self::Ruby),
            "perl" => Some(Self::Perl),
            "r" => Some(Self::R),
            _ => None,
        }
    }
}

/// A run of affected versions. Without either end it is open there, so without both it is every
/// version.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct VersionRange {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    from: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    from_excluded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    to: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    to_included: bool,
}

impl VersionRange {
    fn contains(&self, version: &str) -> bool {
        let after_start =
            self.from
                .as_deref()
                .is_none_or(|from| match compare_nix_versions(version, from) {
                    Ordering::Greater => true,
                    Ordering::Equal => !self.from_excluded,
                    Ordering::Less => false,
                });
        after_start
            && self
                .to
                .as_deref()
                .is_none_or(|to| match compare_nix_versions(version, to) {
                    Ordering::Less => true,
                    Ordering::Equal => self.to_included,
                    Ordering::Greater => false,
                })
    }
}

/// The versions of one package that one vulnerability affects.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Advisory {
    /// The CVE, or the advisory's own ID if it has none.
    pub id: String,
    pub package: String,
    #[serde(default)]
    pub scope: Scope,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ranges: Vec<VersionRange>,
    /// Affected versions listed one by one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub versions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

impl Advisory {
    fn affects(&self, version: &str) -> bool {
        self.versions
            .iter()
            .any(|listed| compare_nix_versions(listed, version) == Ordering::Equal)
            || self.ranges.iter().any(|range| range.contains(version))
    }
}

/// The advisories by package.
#[derive(Debug, Default)]
pub(crate) struct VulnDb {
    by_package: HashMap<Scope, HashMap<String, Vec<Advisory>>>,
    /// When the feed was read.
    pub updated_at: Option<DateTime<Utc>>,
}

impl VulnDb {
    pub(crate) fn new(
        advisories: impl IntoIterator<Item = Advisory>,
        updated_at: Option<DateTime<Utc>>,
    ) -> Self {
        let mut by_package: HashMap<Scope, HashMap<String, Vec<Advisory>>> = HashMap::new();
        for advisory in advisories {
            by_package
                .entry(advisory.scope)
                .or_default()
                .entry(package_key(&advisory.package))
                .or_default()
                .push(advisory);
        }
        Self {
            by_package,
            updated_at,
        }
    }

    /// The advisories that affect `version` of the Nix package `pname`, one for each ID.
    pub(crate) fn matching(&self, pname: &str, version: &str) -> Vec<&Advisory> {
        let (scope, name) = identify(pname);
        let version = without_output(version);
        if version.is_empty() {
            return Vec::new();
        }
        let mut seen = HashSet::new();
        self.by_package
            .get(&scope)
            .and_then(|packages| packages.get(&name))
            .into_iter()
            .flatten()
            .filter(|advisory| advisory.affects(version) && seen.insert(advisory.id.as_str()))
            .collect()
    }

    /// Reads the file that [`save`] wrote, or an OSV or NVD document put in its place.
    fn read(path: &Path) -> anyhow::Result<Self> {
        let file = std::fs::File::open(path)?;
        let size = file.metadata()?.len();
        ensure!(
            size <= MAX_DB_BYTES,
            "{size} bytes, more than the limit of {MAX_DB_BYTES}"
        );
        let mut bytes = Vec::with_capacity(usize::try_from(size)?);
        BufReader::new(file.take(MAX_DB_BYTES)).read_to_end(&mut bytes)?;
        #[derive(Deserialize)]
        struct Probe {
            format: Option<u32>,
        }
        let probe = serde_json::from_slice::<Probe>(&bytes);
        let db = match probe {
            Ok(Probe {
                format: Some(FORMAT),
            }) => {
                let saved: Saved = serde_json::from_slice(&bytes)?;
                Self::new(
                    saved.advisories,
                    DateTime::from_timestamp_millis(saved.updated_at),
                )
            }
            Ok(Probe {
                format: Some(other),
            }) => bail!("format {other} of another Shelter version"),
            Ok(Probe { format: None }) | Err(_) => {
                Self::new(parse_document(&bytes)?.advisories, None)
            }
        };
        ensure!(!db.by_package.is_empty(), "no advisories in it");
        Ok(db)
    }
}

#[derive(Deserialize)]
struct Saved {
    updated_at: i64,
    advisories: Vec<Advisory>,
}

/// Replaces the database at `path` in one step; the old one stays if `advisories` is empty or too
/// large to load again.
pub(crate) fn save(path: &Path, advisories: &[Advisory]) -> anyhow::Result<()> {
    #[derive(Serialize)]
    struct Saving<'a> {
        format: u32,
        updated_at: i64,
        advisories: &'a [Advisory],
    }
    ensure!(!advisories.is_empty(), "the feed has no advisories");
    let dir = path.parent().context("no directory")?;
    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    let mut writer = BufWriter::new(&mut file);
    serde_json::to_writer(
        &mut writer,
        &Saving {
            format: FORMAT,
            updated_at: Utc::now().timestamp_millis(),
            advisories,
        },
    )?;
    writer.flush()?;
    drop(writer);
    let size = file.as_file().metadata()?.len();
    ensure!(
        size <= MAX_DB_BYTES,
        "the database would take {size} bytes, more than the limit of {MAX_DB_BYTES}; choose a \
         smaller feed"
    );
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

/// Whether there is a database to scan with.
#[derive(Clone, Debug)]
pub(crate) enum DbState {
    Missing,
    /// Why it can't be used.
    Unreadable(String),
    Ready(Arc<VulnDb>),
}

impl DbState {
    /// The database, or why nothing can be scanned.
    pub(crate) fn ready(self) -> Result<Arc<VulnDb>, String> {
        match self {
            Self::Ready(db) => Ok(db),
            Self::Missing => Err("this server has no vulnerability database".to_owned()),
            Self::Unreadable(error) => {
                Err(format!("the vulnerability database can't be read: {error}"))
            }
        }
    }
}

type Stamp = (SystemTime, u64);

/// The one parsed copy of the database file, read again when the file changes.
#[derive(Debug)]
pub struct VulnStore {
    path: PathBuf,
    loaded: tokio::sync::Mutex<Option<(Stamp, DbState)>>,
}

impl VulnStore {
    pub fn new(data_dir: &Path) -> Arc<Self> {
        Arc::new(Self {
            path: data_dir.join("vuln-db").join("advisories.json"),
            loaded: tokio::sync::Mutex::new(None),
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Requests that arrive while the file is parsed wait for that one copy.
    pub(crate) async fn get(&self) -> DbState {
        let mut loaded = self.loaded.lock().await;
        let stamp = match std::fs::metadata(&self.path).and_then(|m| Ok((m.modified()?, m.len()))) {
            Ok(stamp) => stamp,
            Err(error) => {
                *loaded = None;
                return if error.kind() == std::io::ErrorKind::NotFound {
                    DbState::Missing
                } else {
                    DbState::Unreadable(error.to_string())
                };
            }
        };
        if let Some((known, state)) = &*loaded
            && *known == stamp
        {
            return state.clone();
        }
        let path = self.path.clone();
        let read = tokio::task::spawn_blocking(move || VulnDb::read(&path)).await;
        let state = match read.map_err(anyhow::Error::from).flatten() {
            Ok(db) => DbState::Ready(Arc::new(db)),
            Err(error) => {
                tracing::warn!(path = %self.path.display(), error = format_args!("{error:#}"), "cannot read the vulnerability database");
                DbState::Unreadable(format!("{error:#}"))
            }
        };
        *loaded = Some((stamp, state.clone()));
        state
    }
}

/// One downloaded document.
#[derive(Debug, Default)]
pub(crate) struct Document {
    pub advisories: Vec<Advisory>,
    /// How many CVEs or OSV records it has.
    pub records: usize,
    /// The page of an NVD response.
    pub page: Option<Page>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Page {
    pub start_index: u64,
    pub total_results: u64,
}

/// Reads an NVD API 2.0 response, an OSV record, or an array of OSV records. Anything else, such
/// as the error object of a server, is refused.
pub(crate) fn parse_document(bytes: &[u8]) -> anyhow::Result<Document> {
    let json: JsonValue = serde_json::from_slice(bytes).context("not a JSON document")?;
    if let Some(entries) = json.get("vulnerabilities").and_then(JsonValue::as_array) {
        let mut advisories = Vec::new();
        for entry in entries {
            let cve = entry
                .get("cve")
                .context("a vulnerability without `cve`: not an NVD API 2.0 response")?;
            advisories.extend(nvd_advisories(cve)?);
        }
        return Ok(Document {
            advisories,
            records: entries.len(),
            page: Page::deserialize(&json).ok(),
        });
    }
    let records = match &json {
        JsonValue::Array(records) => records.as_slice(),
        record => std::slice::from_ref(record),
    };
    let mut advisories = Vec::new();
    for record in records {
        advisories.extend(osv_advisories(record)?);
    }
    Ok(Document {
        advisories,
        records: records.len(),
        page: None,
    })
}

fn text<'a>(json: &'a JsonValue, name: &str) -> Option<&'a str> {
    json.get(name)?.as_str()
}

fn list<'a>(json: &'a JsonValue, name: &str) -> &'a [JsonValue] {
    json.get(name)
        .and_then(JsonValue::as_array)
        .map_or(&[], Vec::as_slice)
}

fn shorten(summary: &str) -> String {
    let line = summary.trim();
    match line.char_indices().nth(MAX_SUMMARY_CHARS) {
        Some((end, _)) => format!("{}…", line[..end].trim_end()),
        None => line.to_owned(),
    }
}

/// The advisories of an [OSV](https://ossf.github.io/osv-schema/) record.
fn osv_advisories(record: &JsonValue) -> anyhow::Result<Vec<Advisory>> {
    let id = text(record, "id").filter(|_| {
        // Every OSV record has `modified`; `affected` is optional.
        record.get("modified").is_some() || record.get("affected").is_some()
    });
    let id = id.context("not an OSV record or an NVD API 2.0 response")?;
    if record.get("withdrawn").is_some_and(|at| !at.is_null()) {
        return Ok(Vec::new());
    }
    let cve = |id: &&str| id.starts_with("CVE-");
    let aliases = list(record, "aliases").iter().filter_map(JsonValue::as_str);
    let id = Some(id)
        .filter(cve)
        .or_else(|| aliases.filter(cve).min())
        .unwrap_or(id);
    let summary = text(record, "summary")
        .or_else(|| text(record, "details"))
        .map(shorten);
    let severity = record
        .pointer("/database_specific/severity")
        .and_then(JsonValue::as_str)
        .map(str::to_ascii_lowercase);
    let mut advisories = Vec::new();
    for affected in list(record, "affected") {
        let Some(package) = affected.get("package") else {
            // Only a Git repository, whose commits a store path doesn't name.
            continue;
        };
        let (Some(scope), Some(name)) = (
            Scope::of_ecosystem(text(package, "ecosystem")),
            text(package, "name"),
        ) else {
            continue;
        };
        let ranges: Vec<VersionRange> = list(affected, "ranges")
            .iter()
            // The events of a `GIT` range are commits, not versions.
            .filter(|range| text(range, "type") != Some("GIT"))
            .flat_map(|range| osv_ranges(list(range, "events")))
            .collect();
        let versions: Vec<String> = list(affected, "versions")
            .iter()
            .filter_map(JsonValue::as_str)
            .map(|tag| version_of_tag(name, tag))
            .collect();
        if ranges.is_empty() && versions.is_empty() {
            continue;
        }
        advisories.push(Advisory {
            id: id.to_owned(),
            package: name.to_owned(),
            scope,
            ranges,
            versions,
            severity: severity.clone(),
            summary: summary.clone(),
        });
    }
    Ok(advisories)
}

/// The affected runs of one OSV range, whose events come in no particular order.
fn osv_ranges(events: &[JsonValue]) -> Vec<VersionRange> {
    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum Event {
        Fixed,
        Introduced,
        LastAffected,
    }
    let mut ordered: Vec<(Option<&str>, Event)> = events
        .iter()
        .flat_map(|event| {
            [
                // "0" stands before every version.
                text(event, "introduced")
                    .map(|version| ((version != "0").then_some(version), Event::Introduced)),
                text(event, "fixed").map(|version| (Some(version), Event::Fixed)),
                text(event, "last_affected").map(|version| (Some(version), Event::LastAffected)),
            ]
        })
        .flatten()
        .collect();
    ordered.sort_by(|(a, a_event), (b, b_event)| {
        match (a, b) {
            (Some(a), Some(b)) => compare_nix_versions(a, b),
            (a, b) => a.is_some().cmp(&b.is_some()),
        }
        .then(a_event.cmp(b_event))
    });
    let mut ranges = Vec::new();
    let mut open: Option<VersionRange> = None;
    for (version, event) in ordered {
        match event {
            Event::Introduced => {
                open.get_or_insert_with(|| VersionRange {
                    from: version.map(str::to_owned),
                    ..VersionRange::default()
                });
            }
            Event::Fixed | Event::LastAffected => {
                if let Some(mut range) = open.take() {
                    range.to = version.map(str::to_owned);
                    range.to_included = event == Event::LastAffected;
                    ranges.push(range);
                }
            }
        }
    }
    ranges.extend(open);
    ranges
}

/// The version that a release tag of `package` names: `openssl-3.0.1`, `curl-8_1_0`, `v1.3.1`.
fn version_of_tag(package: &str, tag: &str) -> String {
    let rest = tag
        .get(..package.len())
        .filter(|start| start.eq_ignore_ascii_case(package))
        .map_or(tag, |_| tag[package.len()..].trim_start_matches(['-', '_']));
    let rest = rest
        .strip_prefix(['v', 'V'])
        .filter(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
        .unwrap_or(rest);
    if rest.contains('.') {
        rest.to_owned()
    } else {
        rest.replace('_', ".")
    }
}

/// The advisories of the `cve` object of an NVD API 2.0 response, one for each product.
fn nvd_advisories(cve: &JsonValue) -> anyhow::Result<Vec<Advisory>> {
    let id = text(cve, "id").context("a CVE without an ID")?;
    if text(cve, "vulnStatus") == Some("Rejected") {
        return Ok(Vec::new());
    }
    let summary = list(cve, "descriptions")
        .iter()
        .find(|description| text(description, "lang") == Some("en"))
        .and_then(|description| text(description, "value"))
        .map(shorten);
    let severity = [
        "/metrics/cvssMetricV40/0/cvssData/baseSeverity",
        "/metrics/cvssMetricV31/0/cvssData/baseSeverity",
        "/metrics/cvssMetricV30/0/cvssData/baseSeverity",
        "/metrics/cvssMetricV2/0/baseSeverity",
    ]
    .into_iter()
    .find_map(|pointer| cve.pointer(pointer)?.as_str())
    .map(str::to_ascii_lowercase);
    let mut products: BTreeMap<(Scope, String), (Vec<VersionRange>, Vec<String>)> = BTreeMap::new();
    let criteria = list(cve, "configurations")
        .iter()
        .flat_map(|configuration| list(configuration, "nodes"))
        .flat_map(|node| list(node, "cpeMatch"))
        .filter(|criterion| criterion.get("vulnerable") == Some(&JsonValue::Bool(true)));
    for criterion in criteria {
        // cpe:2.3:part:vendor:product:version:update:edition:language:sw_edition:target_sw:…
        let cpe = split_cpe(text(criterion, "criteria").unwrap_or_default());
        let field = |index: usize| cpe.get(index).map_or("", String::as_str);
        let (part, product, version, update) = (field(2), field(4), field(5), field(6));
        let Some(scope) = Scope::of_target(field(10)) else {
            continue;
        };
        if !matches!(part, "a" | "o") || matches!(product, "" | "*" | "-") {
            continue;
        }
        let (ranges, versions) = products.entry((scope, product.to_owned())).or_default();
        match version {
            "*" | "" => {
                let bound = |name| text(criterion, name).map(str::to_owned);
                let (from_included, from_excluded) = (
                    bound("versionStartIncluding"),
                    bound("versionStartExcluding"),
                );
                let (to_included, to_excluded) =
                    (bound("versionEndIncluding"), bound("versionEndExcluding"));
                ranges.push(VersionRange {
                    from_excluded: from_excluded.is_some(),
                    from: from_excluded.or(from_included),
                    to_included: to_excluded.is_none() && to_included.is_some(),
                    to: to_excluded.or(to_included),
                });
            }
            // "Not applicable": no version to compare with.
            "-" => (),
            version if matches!(update, "" | "*" | "-") => versions.push(version.to_owned()),
            version => versions.push(format!("{version}{update}")),
        }
    }
    Ok(products
        .into_iter()
        .filter(|(_, (ranges, versions))| !ranges.is_empty() || !versions.is_empty())
        .map(|((scope, package), (ranges, versions))| Advisory {
            id: id.to_owned(),
            package,
            scope,
            ranges,
            versions,
            severity: severity.clone(),
            summary: summary.clone(),
        })
        .collect())
}

/// The fields of a CPE 2.3 name, where a backslash quotes the next character.
fn split_cpe(cpe: &str) -> Vec<String> {
    let mut fields = vec![String::new()];
    let mut chars = cpe.chars();
    while let Some(c) = chars.next() {
        let quoted = if c == '\\' { chars.next() } else { None };
        match (c, quoted) {
            (':', _) => fields.push(String::new()),
            (c, quoted) => {
                if let Some(field) = fields.last_mut() {
                    field.push(quoted.unwrap_or(c));
                }
            }
        }
    }
    fields
}

/// The scope of a Nix package name and the key of the package in it.
fn identify(pname: &str) -> (Scope, String) {
    let lower = pname.to_ascii_lowercase();
    for (prefix, scope) in [
        ("python", Scope::Python),
        ("pypy", Scope::Python),
        ("ruby", Scope::Ruby),
        ("perl", Scope::Perl),
        ("ocaml", Scope::Ocaml),
    ] {
        // `python3.12-urllib3`; the interpreter itself is `python3`.
        if let Some((version, name)) = lower
            .strip_prefix(prefix)
            .and_then(|rest| rest.split_once('-'))
            && version.starts_with(|c: char| c.is_ascii_digit())
            && version.bytes().all(|b| b.is_ascii_digit() || b == b'.')
            && !matches!(name, "" | "minimal")
        {
            return (scope, package_key(name));
        }
    }
    if let Some(name) = lower.strip_prefix("r-").filter(|name| !name.is_empty()) {
        return (Scope::R, package_key(name));
    }
    let name = lower
        .strip_suffix("-minimal-libs")
        .or_else(|| lower.strip_suffix("-minimal"))
        .unwrap_or(&lower);
    // What nixpkgs names differently from the CPE dictionary.
    let name = match name {
        "python3" => "python",
        "nodejs" | "nodejs-slim" => "node.js",
        "linux" => "linux-kernel",
        "expat" => "libexpat",
        "krb5" => "kerberos-5",
        name => name,
    };
    (Scope::System, package_key(name))
}

/// `name` without the differences between how feeds and Nix write the same name.
pub(crate) fn package_key(name: &str) -> String {
    let key: String = name
        .trim()
        .chars()
        .map(|c| match c {
            '_' | '.' => '-',
            c => c.to_ascii_lowercase(),
        })
        .collect();
    if key == "kernel" {
        // How OSV's Linux ecosystem names it.
        return "linux-kernel".to_owned();
    }
    key
}

/// The version of a store path name without the output that it ends with (`3.4.1-dev`).
pub(crate) fn without_output(version: &str) -> &str {
    [
        "-bin", "-lib", "-dev", "-out", "-man", "-doc", "-devdoc", "-info", "-debug", "-static",
    ]
    .into_iter()
    .find_map(|suffix| version.strip_suffix(suffix))
    .filter(|rest| !rest.is_empty())
    .unwrap_or(version)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn db(document: &JsonValue) -> VulnDb {
        let document = parse_document(document.to_string().as_bytes()).unwrap();
        VulnDb::new(document.advisories, None)
    }

    fn affected(db: &VulnDb, pname: &str, versions: &[&str]) -> Vec<bool> {
        versions
            .iter()
            .map(|version| !db.matching(pname, version).is_empty())
            .collect()
    }

    /// GO-2024-2963 and GHSA records in the shape osv.dev serves them.
    #[test]
    fn osv_ranges_keep_each_interval_and_open_ends() {
        let record = |events: JsonValue| {
            json!({
                "schema_version": "1.6.0",
                "id": "GHSA-34jh-p97f-mpxf",
                "modified": "2024-10-30T19:23:51Z",
                "published": "2024-06-17T21:37:20Z",
                "aliases": ["PYSEC-2024-999", "CVE-2024-37891"],
                "summary": "urllib3's Proxy-Authorization request header isn't stripped",
                "affected": [{
                    "package": { "ecosystem": "PyPI", "name": "urllib3", "purl": "pkg:pypi/urllib3" },
                    "ranges": [{ "type": "ECOSYSTEM", "events": events }]
                }],
                "database_specific": { "severity": "MODERATE", "cwe_ids": ["CWE-669"] }
            })
        };
        let two = db(&record(json!([
            { "introduced": "2.0.0" }, { "fixed": "2.2.2" },
            { "introduced": "0" }, { "fixed": "1.26.19" }
        ])));
        assert_eq!(
            affected(
                &two,
                "python3.12-urllib3",
                &["1.26.18", "1.26.19", "2.0.0", "2.2.1", "2.2.2"]
            ),
            [true, false, true, true, false]
        );
        let found = two.matching("python3.12-urllib3", "2.2.1")[0];
        assert_eq!(found.id, "CVE-2024-37891");
        assert_eq!(found.severity.as_deref(), Some("moderate"));

        let unfixed = db(&record(json!([{ "introduced": "0" }])));
        assert_eq!(
            affected(&unfixed, "python3.12-urllib3", &["1.0", "99"]),
            [true, true]
        );
        let last = db(&record(
            json!([{ "introduced": "1.5" }, { "last_affected": "1.9" }]),
        ));
        assert_eq!(
            affected(&last, "python3.12-urllib3", &["1.4", "1.5", "1.9", "1.9.1"]),
            [false, true, true, false]
        );
    }

    #[test]
    fn git_ranges_and_foreign_ecosystems_match_nothing() {
        let fuzz = db(&json!({
            "id": "OSV-2021-1234",
            "modified": "2023-02-01T00:00:00Z",
            "summary": "Heap-buffer-overflow in inflate",
            "affected": [{
                "package": { "name": "openssl", "ecosystem": "OSS-Fuzz", "purl": "pkg:generic/openssl" },
                "ranges": [{
                    "type": "GIT",
                    "repo": "https://github.com/openssl/openssl.git",
                    "events": [
                        { "introduced": "0b1a0a4d8e2b3c5f6a7b8c9d0e1f2a3b4c5d6e7f" },
                        { "fixed": "8f3a1b2c3d4e5f60718293a4b5c6d7e8f9012345" }
                    ]
                }],
                "versions": ["openssl-3.0.1", "openssl-3.0.2"]
            }]
        }));
        assert_eq!(
            affected(&fuzz, "openssl", &["3.0.0", "3.0.1", "3.0.2-dev", "3.4.1"]),
            [false, true, true, false]
        );
        let ecosystem = |ecosystem: &str| {
            db(&json!({
                "id": "GHSA-xxxx-xxxx-xxxx",
                "modified": "2024-01-01T00:00:00Z",
                "affected": [{
                    "package": { "ecosystem": ecosystem, "name": "openssl" },
                    "ranges": [{ "type": "ECOSYSTEM", "events": [{ "introduced": "0" }] }]
                }]
            }))
        };
        for foreign in ["npm", "crates.io", "Debian:12", "PyPI"] {
            assert_eq!(
                affected(&ecosystem(foreign), "openssl", &["3.4.1"]),
                [false],
                "{foreign}"
            );
        }
        assert_eq!(
            affected(&ecosystem("PyPI"), "python3.13-openssl", &["3.4.1"]),
            [true]
        );
        assert_eq!(
            affected(&ecosystem("Bitnami"), "openssl", &["3.4.1"]),
            [true]
        );
        assert!(ecosystem("Bitnami").matching("openssl", "").is_empty());
    }

    #[test]
    fn withdrawn_records_and_rejected_cves_are_dropped() {
        let osv = json!({
            "id": "PYSEC-2023-1", "modified": "2024-01-01T00:00:00Z",
            "withdrawn": "2024-01-02T00:00:00Z",
            "affected": [{ "package": { "ecosystem": "PyPI", "name": "a" }, "versions": ["1"] }]
        });
        assert!(
            parse_document(osv.to_string().as_bytes())
                .unwrap()
                .advisories
                .is_empty()
        );
        let nvd = nvd(
            "Rejected",
            &json!([cpe("cpe:2.3:a:haxx:curl:*:*:*:*:*:*:*:*", json!({}))]),
        );
        assert!(
            parse_document(nvd.to_string().as_bytes())
                .unwrap()
                .advisories
                .is_empty()
        );
    }

    fn cpe(criteria: &str, bounds: JsonValue) -> JsonValue {
        let mut criterion = json!({
            "vulnerable": true,
            "criteria": criteria,
            "matchCriteriaId": "8E6E7A2F-3C5D-4F3B-9D5C-0A1B2C3D4E5F"
        });
        criterion
            .as_object_mut()
            .unwrap()
            .extend(bounds.as_object().unwrap().clone());
        criterion
    }

    /// A page of `services.nvd.nist.gov/rest/json/cves/2.0`.
    fn nvd(status: &str, criteria: &JsonValue) -> JsonValue {
        json!({
            "resultsPerPage": 1, "startIndex": 0, "totalResults": 1,
            "format": "NVD_CVE", "version": "2.0", "timestamp": "2024-11-01T00:00:00.000",
            "vulnerabilities": [{ "cve": {
                "id": "CVE-2024-24790",
                "sourceIdentifier": "security@golang.org",
                "vulnStatus": status,
                "descriptions": [
                    { "lang": "es", "value": "Los métodos" },
                    { "lang": "en", "value": "The various Is methods did not work as expected." }
                ],
                "metrics": { "cvssMetricV31": [{
                    "source": "nvd@nist.gov", "type": "Primary",
                    "cvssData": { "version": "3.1", "baseScore": 9.8, "baseSeverity": "CRITICAL" }
                }] },
                "configurations": [{ "nodes": [
                    { "operator": "OR", "negate": false, "cpeMatch": criteria }
                ] }]
            } }]
        })
    }

    #[test]
    fn nvd_ranges_match_per_criterion() {
        let go = db(&nvd(
            "Analyzed",
            &json!([
                cpe(
                    "cpe:2.3:a:golang:go:*:*:*:*:*:*:*:*",
                    json!({ "versionEndExcluding": "1.21.11" })
                ),
                cpe(
                    "cpe:2.3:a:golang:go:*:*:*:*:*:*:*:*",
                    json!({
                        "versionStartIncluding": "1.22.0", "versionEndExcluding": "1.22.4"
                    })
                ),
                cpe("cpe:2.3:a:golang:go:1.23.0:rc1:*:*:*:*:*:*", json!({})),
            ]),
        ));
        assert_eq!(
            affected(
                &go,
                "go",
                &[
                    "1.21.5",
                    "1.21.11",
                    "1.22.0",
                    "1.22.4",
                    "1.23.0",
                    "1.23.0-rc1"
                ]
            ),
            [true, false, true, false, false, true]
        );
        let found = go.matching("go", "1.21.5")[0];
        assert_eq!(found.severity.as_deref(), Some("critical"));
        assert!(found.summary.as_deref().unwrap().starts_with("The various"));

        let every = db(&nvd(
            "Analyzed",
            &json!([cpe("cpe:2.3:a:x:tool:*:*:*:*:*:*:*:*", json!({}))]),
        ));
        assert_eq!(affected(&every, "tool", &["0.1", "12"]), [true, true]);
        let excluded = db(&nvd(
            "Analyzed",
            &json!([cpe(
                "cpe:2.3:a:x:tool:*:*:*:*:*:*:*:*",
                json!({
                    "versionStartExcluding": "1.0", "versionEndIncluding": "2.0"
                })
            )]),
        ));
        assert_eq!(
            affected(&excluded, "tool", &["1.0", "1.1", "2.0", "2.0.1"]),
            [false, true, true, false]
        );
        for other in [
            "cpe:2.3:a:x:tool:-:*:*:*:*:*:*:*",
            "cpe:2.3:a:x:tool:*:*:*:*:*:wordpress:*:*",
            "cpe:2.3:h:x:tool:*:*:*:*:*:*:*:*",
        ] {
            let other = db(&nvd("Analyzed", &json!([cpe(other, json!({}))])));
            assert_eq!(affected(&other, "tool", &["1.0"]), [false]);
        }
        let kernel = db(&nvd(
            "Analyzed",
            &json!([cpe(
                "cpe:2.3:o:linux:linux_kernel:*:*:*:*:*:*:*:*",
                json!({ "versionEndExcluding": "6.12.4" }),
            )]),
        ));
        assert_eq!(
            affected(&kernel, "linux", &["6.12.3", "6.12.4"]),
            [true, false]
        );
    }

    #[test]
    fn pre_releases_sort_as_in_nix() {
        let range = VersionRange {
            to: Some("2.3.1".into()),
            ..VersionRange::default()
        };
        assert!(range.contains("2.3rc1"));
        assert!(range.contains("2.3.1pre1"));
        assert!(!range.contains("2.3.1"));
    }

    #[test]
    fn names_of_interpreters_and_quoted_products() {
        assert_eq!(identify("python3"), (Scope::System, "python".into()));
        assert_eq!(
            identify("python3-minimal"),
            (Scope::System, "python".into())
        );
        assert_eq!(identify("nodejs-slim"), (Scope::System, "node-js".into()));
        assert_eq!(
            identify("ruby3.3.6-nokogiri"),
            (Scope::Ruby, "nokogiri".into())
        );
        assert_eq!(split_cpe(r"cpe:2.3:a:x:lib\:c\+\+:1")[4], "lib:c++");
    }

    #[tokio::test]
    async fn one_copy_is_shared_until_the_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let store = VulnStore::new(dir.path());
        assert!(matches!(store.get().await, DbState::Missing));

        let advisory = |id: &str| Advisory {
            id: id.into(),
            package: "zlib".into(),
            scope: Scope::System,
            ranges: vec![VersionRange::default()],
            versions: vec![],
            severity: None,
            summary: None,
        };
        save(store.path(), &[advisory("CVE-1")]).unwrap();
        let (DbState::Ready(a), DbState::Ready(b)) = tokio::join!(store.get(), store.get()) else {
            panic!("not loaded");
        };
        assert!(Arc::ptr_eq(&a, &b));
        assert!(a.updated_at.is_some());

        assert!(save(store.path(), &[]).is_err());
        save(store.path(), &[advisory("CVE-1"), advisory("CVE-22")]).unwrap();
        let DbState::Ready(new) = store.get().await else {
            panic!("not reloaded");
        };
        assert_eq!(new.matching("zlib", "1.3.1").len(), 2);

        // What earlier versions saved lost the open ends of ranges.
        std::fs::write(store.path(), r#"[{"id":"CVE-1","package":"zlib"}]"#).unwrap();
        assert!(matches!(store.get().await, DbState::Unreadable(_)));
    }
}
