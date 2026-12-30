//! The value of a flake attribute, for the inspector of the Flake page.
//!
//! Evaluates a single flake attribute path (e.g.
//! `nixosConfigurations.prod.config.services.nginx.virtualHosts`) strictly offline inside a
//! Playpen VM (`--offline --no-allow-import-from-derivation`, 10 s timeout, 256 KiB output cap,
//! zero secrets/network) and caches results briefly per `(project_id, commit_id, attr_path)` so
//! exploring nested NixOS options feels instant.

use std::collections::{HashMap, VecDeque};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use tokio::sync::SemaphorePermit;
use treat::axum::http::StatusCode;
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::ci::{self, CacheAccess, guest};
use crate::server::ci_automation;
use crate::server::ci_manifest::Manifest;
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
#[derive(Clone, Debug, Default, PartialEq, Eq)]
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

/// A project, one of its commits, and what was asked about it.
type CacheKey = (String, String, String);

/// Answers of the last [`CACHE_TTL`]. Whoever asks has to be allowed to see them first.
pub(crate) struct EvalCache<T>(Mutex<HashMap<CacheKey, (T, Instant)>>);

impl<T> Default for EvalCache<T> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<T: Clone> EvalCache<T> {
    pub(crate) fn get(&self, key: &CacheKey) -> Option<T> {
        let mut entries = self.0.lock().ok()?;
        let (answer, stored_at) = entries.get(key)?;
        if stored_at.elapsed() > CACHE_TTL {
            entries.remove(key);
            return None;
        }
        Some(answer.clone())
    }

    pub(crate) fn put(&self, key: CacheKey, answer: T) {
        let Ok(mut entries) = self.0.lock() else {
            return;
        };
        if entries.len() >= CACHE_MAX_ENTRIES {
            entries.retain(|_, (_, stored_at)| stored_at.elapsed() <= CACHE_TTL);
            if entries.len() >= CACHE_MAX_ENTRIES
                && let Some(oldest) = entries
                    .iter()
                    .min_by_key(|(_, (_, stored_at))| *stored_at)
                    .map(|(key, _)| key.clone())
            {
                entries.remove(&oldest);
            }
        }
        entries.insert(key, (answer, Instant::now()));
    }
}

static EVAL_CACHE: LazyLock<EvalCache<FlakeAttrEvalResult>> = LazyLock::new(EvalCache::default);

/// Validates and normalizes an attribute path as the sandbox takes it.
pub(crate) fn validate_attr_path(raw: &str) -> ApiResult<String> {
    guest::validate_attr_path(raw)
        .map(str::to_owned)
        .map_err(|msg| ApiError::bad_request("bad_attr_path", msg))
}

/// The names of an attribute path; a quoted one may contain dots.
pub(crate) fn attr_names(attr_path: &str) -> Vec<String> {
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
    let names = attr_names(attr_path);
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

/// The commit `rev`, trunk without one, if `viewer` may see what jobs evaluated there. Ask before a look at
/// [`EvalCache`] too, which holds what others may see.
pub(crate) async fn visible_commit(
    state: &AppState,
    viewer: &UserId,
    (project_id, project_path): (&ProjectId, &ProjectPath),
    rev: Option<&str>,
) -> ApiResult<CommitId> {
    let snapshot = state.registry.snapshot(project_path).await?;
    let rev = rev
        .map(str::trim)
        .filter(|rev| !rev.is_empty())
        .unwrap_or("trunk()");
    let commit = snapshot.resolve(rev).await?;
    require_ci_output(state, Some(viewer), project_id, &commit.hex()).await?;
    Ok(commit)
}

/// Core live flake attribute evaluator used by both the Treat RPC and REST endpoint.
pub(crate) async fn inspect_flake_attr_inner(
    state: &AppState,
    viewer: &UserId,
    project: (&ProjectId, &ProjectPath),
    rev: Option<&str>,
    raw_attr_path: &str,
) -> ApiResult<FlakeAttrEvalResult> {
    let attr_path = validate_attr_path(raw_attr_path)?;
    let commit_id = visible_commit(state, viewer, project, rev).await?.hex();
    let (project_id, _) = project;

    let cache_key = (
        project_id.as_str().to_owned(),
        commit_id.clone(),
        attr_path.clone(),
    );
    if let Some(mut hit) = EVAL_CACHE.get(&cache_key) {
        hit.cached = true;
        return Ok(hit);
    }

    let evaluated = match &state.ci {
        Some(runner) => evaluate(state, runner, viewer, project_id, &commit_id, &attr_path).await?,
        None => from_manifest(state, project_id, &commit_id, &attr_path).await?,
    };
    let result = FlakeAttrEvalResult {
        commit_id,
        attr_path,
        ..evaluated
    };
    EVAL_CACHE.put(cache_key, result.clone());
    Ok(result)
}

/// An offline VM for an evaluation that `viewer` waits for. It holds the slot of the CI jobs.
pub(crate) struct Sandbox<'a> {
    pub(crate) guest: guest::PreparedGuest,
    /// The guest mounts it.
    _checkout: ci::Checkout,
    _permit: SemaphorePermit<'a>,
}

impl<'a> Sandbox<'a> {
    /// Boots it with the flake of `commit`, and counts it as one of the viewer's evaluations.
    pub(crate) async fn start(
        state: &AppState,
        runner: &'a ci::Runner,
        viewer: &UserId,
        project: &ProjectId,
        commit: &str,
    ) -> ApiResult<Self> {
        // Checks and trunk builds need the slot too, so nobody waits here in front of them.
        let permit = runner.slot.try_acquire().map_err(|_| {
            // The page doesn't get the text of a 5xx.
            ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "eval_busy",
                "The sandbox runner is busy with another job; try again soon",
            )
        })?;
        count_evaluation(viewer, Instant::now())?;
        let checkout = ci::export_source(state, project, commit)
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
        Ok(Self {
            guest,
            _checkout: checkout,
            _permit: permit,
        })
    }

    pub(crate) async fn close(self) {
        self.guest.close().await;
    }
}

/// Evaluates `attr_path` in an offline VM.
async fn evaluate(
    state: &AppState,
    runner: &ci::Runner,
    viewer: &UserId,
    project: &ProjectId,
    commit: &str,
    attr_path: &str,
) -> ApiResult<FlakeAttrEvalResult> {
    let sandbox = Sandbox::start(state, runner, viewer, project, commit).await?;
    let eval = guest::eval_attr(
        &sandbox.guest,
        attr_path,
        EVAL_ATTR_TIMEOUT,
        MAX_ATTR_OUTPUT_BYTES,
    )
    .await;
    sandbox.close().await;

    let eval = eval.map_err(|(_, msg)| ApiError::bad_request("eval_failed", msg))?;
    let text = String::from_utf8_lossy(&eval.value_json).into_owned();
    let pretty = serde_json::from_str::<JsonValue>(&text)
        .and_then(|value| serde_json::to_string_pretty(&value));
    Ok(FlakeAttrEvalResult {
        value_json: pretty.unwrap_or(text),
        diagnostics: eval.diagnostics,
        duration_ms: eval.duration_ms as i64,
        truncated: eval.truncated,
        source: "sandbox".to_owned(),
        ..FlakeAttrEvalResult::default()
    })
}

/// What the recorded evaluation of `commit` says about `attr_path`.
async fn from_manifest(
    state: &AppState,
    project: &ProjectId,
    commit: &str,
    attr_path: &str,
) -> ApiResult<FlakeAttrEvalResult> {
    let manifest =
        ci_automation::saved_manifest_for_commit(&state.db, project.as_str(), commit).await?;
    let value = manifest.and_then(|manifest| lookup_in_manifest(&manifest, attr_path));
    let value_json = value.ok_or_else(|| {
        ApiError::new(
            StatusCode::CONFLICT,
            "eval_unavailable",
            "Live flake attribute evaluation requires a local Playpen sandbox runner (no cached manifest matched this attribute path)",
        )
    })?;
    Ok(FlakeAttrEvalResult {
        value_json,
        source: "manifest".to_owned(),
        ..FlakeAttrEvalResult::default()
    })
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
    let place = (&project.id, &project_path);
    inspect_flake_attr_inner(state, viewer, place, rev.as_deref(), &attr_path).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::ci_manifest;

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
        let manifest = ci_manifest::parse_manifest(guest.to_string().as_bytes()).unwrap();
        let stored = serde_json::to_string(&manifest).unwrap();
        let manifest = ci_manifest::decode_stored_manifest(&stored).unwrap();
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
