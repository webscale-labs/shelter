//! The Playpen side of sandbox CI: turns what `playpen-nix`, which boots the VMs and runs Nix in
//! them, returns into Shelter's statuses, reports, and log text.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, ensure};
use playpen::CgroupMode;
use playpen_nix::{
    CacheLimits, CacheScope, Limits, NixRunner, NixSession, RunnerConfig, SessionSpec,
};
use tokio::io::AsyncWriteExt as _;

use super::ci::{
    CacheAccess, CheckReport, CheckResult, CheckResultStatus, CheckRun, CheckStatus, CheckSummary,
    RunUpdates, Runner,
};
use super::ci_lock_pins::github_pins;
use super::ci_options::{CgroupChoice, CiOptions};

/// The limits of a report, the same as in the guest's `playpen-nix-report`.
const MAX_REPORT_BYTES: usize = 256 << 10;
const MAX_RESULTS: usize = 2_000;
const MAX_RESULT_NAME_BYTES: usize = 256;
const MAX_RESULT_MESSAGE_BYTES: usize = 1024;
const MAX_RESULT_DETAILS_BYTES: usize = 4096;
const MAX_RESULT_DURATION_MS: u32 = 86_400_000;
const MAX_RESULT_LINE: u32 = 10_000_000;

/// The Nix runner and the directory its files live in.
pub(crate) struct Machine {
    nix: NixRunner,
    state_dir: PathBuf,
}

impl Machine {
    pub(crate) fn open(
        vmm: &Path,
        image: &Path,
        state_dir: &Path,
        options: &CiOptions,
    ) -> anyhow::Result<Self> {
        let nix = NixRunner::open(RunnerConfig {
            vmm: vmm.to_owned(),
            image: image.to_owned(),
            state_dir: state_dir.to_owned(),
            cgroups: match &options.ci_cgroup {
                CgroupChoice::Off => CgroupMode::Off,
                CgroupChoice::SelfGroup => CgroupMode::FromSelf,
                CgroupChoice::Path(path) => CgroupMode::Path(path.clone()),
            },
            limits: Limits {
                cpus: options.ci_cpus,
                memory_mib: options.ci_memory_mib,
                check: Duration::from_secs(options.ci_check_timeout_secs),
                ..Limits::default()
            },
            caches: CacheLimits {
                build_mib: options.ci_build_cache_mib,
                public_mib: options.ci_public_cache_mib,
            },
        })
        .context("could not start the sandbox CI runner")?;
        Ok(Self {
            nix,
            state_dir: state_dir.to_owned(),
        })
    }

    /// The identity of the guest image: a manifest one image evaluated may differ in another.
    pub(super) fn image_id(&self) -> &str {
        self.nix.image_id()
    }

    /// Shrinks the dependency caches to their limits and deletes the build caches of projects not
    /// in `projects`. No job may be running.
    pub(super) fn collect_caches(&self, projects: &HashSet<String>) -> anyhow::Result<()> {
        Ok(self
            .nix
            .collect_caches(|project| projects.contains(project))?)
    }
}

/// Deletes the build cache of `project` under the runner directory `state_dir`, once the job that
/// uses it is over. A server may be running on the directory. Blocks.
pub(super) fn clear_build_cache(state_dir: &Path, project: &str) -> anyhow::Result<()> {
    Ok(playpen_nix::clear_build_cache(state_dir, project)?)
}

/// An offline VM with a checkout at `/source` and its locked sources imported.
pub(crate) struct PreparedGuest(NixSession);

impl PreparedGuest {
    pub(crate) async fn close(self) {
        self.0.close().await;
    }
}

/// Boots a VM for the checkout `source` of `project`, whose build cache it may use as `access`
/// says.
pub(crate) async fn start(
    runner: &Runner,
    source: &Path,
    project: &str,
    access: CacheAccess,
) -> anyhow::Result<PreparedGuest> {
    let checkout = source.to_owned();
    let pins = tokio::task::spawn_blocking(move || github_pins(&checkout)).await??;
    let project = project.to_owned();
    let cache = match access {
        CacheAccess::Read => CacheScope::Read { project },
        CacheAccess::ReadWrite => CacheScope::ReadWrite { project },
    };
    let session = runner
        .machine
        .nix
        .start(SessionSpec {
            source,
            pins: &pins,
            cache: &cache,
        })
        .await?;
    Ok(PreparedGuest(session))
}

impl From<playpen_nix::CheckStatus> for CheckStatus {
    fn from(status: playpen_nix::CheckStatus) -> Self {
        match status {
            playpen_nix::CheckStatus::Passed => Self::Passed,
            playpen_nix::CheckStatus::Failed => Self::Failed,
            playpen_nix::CheckStatus::TimedOut => Self::TimedOut,
            playpen_nix::CheckStatus::Error => Self::Error,
        }
    }
}

/// Reads the test results that the guest's `playpen-nix-report` printed. The project controls all
/// of them, so a report outside the limits, which that program keeps, is refused.
fn parse_report(bytes: &[u8]) -> anyhow::Result<CheckReport> {
    #[derive(serde::Deserialize)]
    struct Report {
        summary: CheckSummary,
        results: Vec<Entry>,
    }
    #[derive(serde::Deserialize)]
    struct Entry {
        check: String,
        suite: Option<String>,
        name: String,
        status: CheckResultStatus,
        duration_ms: Option<u32>,
        file: Option<String>,
        line: Option<u32>,
        #[serde(default)]
        flaky: bool,
        message: Option<String>,
        details: Option<String>,
    }

    ensure!(
        bytes.len() <= MAX_REPORT_BYTES,
        "check report is larger than {MAX_REPORT_BYTES} bytes"
    );
    let report: Report = serde_json::from_slice(bytes).context("invalid check report")?;
    ensure!(
        report.summary.flaky <= report.summary.passed,
        "check report has more flaky than passed tests"
    );
    ensure!(
        report.results.len() <= MAX_RESULTS,
        "check report has more than {MAX_RESULTS} results"
    );
    let results = report.results.into_iter().map(|result| {
        let texts = [
            ("check", Some(&result.check), MAX_RESULT_NAME_BYTES),
            ("suite", result.suite.as_ref(), MAX_RESULT_NAME_BYTES),
            ("name", Some(&result.name), MAX_RESULT_NAME_BYTES),
            ("file", result.file.as_ref(), MAX_RESULT_NAME_BYTES),
            ("message", result.message.as_ref(), MAX_RESULT_MESSAGE_BYTES),
            ("details", result.details.as_ref(), MAX_RESULT_DETAILS_BYTES),
        ];
        for (field, text, limit) in texts {
            ensure!(
                text.map_or(0, String::len) <= limit,
                "check report has a {field} of more than {limit} bytes"
            );
        }
        ensure!(
            result.duration_ms.unwrap_or(0) <= MAX_RESULT_DURATION_MS,
            "check report has a duration over {MAX_RESULT_DURATION_MS} ms"
        );
        ensure!(
            (1..=MAX_RESULT_LINE).contains(&result.line.unwrap_or(1)),
            "check report has a line outside 1 to {MAX_RESULT_LINE}"
        );
        Ok(CheckResult {
            check: result.check,
            suite: result.suite,
            name: result.name,
            status: result.status,
            duration_ms: result.duration_ms,
            file: result.file,
            line: result.line,
            flaky: result.flaky,
            message: result.message,
            details: result.details,
        })
    });
    Ok(CheckReport {
        summary: report.summary,
        results: results.collect::<anyhow::Result<_>>()?,
    })
}

/// Builds `packages` and runs the flake checks, streaming the log to `updates` when given.
pub(crate) async fn check(
    guest: &PreparedGuest,
    packages: &[&str],
    updates: Option<&RunUpdates>,
) -> (CheckStatus, String, Option<CheckReport>) {
    let outcome = guest
        .0
        .check(packages, |log| {
            if let Some(updates) = updates {
                updates.send_replace(Arc::new(CheckRun::running(log.to_owned())));
            }
        })
        .await;
    let mut log = outcome.log;
    let report = outcome.report.and_then(|bytes| match parse_report(&bytes) {
        // Most checks write no test results.
        Ok(report) => (!report.summary.is_empty()).then_some(report),
        Err(error) => {
            let _ = writeln!(log, "\nShelter CI: ignoring check report: {error:#}");
            None
        }
    });
    (outcome.status.into(), log, report)
}

/// Evaluates the checkout's flake: the manifest's JSON and the evaluator's diagnostics, or the
/// failed status and its message.
pub(crate) async fn evaluate(
    guest: &PreparedGuest,
) -> Result<(Vec<u8>, String), (CheckStatus, String)> {
    match guest.0.evaluate().await {
        Ok(evaluation) => Ok((evaluation.manifest, evaluation.diagnostics)),
        Err(failure) => Err((failure.status.into(), failure.message)),
    }
}

/// The NARs of `outputs` and their runtime closures, as the tar `nix_cache::Bundle` reads, in an
/// unnamed file. It may take gigabytes, so it lies in the runner's directory rather than in a
/// temporary one that memory may back.
pub(crate) async fn export_cache(
    runner: &Runner,
    guest: &PreparedGuest,
    outputs: &[&str],
) -> anyhow::Result<std::fs::File> {
    let mut file = tokio::fs::File::from_std(tempfile::tempfile_in(&runner.machine.state_dir)?);
    guest.0.export(outputs, &mut file).await?;
    file.flush().await?;
    Ok(file.into_std().await)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    const SUMMARY: &str = r#"{"passed":612,"failed":3,"skipped":2,"error":0,"flaky":1}"#;

    fn parse(results: &[Value]) -> anyhow::Result<CheckReport> {
        let results = serde_json::to_string(results).unwrap();
        parse_report(format!(r#"{{"summary":{SUMMARY},"results":{results}}}"#).as_bytes())
    }

    /// A passed test with `fields` on top.
    fn entry(fields: Value) -> Value {
        let mut entry = json!({ "check": "unit", "name": "a", "status": "passed" });
        let fields = fields.as_object().unwrap().clone();
        entry.as_object_mut().unwrap().extend(fields);
        entry
    }

    #[test]
    fn reads_the_reports_the_guest_prints() {
        let report = parse_report(
            br#"{
                "failed": ["check unit", "package greet"],
                "summary": {"passed": 612, "failed": 3, "skipped": 2, "error": 0, "flaky": 1},
                "results": [
                    {"check": "unit", "suite": "shelter::ci", "name": "reads_a_report",
                     "status": "failed", "duration_ms": 12, "file": "src/ci.rs", "line": 40,
                     "flaky": true, "message": "left != right", "details": "a trace"},
                    {"check": "unit", "name": "b", "status": "error"},
                    {"check": "unit", "name": "c", "status": "skipped"},
                    {"check": "unit", "name": "d", "status": "passed"}
                ]
            }"#,
        )
        .unwrap();
        let bare = |name: &str, status| CheckResult {
            check: "unit".into(),
            suite: None,
            name: name.into(),
            status,
            duration_ms: None,
            file: None,
            line: None,
            flaky: false,
            message: None,
            details: None,
        };
        let full = CheckResult {
            suite: Some("shelter::ci".into()),
            duration_ms: Some(12),
            file: Some("src/ci.rs".into()),
            line: Some(40),
            flaky: true,
            message: Some("left != right".into()),
            details: Some("a trace".into()),
            ..bare("reads_a_report", CheckResultStatus::Failed)
        };
        let expected = CheckReport {
            summary: CheckSummary {
                passed: 612,
                failed: 3,
                skipped: 2,
                error: 0,
                flaky: 1,
            },
            results: vec![
                full,
                bare("b", CheckResultStatus::Error),
                bare("c", CheckResultStatus::Skipped),
                bare("d", CheckResultStatus::Passed),
            ],
        };
        assert_eq!(report, expected);
    }

    #[test]
    fn refuses_a_report_over_a_limit() {
        for (field, limit) in [
            ("check", MAX_RESULT_NAME_BYTES),
            ("suite", MAX_RESULT_NAME_BYTES),
            ("name", MAX_RESULT_NAME_BYTES),
            ("file", MAX_RESULT_NAME_BYTES),
            ("message", MAX_RESULT_MESSAGE_BYTES),
            ("details", MAX_RESULT_DETAILS_BYTES),
        ] {
            let text = |bytes: usize| entry(json!({ field: "é".repeat(bytes / 2) }));
            assert!(parse(&[text(limit)]).is_ok(), "{field}");
            assert!(parse(&[text(limit + 2)]).is_err(), "{field}");
        }
        for (field, value, accepted) in [
            ("duration_ms", json!(0), true),
            ("duration_ms", json!(MAX_RESULT_DURATION_MS), true),
            ("duration_ms", json!(MAX_RESULT_DURATION_MS + 1), false),
            ("duration_ms", json!(-1), false),
            ("line", json!(1), true),
            ("line", json!(MAX_RESULT_LINE), true),
            ("line", json!(MAX_RESULT_LINE + 1), false),
            ("line", json!(0), false),
            ("status", json!("pending"), false),
        ] {
            let read = parse(&[entry(json!({ field: value }))]);
            assert_eq!(read.is_ok(), accepted, "{field}: {value}");
        }
        let passed = entry(json!({}));
        assert!(parse(&vec![passed.clone(); MAX_RESULTS]).is_ok());
        assert!(parse(&vec![passed; MAX_RESULTS + 1]).is_err());

        let mut report = format!(r#"{{"summary":{SUMMARY},"results":[]}}"#).into_bytes();
        report.resize(MAX_REPORT_BYTES, b' ');
        assert!(parse_report(&report).is_ok());
        report.push(b' ');
        assert!(parse_report(&report).is_err());
    }

    #[test]
    fn refuses_a_report_without_a_sound_summary() {
        for report in [
            r#"{"results":[{"check":"unit","name":"a","status":"passed"}]}"#,
            r#"{"summary":{"passed":1,"failed":0,"skipped":0,"error":0,"flaky":2},"results":[]}"#,
            r#"{"summary":{"passed":-1,"failed":0,"skipped":0,"error":0,"flaky":0},"results":[]}"#,
        ] {
            assert!(parse_report(report.as_bytes()).is_err(), "{report}");
        }
    }
}
