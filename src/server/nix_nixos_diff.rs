//! Semantic NixOS / system diffing and Flake Fleet view (`agent-docs/nix-forge-ux-plan.md` §7.3).
//!
//! Compares bounded `nixosSummary` slices emitted by `playpen/nix/scripts/lib/manifest.nix` so
//! reviewers immediately see restarted systemd units, firewall port changes, `/etc` modifications,
//! package upgrades, and kernel changes before merging or deploying.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use sea_orm::{ConnectionTrait as _, FromQueryResult};
use serde::{Deserialize, Serialize};
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::ci_automation::{decode_stored_manifest, latest_trunk_commit_and_manifest};
use crate::server::error::ApiResult;
use crate::server::projects::can_maintain;
use crate::server::query::statement;
use crate::server::typeid::ProjectId;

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
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NixosPackageChange {
    pub pname: String,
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
    pub summary_line: String,
}

impl NixosHostDiff {
    /// Computes the semantic diff between `before` and `after` for `host`, returning `None` when
    /// nothing semantically changed.
    pub fn between(
        host: &str,
        system: Option<&str>,
        before: &NixosSummary,
        after: &NixosSummary,
    ) -> Option<Self> {
        let old_units: BTreeMap<&str, &str> = before
            .systemd_units
            .iter()
            .map(|u| (u.name.as_str(), u.hash.as_str()))
            .collect();
        let new_units: BTreeMap<&str, &str> = after
            .systemd_units
            .iter()
            .map(|u| (u.name.as_str(), u.hash.as_str()))
            .collect();

        let mut added_units = Vec::new();
        let mut removed_units = Vec::new();
        let mut restarted_units = Vec::new();
        for (name, hash) in &new_units {
            match old_units.get(name) {
                None => added_units.push((*name).to_owned()),
                Some(old_hash) if old_hash != hash => restarted_units.push((*name).to_owned()),
                Some(_) => {}
            }
        }
        for name in old_units.keys() {
            if !new_units.contains_key(name) {
                removed_units.push((*name).to_owned());
            }
        }

        let firewall_enable_changed =
            (before.firewall.enable != after.firewall.enable).then_some(after.firewall.enable);
        let old_tcp: BTreeSet<i32> = before.firewall.allowed_tcp_ports.iter().copied().collect();
        let new_tcp: BTreeSet<i32> = after.firewall.allowed_tcp_ports.iter().copied().collect();
        let opened_tcp_ports: Vec<i32> = new_tcp.difference(&old_tcp).copied().collect();
        let closed_tcp_ports: Vec<i32> = old_tcp.difference(&new_tcp).copied().collect();

        let old_udp: BTreeSet<i32> = before.firewall.allowed_udp_ports.iter().copied().collect();
        let new_udp: BTreeSet<i32> = after.firewall.allowed_udp_ports.iter().copied().collect();
        let opened_udp_ports: Vec<i32> = new_udp.difference(&old_udp).copied().collect();
        let closed_udp_ports: Vec<i32> = old_udp.difference(&new_udp).copied().collect();

        let old_etc: BTreeMap<&str, &str> = before
            .etc_files
            .iter()
            .map(|f| (f.target.as_str(), f.hash.as_str()))
            .collect();
        let new_etc: BTreeMap<&str, &str> = after
            .etc_files
            .iter()
            .map(|f| (f.target.as_str(), f.hash.as_str()))
            .collect();
        let mut added_etc_files = Vec::new();
        let mut removed_etc_files = Vec::new();
        let mut modified_etc_files = Vec::new();
        for (target, hash) in &new_etc {
            let display = format!("/etc/{}", target.trim_start_matches('/'));
            match old_etc.get(target) {
                None => added_etc_files.push(display),
                Some(old_hash) if old_hash != hash => modified_etc_files.push(display),
                Some(_) => {}
            }
        }
        for target in old_etc.keys() {
            if !new_etc.contains_key(target) {
                removed_etc_files.push(format!("/etc/{}", target.trim_start_matches('/')));
            }
        }

        let old_pkgs: BTreeMap<&str, &str> = before
            .system_packages
            .iter()
            .map(|p| (p.pname.as_str(), p.version.as_str()))
            .collect();
        let new_pkgs: BTreeMap<&str, &str> = after
            .system_packages
            .iter()
            .map(|p| (p.pname.as_str(), p.version.as_str()))
            .collect();
        let mut updated_packages = Vec::new();
        for (pname, new_ver) in &new_pkgs {
            match old_pkgs.get(pname) {
                None => updated_packages.push(NixosPackageChange {
                    pname: (*pname).to_owned(),
                    old_version: None,
                    new_version: (!new_ver.is_empty()).then(|| (*new_ver).to_owned()),
                }),
                Some(old_ver) if old_ver != new_ver => updated_packages.push(NixosPackageChange {
                    pname: (*pname).to_owned(),
                    old_version: (!old_ver.is_empty()).then(|| (*old_ver).to_owned()),
                    new_version: (!new_ver.is_empty()).then(|| (*new_ver).to_owned()),
                }),
                Some(_) => {}
            }
        }
        for (pname, old_ver) in &old_pkgs {
            if !new_pkgs.contains_key(pname) {
                updated_packages.push(NixosPackageChange {
                    pname: (*pname).to_owned(),
                    old_version: (!old_ver.is_empty()).then(|| (*old_ver).to_owned()),
                    new_version: None,
                });
            }
        }
        updated_packages.truncate(64);

        let kernel_change = if before.kernel_version != after.kernel_version {
            Some(format!(
                "{} → {}",
                before.kernel_version.as_deref().unwrap_or("?"),
                after.kernel_version.as_deref().unwrap_or("?"),
            ))
        } else {
            None
        };
        let state_version_change = if before.state_version != after.state_version {
            Some(format!(
                "{} → {}",
                before.state_version.as_deref().unwrap_or("?"),
                after.state_version.as_deref().unwrap_or("?"),
            ))
        } else {
            None
        };

        let mut parts = Vec::new();
        if !restarted_units.is_empty() {
            let preview: Vec<&str> = restarted_units.iter().take(3).map(String::as_str).collect();
            let extra = restarted_units.len().saturating_sub(3);
            if extra > 0 {
                parts.push(format!("restarts {} (+{extra})", preview.join(", ")));
            } else {
                parts.push(format!("restarts {}", preview.join(", ")));
            }
        }
        if !added_units.is_empty() {
            parts.push(format!("adds {} unit(s)", added_units.len()));
        }
        if !removed_units.is_empty() {
            parts.push(format!("removes {} unit(s)", removed_units.len()));
        }
        if let Some(enabled) = firewall_enable_changed {
            parts.push(if enabled {
                "enables firewall".to_owned()
            } else {
                "disables firewall".to_owned()
            });
        }
        if !opened_tcp_ports.is_empty() {
            let list: Vec<String> = opened_tcp_ports
                .iter()
                .take(4)
                .map(ToString::to_string)
                .collect();
            parts.push(format!("opens TCP {}", list.join(", ")));
        }
        if !closed_tcp_ports.is_empty() {
            let list: Vec<String> = closed_tcp_ports
                .iter()
                .take(4)
                .map(ToString::to_string)
                .collect();
            parts.push(format!("closes TCP {}", list.join(", ")));
        }
        if !opened_udp_ports.is_empty() {
            let list: Vec<String> = opened_udp_ports
                .iter()
                .take(4)
                .map(ToString::to_string)
                .collect();
            parts.push(format!("opens UDP {}", list.join(", ")));
        }
        if !modified_etc_files.is_empty() {
            let preview: Vec<&str> = modified_etc_files
                .iter()
                .take(2)
                .map(String::as_str)
                .collect();
            parts.push(format!("modifies {}", preview.join(", ")));
        }
        if let Some(pkg) = updated_packages
            .iter()
            .find(|p| p.old_version.is_some() && p.new_version.is_some())
        {
            parts.push(format!(
                "updates {} {} → {}",
                pkg.pname,
                pkg.old_version.as_deref().unwrap_or("?"),
                pkg.new_version.as_deref().unwrap_or("?"),
            ));
        } else if !updated_packages.is_empty() {
            parts.push(format!("{} package change(s)", updated_packages.len()));
        }
        if let Some(ref kc) = kernel_change {
            parts.push(format!("kernel {kc}"));
        }

        if parts.is_empty() {
            return None;
        }
        let summary_line = format!("Host {host}: {}", parts.join(" · "));

        Some(Self {
            host: host.to_owned(),
            system: system.map(str::to_owned),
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
            summary_line,
        })
    }
}

/// One NixOS host row in the Flake Fleet view (`src/components/ci/flake-fleet.tsx`).
#[treat::schema]
#[derive(Clone, Debug)]
pub struct NixosFleetHost {
    pub host: String,
    pub system: String,
    pub derivation: Option<String>,
    pub kernel_version: Option<String>,
    pub state_version: Option<String>,
    pub unit_count: i64,
    pub package_count: i64,
    pub open_tcp_ports: Vec<i32>,
    pub last_deployed_commit: Option<String>,
    pub last_deployed_at: Option<DateTime<Utc>>,
    pub last_deploy_effect_id: Option<i64>,
    pub pending_diff: Option<NixosHostDiff>,
    pub is_behind_trunk: bool,
}

#[treat::schema]
#[derive(Clone, Debug)]
pub struct ProjectNixosFleet {
    pub trunk_commit: Option<String>,
    pub hosts: Vec<NixosFleetHost>,
    pub ssh_ca_configured: bool,
    pub ssh_ca_public_key: Option<String>,
    pub nixos_ca_snippet: String,
    pub can_maintain: bool,
}

/// Returns the Fleet / Nodes view for a project's `nixosConfigurations` on trunk.
#[treat::rpc(browser)]
pub async fn project_nixos_fleet(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> ApiResult<ProjectNixosFleet> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let project = access::readable(&state.db, &viewer.user().id, project_path.as_str()).await?;
    let maintainer = can_maintain(&state.db, &project.id, viewer.user()).await?;

    let ca_key: Option<String> = state
        .db
        .query_one_raw(statement(
            "SELECT public_key FROM project_ssh_ca_keys
             WHERE project_id = ? AND retired_at IS NULL AND revoked_at IS NULL
             ORDER BY created_at DESC LIMIT 1",
            [project.id.as_str().into()],
        ))
        .await?
        .and_then(|row| row.try_get_by_index(0).ok());
    let ssh_ca_configured = ca_key.is_some();
    let origin = state.auth_runtime.origin.trim_end_matches('/');
    let nixos_ca_snippet = match ca_key.as_deref() {
        Some(pubkey) => format!(
            "services.openssh.extraConfig = ''\n  TrustedUserCAKeys /etc/ssh/shelter-ca.pub\n'';\nenvironment.etc.\"ssh/shelter-ca.pub\".text = \"{pubkey}\\n\";"
        ),
        None => format!(
            "imports = [ inputs.shelter.nixosModules.shelter-ssh-ca ];\nservices.shelterSshCa.enable = true;\nservices.shelterSshCa.projectUrl = \"{origin}/{}\";",
            project.path
        ),
    };

    let Some((trunk_commit, trunk_manifest)) =
        latest_trunk_commit_and_manifest(&state.db, &project.id).await?
    else {
        return Ok(ProjectNixosFleet {
            trunk_commit: None,
            hosts: Vec::new(),
            ssh_ca_configured,
            ssh_ca_public_key: ca_key,
            nixos_ca_snippet,
            can_maintain: maintainer,
        });
    };

    let nixos_outputs: Vec<_> = trunk_manifest
        .outputs
        .iter()
        .filter(|o| o.kind == "nixosConfigurations" && o.error.is_none())
        .collect();
    if nixos_outputs.is_empty() {
        return Ok(ProjectNixosFleet {
            trunk_commit: Some(trunk_commit),
            hosts: Vec::new(),
            ssh_ca_configured,
            ssh_ca_public_key: ca_key,
            nixos_ca_snippet,
            can_maintain: maintainer,
        });
    }

    // Load recent passed deploy/effect jobs for this project to show deployment freshness.
    #[derive(FromQueryResult)]
    struct DeployedEffect {
        id: i64,
        commit_id: String,
        effect_name: Option<String>,
    }
    let passed_effects = DeployedEffect::find_by_statement(statement(
        "SELECT id, commit_id, effect_name
         FROM sandbox_jobs
         WHERE project_id = ? AND kind = 'effect' AND status = 'passed'
         ORDER BY id DESC LIMIT 50",
        [project.id.as_str().into()],
    ))
    .all(&state.db)
    .await?;

    let mut hosts = Vec::with_capacity(nixos_outputs.len());
    for out in nixos_outputs {
        let summary = trunk_manifest.nixos_summaries.get(&out.name);
        let matched_effect = passed_effects
            .iter()
            .find(|e| {
                e.effect_name
                    .as_deref()
                    .is_some_and(|n| n.contains(&out.name) || n.contains("deploy"))
            })
            .or_else(|| passed_effects.first());

        let last_deployed_commit = matched_effect.map(|e| e.commit_id.clone());
        let is_behind_trunk = last_deployed_commit
            .as_deref()
            .is_some_and(|c| c != trunk_commit.as_str());

        let pending_diff = if let (Some(deployed_commit), Some(trunk_sum)) =
            (last_deployed_commit.as_deref(), summary)
            && deployed_commit != trunk_commit
        {
            load_host_summary(&state.db, &project.id, deployed_commit, &out.name)
                .await
                .and_then(|deployed_sum| {
                    NixosHostDiff::between(
                        &out.name,
                        out.system.as_deref(),
                        &deployed_sum,
                        trunk_sum,
                    )
                })
        } else {
            None
        };

        hosts.push(NixosFleetHost {
            host: out.name.clone(),
            system: out
                .system
                .clone()
                .unwrap_or_else(|| "x86_64-linux".to_owned()),
            derivation: out.derivation.clone(),
            kernel_version: summary.and_then(|s| s.kernel_version.clone()),
            state_version: summary.and_then(|s| s.state_version.clone()),
            unit_count: summary.map_or(0, |s| s.systemd_units.len() as i64),
            package_count: summary.map_or(0, |s| s.system_packages.len() as i64),
            open_tcp_ports: summary
                .map(|s| s.firewall.allowed_tcp_ports.clone())
                .unwrap_or_default(),
            last_deployed_commit,
            last_deployed_at: None,
            last_deploy_effect_id: matched_effect.map(|e| e.id),
            pending_diff,
            is_behind_trunk,
        });
    }
    hosts.sort_by(|a, b| a.host.cmp(&b.host));

    Ok(ProjectNixosFleet {
        trunk_commit: Some(trunk_commit),
        hosts,
        ssh_ca_configured,
        ssh_ca_public_key: ca_key,
        nixos_ca_snippet,
        can_maintain: maintainer,
    })
}

async fn load_host_summary(
    db: &sea_orm::DatabaseConnection,
    project_id: &ProjectId,
    commit_id: &str,
    host: &str,
) -> Option<NixosSummary> {
    let row = db
        .query_one_raw(statement(
            "SELECT manifest FROM sandbox_jobs
             WHERE project_id = ? AND commit_id = ? AND kind IN ('trunk', 'eval')
               AND manifest IS NOT NULL
             ORDER BY id DESC LIMIT 1",
            [project_id.as_str().into(), commit_id.into()],
        ))
        .await
        .ok()??;
    let json: String = row.try_get_by_index(0).ok()?;
    let manifest = decode_stored_manifest(&json).ok()?;
    manifest.nixos_summaries.get(host).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
