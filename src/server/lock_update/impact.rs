//! The summary of an update's impact in the text of its proposal.

use crate::server::ci_evaluations::ProposalNixImpact;

pub(super) const IMPACT_START_MARKER: &str = "<!-- shelter-lock-impact:start -->";
const IMPACT_END_MARKER: &str = "<!-- shelter-lock-impact:end -->";

fn format_signed_bytes(delta: i64) -> String {
    let sign = if delta >= 0 { "+" } else { "-" };
    let abs = delta.unsigned_abs() as f64;
    if abs >= (1024.0 * 1024.0) {
        format!("{sign}{:.1} MiB", abs / (1024.0 * 1024.0))
    } else if abs >= 1024.0 {
        format!("{sign}{:.1} KiB", abs / 1024.0)
    } else {
        format!("{sign}{} B", delta.unsigned_abs())
    }
}

/// The summary for the proposal of a commit whose checks `passed`. Without an `impact`, it is one that
/// only some readers of the project may see.
pub(super) fn section(impact: Option<&ProposalNixImpact>, passed: bool) -> String {
    let checks = if passed { "passed" } else { "failed" };
    let mut lines = vec![format!("- **Checks:** {checks}")];
    match impact {
        Some(impact) => lines.extend(details(impact)),
        None => lines.push(
            "- It depends on private inputs, so its details are only on the Nix impact card, for \
             those who can read them."
                .to_owned(),
        ),
    }
    format!(
        "{IMPACT_START_MARKER}\n### Nix Impact Summary\n\n{}\n{IMPACT_END_MARKER}",
        lines.join("\n")
    )
}

fn details(impact: &ProposalNixImpact) -> Vec<String> {
    let mut lines = Vec::new();
    let mut closures = Vec::new();
    let mut packages = Vec::new();
    if let Some(changes) = &impact.output_changes {
        lines.push(format!("- **Changed outputs:** {}", changes.len()));
        for change in changes {
            let Some(diff) = &change.closure_diff else {
                continue;
            };
            closures.push(format!(
                "`{}.{}`: {} ({:+} paths)",
                change.system.as_deref().unwrap_or("any"),
                change.name,
                format_signed_bytes(diff.size_delta),
                diff.path_count_delta
            ));
            for package in &diff.changed {
                let from = package.from_versions.join(", ");
                let to = package.to_versions.join(", ");
                if !from.is_empty() && !to.is_empty() && from != to {
                    packages.push(format!("`{}` {from} → {to}", package.name));
                }
            }
        }
    }
    packages.sort();
    packages.dedup();
    for (label, mut found, most) in [
        ("Closure delta", closures, 6),
        ("Upgraded packages", packages, 12),
    ] {
        if !found.is_empty() {
            found.truncate(most);
            lines.push(format!("- **{label}:** {}", found.join(", ")));
        }
    }

    if let Some(cost) = &impact.eval_cost {
        let mut parts = Vec::new();
        if let (Some(before), Some(after)) = (cost.before.duration_ms, cost.after.duration_ms) {
            let seconds = |ms| ms as f64 / 1000.0;
            parts.push(format!(
                "time {:.2}s → {:.2}s",
                seconds(before),
                seconds(after)
            ));
        }
        parts.push(format!(
            "allocated {} → {}",
            format_signed_bytes(cost.before.allocated_bytes),
            format_signed_bytes(cost.after.allocated_bytes)
        ));
        lines.push(format!("- **Eval cost:** {}", parts.join(", ")));
    }

    let added: usize = impact.cve_diffs.iter().map(|diff| diff.added.len()).sum();
    let resolved: usize = impact.cve_diffs.iter().map(|diff| diff.removed.len()).sum();
    if added > 0 || resolved > 0 {
        lines.push(format!(
            "- **CVEs:** +{added} introduced, -{resolved} resolved"
        ));
    } else if impact.cve_scanned {
        lines.push("- **CVEs:** 0 new vulnerabilities introduced".to_owned());
    }
    // What CI doesn't build stays unknown, whatever the rest brings.
    if !impact.cve_scanned {
        let note = impact.cve_note.as_ref().map(|note| format!(": {note}"));
        lines.push(format!(
            "- **CVEs:** not scanned completely{}",
            note.unwrap_or_default()
        ));
    }

    if impact.head_eval_errors > 0 {
        let errors = impact.head_eval_errors;
        lines.push(format!("- **Evaluation errors:** {errors}"));
    }
    if !impact.nixos_diffs.is_empty() {
        let hosts: Vec<&str> = impact.nixos_diffs.iter().map(|h| h.host.as_str()).collect();
        lines.push(format!("- **NixOS hosts affected:** {}", hosts.join(", ")));
    }
    lines
}

/// The proposal text `body` with `section`, in place of the one that it has.
pub(super) fn with_section(body: &str, section: &str) -> String {
    let old = body
        .find(IMPACT_START_MARKER)
        .zip(body.find(IMPACT_END_MARKER));
    let (before, after) = match old {
        Some((start, end)) if start <= end => {
            (&body[..start], &body[end + IMPACT_END_MARKER.len()..])
        }
        _ => (body, ""),
    };
    let parts = [before.trim_end(), section, after.trim_start()];
    let parts: Vec<&str> = parts.into_iter().filter(|part| !part.is_empty()).collect();
    parts.join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upserts_impact_section_idempotently() {
        let base = "Updated `nixpkgs` from `aaa` to `bbb`.";
        let sec1 = format!(
            "{IMPACT_START_MARKER}\n### Nix Impact Summary\n\n- **Checks:** failed\n{IMPACT_END_MARKER}"
        );
        let once = with_section(base, &sec1);
        assert!(once.contains("Updated `nixpkgs`"));
        assert!(once.contains("- **Checks:** failed"));

        let sec2 = format!(
            "{IMPACT_START_MARKER}\n### Nix Impact Summary\n\n- **Checks:** passed\n{IMPACT_END_MARKER}"
        );
        let twice = with_section(&once, &sec2);
        assert!(!twice.contains("failed"));
        assert!(twice.contains("- **Checks:** passed"));
        assert_eq!(twice.matches(IMPACT_START_MARKER).count(), 1);
    }
}
