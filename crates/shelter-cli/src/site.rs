//! `shl site`: the hosted site of a project, over the REST API (`…/projects/{owner}/{name}/sites`).

use std::io::Write as _;

use jj_cli::cli_util::CommandHelper;
use jj_cli::command_error::{CommandError, user_error};
use jj_cli::ui::Ui;
use serde::Deserialize;
use serde_json::Value;
use shelter_proto::rest::Text;

use crate::RemoteArg;
use crate::display::{date, for_stdout, print_json, print_table};
use crate::project::project_client;
use crate::runtime::ask;

#[derive(clap::Subcommand, Clone, Debug)]
pub(crate) enum SiteCommand {
    /// Show the address of the site and its deployments, and the previews of proposals
    Status {
        /// Emit raw JSON output
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        remote: RemoteArg,
    },
    /// Put an earlier deployment online, until a push changes the site
    Rollback {
        /// Deployment ID, as `status` shows it (default: the one before the one that is online)
        deployment: Option<i64>,
        #[command(flatten)]
        remote: RemoteArg,
    },
    /// Build the site of trunk again and put it online
    Deploy {
        #[command(flatten)]
        remote: RemoteArg,
    },
    /// Print the newest output of the app that is online
    Log {
        /// Deployment ID, as `status` shows it (default: the one that is online)
        #[arg(conflicts_with = "preview")]
        deployment: Option<i64>,
        /// Number of a proposal, for the app of its preview
        #[arg(long, value_name = "PROPOSAL")]
        preview: Option<i64>,
        #[command(flatten)]
        remote: RemoteArg,
    },
    /// Stop the app that is online, so that its next visitor starts it again
    Restart {
        /// Number of a proposal, for the app of its preview
        #[arg(long, value_name = "PROPOSAL")]
        preview: Option<i64>,
        #[command(flatten)]
        remote: RemoteArg,
    },
}

#[derive(Deserialize)]
struct Sites {
    production: Option<Production>,
    previews: Vec<Preview>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Preview {
    /// Of the proposal.
    number: i64,
    url: Option<Text>,
    /// Of what is online.
    commit_id: Option<Text>,
    app: Option<App>,
    /// What became of the head of the proposal, if that isn't online.
    next: Option<Text>,
}

/// The app that is online.
#[derive(Deserialize)]
struct App {
    state: Text,
    /// Why it doesn't start.
    reason: Option<Text>,
}

impl App {
    fn state(&self) -> &str {
        match &*self.state {
            "failed" => "doesn't start",
            state => state,
        }
    }
}

#[derive(Deserialize)]
struct Production {
    url: Text,
    /// Why no job can build it.
    problem: Option<Text>,
    app: Option<App>,
    /// Newest first.
    deployments: Vec<Deployment>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Deployment {
    id: i64,
    commit_id: Text,
    state: Text,
    active: bool,
    reason: Option<Text>,
    created_at: Text,
}

fn parse(sites: Value) -> Result<Sites, CommandError> {
    serde_json::from_value(sites)
        .map_err(|err| user_error(format!("The server sent malformed sites: {err}")))
}

fn no_site() -> CommandError {
    user_error("This project has no site")
}

fn production(sites: Value) -> Result<Production, CommandError> {
    parse(sites)?.production.ok_or_else(no_site)
}

fn print_production(ui: &mut Ui, site: &Production) -> Result<(), CommandError> {
    writeln!(ui.stdout(), "{}", for_stdout(&site.url))?;
    if let Some(problem) = &site.problem {
        writeln!(ui.stdout(), "{}", for_stdout(problem))?;
    }
    if let Some(app) = &site.app {
        writeln!(ui.stdout(), "App: {}", for_stdout(app.state()))?;
        if let Some(reason) = &app.reason {
            writeln!(ui.stdout(), "{}", for_stdout(reason))?;
        }
    }
    let rows = site.deployments.iter().map(|deployment| {
        let state = if deployment.active {
            "online"
        } else {
            &deployment.state
        };
        [
            deployment.id.to_string(),
            state.to_owned(),
            short(&deployment.commit_id).to_owned(),
            date(&deployment.created_at),
        ]
    });
    print_table(ui, ["ID", "STATE", "COMMIT", "DATE"], rows)?;
    for deployment in &site.deployments {
        if let Some(reason) = &deployment.reason {
            writeln!(ui.stdout(), "{}: {}", deployment.id, for_stdout(reason))?;
        }
    }
    Ok(())
}

fn print_previews(ui: &mut Ui, previews: &[Preview]) -> Result<(), CommandError> {
    let rows = previews.iter().map(|preview| {
        let state = [
            preview.url.as_ref().map(|_| "online"),
            preview.app.as_ref().map(App::state),
            preview.next.as_deref(),
        ];
        [
            format!("#{}", preview.number),
            state.into_iter().flatten().collect::<Vec<_>>().join(", "),
            short(preview.commit_id.as_deref().unwrap_or_default()).to_owned(),
            for_stdout(preview.url.as_deref().unwrap_or_default()).to_string(),
        ]
    });
    print_table(ui, ["PROPOSAL", "STATE", "COMMIT", "PREVIEW"], rows)?;
    Ok(())
}

/// Says which deployment of `sites` is online.
fn print_online(ui: &Ui, sites: Value) -> Result<(), CommandError> {
    let site = production(sites)?;
    if let Some(online) = site.deployments.iter().find(|deployment| deployment.active) {
        writeln!(
            ui.status(),
            "{} shows deployment {} of commit {}",
            site.url,
            online.id,
            short(&online.commit_id)
        )?;
    }
    Ok(())
}

fn short(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

pub(crate) async fn cmd_site(
    ui: &mut Ui,
    command: &CommandHelper,
    subcommand: SiteCommand,
) -> Result<(), CommandError> {
    let (SiteCommand::Status { remote, .. }
    | SiteCommand::Rollback { remote, .. }
    | SiteCommand::Deploy { remote }
    | SiteCommand::Log { remote, .. }
    | SiteCommand::Restart { remote, .. }) = &subcommand;
    let client = project_client(ui, command, None, remote).await?;
    match subcommand {
        SiteCommand::Status { json, .. } => {
            let sites = ask(client.sites()).await?;
            if json {
                return print_json(ui, &sites);
            }
            let sites = parse(sites)?;
            if sites.production.is_none() && sites.previews.is_empty() {
                return Err(no_site());
            }
            if let Some(site) = &sites.production {
                print_production(ui, site)?;
            }
            if !sites.previews.is_empty() {
                print_previews(ui, &sites.previews)?;
            }
        }
        SiteCommand::Rollback { deployment, .. } => {
            let deployment = match deployment {
                Some(deployment) => deployment,
                None => {
                    let site = production(ask(client.sites()).await?)?;
                    let mut older = (site.deployments.iter())
                        .skip_while(|deployment| !deployment.active)
                        .skip(1);
                    older
                        .find(|deployment| &*deployment.state == "ready")
                        .ok_or_else(|| user_error("There is no earlier deployment"))?
                        .id
                }
            };
            print_online(ui, ask(client.roll_back_site(deployment)).await?)?;
        }
        SiteCommand::Deploy { .. } => {
            ask(client.deploy_site()).await?;
            writeln!(
                ui.status(),
                "Started the checks of trunk, which build the site"
            )?;
        }
        SiteCommand::Log {
            deployment,
            preview,
            ..
        } => {
            let log = ask(client.app_log(preview, deployment)).await?;
            if log.is_empty() {
                writeln!(
                    ui.status(),
                    "Nobody has opened the app since the server started"
                )?;
            }
            write!(ui.stdout(), "{}", for_stdout(&log))?;
        }
        SiteCommand::Restart { preview, .. } => {
            ask(client.restart_app(preview)).await?;
            writeln!(ui.status(), "The app starts again with its next visitor")?;
        }
    }
    Ok(())
}
