//! Hosted Streamable HTTP Model Context Protocol (MCP) endpoint (`/api/v1/mcp`)
//! (`agent-docs/nix-forge-ux-plan.md` §6.4).
//!
//! Accepts either a normal Shelter user API token / session or a job-scoped `shld_` debug token
//! (`Authorization: Bearer shld_...`). When authenticated with a `shld_` token, every debug tool
//! is strictly bound to that token's `(project_id, job_id)` and read-only Nix/SCIP context tools
//! are restricted to `token.project_id`.

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use treat::axum::Json;
use treat::axum::http::StatusCode;
use treat::axum::response::{IntoResponse as _, Response};

use crate::AppState;
use crate::server::access;
use crate::server::ci_debug::{
    self, DebugCaller, ExecRequestBody, PromoteBody, RebuildBody, ResetBody, SessionRequest,
    WriteFileBody, sessions,
};
use crate::server::ci_evaluations;
use crate::server::entities::project;
use crate::server::error::{ApiError, ApiResult};
use crate::server::reads;
use crate::server::scip_index;

/// The protocol versions that the endpoint speaks, the newest first.
const PROTOCOL_VERSIONS: [&str; 3] = ["2025-06-18", UNNAMED_VERSION, "2024-11-05"];
/// What a request without the version header speaks: later versions require the header.
const UNNAMED_VERSION: &str = "2025-03-26";
/// The first version without JSON-RPC batches.
const NO_BATCHES_SINCE: &str = "2025-06-18";
const MAX_BATCH: usize = 32;

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

fn result_of(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error_of(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message.into() } })
}

/// Answers the body of a Streamable HTTP MCP POST request, a JSON-RPC 2.0 message or, in the versions
/// that have them, a batch. `version` is its `MCP-Protocol-Version` header.
pub async fn handle_post(
    state: &AppState,
    caller: &DebugCaller,
    version: Option<&str>,
    body: &[u8],
) -> Response {
    let refuse = |code: i64, message: String| {
        let error = error_of(Value::Null, code, message);
        (StatusCode::BAD_REQUEST, Json(error)).into_response()
    };
    let version = version.unwrap_or(UNNAMED_VERSION);
    if !PROTOCOL_VERSIONS.contains(&version) {
        let supported = PROTOCOL_VERSIONS.join(", ");
        let message = format!("Unsupported MCP version {version:?}; supported: {supported}");
        return refuse(INVALID_REQUEST, message);
    }
    let answer = match serde_json::from_slice(body) {
        Err(err) => return refuse(PARSE_ERROR, format!("Parse error: {err}")),
        Ok(Value::Array(_)) if version >= NO_BATCHES_SINCE => {
            let message = format!("MCP {version} has no JSON-RPC batches");
            return refuse(INVALID_REQUEST, message);
        }
        Ok(Value::Array(batch)) => {
            if batch.is_empty() || batch.len() > MAX_BATCH {
                let message = format!("A batch must have 1 to {MAX_BATCH} messages");
                return refuse(INVALID_REQUEST, message);
            }
            let mut answers = Vec::new();
            for message in batch {
                answers.extend(answer(state, caller, message, true).await);
            }
            Some(Value::Array(answers)).filter(|answers| answers != &json!([]))
        }
        Ok(message) => answer(state, caller, message, false).await,
    };
    match answer {
        Some(answer) => Json(answer).into_response(),
        // Only notifications and responses.
        None => StatusCode::ACCEPTED.into_response(),
    }
}

/// The answer to one JSON-RPC message, if it is a request.
async fn answer(
    state: &AppState,
    caller: &DebugCaller,
    message: Value,
    in_batch: bool,
) -> Option<Value> {
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        // A client answers only what this server never asks.
        let is_response = message.get("result").or(message.get("error")).is_some();
        let error = || error_of(Value::Null, INVALID_REQUEST, "The message has no `method`");
        return (!is_response).then(error);
    };
    let id = match message.get("id") {
        None => return None,
        Some(id @ (Value::String(_) | Value::Number(_))) => id.clone(),
        Some(_) => {
            let message = "The `id` of a request must be a string or a number";
            return Some(error_of(Value::Null, INVALID_REQUEST, message));
        }
    };
    let params = message.get("params").unwrap_or(&Value::Null);
    let result = match method {
        "initialize" if in_batch => {
            let message = "`initialize` must not be part of a batch";
            return Some(error_of(id, INVALID_REQUEST, message));
        }
        "initialize" => {
            let wanted = params.get("protocolVersion").and_then(Value::as_str);
            let known = PROTOCOL_VERSIONS
                .into_iter()
                .find(|version| Some(*version) == wanted);
            json!({
                "protocolVersion": known.unwrap_or(PROTOCOL_VERSIONS[0]),
                "capabilities": {
                    "tools": { "listChanged": false }
                },
                "serverInfo": {
                    "name": "shelter-mcp",
                    "version": env!("CARGO_PKG_VERSION")
                }
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tool_definitions() }),
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Some(error_of(id, INVALID_PARAMS, "`params.name` names no tool"));
            };
            let no_arguments = json!({});
            let arguments = params.get("arguments").unwrap_or(&no_arguments);
            // Boxed: the tools' futures are large.
            match Box::pin(call_tool(state, caller, name, arguments)).await {
                Ok(value) => tool_result(value),
                Err(err) if err.code == UNKNOWN_TOOL => {
                    return Some(error_of(id, INVALID_PARAMS, err.message));
                }
                Err(err) => {
                    if err.status.is_server_error() {
                        tracing::error!(tool = name, code = err.code, "{}", err.message);
                    }
                    let text = format!("{}: {}", err.code, err.message);
                    let mut result = json!({
                        "content": [{ "type": "text", "text": text }],
                        "isError": true
                    });
                    if let Some(details) = err.details {
                        result["structuredContent"] = structured(details);
                    }
                    result
                }
            }
        }
        other => {
            let message = format!("Method not found: {other}");
            return Some(error_of(id, METHOD_NOT_FOUND, message));
        }
    };
    Some(result_of(id, result))
}

fn tool_result(value: Value) -> Value {
    let value = structured(value);
    json!({
        "content": [{ "type": "text", "text": format!("{value:#}") }],
        "structuredContent": value,
        "isError": false
    })
}

/// `structuredContent` must be an object: anything else goes into one, as `result`.
fn structured(value: Value) -> Value {
    if value.is_object() {
        value
    } else {
        json!({ "result": value })
    }
}

const UNKNOWN_TOOL: &str = "unknown_tool";

/// The arguments of a tool as `T`. One of another type is refused, not left out.
fn arguments<T: DeserializeOwned>(args: &Value) -> ApiResult<T> {
    T::deserialize(args)
        .map_err(|err| ApiError::bad_request("bad_arguments", format!("Invalid arguments: {err}")))
}

#[derive(Deserialize)]
struct JobArgs {
    project: String,
    job_id: i64,
}

#[derive(Deserialize)]
struct SessionArgs {
    project: String,
    job_id: i64,
    session_id: String,
}

#[derive(Deserialize)]
struct PathArgs {
    path: Option<String>,
}

impl PathArgs {
    fn required(self) -> ApiResult<String> {
        self.path.ok_or_else(|| {
            ApiError::bad_request("bad_arguments", "Invalid arguments: missing field `path`")
        })
    }
}

#[derive(Deserialize)]
struct CommitArgs {
    project: String,
    commit: String,
}

#[derive(Deserialize)]
struct SymbolArgs {
    project: String,
    commit: String,
    symbol: String,
    file: Option<String>,
}

fn to_json(value: impl serde::Serialize) -> ApiResult<Value> {
    serde_json::to_value(value).map_err(ApiError::internal)
}

/// The request of a tool that works in a debug session, if `name` is one.
fn session_request(name: &str, args: &Value) -> ApiResult<Option<SessionRequest>> {
    Ok(Some(match name {
        "debug_exec" => SessionRequest::Exec(arguments::<ExecRequestBody>(args)?),
        "debug_read_file" => SessionRequest::ReadFile(arguments::<PathArgs>(args)?.required()?),
        "debug_write_file" => {
            let path = arguments::<PathArgs>(args)?.required()?;
            SessionRequest::WriteFile(path, arguments::<WriteFileBody>(args)?)
        }
        "debug_list_dir" => {
            let path = arguments::<PathArgs>(args)?.path;
            SessionRequest::ListDir(path.unwrap_or_else(|| "/workspace".to_owned()))
        }
        "debug_checkpoint" => SessionRequest::Checkpoint,
        "debug_reset" => SessionRequest::Reset(arguments::<ResetBody>(args)?),
        "debug_rebuild" => SessionRequest::Rebuild(arguments::<RebuildBody>(args)?),
        "debug_diff" => SessionRequest::Diff,
        "debug_promote_scratch" => SessionRequest::Promote(arguments::<PromoteBody>(args)?),
        "close_debug_vm" => SessionRequest::Close,
        _ => return Ok(None),
    }))
}

/// The project `path`, which a debug token must be for.
async fn scoped_project(
    state: &AppState,
    caller: &DebugCaller,
    path: &str,
) -> ApiResult<project::Model> {
    let path = reads::project_path(path)?;
    let project = access::readable(&state.db, &caller.user().id, path.as_str()).await?;
    if let DebugCaller::DebugToken(token) = caller
        && project.id != token.project_id
    {
        return Err(ApiError::forbidden(
            "Debug token is scoped to a different project",
        ));
    }
    Ok(project)
}

async fn call_tool(
    state: &AppState,
    caller: &DebugCaller,
    name: &str,
    args: &Value,
) -> ApiResult<Value> {
    if let Some(request) = session_request(name, args)? {
        let SessionArgs {
            project,
            job_id,
            session_id,
        } = arguments(args)?;
        let path = reads::project_path(&project)?;
        return sessions::call(state, caller, &path, job_id, &session_id, request).await;
    }
    let job = || {
        let JobArgs { project, job_id } = arguments(args)?;
        ApiResult::Ok((reads::project_path(&project)?, job_id))
    };
    let viewer = &caller.user().id;
    match name {
        "get_failed_ci_context" => {
            let (path, job) = job()?;
            to_json(ci_debug::get_failure_context(state, caller, &path, job).await?)
        }
        "open_debug_vm" => {
            let (path, job) = job()?;
            to_json(sessions::open(state, caller, &path, job).await?)
        }
        "list_debug_vms" => {
            let (path, job) = job()?;
            let live = sessions::list(state, caller, &path, job).await?;
            Ok(json!({ "sessions": live }))
        }
        "get_proposal_nix_impact" => {
            let CommitArgs { project, commit } = arguments(args)?;
            let path = scoped_project(state, caller, &project).await?.path;
            to_json(ci_evaluations::proposal_nix_impact_inner(state, viewer, &path, &commit).await?)
        }
        "get_flake_outputs" => {
            let CommitArgs { project, commit } = arguments(args)?;
            let path = scoped_project(state, caller, &project).await?.path;
            to_json(ci_evaluations::flake_evaluation_inner(state, viewer, &path, &commit).await?)
        }
        "scip_definition" | "scip_references" => {
            let SymbolArgs {
                project,
                commit,
                symbol,
                file,
            } = arguments(args)?;
            let project = scoped_project(state, caller, &project).await?;
            let file = file.as_deref();
            if name == "scip_definition" {
                let found =
                    scip_index::resolve_symbol(state, viewer, &project, &commit, &symbol, file);
                to_json(found.await?)
            } else {
                let found =
                    scip_index::resolve_references(state, viewer, &project, &commit, &symbol, file);
                to_json(found.await?)
            }
        }
        other => Err(ApiError::not_found(
            UNKNOWN_TOOL,
            format!("Unknown MCP tool {other:?}"),
        )),
    }
}

/// The definition of a tool. Its arguments are the strings `required` (and `job_id`, a number), and
/// `others`: optional ones, and those of `required` with more to say.
fn tool(name: &str, description: &str, required: &[&str], others: Value) -> Value {
    let mut properties = Map::new();
    for argument in required {
        let kind = if *argument == "job_id" {
            "integer"
        } else {
            "string"
        };
        properties.insert((*argument).to_owned(), json!({ "type": kind }));
    }
    if let Value::Object(others) = others {
        properties.extend(others);
    }
    json!({
        "name": name,
        "description": description,
        "inputSchema": { "type": "object", "properties": properties, "required": required }
    })
}

/// Complete MCP tool catalog shared between hosted `/api/v1/mcp` and `shl mcp`.
pub fn tool_definitions() -> Vec<Value> {
    const JOB: [&str; 2] = ["project", "job_id"];
    const SESSION: [&str; 3] = ["project", "job_id", "session_id"];
    vec![
        tool(
            "get_failed_ci_context",
            "1-shot orientation for a failed Shelter CI job (no VM boot). Returns failing derivations, phases, diagnostics, log tail, preserved /tmp/nix-build-* paths, and whether a fast failure snapshot is available.",
            &JOB,
            json!({
                "project": { "type": "string", "description": "Project path (owner/name)" },
                "job_id": { "type": "integer", "description": "CI sandbox job ID" }
            }),
        ),
        tool(
            "open_debug_vm",
            "Restore a failed CI job's VM snapshot (or cold-boot fallback) into an airgapped debug VM with read-only /source and writable /workspace. If the job ran an effect, the answer's effect_command is the argv that runs it in the VM.",
            &JOB,
            json!({}),
        ),
        tool(
            "list_debug_vms",
            "List your live debug VMs, to go on with one or to close it when open_debug_vm says that you have too many. Each entry names the project and job_id that its other calls need.",
            &JOB,
            json!({}),
        ),
        tool(
            "debug_exec",
            "Execute a command inside a live debug VM with structured stdout/stderr/exit_code. A command that runs out of time is killed: the answer then has timed_out, and what it printed until then. Optionally pass drv_env (/tmp/nix-build-*) to run inside the failed derivation's exact environment.",
            &["project", "job_id", "session_id", "argv"],
            json!({
                "argv": { "type": "array", "items": { "type": "string" } },
                "cwd": { "type": "string", "description": "Absolute, or relative to /workspace" },
                "env": { "type": "object", "additionalProperties": { "type": "string" } },
                "drv_env": { "type": "string", "description": "Preserved /tmp/nix-build-* directory" },
                "stdin": { "type": "string" },
                "timeout_secs": { "type": "integer" }
            }),
        ),
        tool(
            "debug_read_file",
            "Read a file inside the debug VM (/workspace, /source, /tmp/nix-build-*, or /nix/store/*).",
            &["project", "job_id", "session_id", "path"],
            json!({}),
        ),
        tool(
            "debug_write_file",
            "Write or create a file strictly inside /workspace in the debug VM.",
            &["project", "job_id", "session_id", "path", "content"],
            json!({
                "encoding": { "type": "string", "enum": ["utf8", "base64"] },
                "mode": { "type": "integer" }
            }),
        ),
        tool(
            "debug_list_dir",
            "List entries in an allowed directory inside the debug VM (defaults to /workspace). Of a larger directory it gives any 5000, with truncated: true.",
            &SESSION,
            json!({
                "path": { "type": "string" }
            }),
        ),
        tool(
            "debug_checkpoint",
            "Save a fast rewind checkpoint inside the debug VM (up to 3 per session).",
            &SESSION,
            json!({}),
        ),
        tool(
            "debug_reset",
            "Rewind the debug VM and /workspace to the initial failure state or a saved checkpoint_id.",
            &SESSION,
            json!({
                "checkpoint_id": { "type": "string" }
            }),
        ),
        tool(
            "debug_rebuild",
            "Run offline Nix flake check or Nix build of specific attrs/drvs against /workspace using the VM's warm /nix/store. The answer lists the build directories of failed builds for drv_env, the newest first.",
            &SESSION,
            json!({
                "targets": { "type": "array", "items": { "type": "string" } },
                "timeout_secs": { "type": "integer" }
            }),
        ),
        tool(
            "debug_diff",
            "Get the unified diff and changed-file list between /source and /workspace. New files that a .gitignore ignores are left out.",
            &SESSION,
            json!({}),
        ),
        tool(
            "debug_promote_scratch",
            "Commit /workspace changes as a new Shelter Scratch Run for human review and verification.",
            &SESSION,
            json!({
                "description": { "type": "string" },
                "run_effects": { "type": "boolean" }
            }),
        ),
        tool(
            "close_debug_vm",
            "Terminate a live debug VM immediately and release its slot.",
            &SESSION,
            json!({}),
        ),
        tool(
            "get_proposal_nix_impact",
            "Inspect lock diffs, closure diffs, derivation diffs, eval cost, and CVE changes for a commit vs trunk.",
            &["project", "commit"],
            json!({}),
        ),
        tool(
            "get_flake_outputs",
            "Read recorded Nix flake evaluation outputs for a project commit.",
            &["project", "commit"],
            json!({}),
        ),
        tool(
            "scip_definition",
            "Look up the documentation and definitions of a SCIP symbol, also in projects that the commit pins and you can read.",
            &["project", "commit", "symbol"],
            json!({
                "file": { "type": "string", "description": "The file the symbol is in; needed for a `local` one" }
            }),
        ),
        tool(
            "scip_references",
            "Find where a project revision uses a SCIP symbol.",
            &["project", "commit", "symbol"],
            json!({
                "file": { "type": "string", "description": "The file the symbol is in; needed for a `local` one" }
            }),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::ci_debug::{MintDebugTokenRequest, mint_debug_token, verify_debug_token};
    use crate::server::proposals::rows;
    use crate::server::query::statement;
    use crate::tests::body_bytes;
    use crate::tests::fixture::ProjectFixture;
    use sea_orm::ConnectionTrait as _;

    async fn post(
        f: &ProjectFixture,
        caller: &DebugCaller,
        version: Option<&str>,
        body: Value,
    ) -> (StatusCode, Value) {
        let body = body.to_string();
        let response = handle_post(&f.state, caller, version, body.as_bytes()).await;
        let status = response.status();
        let body = body_bytes(response).await;
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    fn call(name: &str, arguments: Value) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        })
    }

    #[tokio::test]
    async fn the_tools_answer_with_objects_and_take_no_wrong_arguments() {
        let f = ProjectFixture::new("alice/demo").await;
        let commit = f.push_files(&[("README", "hi")]).await;
        let commit = hex::encode(&commit);
        let project = rows::project_id(&*f.project().await);
        let mut jobs = Vec::new();
        for key in ["own", "other"] {
            let insert = "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, status, log, target_system)
                 VALUES (?, 'eval', ?, ?, 'failed', 'boom', 'x86_64-linux') RETURNING id";
            let values = [project.as_str().into(), key.into(), commit.as_str().into()];
            let row = f.state.db.query_one_raw(statement(insert, values)).await;
            jobs.push(row.unwrap().unwrap().try_get_by_index::<i64>(0).unwrap());
        }
        let alice = DebugCaller::User(f.alice.user.clone(), None);
        let request = MintDebugTokenRequest::default();
        let minted = mint_debug_token(&f.state, &alice, &f.project_path(), jobs[0], request).await;
        let token = verify_debug_token(&f.state, &minted.unwrap().token).await;
        let token = DebugCaller::DebugToken(token.unwrap());

        let context = |job: i64| {
            let arguments = json!({ "project": "alice/demo", "job_id": job });
            call("get_failed_ci_context", arguments)
        };
        let (_, own) = post(&f, &token, None, context(jobs[0])).await;
        assert_eq!(own["result"]["isError"], false, "{own}");
        assert_eq!(own["result"]["structuredContent"]["log_tail"], "boom");
        // It exists, and alice may debug it, but not with this token.
        let (_, other) = post(&f, &token, None, context(jobs[1])).await;
        assert_eq!(other["result"]["isError"], true, "{other}");
        let (_, other) = post(&f, &alice, None, context(jobs[1])).await;
        assert_eq!(other["result"]["isError"], false, "{other}");

        // Nothing is recorded, which is no object.
        let arguments = json!({ "project": "alice/demo", "commit": commit });
        let outputs = call("get_flake_outputs", arguments);
        let (_, outputs) = post(&f, &token, None, outputs).await;
        let expected = json!({ "result": null });
        assert_eq!(
            outputs["result"]["structuredContent"], expected,
            "{outputs}"
        );

        for argv in [json!(["sleep", 5]), json!("ls"), json!(null)] {
            let arguments = json!({ "project": "alice/demo", "job_id": jobs[0], "session_id": "dbg", "argv": argv });
            let (_, refused) = post(&f, &token, None, call("debug_exec", arguments)).await;
            let text = refused["result"]["content"][0]["text"].as_str().unwrap();
            assert!(text.starts_with("bad_arguments"), "{text}");
        }
        let (_, unknown) = post(&f, &token, None, call("debug_nothing", json!({}))).await;
        assert_eq!(unknown["error"]["code"], INVALID_PARAMS);
    }

    #[tokio::test]
    async fn a_batch_needs_a_version_that_has_them() {
        let f = ProjectFixture::new("alice/demo").await;
        let alice = DebugCaller::User(f.alice.user.clone(), None);
        let ping = |id: Value| json!({ "jsonrpc": "2.0", "id": id, "method": "ping" });
        let initialized = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        let batch = json!([ping(json!(1)), initialized, ping(json!("b")), { "id": 3 }]);
        for version in [None, Some("2025-03-26")] {
            let (status, answers) = post(&f, &alice, version, batch.clone()).await;
            assert_eq!(status, StatusCode::OK);
            let ids: Vec<_> = answers
                .as_array()
                .unwrap()
                .iter()
                .map(|a| &a["id"])
                .collect();
            assert_eq!(ids, [&json!(1), &json!("b"), &Value::Null]);
        }
        for (version, body) in [
            ("2025-06-18", batch),
            ("1999-01-01", ping(json!(1))),
            ("2025-03-26", json!([])),
        ] {
            let (status, body) = post(&f, &alice, Some(version), body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{version}");
            assert_eq!(body["error"]["code"], INVALID_REQUEST);
        }
        let (status, _) = post(&f, &alice, None, json!([initialized])).await;
        assert_eq!(status, StatusCode::ACCEPTED);

        for (wanted, agreed) in [
            ("2025-03-26", "2025-03-26"),
            ("2025-06-18", "2025-06-18"),
            ("2099-01-01", "2025-06-18"),
        ] {
            let params = json!({ "protocolVersion": wanted });
            let body =
                json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": params });
            let (_, body) = post(&f, &alice, None, body).await;
            assert_eq!(body["result"]["protocolVersion"], agreed);
        }
    }
}
