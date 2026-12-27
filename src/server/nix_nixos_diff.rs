//! Semantic NixOS / system diffing and Flake Fleet view (`agent-docs/nix-forge-ux-plan.md` §7.3).
//!
//! Compares bounded `nixosSummary` slices emitted by `playpen/nix/scripts/lib/manifest.nix` so
//! reviewers immediately see restarted systemd units, firewall port changes, `/etc` modifications,
//! package upgrades, and kernel changes before merging or deploying.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, Utc};
use jj_lib::object_id::ObjectId as _;
use sea_orm::{ConnectionTrait as _, DatabaseConnection, DbErr, FromQueryResult, QueryResult};
use serde::{Deserialize, Serialize};
use shelter_effects::meta::Trigger;
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::ci_automation::{Manifest, decode_stored_manifest};
use crate::server::ci_shelter_pins::may_see_ci_output;
use crate::server::entities::user;
use crate::server::error::{ApiError, ApiResult};
use crate::server::projects::can_maintain;
use crate::server::query::statement;
use crate::server::repo::snapshot::ResolveError;
use crate::server::typeid::ProjectId;
use crate::server::{ci_effects, ssh_ca};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NixosSystemdUnit {
    pub name: String,
    pub hash: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NixosFirewallSummary {
    #[serde(default)]
    pub enable: bool,
    #[serde(default, rename = "allowedTCPPorts")]
    pub allowed_tcp_ports: Vec<i32>,
    #[serde(default, rename = "allowedUDPPorts")]
    pub allowed_udp_ports: Vec<i32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NixosSystemPackage {
    pub pname: String,
    #[serde(default)]
    pub version: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NixosEtcFile {
    pub target: String,
    pub hash: String,
}

/// Lightweight, bounded semantic summary emitted for each `nixosConfigurations.<host>`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NixosSummary {
    #[serde(default)]
    pub systemd_units: Vec<NixosSystemdUnit>,
    #[serde(default)]
    pub firewall: NixosFirewallSummary,
    #[serde(default)]
    pub system_packages: Vec<NixosSystemPackage>,
    #[serde(default)]
    pub etc_files: Vec<NixosEtcFile>,
    #[serde(default)]
    pub kernel_version: Option<String>,
    #[serde(default)]
    pub state_version: Option<String>,
    /// The lists above that leave entries out, by their names in the manifest. `None` in a manifest
    /// of an older guest image, which did not say.
    #[serde(default)]
    pub truncated: Option<Vec<String>>,
}

impl NixosSummary {
    fn is_truncated(&self, list: &str) -> bool {
        if let Some(truncated) = &self.truncated {
            return truncated.iter().any(|name| name == list);
        }
        // Older images read 256 entries, and of those left out the disabled ones, or 128 ports.
        match list {
            "systemdUnits" => self.systemd_units.len() >= 192,
            "etcFiles" => self.etc_files.len() >= 192,
            "systemPackages" => self.system_packages.len() >= 192,
            "allowedTCPPorts" => self.firewall.allowed_tcp_ports.len() >= 128,
            _ => self.firewall.allowed_udp_ports.len() >= 128,
        }
    }
}

/// The package changes of a host that are listed.
const MAX_PACKAGE_CHANGES: usize = 64;

#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NixosPackageChangeKind {
    Added,
    Removed,
    Updated,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NixosPackageChange {
    pub pname: String,
    pub kind: NixosPackageChangeKind,
    pub old_version: Option<String>,
    pub new_version: Option<String>,
}

/// Semantic diff between two NixOS host evaluations.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NixosHostDiff {
    pub host: String,
    pub system: Option<String>,
    pub added_units: Vec<String>,
    pub removed_units: Vec<String>,
    pub restarted_units: Vec<String>,
    pub firewall_enable_changed: Option<bool>,
    pub opened_tcp_ports: Vec<i32>,
    pub closed_tcp_ports: Vec<i32>,
    pub opened_udp_ports: Vec<i32>,
    pub closed_udp_ports: Vec<i32>,
    pub added_etc_files: Vec<String>,
    pub removed_etc_files: Vec<String>,
    pub modified_etc_files: Vec<String>,
    pub updated_packages: Vec<NixosPackageChange>,
    pub kernel_change: Option<String>,
    pub state_version_change: Option<String>,
    /// What has more entries than were compared, for people: there may be more changes, and what
    /// is missing on one side is not reported.
    pub truncated: Vec<String>,
    pub summary_line: String,
}

/// The entries of one list of a host before and after.
struct Listed<T> {
    added: Vec<T>,
    removed: Vec<T>,
    changed: Vec<T>,
}

impl<T: Ord + Clone> Listed<T> {
    /// Compares two lists of names with what they stand for. A name that is missing on a side that
    /// leaves entries out may still be there, so it counts neither as added nor as removed.
    fn between<V: PartialEq>(
        (before, before_cut): (&BTreeMap<T, V>, bool),
        (after, after_cut): (&BTreeMap<T, V>, bool),
    ) -> Self {
        let missing = |from: &BTreeMap<T, V>, other: &BTreeMap<T, V>, other_cut: bool| {
            from.keys()
                .filter(|name| !other_cut && !other.contains_key(name))
                .cloned()
                .collect()
        };
        Self {
            added: missing(after, before, before_cut),
            removed: missing(before, after, after_cut),
            changed: after
                .iter()
                .filter(|(name, value)| before.get(name).is_some_and(|old| old != *value))
                .map(|(name, _)| name.clone())
                .collect(),
        }
    }
}

/// `shown` and how many more of `items` there are, such as `a, b (+3)`.
fn preview(items: &[impl ToString], shown: usize) -> String {
    let list: Vec<String> = items.iter().take(shown).map(ToString::to_string).collect();
    let more = items.len().saturating_sub(shown);
    let list = list.join(", ");
    if more == 0 {
        list
    } else {
        format!("{list} (+{more})")
    }
}

impl NixosHostDiff {
    /// The differences between two evaluations of `host`, or `None` without any.
    pub fn between(
        host: &str,
        system: Option<&str>,
        before: &NixosSummary,
        after: &NixosSummary,
    ) -> Option<Self> {
        let cut = |list| (before.is_truncated(list), after.is_truncated(list));

        let units = |summary: &NixosSummary| -> BTreeMap<String, String> {
            let units = summary.systemd_units.iter();
            units.map(|u| (u.name.clone(), u.hash.clone())).collect()
        };
        let units_cut = cut("systemdUnits");
        let units = Listed::between((&units(before), units_cut.0), (&units(after), units_cut.1));

        let etc = |summary: &NixosSummary| -> BTreeMap<String, String> {
            let path = |target: &str| format!("/etc/{}", target.trim_start_matches('/'));
            let files = summary.etc_files.iter();
            files.map(|f| (path(&f.target), f.hash.clone())).collect()
        };
        let etc_cut = cut("etcFiles");
        let etc = Listed::between((&etc(before), etc_cut.0), (&etc(after), etc_cut.1));

        let ports =
            |ports: &[i32]| -> BTreeMap<i32, ()> { ports.iter().map(|p| (*p, ())).collect() };
        let tcp_cut = cut("allowedTCPPorts");
        let tcp = Listed::between(
            (&ports(&before.firewall.allowed_tcp_ports), tcp_cut.0),
            (&ports(&after.firewall.allowed_tcp_ports), tcp_cut.1),
        );
        let udp_cut = cut("allowedUDPPorts");
        let udp = Listed::between(
            (&ports(&before.firewall.allowed_udp_ports), udp_cut.0),
            (&ports(&after.firewall.allowed_udp_ports), udp_cut.1),
        );

        // A host can have two versions of a package.
        let packages = |summary: &NixosSummary| {
            let mut packages: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            for package in &summary.system_packages {
                let versions = packages.entry(package.pname.clone()).or_default();
                if !package.version.is_empty() {
                    versions.insert(package.version.clone());
                }
            }
            packages
        };
        let packages_cut = cut("systemPackages");
        let (old_packages, new_packages) = (packages(before), packages(after));
        let packages = Listed::between(
            (&old_packages, packages_cut.0),
            (&new_packages, packages_cut.1),
        );
        let version = |packages: &BTreeMap<String, BTreeSet<String>>, name: &str| {
            let versions = packages.get(name)?;
            let versions: Vec<&str> = versions.iter().map(String::as_str).collect();
            (!versions.is_empty()).then(|| versions.join(", "))
        };
        let mut updated_packages: Vec<NixosPackageChange> = packages
            .changed
            .iter()
            .chain(&packages.added)
            .chain(&packages.removed)
            .map(|name| NixosPackageChange {
                pname: name.clone(),
                old_version: version(&old_packages, name),
                new_version: version(&new_packages, name),
                kind: match (
                    old_packages.contains_key(name),
                    new_packages.contains_key(name),
                ) {
                    (false, _) => NixosPackageChangeKind::Added,
                    (_, false) => NixosPackageChangeKind::Removed,
                    _ => NixosPackageChangeKind::Updated,
                },
            })
            .collect();

        let mut truncated = Vec::new();
        for (label, (old, new)) in [
            ("systemd units", units_cut),
            ("/etc files", etc_cut),
            ("system packages", packages_cut),
            ("open TCP ports", tcp_cut),
            ("open UDP ports", udp_cut),
        ] {
            let too_many =
                label == "system packages" && updated_packages.len() > MAX_PACKAGE_CHANGES;
            if old || new || too_many {
                truncated.push(label.to_owned());
            }
        }
        let package_changes = updated_packages.len();
        updated_packages.truncate(MAX_PACKAGE_CHANGES);

        let version_change = |old: &Option<String>, new: &Option<String>| {
            let name = |version: &Option<String>| version.clone().unwrap_or_else(|| "?".to_owned());
            (old != new).then(|| format!("{} → {}", name(old), name(new)))
        };
        let mut diff = Self {
            host: host.to_owned(),
            system: system.map(str::to_owned),
            added_units: units.added,
            removed_units: units.removed,
            restarted_units: units.changed,
            firewall_enable_changed: (before.firewall.enable != after.firewall.enable)
                .then_some(after.firewall.enable),
            opened_tcp_ports: tcp.added,
            closed_tcp_ports: tcp.removed,
            opened_udp_ports: udp.added,
            closed_udp_ports: udp.removed,
            added_etc_files: etc.added,
            removed_etc_files: etc.removed,
            modified_etc_files: etc.changed,
            updated_packages,
            kernel_change: version_change(&before.kernel_version, &after.kernel_version),
            state_version_change: version_change(&before.state_version, &after.state_version),
            truncated,
            summary_line: String::new(),
        };
        let changes = diff.sentences(package_changes);
        if changes.is_empty() {
            return None;
        }
        diff.summary_line = format!("Host {host}: {}", changes.join(" · "));
        Some(diff)
    }

    /// Each change as a few words; none means that nothing changed.
    fn sentences(&self, package_changes: usize) -> Vec<String> {
        // Every field, so that a new one cannot be forgotten here.
        let Self {
            host: _,
            system: _,
            added_units,
            removed_units,
            restarted_units,
            firewall_enable_changed,
            opened_tcp_ports,
            closed_tcp_ports,
            opened_udp_ports,
            closed_udp_ports,
            added_etc_files,
            removed_etc_files,
            modified_etc_files,
            updated_packages,
            kernel_change,
            state_version_change,
            truncated: _,
            summary_line: _,
        } = self;
        let mut parts = Vec::new();
        let mut list = |verb: &str, items: &[String]| {
            if !items.is_empty() {
                parts.push(format!("{verb} {}", preview(items, 3)));
            }
        };
        list("restarts", restarted_units);
        list("adds", added_units);
        list("removes", removed_units);
        if let Some(enabled) = firewall_enable_changed {
            let verb = if *enabled { "enables" } else { "disables" };
            parts.push(format!("{verb} firewall"));
        }
        for (verb, ports) in [
            ("opens TCP", opened_tcp_ports),
            ("closes TCP", closed_tcp_ports),
            ("opens UDP", opened_udp_ports),
            ("closes UDP", closed_udp_ports),
        ] {
            if !ports.is_empty() {
                parts.push(format!("{verb} {}", preview(ports, 4)));
            }
        }
        for (verb, files) in [
            ("modifies", modified_etc_files),
            ("adds", added_etc_files),
            ("removes", removed_etc_files),
        ] {
            if !files.is_empty() {
                parts.push(format!("{verb} {}", preview(files, 2)));
            }
        }
        match updated_packages.first() {
            Some(package) if package_changes == 1 => {
                let version = |version: &Option<String>| version.clone().unwrap_or_default();
                let (old, new) = (version(&package.old_version), version(&package.new_version));
                let text = match package.kind {
                    NixosPackageChangeKind::Added => format!("adds {} {new}", package.pname),
                    NixosPackageChangeKind::Removed => format!("removes {} {old}", package.pname),
                    NixosPackageChangeKind::Updated => {
                        format!("updates {} {old} → {new}", package.pname)
                    }
                };
                parts.push(text.trim_end().to_owned());
            }
            Some(_) => parts.push(format!("changes {package_changes} packages")),
            None => {}
        }
        if let Some(change) = kernel_change {
            parts.push(format!("kernel {change}"));
        }
        if let Some(change) = state_version_change {
            parts.push(format!("state version {change}"));
        }
        parts
    }
}

/// One NixOS host row in the Flake Fleet view (`src/components/ci/flake-fleet.tsx`).
#[treat::schema]
#[derive(Clone, Debug)]
pub struct NixosFleetHost {
    pub host: String,
    pub system: Option<String>,
    pub kernel_version: Option<String>,
    pub unit_count: i64,
    /// The manifest leaves out some of its units, so there may be more.
    pub more_units: bool,
    pub open_tcp_ports: Vec<i32>,
    /// The push effect of trunk that names the host in its `shelterHosts`, which **Deploy** runs.
    pub deploy_effect: Option<String>,
    /// Whether a deployment of the host waits or runs.
    pub deploying: bool,
    /// The last deployment that passed. `None` when Shelter recorded none, which says nothing about
    /// the host: it may have been deployed in another way.
    pub last_deployed_commit: Option<String>,
    pub last_deployed_at: Option<DateTime<Utc>>,
    /// Commits of trunk that are not in the deployed one, at most [`MAX_BEHIND`]. `None` when the
    /// deployed commit is not known, or no longer exists here.
    pub commits_behind: Option<i64>,
    pub pending_diff: Option<NixosHostDiff>,
}

#[treat::schema]
#[derive(Clone, Debug)]
pub struct ProjectNixosFleet {
    /// The newest commit of trunk that was evaluated.
    pub trunk_commit: Option<String>,
    /// Its change ID in hex, which a scratch run of it needs.
    pub trunk_change: Option<String>,
    pub hosts: Vec<NixosFleetHost>,
    /// `None` until a maintainer opens the project's deploy settings, which creates the CA.
    pub nixos_ca_snippet: Option<String>,
    pub can_maintain: bool,
}

type HostSummaries = BTreeMap<String, NixosSummary>;

/// Counting stops here, and the page shows `100+`.
const MAX_BEHIND: usize = 100;

/// Returns the Fleet / Nodes view for a project's `nixosConfigurations` on trunk, and for the nodes of
/// `deploy.nodes` that are none of them. Who may not see
/// what CI evaluated gets no hosts.
#[treat::rpc(browser)]
pub async fn project_nixos_fleet(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> ApiResult<ProjectNixosFleet> {
    fleet_of(state, viewer.user(), &path).await
}

async fn fleet_of(
    state: &AppState,
    viewer: &user::Model,
    path: &str,
) -> ApiResult<ProjectNixosFleet> {
    let project_path = access::project_path(state, &viewer.id, path).await?;
    let project = access::readable(&state.db, &viewer.id, project_path.as_str()).await?;
    let can_maintain = can_maintain(&state.db, &project.id, viewer).await?;
    let mut fleet = ProjectNixosFleet {
        trunk_commit: None,
        trunk_change: None,
        hosts: Vec::new(),
        nixos_ca_snippet: None,
        can_maintain,
    };
    let Some((trunk, manifest)) = trunk_manifest(&state.db, &project.id).await? else {
        return Ok(fleet);
    };
    if !may_see_ci_output(state, Some(&viewer.id), &project, &trunk).await? {
        return Ok(fleet);
    }
    fleet.nixos_ca_snippet = ssh_ca::project_ca_snippet(&state.db, &project).await?;

    let effects = ci_effects::evaluated_effects(&state.db, &project.id, &trunk).await?;
    let deployments = Deployment::of_project(&state.db, &project.id).await?;
    let snapshot = state.registry.snapshot(&project_path).await?;
    // The summaries of each deployed commit, by host; `None` for one whose output the viewer may not
    // see. It may show inputs that they can't read, which trunk has dropped.
    let mut deployed_summaries: HashMap<&str, Option<HostSummaries>> = HashMap::new();
    for output in &manifest.outputs {
        if !matches!(output.kind.as_str(), "nixosConfigurations" | "deploy.nodes")
            || output.error.is_some()
        {
            continue;
        }
        let of_host = |passed: bool| {
            deployments.iter().find(|deployment| {
                deployment.host == output.name && (deployment.passed == 1) == passed
            })
        };
        let deployed = of_host(true);
        let summary = manifest.nixos_summaries.get(&output.name);
        let mut commits_behind = None;
        let mut pending_diff = None;
        if let Some(Deployment { commit_id, .. }) = deployed {
            commits_behind = match snapshot.resolve(&format!("commit_id({commit_id})")).await {
                Ok(_) => {
                    let behind = format!("commit_id({commit_id})..trunk()");
                    Some(snapshot.count(&behind, MAX_BEHIND).await?.0 as i64)
                }
                Err(ResolveError::NotFound(_)) => None,
                Err(error) => return Err(error.into()),
            };
            if let Some(summary) = summary.filter(|_| *commit_id != trunk) {
                if !deployed_summaries.contains_key(commit_id.as_str()) {
                    let found =
                        if may_see_ci_output(state, Some(&viewer.id), &project, commit_id).await? {
                            host_summaries(&state.db, &project.id, commit_id).await?
                        } else {
                            None
                        };
                    deployed_summaries.insert(commit_id, found);
                }
                pending_diff = deployed_summaries[commit_id.as_str()]
                    .as_ref()
                    .and_then(|hosts| hosts.get(&output.name))
                    .and_then(|deployed| {
                        let system = output.system.as_deref();
                        NixosHostDiff::between(&output.name, system, deployed, summary)
                    });
            }
        }
        fleet.hosts.push(NixosFleetHost {
            host: output.name.clone(),
            system: output.system.clone(),
            kernel_version: summary.and_then(|summary| summary.kernel_version.clone()),
            unit_count: summary.map_or(0, |summary| summary.systemd_units.len() as i64),
            more_units: summary.is_some_and(|summary| summary.is_truncated("systemdUnits")),
            open_tcp_ports: summary
                .map(|summary| summary.firewall.allowed_tcp_ports.clone())
                .unwrap_or_default(),
            deploy_effect: effects
                .iter()
                .find(|(_, meta)| {
                    meta.trigger == Trigger::Push && meta.hosts.contains(&output.name)
                })
                .map(|(effect, _)| effect.name.clone()),
            deploying: of_host(false).is_some(),
            last_deployed_commit: deployed.map(|deployment| deployment.commit_id.clone()),
            last_deployed_at: deployed
                .and_then(|deployment| deployment.finished_at)
                .and_then(DateTime::from_timestamp_millis),
            commits_behind,
            pending_diff,
        });
    }
    fleet.hosts.sort_by(|a, b| a.host.cmp(&b.host));
    fleet.trunk_change = match snapshot.resolve(&format!("commit_id({trunk})")).await {
        Ok(id) => Some(snapshot.commit(&id).await?.change_id.hex()),
        Err(ResolveError::NotFound(_)) => None,
        Err(error) => return Err(error.into()),
    };
    fleet.trunk_commit = Some(trunk);
    Ok(fleet)
}

/// The last passed deployment of each host, and the last that has not finished.
#[derive(FromQueryResult)]
struct Deployment {
    host: String,
    passed: i64,
    commit_id: String,
    finished_at: Option<i64>,
}

impl Deployment {
    /// By the hosts that the effects named, not by what the effects are called.
    async fn of_project(db: &DatabaseConnection, project: &ProjectId) -> Result<Vec<Self>, DbErr> {
        // With `max()`, SQLite takes the other columns from the row that has it.
        Self::find_by_statement(statement(
            "SELECT host.value AS host, job.status = 'passed' AS passed, job.commit_id AS commit_id,
                    job.finished_at AS finished_at, max(coalesce(job.finished_at, job.id)) AS last
             FROM sandbox_jobs AS job, json_each(job.effect_hosts) AS host
             WHERE job.project_id = ? AND job.kind = 'effect' AND job.effect_hosts IS NOT NULL
               AND job.status IN ('passed', 'queued', 'running')
             GROUP BY host.value, job.status = 'passed'",
            [project.as_str().into()],
        ))
        .all(db)
        .await
    }
}

/// The newest evaluated commit of trunk.
async fn trunk_manifest(
    db: &DatabaseConnection,
    project: &ProjectId,
) -> ApiResult<Option<(String, Manifest)>> {
    let row = db
        .query_one_raw(statement(
            "SELECT commit_id, manifest FROM sandbox_jobs
             WHERE project_id = ? AND kind = 'trunk' AND manifest IS NOT NULL ORDER BY id DESC LIMIT 1",
            [project.as_str().into()],
        ))
        .await?;
    let Some(row) = row else { return Ok(None) };
    Ok(Some((
        row.try_get_by_index(0)?,
        stored_manifest(&row, 1).await?,
    )))
}

/// The summaries of the hosts at `commit`; `None` without an evaluation of it.
async fn host_summaries(
    db: &DatabaseConnection,
    project: &ProjectId,
    commit: &str,
) -> ApiResult<Option<HostSummaries>> {
    let row = db
        .query_one_raw(statement(
            "SELECT manifest FROM sandbox_jobs
             WHERE project_id = ? AND commit_id = ? AND kind IN ('trunk', 'deploy') AND manifest IS NOT NULL
             ORDER BY id DESC LIMIT 1",
            [project.as_str().into(), commit.into()],
        ))
        .await?;
    let Some(row) = row else { return Ok(None) };
    Ok(Some(stored_manifest(&row, 0).await?.nixos_summaries))
}

/// Reads a manifest, which can have megabytes, away from the async threads.
async fn stored_manifest(row: &QueryResult, column: usize) -> ApiResult<Manifest> {
    let json: String = row.try_get_by_index(column)?;
    tokio::task::spawn_blocking(move || decode_stored_manifest(&json))
        .await
        .map_err(ApiError::internal)?
        .map_err(|err| ApiError::internal(format!("bad stored manifest: {err}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::proposals::rows;
    use crate::tests::fixture::ProjectFixture;
    use crate::tests::objects::Objects;
    use crate::tests::update;

    #[test]
    fn computes_crisp_semantic_nixos_diff() {
        let before = NixosSummary {
            systemd_units: vec![
                NixosSystemdUnit {
                    name: "nginx.service".into(),
                    hash: "aaaa".into(),
                },
                NixosSystemdUnit {
                    name: "sshd.service".into(),
                    hash: "bbbb".into(),
                },
            ],
            firewall: NixosFirewallSummary {
                enable: true,
                allowed_tcp_ports: vec![22, 80],
                allowed_udp_ports: vec![],
            },
            system_packages: vec![NixosSystemPackage {
                pname: "caddy".into(),
                version: "2.8.4".into(),
            }],
            etc_files: vec![NixosEtcFile {
                target: "ssh/sshd_config".into(),
                hash: "1111".into(),
            }],
            kernel_version: Some("6.12.1".into()),
            state_version: Some("24.11".into()),
            truncated: Some(vec![]),
        };
        let after = NixosSummary {
            systemd_units: vec![
                NixosSystemdUnit {
                    name: "nginx.service".into(),
                    hash: "cccc".into(),
                },
                NixosSystemdUnit {
                    name: "sshd.service".into(),
                    hash: "bbbb".into(),
                },
            ],
            firewall: NixosFirewallSummary {
                enable: true,
                allowed_tcp_ports: vec![22, 80, 443],
                allowed_udp_ports: vec![],
            },
            system_packages: vec![NixosSystemPackage {
                pname: "caddy".into(),
                version: "2.9.1".into(),
            }],
            etc_files: vec![NixosEtcFile {
                target: "ssh/sshd_config".into(),
                hash: "2222".into(),
            }],
            kernel_version: Some("6.12.4".into()),
            state_version: Some("24.11".into()),
            truncated: Some(vec![]),
        };

        let diff =
            NixosHostDiff::between("prod-01", Some("x86_64-linux"), &before, &after).unwrap();
        assert_eq!(diff.restarted_units, ["nginx.service"]);
        assert_eq!(diff.opened_tcp_ports, [443]);
        assert_eq!(diff.modified_etc_files, ["/etc/ssh/sshd_config"]);
        assert_eq!(diff.updated_packages.len(), 1);
        assert_eq!(diff.kernel_change.as_deref(), Some("6.12.1 → 6.12.4"));
        assert!(diff.summary_line.contains("restarts nginx.service"));
        assert!(diff.summary_line.contains("opens TCP 443"));
        assert!(diff.summary_line.contains("modifies /etc/ssh/sshd_config"));
        assert!(diff.summary_line.contains("updates caddy 2.8.4 → 2.9.1"));

        // Identical summaries produce None.
        assert!(NixosHostDiff::between("prod-01", Some("x86_64-linux"), &after, &after).is_none());
    }

    #[test]
    fn every_kind_of_change_is_a_difference() {
        let base = NixosSummary {
            truncated: Some(vec![]),
            ..NixosSummary::default()
        };
        let cases: [(&str, fn(&mut NixosSummary)); 9] = [
            ("adds a.service", |s| {
                s.systemd_units.push(NixosSystemdUnit {
                    name: "a.service".into(),
                    hash: "1".into(),
                });
            }),
            ("enables firewall", |s| s.firewall.enable = true),
            ("opens TCP 22", |s| s.firewall.allowed_tcp_ports.push(22)),
            ("opens UDP 53", |s| s.firewall.allowed_udp_ports.push(53)),
            ("adds /etc/hosts", |s| {
                s.etc_files.push(NixosEtcFile {
                    target: "hosts".into(),
                    hash: "1".into(),
                });
            }),
            ("adds git 2.5", |s| {
                s.system_packages.push(NixosSystemPackage {
                    pname: "git".into(),
                    version: "2.5".into(),
                });
            }),
            ("kernel ? → 6.18", |s| {
                s.kernel_version = Some("6.18".into())
            }),
            ("state version ? → 26.05", |s| {
                s.state_version = Some("26.05".into())
            }),
            ("", |_| {}),
        ];
        for (line, change) in cases {
            let mut changed = base.clone();
            change(&mut changed);
            let text = |from: &NixosSummary, to: &NixosSummary| {
                NixosHostDiff::between("web", None, from, to).map(|diff| diff.summary_line)
            };
            let forward = text(&base, &changed);
            assert_eq!(
                forward,
                (!line.is_empty()).then(|| format!("Host web: {line}"))
            );
            assert_eq!(text(&changed, &base).is_some(), !line.is_empty(), "{line}");
        }
    }

    /// An early name pushes the last one out of a list that is cut off.
    #[test]
    fn a_cut_list_claims_no_removals() {
        let summary = |names: &[&str], truncated: Option<Vec<String>>| NixosSummary {
            systemd_units: names
                .iter()
                .map(|name| NixosSystemdUnit {
                    name: (*name).into(),
                    hash: "1".into(),
                })
                .collect(),
            truncated,
            ..NixosSummary::default()
        };
        let cut = || Some(vec!["systemdUnits".to_owned()]);
        let (before, after) = (
            summary(&["b", "c"], Some(vec![])),
            summary(&["a", "b"], cut()),
        );
        let diff = NixosHostDiff::between("web", None, &before, &after).unwrap();
        assert_eq!(
            (diff.added_units, diff.removed_units),
            (vec!["a".to_owned()], vec![])
        );
        assert_eq!(diff.truncated, ["systemd units"]);
        // With both cut off, `a` may have been there too.
        let before = summary(&["b", "c"], cut());
        assert_eq!(NixosHostDiff::between("web", None, &before, &after), None);

        let many: Vec<String> = (0..256).map(|n| format!("u{n:03}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        let (before, after) = (summary(&many[..255], None), summary(&many[1..], None));
        assert_eq!(NixosHostDiff::between("web", None, &before, &after), None);
    }

    #[tokio::test]
    async fn the_fleet_shows_deployments_of_the_hosts_that_effects_name() {
        let f = ProjectFixture::new("alice/fleet").await;
        let project = f.project().await;
        let id = rows::project_id(&project);
        let mut objects = Objects::new();
        let tree = objects.tree(&[("flake.nix", b"{ }")]);
        let old = objects.commit(1, &[], &tree, "old");
        let middle = objects.commit(2, &[&old], &tree, "middle");
        let trunk = objects.commit(3, &[&middle], &tree, "trunk");
        f.push(objects, vec![update("main", None, Some(&trunk))])
            .await;

        let manifest = |kernel: &str| {
            serde_json::json!({
                "outputs": [
                    { "kind": "nixosConfigurations", "name": "web1", "system": "x86_64-linux",
                      "nixosSummary": { "kernelVersion": kernel, "truncated": ["systemdUnits"],
                                        "systemdUnits": [{ "name": "a.service", "hash": "1" }] } },
                    { "kind": "nixosConfigurations", "name": "web10", "system": "x86_64-linux" },
                    { "kind": "deploy.nodes", "name": "db", "system": "aarch64-linux" },
                    { "kind": "effects", "name": "rollout", "system": "x86_64-linux",
                      "fingerprint": r#"{"trigger":"push","hosts":["web1","db"]}"# },
                    { "kind": "effects", "name": "deploy-web10", "system": "x86_64-linux",
                      "fingerprint": r#"{"trigger":"push"}"# },
                ],
            })
            .to_string()
        };
        let add = async |kind: &str,
                         key: &str,
                         commit: &str,
                         status: &str,
                         more: [Option<String>; 2]| {
            let [manifest, hosts] = more;
            let insert = statement(
                "INSERT INTO sandbox_jobs
                     (project_id, kind, job_key, commit_id, status, manifest, effect_hosts, finished_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, iif(? = 'passed', 1700000000000, NULL))",
                [
                    id.as_str().into(), kind.into(), key.into(), commit.into(), status.into(),
                    manifest.into(), hosts.into(), status.into(),
                ],
            );
            f.state.db.execute_raw(insert).await.unwrap();
        };
        let [old, trunk, gone] = [hex::encode(&old), hex::encode(&trunk), "ab".repeat(20)];
        f.state
            .db
            .execute_raw(statement("DELETE FROM sandbox_jobs", []))
            .await
            .unwrap();
        add("trunk", "1", &old, "passed", [Some(manifest("6.12")), None]).await;
        add(
            "trunk",
            "3",
            &trunk,
            "passed",
            [Some(manifest("6.18")), None],
        )
        .await;
        // A proposal's evaluation is not trunk's.
        add("eval", "4", &gone, "passed", [Some(manifest("9.9")), None]).await;
        add(
            "effect",
            "a",
            &old,
            "passed",
            [None, Some(r#"["web1"]"#.into())],
        )
        .await;
        add(
            "effect",
            "b",
            &trunk,
            "failed",
            [None, Some(r#"["web1"]"#.into())],
        )
        .await;
        add("effect", "deploy-web10", &trunk, "passed", [None, None]).await;
        add(
            "effect",
            "c",
            &trunk,
            "queued",
            [None, Some(r#"["web1"]"#.into())],
        )
        .await;

        let fleet = fleet_of(&f.state, &f.alice.user, f.path).await.unwrap();
        assert_eq!(fleet.trunk_commit.as_ref(), Some(&trunk));
        assert_eq!(fleet.trunk_change, Some("03".repeat(16)));
        let [db, web1, web10] = &fleet.hosts[..] else {
            panic!("{fleet:?}")
        };
        assert_eq!(
            (db.host.as_str(), db.deploy_effect.as_deref()),
            ("db", Some("rollout"))
        );
        assert_eq!(web1.deploy_effect.as_deref(), Some("rollout"));
        assert_eq!(web1.last_deployed_commit.as_ref(), Some(&old));
        assert_eq!((web1.commits_behind, web1.deploying), (Some(2), true));
        assert!(web1.last_deployed_at.is_some());
        assert_eq!((web1.unit_count, web1.more_units), (1, true));
        let kernel = web1
            .pending_diff
            .as_ref()
            .and_then(|diff| diff.kernel_change.as_deref());
        assert_eq!(kernel, Some("6.12 → 6.18"));

        // The deployed commit had an input that only contributors may see, which trunk has dropped.
        let restrict = statement(
            "INSERT INTO ci_restricted_inputs (project_id, commit_id, input)
             VALUES (?, ?, 'source_fetch')",
            [id.as_str().into(), old.as_str().into()],
        );
        for restricted in [false, true] {
            if restricted {
                f.state.db.execute_raw(restrict.clone()).await.unwrap();
            }
            for (viewer, sees) in [(&f.alice, true), (&f.bob, !restricted)] {
                let fleet = fleet_of(&f.state, &viewer.user, f.path).await.unwrap();
                let web1 = &fleet.hosts[1];
                assert_eq!(web1.last_deployed_commit.as_ref(), Some(&old));
                assert_eq!(web1.pending_diff.is_some(), sees, "{restricted}");
            }
        }
        // An effect whose name only sounds like the host says nothing about it.
        assert_eq!(
            (
                web10.deploy_effect.as_ref(),
                web10.last_deployed_commit.as_ref()
            ),
            (None, None)
        );
        assert_eq!((web10.commits_behind, web10.deploying), (None, false));

        // The deployed commit is not on this server.
        add(
            "effect",
            "d",
            &gone,
            "passed",
            [None, Some(r#"["web10"]"#.into())],
        )
        .await;
        let fleet = fleet_of(&f.state, &f.alice.user, f.path).await.unwrap();
        let web10 = &fleet.hosts[2];
        assert_eq!(
            (web10.last_deployed_commit.as_ref(), web10.commits_behind),
            (Some(&gone), None)
        );
    }
}
