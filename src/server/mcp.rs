//! Hosted Streamable HTTP Model Context Protocol (MCP) endpoint (`/api/v1/mcp`)
//! (`agent-docs/nix-forge-ux-plan.md` §6.4).
//!
//! Accepts either a normal Shelter user API token / session or a job-scoped `shld_` debug token
//! (`Authorization: Bearer shld_...`). When authenticated with a `shld_` token, every debug tool
//! is strictly bound to that token's `(project_id, job_id)` and read-only Nix/SCIP context tools
//! are restricted to `token.project_id`.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use treat::axum::Json;
use treat::axum::http::StatusCode;
use treat::axum::response::{IntoResponse as _, Response};

use crate::AppState;
use crate::server::access;
use crate::server::ci_automation;
use crate::server::ci_debug::{
    self, DebugCaller, ExecRequestBody, PromoteBody, RebuildBody, ResetBody, WriteFileBody,
};
use crate::server::error::{ApiError, ApiResult};
use crate::server::reads;
use crate::server::scip_index;

const MCP_PROTOCOL_VERSION: &str = "2025-03-26";

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize)]
struct JsonRpcResponse {
    jsonrpc: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

#[derive(Debug, Serialize)]
struct JsonRpcError {
    code: i64,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
}

fn ok_rpc(id: Option<Value>, result: Value) -> Response {
    Json(JsonRpcResponse {
        jsonrpc: "2.0",
        id,
        result: Some(result),
        error: None,
    })
    .into_response()
}

fn err_rpc(
    id: Option<Value>,
    code: i64,
    message: impl Into<String>,
    data: Option<Value>,
) -> Response {
    Json(JsonRpcResponse {
        jsonrpc: "2.0",
        id,
        result: None,
        error: Some(JsonRpcError {
            code,
            message: message.into(),
            data,
        }),
    })
    .into_response()
}

/// Handles a single JSON-RPC 2.0 Streamable HTTP MCP POST request.
pub async fn handle_post(state: &AppState, caller: &DebugCaller, body: &[u8]) -> Response {
    let req: JsonRpcRequest = match serde_json::from_slice(body) {
        Ok(req) => req,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(JsonRpcResponse {
                    jsonrpc: "2.0",
                    id: None,
                    result: None,
                    error: Some(JsonRpcError {
                        code: -32700,
                        message: format!("Parse error: {err}"),
                        data: None,
                    }),
                }),
            )
                .into_response();
        }
    };

    // Notifications (no `id`) receive 202 Accepted.
    if req.id.is_none() && req.method.starts_with("notifications/") {
        return StatusCode::ACCEPTED.into_response();
    }

    match req.method.as_str() {
        "initialize" => ok_rpc(
            req.id,
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": { "listChanged": false }
                },
                "serverInfo": {
                    "name": "shelter-mcp",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        ),
        "ping" => ok_rpc(req.id, json!({})),
        "tools/list" => ok_rpc(req.id, json!({ "tools": tool_definitions() })),
        "tools/call" => {
            let name = req
                .params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let args = req
                .params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match call_tool(state, caller, name, &args).await {
                Ok(value) => {
                    let text = serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".into());
                    ok_rpc(
                        req.id,
                        json!({
                            "content": [{ "type": "text", "text": text }],
                            "structuredContent": value,
                            "isError": false
                        }),
                    )
                }
                Err(err) => ok_rpc(
                    req.id,
                    json!({
                        "content": [{ "type": "text", "text": format!("{}: {}", err.code, err.message) }],
                        "isError": true
                    }),
                ),
            }
        }
        other => err_rpc(req.id, -32601, format!("Method not found: {other}"), None),
    }
}

fn req_str<'a>(args: &'a Value, key: &str) -> ApiResult<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ApiError::bad_request(
                "missing_argument",
                format!("Missing required argument `{key}`"),
            )
        })
}

fn req_i64(args: &Value, key: &str) -> ApiResult<i64> {
    args.get(key).and_then(Value::as_i64).ok_or_else(|| {
        ApiError::bad_request(
            "missing_argument",
            format!("Missing required integer `{key}`"),
        )
    })
}

fn opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

async fn resolve_scoped_project(
    state: &AppState,
    caller: &DebugCaller,
    raw_project: &str,
) -> ApiResult<(
    crate::server::storage::ProjectPath,
    crate::server::entities::project::Model,
)> {
    let path = reads::project_path(raw_project)?;
    let proj = access::readable(&state.db, &caller.user().id, path.as_str()).await?;
    if let DebugCaller::DebugToken(tok) = caller
        && proj.id != tok.project_id
    {
        return Err(ApiError::forbidden(
            "Debug token is scoped to a different project",
        ));
    }
    Ok((path, proj))
}

async fn call_tool(
    state: &AppState,
    caller: &DebugCaller,
    name: &str,
    args: &Value,
) -> ApiResult<Value> {
    match name {
        "get_failed_ci_context" => {
            let path = reads::project_path(req_str(args, "project")?)?;
            let job_id = req_i64(args, "job_id")?;
            let ctx = ci_debug::get_failure_context(state, caller, &path, job_id).await?;
            Ok(serde_json::to_value(ctx).unwrap_or(Value::Null))
        }
        "open_debug_vm" => {
            let path = reads::project_path(req_str(args, "project")?)?;
            let job_id = req_i64(args, "job_id")?;
            let session = ci_debug::open_debug_session(state, caller, &path, job_id).await?;
            Ok(serde_json::to_value(session).unwrap_or(Value::Null))
        }
        "debug_exec" => {
            let path = reads::project_path(req_str(args, "project")?)?;
            let job_id = req_i64(args, "job_id")?;
            let sid = req_str(args, "session_id")?;
            let argv: Vec<String> = args
                .get("argv")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let env: HashMap<String, String> = args
                .get("env")
                .and_then(Value::as_object)
                .map(|obj| {
                    obj.iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                        .collect()
                })
                .unwrap_or_default();
            let req = ExecRequestBody {
                argv,
                cwd: opt_str(args, "cwd").map(str::to_owned),
                env,
                drv_env: opt_str(args, "drv_env").map(str::to_owned),
                stdin: args.get("stdin").and_then(Value::as_str).map(str::to_owned),
                timeout_secs: args.get("timeout_secs").and_then(Value::as_u64),
            };
            let res = ci_debug::exec_in_session(state, caller, &path, job_id, sid, req).await?;
            Ok(serde_json::to_value(res).unwrap_or(Value::Null))
        }
        "debug_read_file" => {
            let path = reads::project_path(req_str(args, "project")?)?;
            let job_id = req_i64(args, "job_id")?;
            let sid = req_str(args, "session_id")?;
            let file_path = req_str(args, "path")?;
            let res =
                ci_debug::read_session_file(state, caller, &path, job_id, sid, file_path).await?;
            Ok(serde_json::to_value(res).unwrap_or(Value::Null))
        }
        "debug_write_file" => {
            let path = reads::project_path(req_str(args, "project")?)?;
            let job_id = req_i64(args, "job_id")?;
            let sid = req_str(args, "session_id")?;
            let file_path = req_str(args, "path")?;
            let content = args
                .get("content")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    ApiError::bad_request("missing_argument", "Missing required `content`")
                })?
                .to_owned();
            let encoding = opt_str(args, "encoding").map(str::to_owned);
            let mode = args.get("mode").and_then(Value::as_u64).map(|m| m as u32);
            let res = ci_debug::write_session_file(
                state,
                caller,
                &path,
                job_id,
                sid,
                file_path,
                WriteFileBody {
                    content,
                    encoding,
                    mode,
                },
            )
            .await?;
            Ok(serde_json::to_value(res).unwrap_or(Value::Null))
        }
        "debug_list_dir" => {
            let path = reads::project_path(req_str(args, "project")?)?;
            let job_id = req_i64(args, "job_id")?;
            let sid = req_str(args, "session_id")?;
            let dir_path = opt_str(args, "path").unwrap_or("/workspace");
            let res =
                ci_debug::list_session_dir(state, caller, &path, job_id, sid, dir_path).await?;
            Ok(serde_json::to_value(res).unwrap_or(Value::Null))
        }
        "debug_checkpoint" => {
            let path = reads::project_path(req_str(args, "project")?)?;
            let job_id = req_i64(args, "job_id")?;
            let sid = req_str(args, "session_id")?;
            let res = ci_debug::checkpoint_session(state, caller, &path, job_id, sid).await?;
            Ok(serde_json::to_value(res).unwrap_or(Value::Null))
        }
        "debug_reset" => {
            let path = reads::project_path(req_str(args, "project")?)?;
            let job_id = req_i64(args, "job_id")?;
            let sid = req_str(args, "session_id")?;
            let checkpoint_id = opt_str(args, "checkpoint_id").map(str::to_owned);
            let res = ci_debug::reset_session(
                state,
                caller,
                &path,
                job_id,
                sid,
                ResetBody { checkpoint_id },
            )
            .await?;
            Ok(serde_json::to_value(res).unwrap_or(Value::Null))
        }
        "debug_rebuild" => {
            let path = reads::project_path(req_str(args, "project")?)?;
            let job_id = req_i64(args, "job_id")?;
            let sid = req_str(args, "session_id")?;
            let targets: Vec<String> = args
                .get("targets")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let timeout_secs = args.get("timeout_secs").and_then(Value::as_u64);
            let res = ci_debug::rebuild_session(
                state,
                caller,
                &path,
                job_id,
                sid,
                RebuildBody {
                    targets,
                    timeout_secs,
                },
            )
            .await?;
            Ok(serde_json::to_value(res).unwrap_or(Value::Null))
        }
        "debug_diff" => {
            let path = reads::project_path(req_str(args, "project")?)?;
            let job_id = req_i64(args, "job_id")?;
            let sid = req_str(args, "session_id")?;
            let res = ci_debug::diff_session(state, caller, &path, job_id, sid).await?;
            Ok(serde_json::to_value(res).unwrap_or(Value::Null))
        }
        "debug_promote_scratch" => {
            let path = reads::project_path(req_str(args, "project")?)?;
            let job_id = req_i64(args, "job_id")?;
            let sid = req_str(args, "session_id")?;
            let description = opt_str(args, "description").map(str::to_owned);
            let run_effects = args
                .get("run_effects")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let res = ci_debug::promote_session_to_scratch(
                state,
                caller,
                &path,
                job_id,
                sid,
                PromoteBody {
                    description,
                    run_effects,
                },
            )
            .await?;
            Ok(serde_json::to_value(res).unwrap_or(Value::Null))
        }
        "close_debug_vm" => {
            let path = reads::project_path(req_str(args, "project")?)?;
            let job_id = req_i64(args, "job_id")?;
            let sid = req_str(args, "session_id")?;
            ci_debug::close_debug_session(state, caller, &path, job_id, sid).await?;
            Ok(json!({ "closed": true, "session_id": sid }))
        }
        // ---- Read-only Nix & SCIP context tools ----
        "get_proposal_nix_impact" => {
            let (path, _proj) =
                resolve_scoped_project(state, caller, req_str(args, "project")?).await?;
            let commit = req_str(args, "commit")?;
            let impact = ci_automation::proposal_nix_impact_inner(
                state,
                &caller.user().id,
                path.as_str(),
                commit,
            )
            .await?;
            Ok(serde_json::to_value(impact).unwrap_or(Value::Null))
        }
        "get_flake_outputs" => {
            let (path, _proj) =
                resolve_scoped_project(state, caller, req_str(args, "project")?).await?;
            let commit = req_str(args, "commit")?;
            let eval = ci_automation::flake_evaluation_inner(
                state,
                &caller.user().id,
                path.as_str(),
                commit,
            )
            .await?;
            Ok(serde_json::to_value(eval).unwrap_or(Value::Null))
        }
        "scip_definition" => {
            let (path, proj) =
                resolve_scoped_project(state, caller, req_str(args, "project")?).await?;
            let commit = req_str(args, "commit")?;
            let symbol = req_str(args, "symbol")?;
            let defs =
                scip_index::resolve_definitions(state, &proj.id, &path, commit, symbol).await?;
            Ok(serde_json::to_value(defs).unwrap_or(Value::Null))
        }
        "scip_references" => {
            let (path, proj) =
                resolve_scoped_project(state, caller, req_str(args, "project")?).await?;
            let commit = req_str(args, "commit")?;
            let symbol = req_str(args, "symbol")?;
            let refs =
                scip_index::resolve_references(state, &proj.id, &path, commit, symbol).await?;
            Ok(serde_json::to_value(refs).unwrap_or(Value::Null))
        }
        other => Err(ApiError::not_found(
            "unknown_tool",
            format!("Unknown MCP tool {other:?}"),
        )),
    }
}

/// Complete MCP tool catalog shared between hosted `/api/v1/mcp` and `shl mcp`.
pub fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "get_failed_ci_context",
            "description": "1-shot orientation for a failed Shelter CI job (no VM boot). Returns failing derivations, phases, diagnostics, log tail, preserved /tmp/nix-build-* paths, and whether a fast failure snapshot is available.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "Project path (owner/name)" },
                    "job_id": { "type": "integer", "description": "CI sandbox job ID" }
                },
                "required": ["project", "job_id"]
            }
        }),
        json!({
            "name": "open_debug_vm",
            "description": "Restore a failed CI job's VM snapshot (or cold-boot fallback) into an airgapped debug VM with read-only /source and writable /workspace.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "job_id": { "type": "integer" }
                },
                "required": ["project", "job_id"]
            }
        }),
        json!({
            "name": "debug_exec",
            "description": "Execute a command inside a live debug VM with structured stdout/stderr/exit_code. Optionally pass drv_env (/tmp/nix-build-*) to run inside the failed derivation's exact environment.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "job_id": { "type": "integer" },
                    "session_id": { "type": "string" },
                    "argv": { "type": "array", "items": { "type": "string" } },
                    "cwd": { "type": "string" },
                    "env": { "type": "object", "additionalProperties": { "type": "string" } },
                    "drv_env": { "type": "string", "description": "Preserved /tmp/nix-build-* directory" },
                    "stdin": { "type": "string" },
                    "timeout_secs": { "type": "integer" }
                },
                "required": ["project", "job_id", "session_id", "argv"]
            }
        }),
        json!({
            "name": "debug_read_file",
            "description": "Read a file inside the debug VM (/workspace, /source, /tmp/nix-build-*, or /nix/store/*).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "job_id": { "type": "integer" },
                    "session_id": { "type": "string" },
                    "path": { "type": "string" }
                },
                "required": ["project", "job_id", "session_id", "path"]
            }
        }),
        json!({
            "name": "debug_write_file",
            "description": "Write or create a file strictly inside /workspace in the debug VM.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "job_id": { "type": "integer" },
                    "session_id": { "type": "string" },
                    "path": { "type": "string" },
                    "content": { "type": "string" },
                    "encoding": { "type": "string", "enum": ["utf8", "base64"] },
                    "mode": { "type": "integer" }
                },
                "required": ["project", "job_id", "session_id", "path", "content"]
            }
        }),
        json!({
            "name": "debug_list_dir",
            "description": "List entries in an allowed directory inside the debug VM (defaults to /workspace).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "job_id": { "type": "integer" },
                    "session_id": { "type": "string" },
                    "path": { "type": "string" }
                },
                "required": ["project", "job_id", "session_id"]
            }
        }),
        json!({
            "name": "debug_checkpoint",
            "description": "Save a fast rewind checkpoint inside the debug VM (up to 3 per session).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "job_id": { "type": "integer" },
                    "session_id": { "type": "string" }
                },
                "required": ["project", "job_id", "session_id"]
            }
        }),
        json!({
            "name": "debug_reset",
            "description": "Rewind the debug VM and /workspace to the initial failure state or a saved checkpoint_id.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "job_id": { "type": "integer" },
                    "session_id": { "type": "string" },
                    "checkpoint_id": { "type": "string" }
                },
                "required": ["project", "job_id", "session_id"]
            }
        }),
        json!({
            "name": "debug_rebuild",
            "description": "Run offline Nix flake check or Nix build of specific attrs/drvs against /workspace using the VM's warm /nix/store.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "job_id": { "type": "integer" },
                    "session_id": { "type": "string" },
                    "targets": { "type": "array", "items": { "type": "string" } },
                    "timeout_secs": { "type": "integer" }
                },
                "required": ["project", "job_id", "session_id"]
            }
        }),
        json!({
            "name": "debug_diff",
            "description": "Get the unified diff and changed-file list between /source and /workspace.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "job_id": { "type": "integer" },
                    "session_id": { "type": "string" }
                },
                "required": ["project", "job_id", "session_id"]
            }
        }),
        json!({
            "name": "debug_promote_scratch",
            "description": "Commit /workspace changes as a new Shelter Scratch Run for human review and verification.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "job_id": { "type": "integer" },
                    "session_id": { "type": "string" },
                    "description": { "type": "string" },
                    "run_effects": { "type": "boolean" }
                },
                "required": ["project", "job_id", "session_id"]
            }
        }),
        json!({
            "name": "close_debug_vm",
            "description": "Terminate a live debug VM immediately and release its slot.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "job_id": { "type": "integer" },
                    "session_id": { "type": "string" }
                },
                "required": ["project", "job_id", "session_id"]
            }
        }),
        json!({
            "name": "get_proposal_nix_impact",
            "description": "Inspect lock diffs, closure diffs, derivation diffs, eval cost, and CVE changes for a commit vs trunk.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "commit": { "type": "string" }
                },
                "required": ["project", "commit"]
            }
        }),
        json!({
            "name": "get_flake_outputs",
            "description": "Read recorded Nix flake evaluation outputs for a project commit.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "commit": { "type": "string" }
                },
                "required": ["project", "commit"]
            }
        }),
        json!({
            "name": "scip_definition",
            "description": "Resolve SCIP symbol definitions (including cross-project pinned flake.lock dependencies).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "commit": { "type": "string" },
                    "symbol": { "type": "string" }
                },
                "required": ["project", "commit", "symbol"]
            }
        }),
        json!({
            "name": "scip_references",
            "description": "Find SCIP references to a symbol across a project revision.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "commit": { "type": "string" },
                    "symbol": { "type": "string" }
                },
                "required": ["project", "commit", "symbol"]
            }
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::ci_debug::{MintDebugTokenRequest, mint_debug_token, verify_debug_token};
    use crate::server::entities::project as project_entity;
    use crate::server::enums::{ProjectRole, ProjectVisibility};
    use crate::server::project::Limits;
    use crate::server::query::statement;
    use crate::server::storage::ProjectPath;
    use crate::server::typeid::ProjectId;
    use crate::tests::{TestStore, insert_user};
    use chrono::Utc;
    use http_body_util::BodyExt as _;
    use sea_orm::{ActiveModelTrait as _, ActiveValue::Set, ConnectionTrait as _};

    async fn decode_json(resp: Response) -> Value {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn mcp_initialize_list_and_scoped_failure_context() {
        let store = TestStore::new().await;
        let state = store.state(Limits::default()).await;
        let alice = insert_user(&state, "alice", false).await;
        let path = ProjectPath::parse("alice/mcpdemo").unwrap();
        let pid = ProjectId::new();
        project_entity::ActiveModel {
            id: Set(pid.clone()),
            path: Set(path.as_str().to_owned()),
            name: Set("mcpdemo".to_owned()),
            description: Set(String::new()),
            visibility: Set(ProjectVisibility::Private),
            trunk_merge_role: Set(ProjectRole::Maintainer),
            owner_id: Set(Some(alice.id.clone())),
            default_bookmark: Set("main".to_owned()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(&state.db)
        .await
        .unwrap();

        state
            .db
            .execute_raw(statement(
                "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, status, log, target_system)
                 VALUES (?, 'scratch', 'scratch:mcp', '0123456789abcdef0123456789abcdef01234567', 'failed', 'boom\n', 'x86_64-linux')",
                [pid.as_str().into()],
            ))
            .await
            .unwrap();
        let job_id: i64 = state
            .db
            .query_one_raw(statement("SELECT MAX(id) FROM sandbox_jobs", []))
            .await
            .unwrap()
            .unwrap()
            .try_get_by_index(0)
            .unwrap();

        let user_caller = DebugCaller::User(alice.clone());
        let created = mint_debug_token(
            &state,
            &user_caller,
            &path,
            job_id,
            MintDebugTokenRequest::default(),
        )
        .await
        .unwrap();
        let tok_caller =
            DebugCaller::DebugToken(verify_debug_token(&state, &created.token).await.unwrap());

        // initialize
        let init_body =
            serde_json::to_vec(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}))
                .unwrap();
        let init_resp = decode_json(handle_post(&state, &tok_caller, &init_body).await).await;
        assert_eq!(init_resp["result"]["serverInfo"]["name"], "shelter-mcp");

        // tools/list
        let list_body =
            serde_json::to_vec(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).unwrap();
        let list_resp = decode_json(handle_post(&state, &tok_caller, &list_body).await).await;
        assert!(list_resp["result"]["tools"].as_array().unwrap().len() >= 16);

        // tools/call get_failed_ci_context with matching job_id succeeds
        let call_body = serde_json::to_vec(&json!({
            "jsonrpc":"2.0",
            "id":3,
            "method":"tools/call",
            "params":{
                "name":"get_failed_ci_context",
                "arguments":{"project":"alice/mcpdemo","job_id":job_id}
            }
        }))
        .unwrap();
        let call_resp = decode_json(handle_post(&state, &tok_caller, &call_body).await).await;
        assert_eq!(call_resp["result"]["isError"], false);
        assert_eq!(call_resp["result"]["structuredContent"]["job_id"], job_id);

        // tools/call get_failed_ci_context with wrong job_id is rejected
        let wrong_body = serde_json::to_vec(&json!({
            "jsonrpc":"2.0",
            "id":4,
            "method":"tools/call",
            "params":{
                "name":"get_failed_ci_context",
                "arguments":{"project":"alice/mcpdemo","job_id":job_id + 99}
            }
        }))
        .unwrap();
        let wrong_resp = decode_json(handle_post(&state, &tok_caller, &wrong_body).await).await;
        assert_eq!(wrong_resp["result"]["isError"], true);
    }
}
