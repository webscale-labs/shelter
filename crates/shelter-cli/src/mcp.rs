//! `shl mcp`: local stdio Model Context Protocol (MCP) server for coding agents
//! (`agent-docs/nix-forge-ux-plan.md` §6.4).
//!
//! Reads newline-delimited JSON-RPC 2.0 messages from stdin, forwards them to Shelter's hosted
//! `/api/v1/mcp` endpoint using the user's configured credentials or `SHELTER_DEBUG_TOKEN`
//! (`--token shld_...`), and writes responses to stdout.
//!
//! Every message is a request of its own that starts at once: a tool that boots a VM takes minutes,
//! in which the client may still ping, call others, or cancel. A cancelled request ends here, and
//! gets no response.

use std::collections::HashMap;
use std::io::{BufRead as _, Write as _};

use futures::StreamExt as _;
use futures::future::{AbortHandle, abortable};
use futures::stream::FuturesUnordered;
use jj_cli::cli_util::CommandHelper;
use jj_cli::command_error::{CommandError, user_error};
use jj_cli::ui::Ui;
use serde_json::{Value, json};

use crate::client::Client;
use crate::remotes::RemotesFile;
use crate::runtime::net;
use crate::servers;

#[derive(clap::Args, Clone, Debug)]
pub(crate) struct McpArgs {
    /// Shelter server alias or URL (defaults to the current repo's remote or default server)
    #[arg(long = "server", env = "SHELTER_SERVER")]
    server: Option<String>,
    /// Optional job-scoped `shld_` debug token or API bearer token
    #[arg(long = "token", env = "SHELTER_DEBUG_TOKEN", hide_env_values = true)]
    token: Option<String>,
}

async fn resolve_server_url(
    ui: &mut Ui,
    command: &CommandHelper,
    explicit: Option<&str>,
) -> Result<String, CommandError> {
    if let Some(s) = explicit {
        return servers::server_url(Some(s)).map_err(user_error);
    }
    if let Ok(ws) = command.workspace_helper_no_snapshot(ui).await
        && let Ok(remotes) = RemotesFile::load(ws.repo_path())
        && let Ok((_, entry)) = remotes.resolve(None)
    {
        return Ok(entry.server);
    }
    servers::server_url(None).map_err(user_error)
}

pub(crate) async fn cmd_mcp(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &McpArgs,
) -> Result<(), CommandError> {
    let server = resolve_server_url(ui, command, args.server.as_deref()).await?;
    let mut client = Client::for_server(&server).map_err(user_error)?;
    if let Some(tok) = args
        .token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        client = client.with_bearer_token(tok.to_owned());
    }

    // A read of stdin blocks, and can't be cancelled.
    let (sender, lines) = tokio::sync::mpsc::channel(32);
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let failed = line.is_err();
            if sender.blocking_send(line).is_err() || failed {
                break;
            }
        }
    });
    net(serve(&client, lines)).await
}

fn respond(response: &Value) -> std::io::Result<()> {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{response}")?;
    out.flush()
}

fn error_response(id: &Value, code: i64, message: String) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// The response to `message`, whose request failed with `err`: an error for every request in it, or
/// `None` if there is none.
fn failure(message: &Value, err: &anyhow::Error) -> Option<Value> {
    let error = |message: &Value| {
        let id = message.get("id")?;
        Some(error_response(id, -32000, format!("{err:#}")))
    };
    match message {
        Value::Array(batch) => {
            let errors: Vec<Value> = batch.iter().filter_map(error).collect();
            (!errors.is_empty()).then_some(Value::Array(errors))
        }
        message => error(message),
    }
}

/// Forwards the messages of `lines`, all at the same time, until there are no more and each one has
/// its response. Runs inside [`net`].
async fn serve(
    client: &Client,
    mut lines: tokio::sync::mpsc::Receiver<std::io::Result<String>>,
) -> Result<(), CommandError> {
    let mut running = FuturesUnordered::new();
    // By request ID, as JSON.
    let mut cancels: HashMap<String, AbortHandle> = HashMap::new();
    let mut open = true;
    while open || !running.is_empty() {
        let line = tokio::select! {
            line = lines.recv(), if open => line,
            Some((id, response)) = running.next() => {
                if let Some(id) = id {
                    cancels.remove(&id);
                }
                if let Ok(Some(response)) = response {
                    respond(&response)?;
                }
                continue;
            }
        };
        let Some(line) = line else {
            open = false;
            continue;
        };
        let line = line.map_err(|err| user_error(format!("Failed reading MCP stdin: {err}")))?;
        if line.trim().is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_str(&line) {
            Ok(message) => message,
            Err(err) => {
                respond(&error_response(
                    &Value::Null,
                    -32700,
                    format!("Parse error: {err}"),
                ))?;
                continue;
            }
        };
        if message["method"] == "notifications/cancelled" {
            if let Some(cancel) = cancels.remove(&message["params"]["requestId"].to_string()) {
                cancel.abort();
            }
            continue;
        }
        let id = message.get("id").map(Value::to_string);
        let (request, cancel) = abortable(async move {
            match client.mcp_post(&message).await {
                Ok(response) => response,
                Err(err) => failure(&message, &err),
            }
        });
        if let Some(id) = &id {
            cancels.insert(id.clone(), cancel);
        }
        running.push(async move { (id, request.await) });
    }
    Ok(())
}
