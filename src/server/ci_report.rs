//! The test results of the checks of a run: their types and the limits of what a guest may report.

use std::fmt::Write as _;

use anyhow::{Context as _, ensure};

/// The limits of a report, the same as in the guest's `playpen-nix-report`.
const MAX_REPORT_BYTES: usize = 256 << 10;
const MAX_RESULTS: usize = 2_000;
const MAX_RESULT_NAME_BYTES: usize = 256;
const MAX_RESULT_MESSAGE_BYTES: usize = 1024;
const MAX_RESULT_DETAILS_BYTES: usize = 4096;
const MAX_RESULT_DURATION_MS: u32 = 86_400_000;
const MAX_RESULT_LINE: u32 = 10_000_000;

#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckResultStatus {
    Passed,
    Failed,
    Skipped,
    Error,
}

/// One test of the test results that a check wrote.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckResult {
    /// The flake check that wrote it.
    pub check: String,
    pub suite: Option<String>,
    pub name: String,
    pub status: CheckResultStatus,
    pub duration_ms: Option<u32>,
    pub file: Option<String>,
    pub line: Option<u32>,
    /// Whether it passed after a failed attempt.
    pub flaky: bool,
    pub message: Option<String>,
    pub details: Option<String>,
}

/// How many tests of a run had each status, also those that [`CheckReport::results`] lacks.
#[treat::schema]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckSummary {
    pub passed: u32,
    pub failed: u32,
    pub skipped: u32,
    pub error: u32,
    /// Those of `passed` that failed first.
    pub flaky: u32,
}

/// The test results of a run, which the guest gathers from the files its checks wrote.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckReport {
    pub summary: CheckSummary,
    pub results: Vec<CheckResult>,
}

impl CheckReport {
    /// Reads what the guest's `playpen-nix-report` printed, which is also how a report is stored.
    /// The project controls all of it, so a report outside the limits, which that program keeps, is
    /// refused.
    pub(super) fn parse(json: &str) -> anyhow::Result<Self> {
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
            json.len() <= MAX_REPORT_BYTES,
            "check report is larger than {MAX_REPORT_BYTES} bytes"
        );
        let report: Report = serde_json::from_str(json).context("invalid check report")?;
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
        Ok(Self {
            summary: report.summary,
            results: results.collect::<anyhow::Result<_>>()?,
        })
    }
}

/// What a [`CheckRun`](super::ci::CheckRun) tells about its [`CheckReport`]. A report can take 256 KiB, and an open page
/// renders again at each change in its project, so it asks for the results with
/// [`proposal_check_report`](super::ci::proposal_check_report), once for each `id`.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckReportHead {
    /// The hash of the report.
    pub id: String,
    pub summary: CheckSummary,
}

impl CheckReportHead {
    /// The head of a report as stored, or `None` for one from before reports had a summary.
    pub(crate) fn of(json: &str) -> Option<Self> {
        #[derive(serde::Deserialize)]
        struct Report {
            summary: CheckSummary,
        }
        let Report { summary } = serde_json::from_str(json).ok()?;
        Some(Self {
            id: blake3::hash(json.as_bytes()).to_hex().to_string(),
            summary,
        })
    }
}

/// How much of the reason why a report was refused goes to the log. It can quote the report.
const MAX_REFUSAL_CHARS: usize = 300;

/// The JSON of a report as Shelter stores it, or `None` for one without a test: most checks write
/// no results. What is wrong with a refused one goes to `log`.
pub(super) fn read_report(bytes: Vec<u8>, log: &mut String) -> Option<String> {
    let read = || {
        let json = String::from_utf8(bytes).context("invalid check report")?;
        let summary = CheckReport::parse(&json)?.summary;
        let counts = [
            summary.passed,
            summary.failed,
            summary.skipped,
            summary.error,
        ];
        anyhow::Ok((counts != [0; 4]).then_some(json))
    };
    read().unwrap_or_else(|error| {
        let error = format!("{error:#}");
        let end = error
            .char_indices()
            .nth(MAX_REFUSAL_CHARS)
            .map_or(error.len(), |(index, _)| index);
        let _ = writeln!(
            log,
            "\nShelter CI: ignoring check report: {}",
            &error[..end]
        );
        None
    })
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    const SUMMARY: &str = r#"{"passed":612,"failed":3,"skipped":2,"error":0,"flaky":1}"#;

    fn parse(results: &[Value]) -> anyhow::Result<CheckReport> {
        let results = serde_json::to_string(results).unwrap();
        CheckReport::parse(&format!(r#"{{"summary":{SUMMARY},"results":{results}}}"#))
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
        let report = CheckReport::parse(
            r#"{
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

        let mut report = format!(r#"{{"summary":{SUMMARY},"results":[]}}"#);
        report.push_str(&" ".repeat(MAX_REPORT_BYTES - report.len()));
        assert!(CheckReport::parse(&report).is_ok());
        report.push(' ');
        assert!(CheckReport::parse(&report).is_err());
    }

    #[test]
    fn refuses_a_report_without_a_sound_summary() {
        for report in [
            r#"{"results":[{"check":"unit","name":"a","status":"passed"}]}"#,
            r#"{"summary":{"passed":1,"failed":0,"skipped":0,"error":0,"flaky":2},"results":[]}"#,
            r#"{"summary":{"passed":-1,"failed":0,"skipped":0,"error":0,"flaky":0},"results":[]}"#,
        ] {
            assert!(CheckReport::parse(report).is_err(), "{report}");
        }
    }

    #[test]
    fn keeps_a_report_as_printed_and_logs_little_of_a_refused_one() {
        let read = |json: &str| {
            let mut log = String::new();
            (read_report(json.as_bytes().to_vec(), &mut log), log)
        };
        let report = |passed: u32, status: &str| {
            format!(
                r#"{{"failed":[],"summary":{{"passed":{passed},"failed":0,"skipped":0,"error":0,"flaky":0}},"results":[{{"check":"unit","name":"a","status":"{status}"}}]}}"#
            )
        };
        let good = report(1, "passed");
        assert_eq!(read(&good), (Some(good.clone()), String::new()));
        let empty = good.replace("\"passed\":1", "\"passed\":0");
        assert_eq!(read(&empty), (None, String::new()));

        let prefix = "\nShelter CI: ignoring check report: ";
        let (stored, log) = read(&report(1, &"é".repeat(100_000)));
        assert_eq!(stored, None);
        let reason = log.strip_prefix(prefix).unwrap().trim_end();
        assert_eq!(reason.chars().count(), MAX_REFUSAL_CHARS);
        assert!(reason.starts_with("invalid check report: "), "{reason}");
    }
}
