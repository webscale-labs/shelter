//! `shl mcp`: local stdio Model Context Protocol (MCP) server for coding agents
//! (`agent-docs/nix-forge-ux-plan.md` §6.4).
//!
//! Reads newline-delimited JSON-RPC 2.0 messages from stdin, forwards them to Shelter's hosted
//! `/api/v1/mcp` endpoint using the user's configured credentials or `SHELTER_DEBUG_TOKEN`
//! (`--token shld_...`), and writes responses to stdout.

use std::io::{BufRead as _, Write as _};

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

    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut out = stdout.lock();

    for line in stdin.lock().lines() {
        let line = line.map_err(|err| user_error(format!("Failed reading MCP stdin: {err}")))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                let err_resp = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": format!("Parse error: {err}") }
                });
                writeln!(out, "{err_resp}")?;
                out.flush()?;
                continue;
            }
        };
        let id = req.get("id").cloned();
        match net(client.mcp_post(&req)).await {
            Ok(Some(resp)) => {
                writeln!(out, "{resp}")?;
                out.flush()?;
            }
            Ok(None) => {
                // Notification; no response emitted.
            }
            Err(err) => {
                if id.is_some() {
                    let err_resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32000, "message": format!("{err:#}") }
                    });
                    writeln!(out, "{err_resp}")?;
                    out.flush()?;
                }
            }
        }
    }
    Ok(())
}
