//! Running effects straight from the session that evaluated their commit.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use async_trait::async_trait;
use shelter_proto::runner::{EffectJobConfig, RunnerJobStatus};
use tokio::time::{Instant, timeout_at};

use crate::mask::TRUNCATED;
use crate::meta::{self, EvaluatedEffect, Trigger};
use crate::services::MAX_RECORDED;
use crate::{EffectHost, Executor, MAX_LOG_BYTES, RecordedRequest};

/// A session that has a commit and can evaluate it.
#[async_trait]
pub trait EffectSource: Send + Sync {
    /// The manifest of the commit, evaluated with its repository's Hercules CI arguments.
    async fn manifest(&self) -> anyhow::Result<Vec<u8>>;
    /// Builds what the effect `derivation` needs and writes its closure to `target`.
    async fn export(&self, derivation: &str, target: &Path) -> anyhow::Result<()>;
}

/// Writes the closure of the effect `name` for `system` to `target`. Gives the effect's derivation.
pub async fn export(
    source: &dyn EffectSource,
    system: &str,
    name: &str,
    target: &Path,
) -> anyhow::Result<String> {
    let effects = meta::effects(&source.manifest().await?, system)?;
    let effect = effects
        .into_iter()
        .find(|effect| effect.name == name)
        .with_context(|| format!("This commit has no effect {name} for {system}"))?;
    source.export(&effect.derivation, target).await?;
    Ok(effect.derivation)
}

/// How long a dry run may take in all. It holds a slot for CI jobs, and anyone who can read the project
/// may start one.
pub const DRY_RUN_LIMIT: Duration = Duration::from_secs(30 * 60);
/// How many effects a dry run takes.
const MAX_EFFECTS: usize = 32;
/// How much output the effects of a dry run keep together.
const LOG_BYTES: usize = 4 * MAX_LOG_BYTES;

pub struct DryRunReport {
    /// The first status that is not a pass.
    pub status: RunnerJobStatus,
    pub log: String,
    pub recorded: Vec<RecordedRequest>,
}

/// Runs the effect that `template` names, or without a name every push effect, one after another. The
/// template says how: see [`EffectJobConfig::dry_run`]. `scratch` is a directory for closures. After
/// `limit`, usually [`DRY_RUN_LIMIT`], it ends as timed out.
pub async fn dry_run(
    executor: &Executor,
    source: &dyn EffectSource,
    template: &EffectJobConfig,
    system: &str,
    host: Arc<dyn EffectHost>,
    scratch: &Path,
    limit: Duration,
) -> anyhow::Result<DryRunReport> {
    anyhow::ensure!(template.dry_run, "the template is not for a dry run");
    let deadline = Instant::now() + limit;
    let mut report = DryRunReport {
        status: RunnerJobStatus::Passed,
        log: String::new(),
        recorded: Vec::new(),
    };
    let Ok(manifest) = timeout_at(deadline, source.manifest()).await else {
        report.time_out(limit);
        return Ok(report);
    };
    let effects = chosen(&manifest?, &template.effect_name, system)?;
    // Each gets the same part of the log.
    let share = LOG_BYTES / effects.len().max(1);
    if effects.is_empty() {
        report.log = format!("This commit has no effects that run on a push for {system}.\n");
    }
    for EvaluatedEffect {
        name,
        derivation,
        meta,
    } in effects
    {
        report
            .log
            .push_str(&format!("\nDry run of the effect {name}:\n"));
        let closure = tempfile::Builder::new()
            .prefix("dry-run-")
            .suffix(".tar")
            .tempfile_in(scratch)?
            .into_temp_path();
        match timeout_at(deadline, source.export(&derivation, &closure)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                report.output(&format!("{error:#}"), share);
                report.worsen(RunnerJobStatus::Failed);
                continue;
            }
            Err(_) => {
                report.time_out(limit);
                break;
            }
        }
        let config = EffectJobConfig {
            timeout_secs: meta
                .timeout()
                .map_or(template.timeout_secs, |secs| secs.unsigned_abs().into()),
            effect_name: name,
            derivation,
            ..template.clone()
        };
        let stop = tokio::time::sleep_until(deadline);
        let run = executor
            .run_until(&config, &closure, host.clone(), stop)
            .await;
        report.output(&run.log, share);
        report.record(run.recorded);
        if run.status == RunnerJobStatus::Cancelled {
            report.time_out(limit);
            break;
        }
        report.worsen(run.status);
    }
    Ok(report)
}

/// The effect `only` of the manifest, or if that is empty, its push effects.
fn chosen(manifest: &[u8], only: &str, system: &str) -> anyhow::Result<Vec<EvaluatedEffect>> {
    let mut effects = meta::effects(manifest, system)?;
    if only.is_empty() {
        effects.retain(|effect| effect.meta.trigger == Trigger::Push);
    } else {
        effects.retain(|effect| effect.name == only);
        anyhow::ensure!(
            !effects.is_empty(),
            "This commit has no effect {only} for {system}"
        );
    }
    anyhow::ensure!(
        effects.len() <= MAX_EFFECTS,
        "This commit has {} effects, and a dry run takes up to {MAX_EFFECTS}. Run one of them by its name.",
        effects.len()
    );
    Ok(effects)
}

impl DryRunReport {
    /// Adds the requests of one effect, as far as there is room.
    fn record(&mut self, requests: Vec<RecordedRequest>) {
        let room = MAX_RECORDED - self.recorded.len();
        self.recorded.extend(requests.into_iter().take(room));
    }

    /// Adds the end of the output of one effect, up to `limit` bytes.
    fn output(&mut self, text: &str, limit: usize) {
        let start = text.ceil_char_boundary(text.len().saturating_sub(limit));
        if start > 0 {
            self.log.push_str(TRUNCATED);
        }
        self.log.push_str(&text[start..]);
        if !self.log.ends_with('\n') {
            self.log.push('\n');
        }
    }

    fn time_out(&mut self, limit: Duration) {
        self.log.push_str(&format!(
            "The dry run did not finish in {} seconds. Its other effects did not run.\n",
            limit.as_secs()
        ));
        self.worsen(RunnerJobStatus::TimedOut);
    }

    fn worsen(&mut self, status: RunnerJobStatus) {
        if self.status == RunnerJobStatus::Passed {
            self.status = status;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dry_run_takes_a_limited_number_of_effects() {
        let manifest = |count: usize| {
            let outputs = (0..count).map(|i| {
                serde_json::json!({
                    "kind": "effects", "system": "x86_64-linux", "name": format!("e{i}"),
                    "derivation": format!("/nix/store/{i}.drv"), "fingerprint": r#"{"trigger":"push"}"#,
                })
            });
            serde_json::json!({ "outputs": outputs.collect::<Vec<_>>() })
                .to_string()
                .into_bytes()
        };
        let chosen = |count, only| {
            chosen(&manifest(count), only, "x86_64-linux").map(|effects| effects.len())
        };
        assert_eq!(chosen(MAX_EFFECTS, "").unwrap(), MAX_EFFECTS);
        let error = chosen(MAX_EFFECTS + 1, "").unwrap_err().to_string();
        assert!(error.contains("has 33 effects"), "{error}");
        assert_eq!(chosen(MAX_EFFECTS + 1, "e32").unwrap(), 1);
    }

    #[test]
    fn effects_share_the_log_and_the_requests_of_a_dry_run() {
        let mut report = DryRunReport {
            status: RunnerJobStatus::Passed,
            log: String::new(),
            recorded: Vec::new(),
        };
        let share = LOG_BYTES / MAX_EFFECTS;
        for effect in 0..MAX_EFFECTS {
            let request = RecordedRequest {
                method: "GET".into(),
                path: "/".into(),
                host: format!("{effect}.example"),
                content_length: 0,
                timestamp: chrono::Utc::now(),
            };
            report.output(
                &format!("{}end of {effect}", "x".repeat(MAX_LOG_BYTES)),
                share,
            );
            report.record(vec![request; MAX_RECORDED - 10]);
        }
        assert!(
            report.log.len() <= LOG_BYTES + MAX_EFFECTS * (TRUNCATED.len() + 1),
            "{}",
            report.log.len()
        );
        for effect in 0..MAX_EFFECTS {
            assert!(
                report.log.contains(&format!("end of {effect}\n")),
                "{effect}"
            );
        }
        assert_eq!(report.recorded.len(), MAX_RECORDED);
        assert_eq!(report.recorded.last().unwrap().host, "1.example");
    }
}
