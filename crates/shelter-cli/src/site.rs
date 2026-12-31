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
pub(crate) enum DataCommand {
    /// Show how much the app stores, and its backups
    Status {
        /// Emit raw JSON output
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        remote: RemoteArg,
    },
    /// Make a backup now
    Backup {
        #[command(flatten)]
        remote: RemoteArg,
    },
    /// Give the app the data of a backup. What it has now becomes a backup, too
    Restore {
        /// Backup ID, as `status` shows it
        backup: String,
        /// Don't try the app on a copy first
        #[arg(long)]
        untried: bool,
        #[command(flatten)]
        remote: RemoteArg,
    },
    /// Download the files in a backup as `.tar.zst`
    Download {
        /// Backup ID, as `status` shows it
        backup: String,
        /// A new file, or `-` for standard output
        file: std::path::PathBuf,
        #[command(flatten)]
        remote: RemoteArg,
    },
}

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
        /// Give the app the data from just before a newer version got it, and not that of today
        #[arg(long)]
        data_before: bool,
        /// Put an app that stores data online without a try on a copy of that
        #[arg(long)]
        untried: bool,
        #[command(flatten)]
        remote: RemoteArg,
    },
    /// Show or change the stored data of the app that is online
    #[command(subcommand)]
    Data(DataCommand),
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
        /// End an app that has been storing its data for longer than 10 minutes. What isn't stored yet is lost
        #[arg(long)]
        force: bool,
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
#[serde(rename_all = "camelCase")]
struct App {
    state: Text,
    /// Why it doesn't start.
    reason: Option<Text>,
    /// What it waits for, or what happens to its data.
    doing: Option<Text>,
    /// Since when it has been storing its data, if that takes very long.
    stores_since: Option<Text>,
}

impl App {
    fn state(&self) -> &str {
        match &*self.state {
            "failed" => "doesn't start",
            state => state,
        }
    }
}

/// The data of the app of production.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Data {
    size_mib: Option<i64>,
    used_bytes: Option<u64>,
    capacity_bytes: Option<u64>,
    is_used: bool,
    is_elsewhere: bool,
    backups: Vec<Backup>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Backup {
    id: Text,
    kind: Text,
    commit: Option<Text>,
    created_at: Text,
    is_stored: bool,
    error: Option<Text>,
    tested_at: Option<Text>,
    test_error: Option<Text>,
    expires_at: Option<Text>,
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
        if let Some(doing) = &app.doing {
            writeln!(ui.stdout(), "{}", for_stdout(doing))?;
        }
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

fn print_data(ui: &mut Ui, data: Value) -> Result<(), CommandError> {
    let data: Data =
        serde_json::from_value(data).map_err(|err| user_error(format!("invalid answer: {err}")))?;
    let mib = |bytes: u64| bytes >> 20;
    let size = match (data.used_bytes, data.capacity_bytes, data.size_mib) {
        (Some(used), Some(size), _) => format!("{} of {} MiB", mib(used), mib(size)),
        (_, _, Some(size)) => format!("{size} MiB"),
        _ => "none".to_owned(),
    };
    let unused = match data.size_mib.is_some() && !data.is_used {
        true => ". The version that is online doesn't use it",
        false => "",
    };
    writeln!(ui.stdout(), "Data: {size}{unused}")?;
    if !data.is_elsewhere {
        writeln!(ui.stdout(), "Its backups are on the server's own disk")?;
    }
    let rows = data.backups.iter().map(|backup| {
        let state = match (&backup.expires_at, &backup.error, backup.is_stored) {
            (Some(at), ..) => format!("goes {}", date(at)),
            (_, Some(_), _) => "not stored".to_owned(),
            (_, _, false) => "being stored".to_owned(),
            _ => match (&backup.tested_at, &backup.test_error) {
                (Some(_), None) => "tested".to_owned(),
                (Some(_), Some(_)) => "test failed".to_owned(),
                _ => "stored".to_owned(),
            },
        };
        [
            for_stdout(&backup.id).to_string(),
            for_stdout(&backup.kind).to_string(),
            state,
            short(backup.commit.as_deref().unwrap_or_default()).to_owned(),
            date(&backup.created_at),
        ]
    });
    print_table(ui, ["BACKUP", "KIND", "STATE", "COMMIT", "DATE"], rows)?;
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
    | SiteCommand::Restart { remote, .. }
    | SiteCommand::Data(
        DataCommand::Status { remote, .. }
        | DataCommand::Backup { remote }
        | DataCommand::Restore { remote, .. }
        | DataCommand::Download { remote, .. },
    )) = &subcommand;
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
        SiteCommand::Rollback {
            deployment,
            data_before,
            untried,
            ..
        } => {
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
            let data = if data_before { "before" } else { "keep" };
            let sites = ask(client.roll_back_site(deployment, data, untried)).await?;
            print_online(ui, sites)?;
        }
        SiteCommand::Data(DataCommand::Status { json, .. }) => {
            let data = ask(client.app_data()).await?;
            match json {
                true => print_json(ui, &data)?,
                false => print_data(ui, data)?,
            }
        }
        SiteCommand::Data(DataCommand::Backup { .. }) => {
            print_data(ui, ask(client.back_up_app_data()).await?)?;
        }
        SiteCommand::Data(DataCommand::Restore {
            backup, untried, ..
        }) => {
            ask(client.restore_app_data(&backup, untried)).await?;
            writeln!(
                ui.status(),
                "The app has the data of that backup. What it had is a backup now, too"
            )?;
        }
        SiteCommand::Data(DataCommand::Download { backup, file, .. }) => {
            if file.as_os_str() == "-" {
                let mut out = std::io::stdout();
                return ask(client.download_app_data(&backup, &mut out)).await;
            }
            let shown = file.display().to_string();
            // Nothing of what someone has goes, and nothing half stays.
            let mut out = std::fs::File::create_new(&file)
                .map_err(|error| user_error(format!("Can't create {shown}: {error}")))?;
            if let Err(error) = ask(client.download_app_data(&backup, &mut out)).await {
                let _ = std::fs::remove_file(&file);
                return Err(error);
            }
            writeln!(ui.status(), "Wrote the files to {}", for_stdout(&shown))?;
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
        SiteCommand::Restart { preview, force, .. } => {
            let sites = ask(client.restart_app(preview, force)).await?;
            if force {
                writeln!(
                    ui.status(),
                    "The app ends now. What it had not stored yet is lost"
                )?;
                return Ok(());
            }
            writeln!(ui.status(), "The app starts again with its next visitor")?;
            let sites: Sites = serde_json::from_value(sites)
                .map_err(|err| user_error(format!("invalid answer: {err}")))?;
            let app = match preview {
                None => sites.production.and_then(|site| site.app),
                Some(number) => (sites.previews.into_iter())
                    .find(|site| site.number == number)
                    .and_then(|site| site.app),
            };
            if app.is_some_and(|app| app.stores_since.is_some()) {
                writeln!(
                    ui.status(),
                    "Before that, it still has to store its data, which has taken longer than 10 minutes. With \
                     --force, it ends now, and what isn't stored yet is lost"
                )?;
            }
        }
    }
    Ok(())
}
