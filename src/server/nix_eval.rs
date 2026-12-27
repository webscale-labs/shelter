//! Sandboxed live flake attribute inspector (`agent-docs/nix-forge-ux-plan.md` §8.4).
//!
//! Evaluates a single flake attribute path (e.g.
//! `nixosConfigurations.prod.config.services.nginx.virtualHosts`) strictly offline inside a
//! Playpen VM (`--offline --no-allow-import-from-derivation`, 10 s timeout, 256 KiB output cap,
//! zero secrets/network) and caches results briefly per `(project_id, commit_id, attr_path)` so
//! exploring nested NixOS options feels instant.

use std::collections::{HashMap, VecDeque};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use jj_lib::object_id::ObjectId as _;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use treat::axum::http::StatusCode;
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::ci::{self, CacheAccess, guest};
use crate::server::ci_automation::{self, Manifest};
use crate::server::ci_shelter_pins::require_ci_output;
use crate::server::error::{ApiError, ApiResult};
use crate::server::storage::ProjectPath;
use crate::server::typeid::{ProjectId, UserId};

const EVAL_ATTR_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_ATTR_OUTPUT_BYTES: u64 = 256 << 10;
const CACHE_MAX_ENTRIES: usize = 256;
const CACHE_TTL: Duration = Duration::from_secs(15 * 60);
/// Most evaluations in a VM that one user may start in [`USER_WINDOW`].
const USER_EVALUATIONS: usize = 30;
const USER_WINDOW: Duration = Duration::from_secs(10 * 60);

/// When each user started their latest evaluations.
static USER_STARTS: LazyLock<Mutex<HashMap<UserId, VecDeque<Instant>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Counts an evaluation that `user` starts now, or refuses it.
fn count_evaluation(user: &UserId, now: Instant) -> ApiResult<()> {
    let mut users = USER_STARTS.lock().map_err(ApiError::internal)?;
    let recent = |start: &Instant| now.duration_since(*start) < USER_WINDOW;
    users.retain(|_, starts| starts.back().is_some_and(recent));
    let starts = users.entry(user.clone()).or_default();
    while starts.front().is_some_and(|start| !recent(start)) {
        starts.pop_front();
    }
    if starts.len() >= USER_EVALUATIONS {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "eval_rate_limited",
            format!(
                "You have started {USER_EVALUATIONS} evaluations in {} minutes; try again soon",
                USER_WINDOW.as_secs() / 60
            ),
        ));
    }
    starts.push_back(now);
    Ok(())
}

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

/// Validates and normalizes an attribute path as the sandbox takes it.
pub(crate) fn validate_attr_path(raw: &str) -> ApiResult<String> {
    guest::validate_attr_path(raw)
        .map(str::to_owned)
        .map_err(|msg| ApiError::bad_request("bad_attr_path", msg))
}

/// The names of an attribute path; a quoted one may contain dots.
fn segments(attr_path: &str) -> Vec<String> {
    let mut names = vec![String::new()];
    let mut quoted = false;
    for c in attr_path.chars() {
        match c {
            '"' => quoted = !quoted,
            '.' if !quoted => names.push(String::new()),
            c => names.last_mut().expect("it starts with one").push(c),
        }
    }
    names
}

/// The value of `attr_path` as far as the recorded evaluation tells it, as JSON: the outputs of a kind
/// (such as `packages` or `packages.x86_64-linux`), one output, or a part of the summary of a NixOS
/// configuration.
fn lookup_in_manifest(manifest: &Manifest, attr_path: &str) -> Option<String> {
    let names = segments(attr_path);
    let (kind, rest) = names.split_first()?;
    let mut tree = serde_json::Map::new();
    for output in manifest
        .outputs
        .iter()
        .filter(|output| output.kind == *kind)
    {
        let summary = (kind == "nixosConfigurations")
            .then(|| manifest.nixos_summaries.get(&output.name))
            .flatten();
        let value = match summary {
            Some(summary) => serde_json::to_value(summary).ok()?,
            None => {
                let mut value = serde_json::Map::new();
                for (name, text) in [
                    ("drvPath", &output.derivation),
                    ("program", &output.fingerprint),
                    ("error", &output.error),
                ] {
                    if let Some(text) = text {
                        value.insert(name.into(), text.as_str().into());
                    }
                }
                if output.derivation.is_some() {
                    value.insert("_type".into(), "derivation".into());
                }
                value.into()
            }
        };
        let siblings = match &output.system {
            Some(system) => tree
                .entry(system.clone())
                .or_insert_with(|| JsonValue::Object(serde_json::Map::new()))
                .as_object_mut()?,
            None => &mut tree,
        };
        siblings.insert(output.name.clone(), value);
    }
    if tree.is_empty() {
        return None;
    }
    let tree = JsonValue::Object(tree);
    let mut value = &tree;
    for name in rest {
        value = value.get(name)?;
    }
    serde_json::to_string_pretty(value).ok()
}

/// Core live flake attribute evaluator used by both the Treat RPC and REST endpoint.
pub(crate) async fn inspect_flake_attr_inner(
    state: &AppState,
    viewer: &UserId,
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
    // Before the cache too: it holds what others may see.
    require_ci_output(state, Some(viewer), project_id, &commit_id).await?;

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
        // Checks and trunk builds need the slot too, so nobody waits here in front of them.
        let _permit = runner.slot.try_acquire().map_err(|_| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "eval_busy",
                "The sandbox runner is busy with another job; try again soon",
            )
        })?;
        count_evaluation(viewer, Instant::now())?;
        let checkout = ci::export_source(state, project_id, &commit_id)
            .await
            .map_err(|err| ApiError::internal(format!("could not export commit: {err:#}")))?;
        if !checkout.has_flake()? {
            return Err(ApiError::bad_request(
                "no_flake",
                "This revision has no flake.nix at its root",
            ));
        }
        let guest = guest::start(state, runner, &checkout, None, None, CacheAccess::Read)
            .await
            .map_err(|err| {
                ApiError::bad_request(
                    "eval_setup_failed",
                    format!("Could not prepare offline evaluation sandbox: {err:#}"),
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
    let saved =
        ci_automation::saved_manifest_for_commit(&state.db, project_id.as_str(), &commit_id)
            .await?;
    let manifest = saved
        .as_deref()
        .map(ci_automation::decode_stored_manifest)
        .transpose()
        .map_err(|err| ApiError::internal(format!("could not read the saved evaluation: {err}")))?;
    if let Some(pretty) = manifest.and_then(|manifest| lookup_in_manifest(&manifest, &attr_path)) {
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
        StatusCode::SERVICE_UNAVAILABLE,
        "eval_unavailable",
        "Live flake attribute evaluation requires a local Playpen sandbox runner (no cached manifest matched this attribute path)",
    ))
}

/// Evaluates a single flake attribute path strictly offline for the Flake page inspector. It starts a
/// VM, so it needs an account.
#[treat::rpc(browser)]
pub async fn inspect_flake_attr(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    rev: Option<String>,
    attr_path: String,
) -> ApiResult<FlakeAttrEvalResult> {
    let viewer = &viewer.user().id;
    let project_path = access::project_path(state, viewer, &path).await?;
    let project = access::readable(&state.db, viewer, project_path.as_str()).await?;
    inspect_flake_attr_inner(
        state,
        viewer,
        &project.id,
        &project_path,
        rev.as_deref(),
        &attr_path,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `playpen-nix-eval` prints, stored and read back as a job does it.
    #[test]
    fn the_fallback_reads_a_stored_manifest() {
        let guest = serde_json::json!({
            "outputs": [
                { "kind": "packages", "system": "x86_64-linux", "name": "default",
                  "derivation": "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-app.drv" },
                { "kind": "packages", "system": "x86_64-linux", "name": "v1.2",
                  "derivation": "/nix/store/cccccccccccccccccccccccccccccccc-old.drv" },
                { "kind": "packages", "system": "aarch64-linux", "name": "default", "error": "broken" },
                { "kind": "devShells", "system": "x86_64-linux", "name": "default",
                  "derivation": "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-shell.drv" },
                { "kind": "nixosConfigurations", "name": "prod",
                  "derivation": "/nix/store/dddddddddddddddddddddddddddddddd-system.drv",
                  "nixosSummary": { "kernelVersion": "6.12.1" } },
            ],
        });
        let manifest = ci_automation::parse_manifest(guest.to_string().as_bytes()).unwrap();
        let stored = serde_json::to_string(&manifest).unwrap();
        let manifest = ci_automation::decode_stored_manifest(&stored).unwrap();
        let look = |path: &str| -> Option<JsonValue> {
            Some(serde_json::from_str(&lookup_in_manifest(&manifest, path)?).unwrap())
        };
        assert_eq!(
            look("packages.x86_64-linux.default").unwrap()["drvPath"],
            "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-app.drv"
        );
        assert_eq!(
            look(r#"packages.x86_64-linux."v1.2".drvPath"#).unwrap(),
            "/nix/store/cccccccccccccccccccccccccccccccc-old.drv"
        );
        assert_eq!(
            look("packages").unwrap()["aarch64-linux"]["default"]["error"],
            "broken"
        );
        let shells = look("devShells.x86_64-linux").unwrap();
        assert_eq!(shells.as_object().unwrap().len(), 1);
        let kernel = look("nixosConfigurations.prod").unwrap().to_string();
        assert!(kernel.contains("6.12.1"), "{kernel}");
        assert_eq!(look("packages.x86_64-linux.missing"), None);
        assert_eq!(look("lib"), None);
    }

    #[test]
    fn each_user_starts_only_so_many_evaluations() {
        let (alice, bob) = (UserId::new(), UserId::new());
        let now = Instant::now();
        for _ in 0..USER_EVALUATIONS {
            count_evaluation(&alice, now).unwrap();
        }
        let refused = count_evaluation(&alice, now).unwrap_err();
        assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS);
        count_evaluation(&bob, now).unwrap();
        count_evaluation(&alice, now + USER_WINDOW).unwrap();
    }

    #[test]
    fn rejects_unsafe_attr_paths() {
        assert!(validate_attr_path("packages.x86_64-linux.default").is_ok());
        assert!(validate_attr_path("--impure").is_err());
        assert!(validate_attr_path("packages#foo").is_err());
        assert!(validate_attr_path("").is_err());
    }
}
