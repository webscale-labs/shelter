//! Scheduled trunk reproducibility checks (`agent-docs/nix-forge-plan.md` §10).
//!
//! Off by default, trunk only. Projects opt in via the shared `ci_schedules` table
//! (`kind = 'reproducibility'`) specifying which outputs to rebuild (default `packages`) and a
//! UTC schedule. On a bit-for-bit mismatch, Shelter keeps both the original and `.check` NARs for
//! 7 days and computes a file-level diff directly from the NAR streams.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail, ensure};
use chrono::{DateTime, Utc};
use sea_orm::{ConnectionTrait as _, DatabaseConnection, DbErr, FromQueryResult};
use sha2::Digest as _;
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::ci_schedules::{self, ScheduleWhen};
use crate::server::error::{ApiError, ApiResult};
use crate::server::projects::can_maintain;
use crate::server::query::statement;
use crate::server::storage::now_millis;
use crate::server::typeid::ProjectId;

/// Retained NAR lifetime on reproducibility mismatch (7 days).
pub const REPRO_NAR_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// One differing file path between the original output NAR and the `.check` rebuild NAR.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReproDiffFile {
    pub path: String,
    /// `"added"`, `"removed"`, or `"modified"`.
    pub kind: String,
    pub original_size: Option<i64>,
    pub check_size: Option<i64>,
}

/// Latest reproducibility result for one flake output.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReproResultView {
    pub id: i64,
    pub commit_id: String,
    pub system: String,
    pub output_name: String,
    pub drv_path: String,
    pub store_path: Option<String>,
    /// `"reproducible"`, `"differs"`, or `"failed"`.
    pub status: String,
    pub diff_files: Vec<ReproDiffFile>,
    pub checked_at: DateTime<Utc>,
    pub has_nars: bool,
}

/// Combined view for a project's Reproducibility settings & latest results.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectReproducibilityView {
    pub enabled: bool,
    pub outputs_selector: String,
    pub hour_utc: i32,
    pub day_of_week: Option<i32>,
    pub next_run_at: Option<DateTime<Utc>>,
    pub last_run_at: Option<DateTime<Utc>>,
    pub last_status: Option<String>,
    pub results: Vec<ReproResultView>,
}

#[treat::schema]
#[derive(Clone, Debug)]
pub struct UpdateReproducibilityConfig {
    pub enabled: bool,
    pub outputs_selector: String,
    pub hour_utc: i32,
    pub day_of_week: Option<i32>,
}

/// Creates the `shelter_reproducibility_results` table if it does not exist.
pub async fn sync_schema(db: &DatabaseConnection) -> Result<(), DbErr> {
    db.execute_raw(statement(
        "CREATE TABLE IF NOT EXISTS shelter_reproducibility_results (
             id INTEGER PRIMARY KEY,
             project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
             commit_id TEXT NOT NULL,
             system TEXT NOT NULL,
             output_name TEXT NOT NULL,
             drv_path TEXT NOT NULL,
             store_path TEXT,
             status TEXT NOT NULL CHECK (status IN ('reproducible', 'differs', 'failed')),
             diff_files_json TEXT,
             orig_nar_path TEXT,
             check_nar_path TEXT,
             log TEXT,
             checked_at INTEGER NOT NULL,
             expires_at INTEGER NOT NULL
         )",
        [],
    ))
    .await?;
    db.execute_raw(statement(
        "CREATE INDEX IF NOT EXISTS shelter_repro_project_output
         ON shelter_reproducibility_results (project_id, system, output_name, id)",
        [],
    ))
    .await?;
    Ok(())
}

/// Directory storing retained original and `.check` NAR files for `project_id`.
pub(crate) fn repro_nar_dir(data_dir: &Path, project_id: &ProjectId) -> PathBuf {
    data_dir.join("repro-nars").join(project_id.as_str())
}

/// Records one reproducibility check result and (when `differs`) persists both NARs for 7 days.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn record_result(
    db: &DatabaseConnection,
    data_dir: &Path,
    project_id: &ProjectId,
    commit_id: &str,
    system: &str,
    output_name: &str,
    drv_path: &str,
    store_path: Option<&str>,
    status: &str,
    original_nar: Option<&[u8]>,
    check_nar: Option<&[u8]>,
    log: Option<&str>,
) -> anyhow::Result<Vec<ReproDiffFile>> {
    let now = now_millis();
    let expires_at = now.saturating_add(REPRO_NAR_TTL_MS);

    let mut diff_files = Vec::new();
    let mut orig_path_str = None;
    let mut check_path_str = None;

    if status == "differs"
        && let (Some(orig), Some(chk)) = (original_nar, check_nar)
    {
        diff_files = diff_nars(orig, chk).unwrap_or_default();
        let dir = repro_nar_dir(data_dir, project_id);
        std::fs::create_dir_all(&dir)?;
        let safe_name: String = output_name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let p_orig = dir.join(format!("{now}-{safe_name}.orig.nar"));
        let p_chk = dir.join(format!("{now}-{safe_name}.check.nar"));
        std::fs::write(&p_orig, orig)?;
        std::fs::write(&p_chk, chk)?;
        orig_path_str = Some(p_orig.to_string_lossy().into_owned());
        check_path_str = Some(p_chk.to_string_lossy().into_owned());
    }

    let diff_json = serde_json::to_string(&diff_files).ok();
    db.execute_raw(statement(
        "INSERT INTO shelter_reproducibility_results
             (project_id, commit_id, system, output_name, drv_path, store_path, status,
              diff_files_json, orig_nar_path, check_nar_path, log, checked_at, expires_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        [
            project_id.as_str().into(),
            commit_id.into(),
            system.into(),
            output_name.into(),
            drv_path.into(),
            store_path.into(),
            status.into(),
            diff_json.into(),
            orig_path_str.into(),
            check_path_str.into(),
            log.into(),
            now.into(),
            expires_at.into(),
        ],
    ))
    .await?;
    Ok(diff_files)
}

/// Removes retained NAR files whose 7-day retention window has elapsed.
pub(crate) async fn purge_expired_nars(
    db: &DatabaseConnection,
    now_ms: i64,
) -> Result<usize, DbErr> {
    #[derive(FromQueryResult)]
    struct Row {
        id: i64,
        orig_nar_path: Option<String>,
        check_nar_path: Option<String>,
    }
    let rows = Row::find_by_statement(statement(
        "SELECT id, orig_nar_path, check_nar_path FROM shelter_reproducibility_results
         WHERE expires_at <= ? AND (orig_nar_path IS NOT NULL OR check_nar_path IS NOT NULL)",
        [now_ms.into()],
    ))
    .all(db)
    .await?;
    let mut cleaned = 0usize;
    for row in rows {
        if let Some(p) = row.orig_nar_path {
            let _ = std::fs::remove_file(p);
        }
        if let Some(p) = row.check_nar_path {
            let _ = std::fs::remove_file(p);
        }
        let _ = db
            .execute_raw(statement(
                "UPDATE shelter_reproducibility_results
                 SET orig_nar_path = NULL, check_nar_path = NULL WHERE id = ?",
                [row.id.into()],
            ))
            .await;
        cleaned += 1;
    }
    Ok(cleaned)
}

pub(crate) async fn get_reproducibility_inner(
    db: &DatabaseConnection,
    project_id: &ProjectId,
) -> ApiResult<ProjectReproducibilityView> {
    #[derive(FromQueryResult)]
    struct SchedRow {
        target_name: String,
        when_json: String,
        enabled: i64,
        next_run_at: Option<i64>,
        last_run_at: Option<i64>,
        last_status: Option<String>,
    }
    let sched = SchedRow::find_by_statement(statement(
        "SELECT target_name, when_json, enabled, next_run_at, last_run_at, last_status
         FROM ci_schedules WHERE project_id = ? AND kind = 'reproducibility' ORDER BY id DESC LIMIT 1",
        [project_id.as_str().into()],
    ))
    .one(db)
    .await?;

    let (enabled, outputs_selector, hour_utc, day_of_week, next_run_at, last_run_at, last_status) =
        if let Some(s) = sched {
            let when: ScheduleWhen = serde_json::from_str(&s.when_json).unwrap_or_default();
            let hr = when
                .hour
                .as_ref()
                .and_then(|v| v.first().copied())
                .map(i32::from)
                .unwrap_or(3);
            let dow = when
                .day_of_week
                .as_ref()
                .and_then(|v| v.first().copied())
                .map(i32::from);
            (
                s.enabled != 0,
                s.target_name,
                hr,
                dow,
                s.next_run_at.and_then(DateTime::from_timestamp_millis),
                s.last_run_at.and_then(DateTime::from_timestamp_millis),
                s.last_status,
            )
        } else {
            (false, "packages".to_owned(), 3, Some(0), None, None, None)
        };

    #[derive(FromQueryResult)]
    struct ResRow {
        id: i64,
        commit_id: String,
        system: String,
        output_name: String,
        drv_path: String,
        store_path: Option<String>,
        status: String,
        diff_files_json: Option<String>,
        orig_nar_path: Option<String>,
        check_nar_path: Option<String>,
        checked_at: i64,
    }
    // Latest result per `(system, output_name)`
    let rows = ResRow::find_by_statement(statement(
        "SELECT r.id, r.commit_id, r.system, r.output_name, r.drv_path, r.store_path, r.status,
                r.diff_files_json, r.orig_nar_path, r.check_nar_path, r.checked_at
         FROM shelter_reproducibility_results r
         WHERE r.project_id = ?
           AND r.id = (
               SELECT MAX(r2.id) FROM shelter_reproducibility_results r2
               WHERE r2.project_id = r.project_id AND r2.system = r.system AND r2.output_name = r.output_name
           )
         ORDER BY r.system, r.output_name",
        [project_id.as_str().into()],
    ))
    .all(db)
    .await?;

    let results = rows
        .into_iter()
        .map(|r| ReproResultView {
            id: r.id,
            commit_id: r.commit_id,
            system: r.system,
            output_name: r.output_name,
            drv_path: r.drv_path,
            store_path: r.store_path,
            status: r.status,
            diff_files: r
                .diff_files_json
                .as_deref()
                .and_then(|j| serde_json::from_str(j).ok())
                .unwrap_or_default(),
            checked_at: DateTime::from_timestamp_millis(r.checked_at).unwrap_or_else(Utc::now),
            has_nars: r.orig_nar_path.is_some() && r.check_nar_path.is_some(),
        })
        .collect();

    Ok(ProjectReproducibilityView {
        enabled,
        outputs_selector,
        hour_utc,
        day_of_week,
        next_run_at,
        last_run_at,
        last_status,
        results,
    })
}

/// Reads a project's reproducibility schedule and latest per-output rebuild results.
#[treat::rpc(browser)]
pub async fn project_reproducibility(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> ApiResult<ProjectReproducibilityView> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let project_row = access::readable(&state.db, &viewer.user().id, project_path.as_str()).await?;
    get_reproducibility_inner(&state.db, &project_row.id).await
}

/// Updates a project's opt-in trunk reproducibility schedule (maintainers only).
#[treat::rpc(browser)]
pub async fn update_reproducibility_schedule(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    input: UpdateReproducibilityConfig,
) -> ApiResult<ProjectReproducibilityView> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let project_row = access::readable(&state.db, &viewer.user().id, project_path.as_str()).await?;
    if !can_maintain(&state.db, &project_row.id, viewer.user()).await? {
        return Err(ApiError::forbidden(
            "Only project maintainers can configure reproducibility checks",
        ));
    }
    let selector = input.outputs_selector.trim();
    if selector.is_empty() || selector.len() > 128 {
        return Err(ApiError::bad_request(
            "bad_selector",
            "Outputs selector must be 1..=128 characters (e.g. `packages`)",
        ));
    }
    let hour = u8::try_from(input.hour_utc.clamp(0, 23)).unwrap_or(3);
    let dow = input
        .day_of_week
        .map(|d| vec![u8::try_from(d.clamp(0, 6)).unwrap_or(0)]);
    let when = ScheduleWhen {
        minute: Some(vec![0]),
        hour: Some(vec![hour]),
        day_of_week: dow,
        day_of_month: None,
    };

    // Keep one reproducibility schedule row per project.
    state
        .db
        .execute_raw(statement(
            "DELETE FROM ci_schedules WHERE project_id = ? AND kind = 'reproducibility' AND target_name <> ?",
            [project_row.id.as_str().into(), selector.into()],
        ))
        .await?;
    ci_schedules::upsert_schedule(
        &state.db,
        &project_row.id,
        "reproducibility",
        selector,
        &when,
        input.enabled,
        now_millis(),
    )
    .await?;

    get_reproducibility_inner(&state.db, &project_row.id).await
}

// ---------------------------------------------------------------------------
// Pure-Rust Nix Archive (NAR) parser & file-level comparator
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct NarEntryMeta {
    kind: &'static str,
    executable: bool,
    size: u64,
    digest: [u8; 32],
}

struct NarReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> NarReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn read_u64(&mut self) -> anyhow::Result<u64> {
        ensure!(self.pos + 8 <= self.buf.len(), "truncated NAR u64");
        let n = u64::from_le_bytes(self.buf[self.pos..self.pos + 8].try_into().unwrap());
        self.pos += 8;
        Ok(n)
    }

    fn read_bytes(&mut self) -> anyhow::Result<&'a [u8]> {
        let len = usize::try_from(self.read_u64()?).context("NAR length overflow")?;
        let padded = (len + 7) & !7;
        ensure!(self.pos + padded <= self.buf.len(), "truncated NAR payload");
        let data = &self.buf[self.pos..self.pos + len];
        // Padding bytes must be zero in valid NARs.
        self.pos += padded;
        Ok(data)
    }

    fn read_str(&mut self) -> anyhow::Result<&'a str> {
        std::str::from_utf8(self.read_bytes()?).context("non-UTF8 NAR string")
    }

    fn expect(&mut self, expected: &str) -> anyhow::Result<()> {
        let got = self.read_str()?;
        ensure!(
            got == expected,
            "expected NAR token {expected:?}, got {got:?}"
        );
        Ok(())
    }

    fn parse_node(
        &mut self,
        prefix: &str,
        out: &mut BTreeMap<String, NarEntryMeta>,
    ) -> anyhow::Result<()> {
        self.expect("(")?;
        self.expect("type")?;
        let kind = self.read_str()?;
        match kind {
            "regular" => {
                let mut executable = false;
                let mut next = self.read_str()?;
                if next == "executable" {
                    self.expect("")?;
                    executable = true;
                    next = self.read_str()?;
                }
                ensure!(next == "contents", "expected 'contents', got {next:?}");
                let data = self.read_bytes()?;
                self.expect(")")?;
                let digest: [u8; 32] = sha2::Sha256::digest(data).into();
                out.insert(
                    if prefix.is_empty() {
                        ".".to_owned()
                    } else {
                        prefix.to_owned()
                    },
                    NarEntryMeta {
                        kind: "regular",
                        executable,
                        size: data.len() as u64,
                        digest,
                    },
                );
            }
            "symlink" => {
                self.expect("target")?;
                let target = self.read_bytes()?;
                self.expect(")")?;
                let digest: [u8; 32] = sha2::Sha256::digest(target).into();
                out.insert(
                    if prefix.is_empty() {
                        ".".to_owned()
                    } else {
                        prefix.to_owned()
                    },
                    NarEntryMeta {
                        kind: "symlink",
                        executable: false,
                        size: target.len() as u64,
                        digest,
                    },
                );
            }
            "directory" => loop {
                let tok = self.read_str()?;
                if tok == ")" {
                    break;
                }
                ensure!(tok == "entry", "expected 'entry' or ')', got {tok:?}");
                self.expect("(")?;
                self.expect("name")?;
                let name = self.read_str()?;
                self.expect("node")?;
                let child = if prefix.is_empty() {
                    name.to_owned()
                } else {
                    format!("{prefix}/{name}")
                };
                self.parse_node(&child, out)?;
                self.expect(")")?;
            },
            other => bail!("unknown NAR node type {other:?}"),
        }
        Ok(())
    }
}

fn parse_nar_tree(bytes: &[u8]) -> anyhow::Result<BTreeMap<String, NarEntryMeta>> {
    let mut reader = NarReader::new(bytes);
    reader.expect("nix-archive-1")?;
    let mut entries = BTreeMap::new();
    reader.parse_node("", &mut entries)?;
    Ok(entries)
}

/// Compares two Nix Archive (NAR) byte streams and returns every file path that differs.
pub fn diff_nars(orig: &[u8], check: &[u8]) -> anyhow::Result<Vec<ReproDiffFile>> {
    let a = parse_nar_tree(orig).context("parse original NAR")?;
    let b = parse_nar_tree(check).context("parse .check NAR")?;
    let mut diffs = Vec::new();
    for (path, ma) in &a {
        match b.get(path) {
            None => diffs.push(ReproDiffFile {
                path: path.clone(),
                kind: "removed".to_owned(),
                original_size: Some(ma.size as i64),
                check_size: None,
            }),
            Some(mb) if ma != mb => diffs.push(ReproDiffFile {
                path: path.clone(),
                kind: "modified".to_owned(),
                original_size: Some(ma.size as i64),
                check_size: Some(mb.size as i64),
            }),
            Some(_) => {}
        }
    }
    for (path, mb) in &b {
        if !a.contains_key(path) {
            diffs.push(ReproDiffFile {
                path: path.clone(),
                kind: "added".to_owned(),
                original_size: None,
                check_size: Some(mb.size as i64),
            });
        }
    }
    diffs.sort_by(|x, y| x.path.cmp(&y.path));
    Ok(diffs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::proposals::rows;
    use crate::tests::fixture::ProjectFixture;

    fn write_nar_str(out: &mut Vec<u8>, s: &[u8]) {
        out.extend_from_slice(&(s.len() as u64).to_le_bytes());
        out.extend_from_slice(s);
        let pad = (8 - (s.len() % 8)) % 8;
        out.extend(std::iter::repeat_n(0u8, pad));
    }

    fn build_test_dir_nar(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        write_nar_str(&mut out, b"nix-archive-1");
        write_nar_str(&mut out, b"(");
        write_nar_str(&mut out, b"type");
        write_nar_str(&mut out, b"directory");
        for &(name, body) in files {
            write_nar_str(&mut out, b"entry");
            write_nar_str(&mut out, b"(");
            write_nar_str(&mut out, b"name");
            write_nar_str(&mut out, name.as_bytes());
            write_nar_str(&mut out, b"node");
            write_nar_str(&mut out, b"(");
            write_nar_str(&mut out, b"type");
            write_nar_str(&mut out, b"regular");
            write_nar_str(&mut out, b"contents");
            write_nar_str(&mut out, body);
            write_nar_str(&mut out, b")");
            write_nar_str(&mut out, b")");
        }
        write_nar_str(&mut out, b")");
        out
    }

    #[test]
    fn nar_differ_reports_added_removed_and_modified_files() {
        let orig = build_test_dir_nar(&[
            ("a.txt", b"same"),
            ("b.txt", b"old-build-timestamp"),
            ("only-orig.txt", b"123"),
        ]);
        let chk = build_test_dir_nar(&[
            ("a.txt", b"same"),
            ("b.txt", b"new-build-timestamp-longer"),
            ("only-check.txt", b"4567"),
        ]);
        let diffs = diff_nars(&orig, &chk).unwrap();
        assert_eq!(diffs.len(), 3);
        assert_eq!(diffs[0].path, "b.txt");
        assert_eq!(diffs[0].kind, "modified");
        assert_eq!(diffs[1].path, "only-check.txt");
        assert_eq!(diffs[1].kind, "added");
        assert_eq!(diffs[2].path, "only-orig.txt");
        assert_eq!(diffs[2].kind, "removed");
    }

    #[tokio::test]
    async fn records_diff_result_retains_nars_and_purges_after_ttl() {
        let f = ProjectFixture::new("alice/repro").await;
        let project = f.project().await;
        let pid = rows::project_id(&project);
        let orig = build_test_dir_nar(&[("bin", b"v1")]);
        let chk = build_test_dir_nar(&[("bin", b"v2")]);

        let diffs = record_result(
            &f.state.db,
            &f.state.data_dir,
            &pid,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "x86_64-linux",
            "default",
            "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-default.drv",
            Some("/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-default"),
            "differs",
            Some(&orig),
            Some(&chk),
            Some("output differs"),
        )
        .await
        .unwrap();
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].path, "bin");

        let view = get_reproducibility_inner(&f.state.db, &pid).await.unwrap();
        assert_eq!(view.results.len(), 1);
        assert_eq!(view.results[0].status, "differs");
        assert!(view.results[0].has_nars);

        let cleaned = purge_expired_nars(&f.state.db, now_millis() + REPRO_NAR_TTL_MS + 1000)
            .await
            .unwrap();
        assert_eq!(cleaned, 1);
        let view2 = get_reproducibility_inner(&f.state.db, &pid).await.unwrap();
        assert!(!view2.results[0].has_nars);
    }
}
