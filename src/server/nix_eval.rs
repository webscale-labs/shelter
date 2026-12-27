//! Sandboxed live flake attribute inspector (`agent-docs/nix-forge-ux-plan.md` §8.4).
//!
//! Evaluates a single flake attribute path (e.g.
//! `nixosConfigurations.prod.config.services.nginx.virtualHosts`) strictly offline inside a
//! Playpen VM (`--offline --no-allow-import-from-derivation`, 10 s timeout, 256 KiB output cap,
//! zero secrets/network) and caches results briefly per `(project_id, commit_id, attr_path)` so
//! exploring nested NixOS options feels instant.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use jj_lib::object_id::ObjectId as _;
use sea_orm::ConnectionTrait as _;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::Visitor;
use crate::server::ci::{self, CacheAccess};
use crate::server::ci_guest as guest;
use crate::server::error::{ApiError, ApiResult};
use crate::server::query::statement;
use crate::server::storage::ProjectPath;
use crate::server::typeid::ProjectId;
use crate::server::visitors;

const EVAL_ATTR_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_ATTR_OUTPUT_BYTES: u64 = 256 << 10;
const CACHE_MAX_ENTRIES: usize = 256;
const CACHE_TTL: Duration = Duration::from_secs(15 * 60);

/// Result of inspecting a single flake attribute path.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlakeAttrEvalResult {
    pub commit_id: String,
    pub attr_path: String,
    /// Pretty-printed JSON value returned by offline `nix eval` (or cached manifest summary).
    pub value_json: String,
    pub diagnostics: String,
    pub duration_ms: i64,
    pub cached: bool,
    pub truncated: bool,
    /// `"sandbox"` when evaluated live in an offline Playpen VM, or `"manifest"` when answered
    /// from the recorded evaluation manifest.
    pub source: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EvalAttrRestBody {
    pub attr_path: String,
    #[serde(default)]
    pub rev: Option<String>,
}

#[derive(Clone)]
struct CachedEval {
    result: FlakeAttrEvalResult,
    stored_at: Instant,
}

static EVAL_CACHE: LazyLock<Mutex<HashMap<(String, String, String), CachedEval>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn cache_get(key: &(String, String, String)) -> Option<FlakeAttrEvalResult> {
    let mut guard = EVAL_CACHE.lock().ok()?;
    let entry = guard.get(key)?;
    if entry.stored_at.elapsed() > CACHE_TTL {
        guard.remove(key);
        return None;
    }
    let mut hit = entry.result.clone();
    hit.cached = true;
    Some(hit)
}

fn cache_put(key: (String, String, String), result: FlakeAttrEvalResult) {
    let Ok(mut guard) = EVAL_CACHE.lock() else {
        return;
    };
    if guard.len() >= CACHE_MAX_ENTRIES {
        let now = Instant::now();
        guard.retain(|_, v| now.duration_since(v.stored_at) <= CACHE_TTL);
        if guard.len() >= CACHE_MAX_ENTRIES
            && let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, v)| v.stored_at)
                .map(|(k, _)| k.clone())
        {
            guard.remove(&oldest_key);
        }
    }
    guard.insert(
        key,
        CachedEval {
            result,
            stored_at: Instant::now(),
        },
    );
}

/// Validates and normalizes an attribute path using `playpen_nix::validate_attr_path`.
pub(crate) fn validate_attr_path(raw: &str) -> ApiResult<String> {
    playpen_nix::validate_attr_path(raw)
        .map(str::to_owned)
        .map_err(|msg| ApiError::bad_request("bad_attr_path", msg))
}

/// Attempts to answer a top-level attribute query (such as `packages`, `packages.x86_64-linux`,
/// `nixosConfigurations`, `devShells`, `checks`, or `apps`) from the commit's recorded evaluation
/// manifest JSON when no local Playpen runner is enabled.
pub(crate) fn lookup_in_manifest(manifest_json: &str, attr_path: &str) -> Option<String> {
    let doc: JsonValue = serde_json::from_str(manifest_json).ok()?;
    let segments: Vec<&str> = attr_path
        .split('.')
        .map(|s| s.trim_matches('"'))
        .filter(|s| !s.is_empty())
        .collect();
    if segments.is_empty() {
        return None;
    }

    // Direct lookup into `nixosSummaries` if querying `nixosConfigurations` or `nixosConfigurations.<host>`.
    if segments[0] == "nixosConfigurations"
        && let Some(summaries) = doc.get("nixosSummaries").and_then(JsonValue::as_object)
    {
        if segments.len() == 1 {
            return serde_json::to_string_pretty(&JsonValue::Object(summaries.clone())).ok();
        }
        if let Some(host_val) = summaries.get(segments[1]) {
            let mut cursor = host_val;
            for seg in &segments[2..] {
                cursor = cursor.get(*seg)?;
            }
            return serde_json::to_string_pretty(cursor).ok();
        }
    }

    // Map flake output categories (`packages`, `devShells`, `checks`, `apps`, `nixosConfigurations`)
    // from the manifest's `outputs` array.
    let want_kind = match segments[0] {
        "packages" => "package",
        "devShells" => "devShell",
        "checks" => "check",
        "apps" => "app",
        "nixosConfigurations" => "nixosConfiguration",
        "nixosModules" => "nixosModule",
        "overlays" => "overlay",
        _ => return None,
    };
    let outputs = doc.get("outputs")?.as_array()?;
    let mut tree: serde_json::Map<String, JsonValue> = serde_json::Map::new();
    for item in outputs {
        if item.get("kind").and_then(JsonValue::as_str) != Some(want_kind) {
            continue;
        }
        let Some(name) = item.get("name").and_then(JsonValue::as_str) else {
            continue;
        };
        let system = item.get("system").and_then(JsonValue::as_str);
        if let Some(sys) = system {
            let entry = tree
                .entry(sys.to_owned())
                .or_insert_with(|| JsonValue::Object(serde_json::Map::new()));
            if let Some(obj) = entry.as_object_mut() {
                obj.insert(name.to_owned(), item.clone());
            }
        } else {
            tree.insert(name.to_owned(), item.clone());
        }
    }
    if tree.is_empty() {
        return None;
    }

    let root_val = JsonValue::Object(tree);
    let mut cursor = &root_val;
    for seg in &segments[1..] {
        cursor = cursor.get(*seg)?;
    }
    serde_json::to_string_pretty(cursor).ok()
}

/// Core live flake attribute evaluator used by both the Treat RPC and REST endpoint.
pub(crate) async fn inspect_flake_attr_inner(
    state: &AppState,
    project_id: &ProjectId,
    project_path: &ProjectPath,
    rev: Option<&str>,
    raw_attr_path: &str,
) -> ApiResult<FlakeAttrEvalResult> {
    let attr_path = validate_attr_path(raw_attr_path)?;
    let snapshot = state.registry.snapshot(project_path).await?;
    let rev_expr = rev
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("trunk()");
    let commit = snapshot.resolve(rev_expr).await?;
    let commit_id = commit.hex();

    let cache_key = (
        project_id.as_str().to_owned(),
        commit_id.clone(),
        attr_path.clone(),
    );
    if let Some(hit) = cache_get(&cache_key) {
        return Ok(hit);
    }

    // Prefer live strictly-offline Playpen VM evaluation when local CI is configured.
    if let Some(runner) = &state.ci {
        let _permit = runner.slot.acquire().await.map_err(|_| {
            ApiError::new(
                treat::axum::http::StatusCode::SERVICE_UNAVAILABLE,
                "eval_busy",
                "Local sandbox runner is shutting down",
            )
        })?;
        let checkout = ci::export_source(state, project_id, &commit_id)
            .await
            .map_err(|err| ApiError::internal(format!("could not export commit: {err}")))?;
        if !checkout.has_flake().unwrap_or(false) {
            return Err(ApiError::bad_request(
                "no_flake",
                "This revision has no flake.nix at its root",
            ));
        }
        let guest = guest::start(
            state,
            runner,
            project_id,
            &checkout.source(),
            &checkout.cache(),
            CacheAccess::Read,
        )
        .await
        .map_err(|err| {
            ApiError::bad_request(
                "eval_setup_failed",
                format!("Could not prepare offline evaluation sandbox: {err}"),
            )
        })?;
        let eval_res =
            guest::eval_attr(&guest, &attr_path, EVAL_ATTR_TIMEOUT, MAX_ATTR_OUTPUT_BYTES).await;
        guest.close().await;

        let eval = eval_res.map_err(|(_, msg)| ApiError::bad_request("eval_failed", msg))?;
        let raw_text = String::from_utf8_lossy(&eval.value_json).into_owned();
        let pretty = serde_json::from_str::<JsonValue>(&raw_text)
            .ok()
            .and_then(|v| serde_json::to_string_pretty(&v).ok())
            .unwrap_or(raw_text);
        let result = FlakeAttrEvalResult {
            commit_id,
            attr_path,
            value_json: pretty,
            diagnostics: eval.diagnostics,
            duration_ms: eval.duration_ms as i64,
            cached: false,
            truncated: eval.truncated,
            source: "sandbox".to_owned(),
        };
        cache_put(cache_key, result.clone());
        return Ok(result);
    }

    // Fallback when no local Playpen runner is configured: answer from recorded evaluation manifest
    // if one exists for this commit.
    let manifest_row = state
        .db
        .query_one_raw(statement(
            "SELECT manifest FROM sandbox_jobs
             WHERE project_id = ? AND commit_id = ? AND manifest IS NOT NULL
             ORDER BY id DESC LIMIT 1",
            [project_id.as_str().into(), commit_id.as_str().into()],
        ))
        .await?;
    if let Some(manifest_json) = manifest_row
        .and_then(|r| r.try_get_by_index::<Option<String>>(0).ok())
        .flatten()
        && let Some(pretty) = lookup_in_manifest(&manifest_json, &attr_path)
    {
        let result = FlakeAttrEvalResult {
            commit_id,
            attr_path,
            value_json: pretty,
            diagnostics: String::new(),
            duration_ms: 0,
            cached: false,
            truncated: false,
            source: "manifest".to_owned(),
        };
        cache_put(cache_key, result.clone());
        return Ok(result);
    }

    Err(ApiError::new(
        treat::axum::http::StatusCode::SERVICE_UNAVAILABLE,
        "eval_unavailable",
        "Live flake attribute evaluation requires a local Playpen sandbox runner (no cached manifest matched this attribute path)",
    ))
}

/// Evaluates a single flake attribute path strictly offline for the Flake page inspector.
#[treat::rpc(browser)]
pub async fn inspect_flake_attr(
    state: &AppState,
    visitor: Extract<Visitor>,
    path: String,
    rev: Option<String>,
    attr_path: String,
) -> ApiResult<FlakeAttrEvalResult> {
    let (project_path, _permit) = visitors::page_read(state, &visitor, &path).await?;
    let project_row = access::readable(
        &state.db,
        visitor.user().map(|u| &u.id),
        project_path.as_str(),
    )
    .await?;
    inspect_flake_attr_inner(
        state,
        &project_row.id,
        &project_path,
        rev.as_deref(),
        &attr_path,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_fallback_resolves_packages_and_nixos_summaries() {
        let manifest = r#"{
            "outputs": [
                { "kind": "package", "system": "x86_64-linux", "name": "default", "drvPath": "/nix/store/aaa-app.drv" },
                { "kind": "devShell", "system": "x86_64-linux", "name": "default", "drvPath": "/nix/store/bbb-shell.drv" }
            ],
            "nixosSummaries": {
                "prod": {
                    "kernelVersion": "6.12.1",
                    "firewall": { "enable": true, "allowedTCPPorts": [22, 443] }
                }
            }
        }"#;
        let pkg = lookup_in_manifest(manifest, "packages.x86_64-linux.default").unwrap();
        assert!(pkg.contains("/nix/store/aaa-app.drv"));

        let fw = lookup_in_manifest(manifest, "nixosConfigurations.prod.firewall").unwrap();
        assert!(fw.contains("443"));

        assert!(lookup_in_manifest(manifest, "lib.unknown").is_none());
    }

    #[test]
    fn rejects_unsafe_attr_paths() {
        assert!(validate_attr_path("packages.x86_64-linux.default").is_ok());
        assert!(validate_attr_path("--impure").is_err());
        assert!(validate_attr_path("packages#foo").is_err());
        assert!(validate_attr_path("").is_err());
    }
}
