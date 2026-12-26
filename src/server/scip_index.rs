//! SCIP code intelligence indices with cross-project pinned links (`agent-docs/nix-forge-plan.md` §8).
//!
//! Parses standard SCIP protobuf (`index.scip`) using `prost`, stores compact per-commit/per-file
//! lookup blobs on disk under `<data_dir>/scip-indices/<project_id>/<commit_id>/` (avoiding
//! hundreds of thousands of occurrence rows in SQLite), keeps only commit-level metadata and
//! cross-project package-to-project mappings in SQLite, supports nearest-indexed-ancestor lookup,
//! and resolves cross-project symbol definitions to the exact pinned Shelter commit in `flake.lock`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use chrono::{DateTime, Utc};
use prost::Message as _;
use sea_orm::{ConnectionTrait as _, DatabaseConnection, DbErr, FromQueryResult};
use serde::{Deserialize, Serialize};
use sha2::Digest as _;
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::error::{ApiError, ApiResult};
use crate::server::projects::can_maintain;
use crate::server::query::statement;
use crate::server::storage::{ProjectPath, now_millis};
use crate::server::typeid::ProjectId;

/// SCIP `SymbolRole::Definition` bitflag (from `scip.proto`).
pub const ROLE_DEFINITION: i32 = 0x1;

// ---------------------------------------------------------------------------
// Standard SCIP protobuf wire schema (subset required for go-to-def / refs)
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, prost::Message)]
pub struct ScipIndexProto {
    #[prost(message, optional, tag = "1")]
    pub metadata: Option<ScipMetadataProto>,
    #[prost(message, repeated, tag = "2")]
    pub documents: Vec<ScipDocumentProto>,
    #[prost(message, repeated, tag = "3")]
    pub external_symbols: Vec<ScipSymbolInfoProto>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ScipMetadataProto {
    #[prost(string, tag = "3")]
    pub project_root: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ScipDocumentProto {
    #[prost(string, tag = "4")]
    pub language: String,
    #[prost(string, tag = "1")]
    pub relative_path: String,
    #[prost(message, repeated, tag = "2")]
    pub occurrences: Vec<ScipOccurrenceProto>,
    #[prost(message, repeated, tag = "3")]
    pub symbols: Vec<ScipSymbolInfoProto>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ScipOccurrenceProto {
    /// Either `[start_line, start_char, end_char]` (3 elems) or
    /// `[start_line, start_char, end_line, end_char]` (4 elems).
    #[prost(int32, repeated, tag = "1")]
    pub range: Vec<i32>,
    #[prost(string, tag = "2")]
    pub symbol: String,
    #[prost(int32, tag = "3")]
    pub symbol_roles: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ScipSymbolInfoProto {
    #[prost(string, tag = "1")]
    pub symbol: String,
    #[prost(string, repeated, tag = "3")]
    pub documentation: Vec<String>,
}

// ---------------------------------------------------------------------------
// Compact on-disk lookup blobs + public DTOs
// ---------------------------------------------------------------------------

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScipOccurrenceView {
    pub symbol: String,
    pub start_line: i32,
    pub start_col: i32,
    pub end_line: i32,
    pub end_col: i32,
    pub is_definition: bool,
    pub documentation: Option<String>,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScipFileView {
    pub commit_id: String,
    /// When the requested commit was not indexed directly, names the nearest indexed ancestor.
    pub inherited_from_commit: Option<String>,
    pub relative_path: String,
    pub occurrences: Vec<ScipOccurrenceView>,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScipLocationLink {
    pub project_path: String,
    pub commit_id: String,
    pub relative_path: String,
    pub start_line: i32,
    pub start_col: i32,
    pub end_line: i32,
    pub end_col: i32,
    pub cross_project: bool,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScipPackageMappingView {
    pub manager: String,
    pub package_name: String,
    pub target_project_path: String,
    pub is_override: bool,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScipProjectStatusView {
    pub latest_commit_id: Option<String>,
    pub indexed_at: Option<DateTime<Utc>>,
    pub file_count: i64,
    pub symbol_count: i64,
    pub source: Option<String>,
    pub status: Option<String>,
    pub message: Option<String>,
    pub package_mappings: Vec<ScipPackageMappingView>,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScipSymbolSearchMatch {
    pub symbol: String,
    pub display_name: String,
    pub relative_path: String,
    /// 1-based line number suitable for `#L{line}` code links.
    pub line: i32,
    pub commit_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredFileOccurrences {
    relative_path: String,
    occurrences: Vec<StoredOccurrence>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredOccurrence {
    symbol: String,
    start_line: i32,
    start_col: i32,
    end_line: i32,
    end_col: i32,
    is_definition: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    documentation: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredSymbolDef {
    relative_path: String,
    start_line: i32,
    start_col: i32,
    end_line: i32,
    end_col: i32,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
struct StoredCommitSymbolMap {
    definitions: BTreeMap<String, Vec<StoredSymbolDef>>,
    references: BTreeMap<String, Vec<StoredSymbolDef>>,
}

/// Parsed SCIP global symbol coordinates (`<scheme> <manager> <pkg> <version> <descriptor>`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedScipSymbol {
    pub scheme: String,
    pub manager: String,
    pub package_name: String,
    pub version: String,
    pub descriptor: String,
}

/// Parses a global SCIP symbol string (e.g. `rust-analyzer cargo my-crate 0.1.0 foo/Bar#`).
/// Returns `None` for local symbols (`local ...`).
pub fn parse_scip_symbol(symbol: &str) -> Option<ParsedScipSymbol> {
    if symbol.starts_with("local ") {
        return None;
    }
    let mut parts = symbol.splitn(5, ' ');
    let scheme = parts.next()?.to_owned();
    let manager = parts.next()?.to_owned();
    let package_name = parts.next()?.to_owned();
    let version = parts.next()?.to_owned();
    let descriptor = parts.next()?.to_owned();
    if manager == "." || package_name == "." {
        return None;
    }
    Some(ParsedScipSymbol {
        scheme,
        manager,
        package_name,
        version,
        descriptor,
    })
}

/// Creates `shelter_scip_commits` and `shelter_scip_packages` metadata tables in SQLite.
pub async fn sync_schema(db: &DatabaseConnection) -> Result<(), DbErr> {
    db.execute_raw(statement(
        "CREATE TABLE IF NOT EXISTS shelter_scip_commits (
             project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
             commit_id TEXT NOT NULL,
             indexed_at INTEGER NOT NULL,
             file_count INTEGER NOT NULL DEFAULT 0,
             symbol_count INTEGER NOT NULL DEFAULT 0,
             source TEXT NOT NULL DEFAULT 'flake_output',
             status TEXT NOT NULL DEFAULT 'indexed',
             message TEXT,
             PRIMARY KEY (project_id, commit_id)
         ) WITHOUT ROWID",
        [],
    ))
    .await?;
    db.execute_raw(statement(
        "CREATE TABLE IF NOT EXISTS shelter_scip_packages (
             project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
             manager TEXT NOT NULL,
             package_name TEXT NOT NULL,
             target_project_path TEXT NOT NULL,
             is_override INTEGER NOT NULL DEFAULT 0,
             PRIMARY KEY (project_id, manager, package_name)
         ) WITHOUT ROWID",
        [],
    ))
    .await?;
    db.execute_raw(statement(
        "CREATE INDEX IF NOT EXISTS shelter_scip_pkg_lookup
         ON shelter_scip_packages (manager, package_name, is_override)",
        [],
    ))
    .await?;
    Ok(())
}

fn commit_index_dir(data_dir: &Path, project_id: &ProjectId, commit_id: &str) -> PathBuf {
    data_dir
        .join("scip-indices")
        .join(project_id.as_str())
        .join(commit_id)
}

fn file_blob_name(relative_path: &str) -> String {
    let digest = hex::encode(sha2::Sha256::digest(relative_path.as_bytes()));
    format!("file-{digest}.json")
}

fn decode_range(range: &[i32]) -> Option<(i32, i32, i32, i32)> {
    match range {
        [sl, sc, ec] => Some((*sl, *sc, *sl, *ec)),
        [sl, sc, el, ec] => Some((*sl, *sc, *el, *ec)),
        _ => None,
    }
}

/// Ingests raw `index.scip` protobuf bytes for `(project_id, project_path, commit_id)`, writing
/// compact per-file and per-commit JSON lookup blobs to disk and recording commit & package
/// metadata in SQLite.
pub(crate) async fn ingest_scip_bytes(
    db: &DatabaseConnection,
    data_dir: &Path,
    project_id: &ProjectId,
    project_path: &str,
    commit_id: &str,
    source: &str,
    raw_scip: &[u8],
) -> anyhow::Result<(i64, i64)> {
    let index = ScipIndexProto::decode(raw_scip).context("decode index.scip protobuf")?;
    let dir = commit_index_dir(data_dir, project_id, commit_id);
    std::fs::create_dir_all(&dir)?;

    let mut symbol_docs: BTreeMap<String, String> = BTreeMap::new();
    for ext in &index.external_symbols {
        if !ext.documentation.is_empty() {
            symbol_docs.insert(ext.symbol.clone(), ext.documentation.join("\n"));
        }
    }
    for doc in &index.documents {
        for sym in &doc.symbols {
            if !sym.documentation.is_empty() {
                symbol_docs.insert(sym.symbol.clone(), sym.documentation.join("\n"));
            }
        }
    }

    let mut symbol_map = StoredCommitSymbolMap::default();
    let mut defined_packages: BTreeSet<(String, String)> = BTreeSet::new();
    let mut file_count = 0i64;

    for doc in &index.documents {
        if doc.relative_path.is_empty() || doc.relative_path.contains("..") {
            continue;
        }
        let mut stored_occs = Vec::with_capacity(doc.occurrences.len());
        for occ in &doc.occurrences {
            let Some((sl, sc, el, ec)) = decode_range(&occ.range) else {
                continue;
            };
            if occ.symbol.is_empty() {
                continue;
            }
            let is_def = (occ.symbol_roles & ROLE_DEFINITION) != 0;
            let loc = StoredSymbolDef {
                relative_path: doc.relative_path.clone(),
                start_line: sl,
                start_col: sc,
                end_line: el,
                end_col: ec,
            };
            if is_def {
                symbol_map
                    .definitions
                    .entry(occ.symbol.clone())
                    .or_default()
                    .push(loc);
                if let Some(parsed) = parse_scip_symbol(&occ.symbol) {
                    defined_packages.insert((parsed.manager, parsed.package_name));
                }
            } else {
                symbol_map
                    .references
                    .entry(occ.symbol.clone())
                    .or_default()
                    .push(loc);
            }
            stored_occs.push(StoredOccurrence {
                symbol: occ.symbol.clone(),
                start_line: sl,
                start_col: sc,
                end_line: el,
                end_col: ec,
                is_definition: is_def,
                documentation: symbol_docs.get(&occ.symbol).cloned(),
            });
        }
        let blob = StoredFileOccurrences {
            relative_path: doc.relative_path.clone(),
            occurrences: stored_occs,
        };
        let blob_path = dir.join(file_blob_name(&doc.relative_path));
        std::fs::write(&blob_path, serde_json::to_vec(&blob)?)?;
        file_count += 1;
    }

    let symbol_count = symbol_map.definitions.len() as i64;
    std::fs::write(dir.join("symbols.json"), serde_json::to_vec(&symbol_map)?)?;

    let now = now_millis();
    db.execute_raw(statement(
        "INSERT INTO shelter_scip_commits
             (project_id, commit_id, indexed_at, file_count, symbol_count, source, status, message)
         VALUES (?, ?, ?, ?, ?, ?, 'indexed', NULL)
         ON CONFLICT (project_id, commit_id) DO UPDATE SET
             indexed_at = excluded.indexed_at,
             file_count = excluded.file_count,
             symbol_count = excluded.symbol_count,
             source = excluded.source,
             status = 'indexed',
             message = NULL",
        [
            project_id.as_str().into(),
            commit_id.into(),
            now.into(),
            file_count.into(),
            symbol_count.into(),
            source.into(),
        ],
    ))
    .await?;

    // Record discovered packages exported by this project (never overwriting manual overrides).
    for (manager, pkg) in defined_packages {
        let _ = db
            .execute_raw(statement(
                "INSERT INTO shelter_scip_packages
                     (project_id, manager, package_name, target_project_path, is_override)
                 VALUES (?, ?, ?, ?, 0)
                 ON CONFLICT (project_id, manager, package_name) DO UPDATE SET
                     target_project_path = CASE
                         WHEN shelter_scip_packages.is_override = 1 THEN shelter_scip_packages.target_project_path
                         ELSE excluded.target_project_path
                     END",
                [
                    project_id.as_str().into(),
                    manager.into(),
                    pkg.into(),
                    project_path.into(),
                ],
            ))
            .await;
    }

    Ok((file_count, symbol_count))
}

/// Resolves the exact commit to read SCIP blobs from: prefers `commit_id` itself, otherwise falls
/// back to the latest indexed commit of the project (`inherited_from_commit = Some(...)`).
async fn resolve_indexed_commit(
    db: &DatabaseConnection,
    project_id: &ProjectId,
    commit_id: &str,
) -> Result<Option<(String, Option<String>)>, DbErr> {
    let exact = db
        .query_one_raw(statement(
            "SELECT commit_id FROM shelter_scip_commits
             WHERE project_id = ? AND commit_id = ? AND status = 'indexed'",
            [project_id.as_str().into(), commit_id.into()],
        ))
        .await?;
    if exact.is_some() {
        return Ok(Some((commit_id.to_owned(), None)));
    }
    let fallback: Option<String> = db
        .query_one_raw(statement(
            "SELECT commit_id FROM shelter_scip_commits
             WHERE project_id = ? AND status = 'indexed'
             ORDER BY indexed_at DESC LIMIT 1",
            [project_id.as_str().into()],
        ))
        .await?
        .and_then(|r| r.try_get_by_index(0).ok());
    Ok(fallback.map(|c| (c.clone(), Some(c))))
}

pub(crate) async fn read_file_occurrences(
    state: &AppState,
    project_id: &ProjectId,
    commit_id: &str,
    relative_path: &str,
) -> ApiResult<Option<ScipFileView>> {
    let Some((idx_commit, inherited)) =
        resolve_indexed_commit(&state.db, project_id, commit_id).await?
    else {
        return Ok(None);
    };
    let blob_path = commit_index_dir(&state.data_dir, project_id, &idx_commit)
        .join(file_blob_name(relative_path));
    let Ok(bytes) = tokio::fs::read(&blob_path).await else {
        return Ok(Some(ScipFileView {
            commit_id: commit_id.to_owned(),
            inherited_from_commit: inherited,
            relative_path: relative_path.to_owned(),
            occurrences: Vec::new(),
        }));
    };
    let stored: StoredFileOccurrences = serde_json::from_slice(&bytes)
        .map_err(|err| ApiError::internal(format!("corrupt SCIP file blob: {err}")))?;
    Ok(Some(ScipFileView {
        commit_id: commit_id.to_owned(),
        inherited_from_commit: inherited,
        relative_path: stored.relative_path,
        occurrences: stored
            .occurrences
            .into_iter()
            .map(|o| ScipOccurrenceView {
                symbol: o.symbol,
                start_line: o.start_line,
                start_col: o.start_col,
                end_line: o.end_line,
                end_col: o.end_col,
                is_definition: o.is_definition,
                documentation: o.documentation,
            })
            .collect(),
    }))
}

fn load_symbol_map(
    data_dir: &Path,
    project_id: &ProjectId,
    commit_id: &str,
) -> Option<StoredCommitSymbolMap> {
    let path = commit_index_dir(data_dir, project_id, commit_id).join("symbols.json");
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Resolves definition location(s) for `symbol` inside `project_path` at `commit_id`, falling back
/// to cross-project pinned Shelter dependencies via `flake.lock` + `shelter_scip_packages`!
pub(crate) async fn resolve_definitions(
    state: &AppState,
    project_id: &ProjectId,
    project_path: &ProjectPath,
    commit_id: &str,
    symbol: &str,
) -> ApiResult<Vec<ScipLocationLink>> {
    let Some((idx_commit, _)) = resolve_indexed_commit(&state.db, project_id, commit_id).await?
    else {
        return Ok(Vec::new());
    };
    if let Some(map) = load_symbol_map(&state.data_dir, project_id, &idx_commit)
        && let Some(defs) = map.definitions.get(symbol)
        && !defs.is_empty()
    {
        return Ok(defs
            .iter()
            .map(|d| ScipLocationLink {
                project_path: project_path.as_str().to_owned(),
                commit_id: idx_commit.clone(),
                relative_path: d.relative_path.clone(),
                start_line: d.start_line,
                start_col: d.start_col,
                end_line: d.end_line,
                end_col: d.end_col,
                cross_project: false,
            })
            .collect());
    }

    // Cross-project lookup: parse SCIP symbol's `(manager, package_name)`, find matching Shelter
    // target project (override on current project first, then global auto-discovered mapping),
    // and match its exact pinned commit from `flake.lock` if present!
    let Some(parsed) = parse_scip_symbol(symbol) else {
        return Ok(Vec::new());
    };
    let target_path: Option<String> = state
        .db
        .query_one_raw(statement(
            "SELECT target_project_path FROM shelter_scip_packages
             WHERE manager = ? AND package_name = ?
               AND (project_id = ? OR is_override = 0)
             ORDER BY (project_id = ? AND is_override = 1) DESC, is_override DESC LIMIT 1",
            [
                parsed.manager.as_str().into(),
                parsed.package_name.as_str().into(),
                project_id.as_str().into(),
                project_id.as_str().into(),
            ],
        ))
        .await?
        .and_then(|r| r.try_get_by_index(0).ok());

    let Some(target_path_str) = target_path else {
        return Ok(Vec::new());
    };
    let target_proj_id_str: Option<String> = state
        .db
        .query_one_raw(statement(
            "SELECT id FROM projects WHERE path = ?",
            [target_path_str.as_str().into()],
        ))
        .await?
        .and_then(|r| r.try_get_by_index(0).ok());
    let Some(target_proj_id) = target_proj_id_str.and_then(|s| ProjectId::parse(&s).ok()) else {
        return Ok(Vec::new());
    };

    // Determine pinned commit of `target_path_str` from this project's `flake.lock` if available.
    let mut pinned_commit: Option<String> = None;
    if let Ok(pins) = crate::server::ci_shelter_pins::extract_shelter_pins_from_commit(
        state, project_id, commit_id,
    )
    .await
    {
        for sp in &pins {
            if sp.project_path == target_path_str {
                pinned_commit = Some(sp.rev.clone());
                break;
            }
        }
    }

    let lookup_commit = match pinned_commit {
        Some(c) => resolve_indexed_commit(&state.db, &target_proj_id, &c).await?,
        None => {
            let latest: Option<String> = state
                .db
                .query_one_raw(statement(
                    "SELECT commit_id FROM shelter_scip_commits
                     WHERE project_id = ? AND status = 'indexed'
                     ORDER BY indexed_at DESC LIMIT 1",
                    [target_proj_id.as_str().into()],
                ))
                .await?
                .and_then(|r| r.try_get_by_index(0).ok());
            latest.map(|c| (c, None))
        }
    };
    let Some((target_commit, _)) = lookup_commit else {
        return Ok(Vec::new());
    };
    let Some(target_map) = load_symbol_map(&state.data_dir, &target_proj_id, &target_commit) else {
        return Ok(Vec::new());
    };

    // Match exact symbol first, then fall back to matching by descriptor (ignoring version bump).
    let matched = target_map.definitions.get(symbol).cloned().or_else(|| {
        target_map
            .definitions
            .iter()
            .find(|(k, _)| {
                parse_scip_symbol(k).is_some_and(|p| {
                    p.manager == parsed.manager
                        && p.package_name == parsed.package_name
                        && p.descriptor == parsed.descriptor
                })
            })
            .map(|(_, v)| v.clone())
    });

    Ok(matched
        .unwrap_or_default()
        .into_iter()
        .map(|d| ScipLocationLink {
            project_path: target_path_str.clone(),
            commit_id: target_commit.clone(),
            relative_path: d.relative_path,
            start_line: d.start_line,
            start_col: d.start_col,
            end_line: d.end_line,
            end_col: d.end_col,
            cross_project: true,
        })
        .collect())
}

/// Finds all references to `symbol` within the project at `commit_id`.
pub(crate) async fn resolve_references(
    state: &AppState,
    project_id: &ProjectId,
    project_path: &ProjectPath,
    commit_id: &str,
    symbol: &str,
) -> ApiResult<Vec<ScipLocationLink>> {
    let Some((idx_commit, _)) = resolve_indexed_commit(&state.db, project_id, commit_id).await?
    else {
        return Ok(Vec::new());
    };
    let Some(map) = load_symbol_map(&state.data_dir, project_id, &idx_commit) else {
        return Ok(Vec::new());
    };
    Ok(map
        .references
        .get(symbol)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|d| ScipLocationLink {
            project_path: project_path.as_str().to_owned(),
            commit_id: idx_commit.clone(),
            relative_path: d.relative_path,
            start_line: d.start_line,
            start_col: d.start_col,
            end_line: d.end_line,
            end_col: d.end_col,
            cross_project: false,
        })
        .collect())
}

pub(crate) async fn project_status_inner(
    db: &DatabaseConnection,
    project_id: &ProjectId,
) -> ApiResult<ScipProjectStatusView> {
    #[derive(FromQueryResult)]
    struct CommitRow {
        commit_id: String,
        indexed_at: i64,
        file_count: i64,
        symbol_count: i64,
        source: String,
        status: String,
        message: Option<String>,
    }
    let latest = CommitRow::find_by_statement(statement(
        "SELECT commit_id, indexed_at, file_count, symbol_count, source, status, message
         FROM shelter_scip_commits WHERE project_id = ? ORDER BY indexed_at DESC LIMIT 1",
        [project_id.as_str().into()],
    ))
    .one(db)
    .await?;

    #[derive(FromQueryResult)]
    struct PkgRow {
        manager: String,
        package_name: String,
        target_project_path: String,
        is_override: i64,
    }
    let pkgs = PkgRow::find_by_statement(statement(
        "SELECT manager, package_name, target_project_path, is_override
         FROM shelter_scip_packages WHERE project_id = ? ORDER BY manager, package_name",
        [project_id.as_str().into()],
    ))
    .all(db)
    .await?;

    let package_mappings = pkgs
        .into_iter()
        .map(|p| ScipPackageMappingView {
            manager: p.manager,
            package_name: p.package_name,
            target_project_path: p.target_project_path,
            is_override: p.is_override != 0,
        })
        .collect();

    if let Some(c) = latest {
        Ok(ScipProjectStatusView {
            latest_commit_id: Some(c.commit_id),
            indexed_at: DateTime::from_timestamp_millis(c.indexed_at),
            file_count: c.file_count,
            symbol_count: c.symbol_count,
            source: Some(c.source),
            status: Some(c.status),
            message: c.message,
            package_mappings,
        })
    } else {
        Ok(ScipProjectStatusView {
            latest_commit_id: None,
            indexed_at: None,
            file_count: 0,
            symbol_count: 0,
            source: None,
            status: None,
            message: Some("No SCIP index has been produced for this project yet.".to_owned()),
            package_mappings,
        })
    }
}

/// Extracts a concise human-readable display name from a SCIP symbol string.
pub fn scip_symbol_display_name(symbol: &str) -> String {
    let descriptor = parse_scip_symbol(symbol)
        .map(|p| p.descriptor)
        .unwrap_or_else(|| symbol.to_owned());
    let cleaned = descriptor
        .trim_end_matches('.')
        .trim_end_matches('#')
        .trim_end_matches("()")
        .replace("().", ".")
        .replace('#', "::")
        .replace('/', "::");
    let trimmed = cleaned.trim_matches(':');
    if trimmed.is_empty() {
        symbol.to_owned()
    } else {
        trimmed.to_owned()
    }
}

pub(crate) async fn search_symbols_in_project(
    state: &AppState,
    project_id: &ProjectId,
    raw_query: &str,
    limit: usize,
) -> ApiResult<Vec<ScipSymbolSearchMatch>> {
    let query = raw_query
        .trim()
        .trim_start_matches('#')
        .to_ascii_lowercase();
    if query.len() < 2 {
        return Ok(Vec::new());
    }
    let max_results = limit.clamp(1, 25);
    let latest_commit: Option<String> = state
        .db
        .query_one_raw(statement(
            "SELECT commit_id FROM shelter_scip_commits
             WHERE project_id = ? AND status = 'indexed'
             ORDER BY indexed_at DESC LIMIT 1",
            [project_id.as_str().into()],
        ))
        .await?
        .and_then(|r| r.try_get_by_index(0).ok());

    let Some(commit_id) = latest_commit else {
        return Ok(Vec::new());
    };
    let Some(map) = load_symbol_map(&state.data_dir, project_id, &commit_id) else {
        return Ok(Vec::new());
    };

    // Rank: exact leaf match (0), prefix of leaf name (1), prefix of display name (2), substring (3).
    let mut ranked: Vec<(u8, String, ScipSymbolSearchMatch)> = Vec::new();
    for (symbol, defs) in &map.definitions {
        let Some(first) = defs.first() else {
            continue;
        };
        let display_name = scip_symbol_display_name(symbol);
        let lower_full = display_name.to_ascii_lowercase();
        let leaf = lower_full
            .rsplit([':', '.', '/'])
            .next()
            .unwrap_or(lower_full.as_str());
        let rank = if leaf == query {
            0
        } else if leaf.starts_with(&query) {
            1
        } else if lower_full.starts_with(&query) {
            2
        } else if lower_full.contains(&query) {
            3
        } else {
            continue;
        };
        ranked.push((
            rank,
            lower_full,
            ScipSymbolSearchMatch {
                symbol: symbol.clone(),
                display_name,
                relative_path: first.relative_path.clone(),
                line: first.start_line.saturating_add(1),
                commit_id: commit_id.clone(),
            },
        ));
    }
    ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok(ranked
        .into_iter()
        .take(max_results)
        .map(|(_, _, m)| m)
        .collect())
}

/// Browser RPC: searches indexed SCIP symbol definitions in the project's latest index
/// (backing `#symbol` search in the command palette).
#[treat::rpc(browser)]
pub async fn scip_search_symbols(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    query: String,
    limit: Option<u64>,
) -> ApiResult<Vec<ScipSymbolSearchMatch>> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let project_row = access::readable(&state.db, &viewer.user().id, project_path.as_str()).await?;
    search_symbols_in_project(state, &project_row.id, &query, limit.unwrap_or(12) as usize).await
}

/// Browser RPC: returns SCIP occurrences for a file at `commit_id` (or nearest indexed ancestor).
#[treat::rpc(browser)]
pub async fn scip_file_occurrences(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    commit_id: String,
    relative_path: String,
) -> ApiResult<Option<ScipFileView>> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let project_row = access::readable(&state.db, &viewer.user().id, project_path.as_str()).await?;
    read_file_occurrences(state, &project_row.id, &commit_id, &relative_path).await
}

/// Browser RPC: resolves go-to-definition for a SCIP symbol (including cross-project pinned links).
#[treat::rpc(browser)]
pub async fn scip_definition(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    commit_id: String,
    symbol: String,
) -> ApiResult<Vec<ScipLocationLink>> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let project_row = access::readable(&state.db, &viewer.user().id, project_path.as_str()).await?;
    resolve_definitions(state, &project_row.id, &project_path, &commit_id, &symbol).await
}

/// Browser RPC: finds references to a SCIP symbol within the project.
#[treat::rpc(browser)]
pub async fn scip_references(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    commit_id: String,
    symbol: String,
) -> ApiResult<Vec<ScipLocationLink>> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let project_row = access::readable(&state.db, &viewer.user().id, project_path.as_str()).await?;
    resolve_references(state, &project_row.id, &project_path, &commit_id, &symbol).await
}

/// Browser RPC: reads SCIP indexing status and cross-project package overrides.
#[treat::rpc(browser)]
pub async fn scip_project_status(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> ApiResult<ScipProjectStatusView> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let project_row = access::readable(&state.db, &viewer.user().id, project_path.as_str()).await?;
    project_status_inner(&state.db, &project_row.id).await
}

/// Browser RPC: sets a maintainer override mapping a SCIP `(manager, package_name)` to a Shelter
/// project path for cross-project go-to-definition links.
#[treat::rpc(browser)]
pub async fn upsert_scip_package_override(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    manager: String,
    package_name: String,
    target_project_path: String,
) -> ApiResult<ScipProjectStatusView> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let project_row = access::readable(&state.db, &viewer.user().id, project_path.as_str()).await?;
    if !can_maintain(&state.db, &project_row.id, viewer.user()).await? {
        return Err(ApiError::forbidden(
            "Only project maintainers can configure SCIP package overrides",
        ));
    }
    let mgr = manager.trim();
    let pkg = package_name.trim();
    let target = ProjectPath::parse(target_project_path.trim()).ok_or_else(|| {
        ApiError::bad_request("bad_target_project", "Invalid target Shelter project path")
    })?;
    if mgr.is_empty() || pkg.is_empty() || mgr.len() > 64 || pkg.len() > 128 {
        return Err(ApiError::bad_request(
            "bad_package",
            "Package manager and name must be non-empty",
        ));
    }
    state
        .db
        .execute_raw(statement(
            "INSERT INTO shelter_scip_packages
                 (project_id, manager, package_name, target_project_path, is_override)
             VALUES (?, ?, ?, ?, 1)
             ON CONFLICT (project_id, manager, package_name) DO UPDATE SET
                 target_project_path = excluded.target_project_path,
                 is_override = 1",
            [
                project_row.id.as_str().into(),
                mgr.into(),
                pkg.into(),
                target.as_str().into(),
            ],
        ))
        .await?;
    project_status_inner(&state.db, &project_row.id).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::proposals::rows;
    use crate::tests::fixture::ProjectFixture;
    use crate::tests::objects::Objects;
    use crate::tests::update;

    #[test]
    fn parses_global_and_ignores_local_scip_symbols() {
        assert!(parse_scip_symbol("local 0").is_none());
        let p = parse_scip_symbol("rust-analyzer cargo shelter-api 0.1.0 auth/verify().").unwrap();
        assert_eq!(p.manager, "cargo");
        assert_eq!(p.package_name, "shelter-api");
        assert_eq!(p.version, "0.1.0");
        assert_eq!(p.descriptor, "auth/verify().");
    }

    #[tokio::test]
    async fn ingests_scip_and_resolves_cross_project_pinned_definition() {
        let f_dep = ProjectFixture::new("alice/api").await;
        let dep_proj = f_dep.project().await;
        let dep_id = rows::project_id(&dep_proj);
        let mut dep_objs = Objects::new();
        let dep_commit = dep_objs.commit_files(1, &[], "init", &[("lib.rs", "pub fn verify() {}")]);
        f_dep
            .push(dep_objs, vec![update("main", None, Some(&dep_commit))])
            .await;
        let dep_hex = hex::encode(dep_commit);

        // Index `alice/api` with definition of `rust-analyzer cargo alice-api 0.1.0 verify().`
        let dep_scip = ScipIndexProto {
            metadata: Some(ScipMetadataProto {
                project_root: "file:///source".into(),
            }),
            documents: vec![ScipDocumentProto {
                language: "rust".into(),
                relative_path: "lib.rs".into(),
                occurrences: vec![ScipOccurrenceProto {
                    range: vec![0, 7, 13],
                    symbol: "rust-analyzer cargo alice-api 0.1.0 verify().".into(),
                    symbol_roles: ROLE_DEFINITION,
                }],
                symbols: vec![ScipSymbolInfoProto {
                    symbol: "rust-analyzer cargo alice-api 0.1.0 verify().".into(),
                    documentation: vec!["Verifies auth tokens.".into()],
                }],
            }],
            external_symbols: vec![],
        };
        let (fc, sc) = ingest_scip_bytes(
            &f_dep.state.db,
            &f_dep.state.data_dir,
            &dep_id,
            "alice/api",
            &dep_hex,
            "flake_output",
            &dep_scip.encode_to_vec(),
        )
        .await
        .unwrap();
        assert_eq!((fc, sc), (1, 1));

        // Create dependent project `alice/web` on the SAME server pinning `alice/api` at `dep_hex`.
        crate::tests::create_project(&f_dep.app, "alice/web").await;
        let web_path = ProjectPath::parse("alice/web").unwrap();
        let web_proj = f_dep.state.registry.get(&web_path).await.unwrap();
        let web_id = rows::project_id(&web_proj);
        let origin = f_dep.state.auth_runtime.origin.trim_end_matches('/');
        let lock = serde_json::json!({
            "version": 7,
            "root": "root",
            "nodes": {
                "root": { "inputs": { "api": "api" } },
                "api": {
                    "locked": {
                        "type": "git",
                        "url": format!("{origin}/alice/api.git"),
                        "rev": dep_hex,
                        "narHash": "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
                    }
                }
            }
        })
        .to_string();
        let mut web_objs = Objects::new();
        let web_commit = web_objs.commit_files(
            1,
            &[],
            "web",
            &[
                ("flake.lock", &lock),
                ("main.rs", "fn main() { alice_api::verify(); }"),
            ],
        );
        crate::tests::set_owner(&f_dep.state, "alice/web", &f_dep.alice.user).await;
        let req = crate::tests::push_request(
            web_objs.finish(),
            vec![update("main", None, Some(&web_commit))],
        );
        let reply = crate::tests::send_as(
            &f_dep.app,
            "POST",
            &format!("{}/push", crate::tests::project_uri("alice/web")),
            Some(&f_dep.alice.bearer()),
            req.encode_to_vec(),
        )
        .await;
        assert_eq!(reply.status, treat::axum::http::StatusCode::OK);
        let web_hex = hex::encode(web_commit);

        let web_scip = ScipIndexProto {
            metadata: None,
            documents: vec![ScipDocumentProto {
                language: "rust".into(),
                relative_path: "main.rs".into(),
                occurrences: vec![ScipOccurrenceProto {
                    range: vec![0, 23, 29],
                    symbol: "rust-analyzer cargo alice-api 0.1.0 verify().".into(),
                    symbol_roles: 0,
                }],
                symbols: vec![],
            }],
            external_symbols: vec![],
        };
        ingest_scip_bytes(
            &f_dep.state.db,
            &f_dep.state.data_dir,
            &web_id,
            "alice/web",
            &web_hex,
            "flake_output",
            &web_scip.encode_to_vec(),
        )
        .await
        .unwrap();

        // Resolving definition of `alice-api`'s symbol from `alice/web` jumps directly to
        // `alice/api` at the exact pinned commit `dep_hex`!
        let defs = resolve_definitions(
            &f_dep.state,
            &web_id,
            &web_path,
            &web_hex,
            "rust-analyzer cargo alice-api 0.1.0 verify().",
        )
        .await
        .unwrap();
        assert_eq!(defs.len(), 1);
        assert!(defs[0].cross_project);
        assert_eq!(defs[0].project_path, "alice/api");
        assert_eq!(defs[0].commit_id, dep_hex);
        assert_eq!(defs[0].relative_path, "lib.rs");
        assert_eq!(defs[0].start_line, 0);

        // Symbol search ranks leaf matches accurately and returns 1-based line numbers.
        let hits = search_symbols_in_project(&f_dep.state, &dep_id, "#ver", 10)
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].display_name, "verify");
        assert_eq!(hits[0].relative_path, "lib.rs");
        assert_eq!(hits[0].line, 1);
    }
}
