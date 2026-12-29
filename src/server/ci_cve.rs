//! Known vulnerabilities in the runtime closures that CI built: all of trunk's, and what a proposal
//! adds to or removes from them (`agent-docs/flake-page.md`).
//!
//! Every report scans the recorded closures with the current database ([`super::vuln_db`]), so an
//! advisory from today also shows in what was built last month. A report that couldn't be made says
//! so: an output without a closure is not scanned, which is not the same as having no CVEs.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use anyhow::{Context as _, bail, ensure};
use chrono::{DateTime, NaiveDate, Utc};
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPathBuf;
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::Visitor;
use crate::server::built_closures::{self, BuiltClosure, Closures, OutputKey};
use crate::server::ci_manifest::{Change, FlakeChange};
use crate::server::ci_shelter_pins;
use crate::server::error::{ApiError, ApiResult};
use crate::server::nix_diff::{ClosureSnapshot, split_drv_name};
use crate::server::project::Project;
use crate::server::proposals::rows::project_id;
use crate::server::query::scalar;
use crate::server::repo::files::{EntryKind, PathRead, text};
use crate::server::repo::snapshot::Snapshot;
use crate::server::storage::ProjectPath;
use crate::server::typeid::UserId;
use crate::server::visitors;
use crate::server::vuln_db::{DbState, VulnDb, package_key, without_output};

const MAX_WHITELIST_BYTES: usize = 256 << 10;
/// The kinds of outputs that users run, whose CVEs are unknown without a closure.
const UNKNOWN_UNLESS_BUILT: [&str; 6] = [
    "packages",
    "nixosConfigurations",
    "homeConfigurations",
    "devShells",
    "apps",
    "effects",
];
/// Outputs that a note names before it only counts.
const MAX_NAMED: usize = 3;
const WHITELIST_FILES: [&str; 2] = [".vulnix.toml", "vulnix-whitelist.toml"];

/// A known vulnerability of a package in an output's runtime closure.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CveFinding {
    pub cve_id: String,
    pub package: String,
    pub version: String,
    pub severity: Option<String>,
    pub summary: Option<String>,
    /// One store path of the package; its other outputs aren't listed.
    pub store_path: String,
}

/// What the CVEs of a changed package were compared with.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CveComparison {
    /// The closure of the same package on trunk.
    Compared,
    /// Trunk doesn't have the package, so all of its CVEs are new.
    NewPackage,
    /// Trunk has the package, but no closure of it was recorded: which CVEs are new is unknown.
    NoBaseline,
    /// No closure of the proposed package was recorded.
    NotScanned,
}

/// The CVEs that a proposal adds to and removes from one changed package.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputCveDiff {
    pub system: String,
    pub attr: String,
    pub comparison: CveComparison,
    /// The commit whose build of trunk's package was compared.
    pub baseline_commit: Option<String>,
    /// Empty unless the comparison says which are new.
    pub added: Vec<CveFinding>,
    pub removed: Vec<CveFinding>,
    /// All CVEs of the proposed package; `null` if it wasn't scanned.
    pub total: Option<i64>,
    pub whitelisted_count: i64,
}

/// The CVE changes of a proposal, and whether they are complete.
#[derive(Debug, Default)]
pub(crate) struct ProposalCves {
    pub diffs: Vec<OutputCveDiff>,
    /// Every output that the proposal changes was compared.
    pub scanned: bool,
    /// Every changed package that CI builds was compared. If the proposal also changes outputs that
    /// CI never builds, at least one package was.
    pub built_scanned: bool,
    /// Why not, or what is wrong with the whitelist.
    pub note: Option<String>,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputCveReport {
    pub system: String,
    pub attr: String,
    /// The commit that built this output; `null` if no closure of it was recorded, and then the
    /// output wasn't scanned.
    pub built_commit: Option<String>,
    pub findings: Vec<CveFinding>,
    pub whitelisted_count: i64,
}

#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CveScanState {
    /// At least one output was scanned.
    Scanned,
    /// The server has no vulnerability database.
    NoDatabase,
    /// The database can't be read.
    DatabaseUnreadable,
    /// CI recorded no closure of trunk's outputs.
    NothingBuilt,
}

/// The known CVEs of what trunk builds.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrunkCveReport {
    pub state: CveScanState,
    /// The newest evaluated trunk commit, which the report is about.
    pub commit_id: Option<String>,
    /// Trunk has a newer commit that isn't evaluated yet.
    pub behind: bool,
    pub outputs: Vec<OutputCveReport>,
    /// Different CVEs in all scanned outputs; `null` if none was scanned.
    pub total_cves: Option<i64>,
    /// When the database was downloaded.
    pub database_updated_at: Option<DateTime<Utc>>,
    /// Why parts of the repository's whitelist are ignored.
    pub whitelist_problems: Vec<String>,
}

/// A `vulnix` whitelist: a TOML table for each package (`["openssl"]`, `["openssl-3.4.1"]`, or
/// `["*"]`) with the accepted `cve` IDs, or none for the whole package, and an optional `until`
/// date. A table that says anything else is ignored: a typo must not hide vulnerabilities.
#[derive(Clone, Debug, Default)]
pub(crate) struct CveWhitelist {
    rules: Vec<WhitelistRule>,
    pub problems: Vec<String>,
}

#[derive(Clone, Debug)]
struct WhitelistRule {
    /// `None` for `*`.
    package: Option<String>,
    version: Option<String>,
    /// `None` accepts every CVE of the package.
    cves: Option<BTreeSet<String>>,
    /// The last day it holds.
    until: Option<NaiveDate>,
}

impl CveWhitelist {
    fn broken(problem: String) -> Self {
        Self {
            rules: Vec::new(),
            problems: vec![problem],
        }
    }

    pub(crate) fn parse(toml: &str) -> Self {
        let table = match shelter_proto::toml_text::parse(toml) {
            Ok(table) => table,
            Err(problem) => return Self::broken(problem),
        };
        let mut whitelist = Self::default();
        for (header, entry) in &table {
            match WhitelistRule::parse(header, entry) {
                Ok(rule) => whitelist.rules.push(rule),
                Err(error) => whitelist.problems.push(format!("[{header:?}] {error}")),
            }
        }
        whitelist
    }

    /// The whitelist in the root of `commit`; empty without one.
    pub(crate) async fn of_commit(snapshot: &Snapshot, commit: &str) -> ApiResult<Self> {
        let id = CommitId::try_from_hex(commit)
            .ok_or_else(|| ApiError::internal(format!("bad commit ID {commit}")))?;
        for name in WHITELIST_FILES {
            let path = RepoPathBuf::from_internal_string(name).map_err(ApiError::internal)?;
            let read = snapshot
                .read_path(&id, &path, Some(MAX_WHITELIST_BYTES))
                .await?;
            let mut whitelist = match read {
                PathRead::Missing => continue,
                PathRead::File(file) if file.kind == EntryKind::File && !file.truncated => {
                    match text(&file.bytes) {
                        Some(toml) => Self::parse(toml),
                        None => Self::broken("not a text file".to_owned()),
                    }
                }
                _ => Self::broken(format!(
                    "not a regular file of at most {MAX_WHITELIST_BYTES} bytes"
                )),
            };
            for problem in &mut whitelist.problems {
                *problem = format!("{name}: {problem}");
            }
            return Ok(whitelist);
        }
        Ok(Self::default())
    }

    fn accepts(&self, package: &str, version: &str, cve: &str, today: NaiveDate) -> bool {
        let package = package_key(package);
        self.rules.iter().any(|rule| {
            rule.package.as_ref().is_none_or(|name| *name == package)
                && rule
                    .version
                    .as_deref()
                    .is_none_or(|wanted| wanted == version)
                && rule.until.is_none_or(|until| today <= until)
                && rule
                    .cves
                    .as_ref()
                    .is_none_or(|cves| cves.contains(&cve.to_ascii_uppercase()))
        })
    }
}

impl WhitelistRule {
    fn parse(header: &str, entry: &toml::Value) -> anyhow::Result<Self> {
        let entry = entry.as_table().context("is not a table")?;
        if let Some(key) = entry
            .keys()
            .find(|key| !matches!(key.as_str(), "cve" | "until" | "comment" | "issue_url"))
        {
            bail!("has the unknown key `{key}`");
        }
        let cves = match entry.get("cve") {
            None => None,
            Some(toml::Value::Array(ids)) if !ids.is_empty() => Some(
                ids.iter()
                    .map(|id| {
                        let id = id.as_str().map(str::trim).filter(|id| !id.is_empty());
                        Ok(id
                            .context("`cve` has an entry that is no ID")?
                            .to_ascii_uppercase())
                    })
                    .collect::<anyhow::Result<BTreeSet<_>>>()?,
            ),
            Some(_) => bail!("`cve` is not a list of IDs, such as [\"CVE-2024-0001\"]"),
        };
        let until = match entry.get("until") {
            None => None,
            Some(toml::Value::String(date)) => Some(
                NaiveDate::parse_from_str(date.trim(), "%Y-%m-%d")
                    .ok()
                    .context("`until` is not a date such as 2027-01-31")?,
            ),
            Some(toml::Value::Datetime(toml::value::Datetime {
                date: Some(date),
                time: None,
                offset: None,
            })) => Some(
                NaiveDate::from_ymd_opt(date.year.into(), date.month.into(), date.day.into())
                    .context("`until` is not a date")?,
            ),
            Some(_) => bail!("`until` is not a date such as 2027-01-31"),
        };
        if header == "*" {
            ensure!(cves.is_some(), "needs a list of `cve` IDs");
            return Ok(Self {
                package: None,
                version: None,
                cves,
                until,
            });
        }
        let (package, version) = split_drv_name(header);
        ensure!(!package.is_empty(), "names no package");
        Ok(Self {
            package: Some(package_key(package)),
            version: (!version.is_empty()).then(|| version.to_owned()),
            cves,
            until,
        })
    }
}

/// The CVEs of one closure that CI recorded.
#[derive(Clone, Debug, Default)]
pub(crate) struct Scan {
    pub findings: Vec<CveFinding>,
    pub whitelisted: i64,
}

/// Finds the vulnerable packages of `closure`, each version once however many outputs it has.
pub(crate) fn scan_closure(
    db: &VulnDb,
    closure: &ClosureSnapshot,
    whitelist: &CveWhitelist,
    today: NaiveDate,
) -> Scan {
    let mut scan = Scan::default();
    let mut seen = HashSet::new();
    for entry in &closure.closure {
        let (package, version) = split_drv_name(&entry.path);
        let version = without_output(version);
        if version.is_empty() || !seen.insert((package, version)) {
            continue;
        }
        for advisory in db.matching(package, version) {
            if whitelist.accepts(package, version, &advisory.id, today) {
                scan.whitelisted += 1;
                continue;
            }
            scan.findings.push(CveFinding {
                cve_id: advisory.id.clone(),
                package: package.to_owned(),
                version: version.to_owned(),
                severity: advisory.severity.clone(),
                summary: advisory.summary.clone(),
                store_path: entry.path.clone(),
            });
        }
    }
    scan.findings.sort_by(|a, b| {
        (&a.cve_id, &a.package, &a.version).cmp(&(&b.cve_id, &b.package, &b.version))
    });
    scan
}

/// The findings of `head` that `base` lacks, and those of `base` that `head` lacks. A CVE that
/// stays in a package whose version changed is neither.
pub(crate) fn diff_findings(
    base: &[CveFinding],
    head: &[CveFinding],
) -> (Vec<CveFinding>, Vec<CveFinding>) {
    fn without(of: &[CveFinding], other: &[CveFinding]) -> Vec<CveFinding> {
        let known: HashSet<(&str, &str)> = other
            .iter()
            .map(|f| (f.cve_id.as_str(), f.package.as_str()))
            .collect();
        of.iter()
            .filter(|f| !known.contains(&(f.cve_id.as_str(), f.package.as_str())))
            .cloned()
            .collect()
    }
    (without(head, base), without(base, head))
}

/// Scans `closures` with one database and whitelist, and gives each output's scan with the commit that
/// built it. An output whose closure can't be read is missing.
pub(crate) async fn scan_all(
    db: std::sync::Arc<VulnDb>,
    closures: Closures,
    whitelist: CveWhitelist,
) -> ApiResult<BTreeMap<OutputKey, (String, Scan)>> {
    let today = Utc::now().date_naive();
    tokio::task::spawn_blocking(move || {
        closures
            .into_iter()
            .filter_map(|(key, BuiltClosure { commit, json })| {
                match ClosureSnapshot::parse(&json) {
                    Ok(closure) => {
                        let scan = scan_closure(&db, &closure, &whitelist, today);
                        Some((key, (commit, scan)))
                    }
                    Err(error) => {
                        tracing::warn!(%commit, output = ?key, error = format_args!("{error:#}"), "unreadable closure");
                        None
                    }
                }
            })
            .collect()
    })
    .await
    .map_err(ApiError::internal)
}

/// Compares the CVEs of the packages in `changes` between the closures of trunk (`base`) and of
/// `head_commit`. `systems` are those that CI builds for the project. It builds no hosts, dev shells,
/// apps or effects, nor packages for other systems: what they bring is unknown, and the note says so.
pub(crate) async fn proposal_cves(
    state: &AppState,
    snapshot: &Snapshot,
    head_commit: &str,
    changes: &[FlakeChange],
    systems: &[String],
    base: Closures,
    head: Closures,
) -> ApiResult<ProposalCves> {
    let db = match state.vuln_db.get().await.ready() {
        Ok(db) => db,
        Err(note) => {
            return Ok(ProposalCves {
                note: Some(note),
                ..ProposalCves::default()
            });
        }
    };
    let whitelist = CveWhitelist::of_commit(snapshot, head_commit).await?;
    let mut notes = whitelist.problems.clone();
    let mut base = scan_all(db.clone(), base, whitelist.clone()).await?;
    let mut head = scan_all(db, head, whitelist).await?;

    let mut complete = true;
    let mut unbuilt = Vec::new();
    let mut diffs = Vec::new();
    for change in changes {
        if change.change == Change::Removed || !UNKNOWN_UNLESS_BUILT.contains(&&*change.kind) {
            continue;
        }
        let system = change
            .system
            .as_ref()
            .filter(|system| change.kind == "packages" && systems.contains(system));
        let Some(system) = system else {
            unbuilt.push(match &change.system {
                Some(system) => format!("{}.{} ({system})", change.kind, change.name),
                None => format!("{}.{}", change.kind, change.name),
            });
            continue;
        };
        let key = (system.clone(), change.name.clone());
        let mut diff = OutputCveDiff {
            system: system.clone(),
            attr: change.name.clone(),
            comparison: CveComparison::NotScanned,
            baseline_commit: None,
            added: Vec::new(),
            removed: Vec::new(),
            total: None,
            whitelisted_count: 0,
        };
        if let Some((_, scan)) = head.remove(&key) {
            diff.total = Some(scan.findings.len() as i64);
            diff.whitelisted_count = scan.whitelisted;
            if change.change == Change::Added {
                diff.comparison = CveComparison::NewPackage;
                diff.added = scan.findings;
            } else if let Some((commit, before)) = base.remove(&key) {
                diff.comparison = CveComparison::Compared;
                diff.baseline_commit = Some(commit);
                (diff.added, diff.removed) = diff_findings(&before.findings, &scan.findings);
            } else {
                diff.comparison = CveComparison::NoBaseline;
            }
        }
        complete &= matches!(
            diff.comparison,
            CveComparison::Compared | CveComparison::NewPackage
        );
        diffs.push(diff);
    }
    if !unbuilt.is_empty() {
        let shown = unbuilt[..unbuilt.len().min(MAX_NAMED)].join(", ");
        let more = match unbuilt.len().saturating_sub(MAX_NAMED) {
            0 => String::new(),
            more => format!(" and {more} more"),
        };
        notes.insert(
            0,
            format!("this project's CI doesn't build {shown}{more}, so their CVEs are unknown"),
        );
    }
    if !complete {
        notes.insert(
            0,
            "some changed packages have no recorded closure to compare".to_owned(),
        );
    }
    Ok(ProposalCves {
        scanned: complete && unbuilt.is_empty(),
        built_scanned: complete && (unbuilt.is_empty() || !diffs.is_empty()),
        diffs,
        note: (!notes.is_empty()).then(|| notes.join("; ")),
    })
}

/// What stands for trunk in a report.
pub(super) struct EvaluatedTrunk {
    /// The tip, or the newest commit that was evaluated.
    commit: String,
    /// Whether it isn't the tip.
    behind: bool,
    derivations: built_closures::Derivations,
}

/// The evaluation of the trunk, whose tip is `tip`.
pub(super) async fn evaluated_trunk(
    state: &AppState,
    project: &Project,
    tip: &str,
) -> ApiResult<Option<EvaluatedTrunk>> {
    let id = project_id(project);
    if let Some(derivations) = built_closures::derivations(&state.db, id.as_str(), tip).await? {
        return Ok(Some(EvaluatedTrunk {
            commit: tip.to_owned(),
            behind: false,
            derivations,
        }));
    }
    let newest = "SELECT commit_id FROM sandbox_jobs
                  WHERE project_id = ? AND kind = 'trunk' AND manifest IS NOT NULL
                  ORDER BY id DESC LIMIT 1";
    let commit: Option<String> = scalar(&state.db, newest, [id.as_str().into()]).await?;
    let Some(commit) = commit else {
        return Ok(None);
    };
    let derivations = built_closures::derivations(&state.db, id.as_str(), &commit).await?;
    Ok(derivations.map(|derivations| EvaluatedTrunk {
        commit,
        behind: true,
        derivations,
    }))
}

/// The CVEs of what the trunk of the project at `path` builds, for `viewer`, who may read it.
pub(crate) async fn trunk_cves(
    state: &AppState,
    viewer: Option<&UserId>,
    path: &ProjectPath,
) -> ApiResult<TrunkCveReport> {
    let row = access::readable(&state.db, viewer, path.as_str()).await?;
    let snapshot = state.registry.snapshot(path).await?;
    let tip = snapshot.resolve("trunk()").await?.hex();
    let trunk = evaluated_trunk(state, snapshot.project(), &tip).await?;
    if let Some(trunk) = &trunk {
        ci_shelter_pins::require_ci_output(state, viewer, &row.id, &trunk.commit).await?;
    }
    scan_trunk(state, &snapshot, trunk).await
}

/// The CVEs of `trunk`, for those who may see the output of its jobs.
pub(super) async fn scan_trunk(
    state: &AppState,
    snapshot: &Snapshot,
    trunk: Option<EvaluatedTrunk>,
) -> ApiResult<TrunkCveReport> {
    let mut report = TrunkCveReport {
        state: CveScanState::NothingBuilt,
        commit_id: None,
        behind: false,
        outputs: Vec::new(),
        total_cves: None,
        database_updated_at: None,
        whitelist_problems: Vec::new(),
    };
    let Some(trunk) = trunk else {
        return Ok(report);
    };
    let EvaluatedTrunk {
        commit,
        behind,
        derivations,
    } = trunk;
    report.behind = behind;
    report.commit_id = Some(commit.clone());
    let db = match state.vuln_db.get().await {
        DbState::Ready(db) => db,
        DbState::Missing => {
            report.state = CveScanState::NoDatabase;
            return Ok(report);
        }
        DbState::Unreadable(_) => {
            report.state = CveScanState::DatabaseUnreadable;
            return Ok(report);
        }
    };
    report.database_updated_at = db.updated_at;
    let closures =
        built_closures::closures(&state.db, snapshot.project(), &commit, Some(&derivations))
            .await?;
    let whitelist = CveWhitelist::of_commit(snapshot, &commit).await?;
    report.whitelist_problems.clone_from(&whitelist.problems);
    let mut scans = scan_all(db, closures, whitelist).await?;
    let mut cves = BTreeSet::new();
    for (key, _) in derivations {
        let (built_commit, scan) = match scans.remove(&key) {
            Some((commit, scan)) => (Some(commit), scan),
            None => (None, Scan::default()),
        };
        if built_commit.is_some() {
            report.state = CveScanState::Scanned;
            cves.extend(scan.findings.iter().map(|finding| finding.cve_id.clone()));
        }
        let (system, attr) = key;
        report.outputs.push(OutputCveReport {
            system,
            attr,
            built_commit,
            findings: scan.findings,
            whitelisted_count: scan.whitelisted,
        });
    }
    if report.state == CveScanState::Scanned {
        report.total_cves = Some(cves.len() as i64);
    }
    Ok(report)
}

#[treat::rpc(browser)]
pub async fn trunk_cve_report(
    state: &AppState,
    visitor: Extract<Visitor>,
    path: String,
) -> ApiResult<TrunkCveReport> {
    let (path, permit) = visitors::page_read(state, &visitor, &path).await?;
    visitors::within(&permit, trunk_cves(state, visitor.id(), &path)).await
}
