//! `shl auth`: credentials for Shelter servers.

use std::io::BufRead as _;
use std::io::IsTerminal as _;
use std::io::Write as _;

use jj_cli::command_error::CommandError;
use jj_cli::command_error::user_error;
use jj_cli::ui::Ui;

use crate::credentials;
use crate::credentials::Credential;
use crate::servers::ServersFile;
use crate::user_err;

#[derive(clap::Subcommand, Clone, Debug)]
pub enum AuthCommand {
    /// Store credentials for a server
    ///
    /// The secret is read from stdin: a bearer token, or the password when
    /// `--username` is given (HTTP basic authentication). Credentials are
    /// stored for the server's root URL and apply to every request whose URL
    /// starts with it.
    Login {
        /// Server alias or root URL, e.g. https://shelter.example.com
        /// (default: the default server)
        server: Option<String>,
        /// Use HTTP basic authentication with this user name
        #[arg(long)]
        username: Option<String>,
    },
    /// Remove the stored credentials of a server
    Logout {
        /// Server alias or root URL (default: the default server)
        server: Option<String>,
    },
    /// List servers with stored credentials
    List,
}

/// Reads the secret: prompts without echo on a terminal, otherwise reads
/// one line from stdin.
fn read_secret(ui: &Ui, prompt: &str) -> Result<String, CommandError> {
    let secret = if std::io::stdin().is_terminal() && ui.can_prompt() {
        ui.prompt_password(prompt)?
    } else {
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        line.trim_end_matches(['\r', '\n']).to_owned()
    };
    if secret.is_empty() {
        return Err(user_error("No secret given on stdin"));
    }
    Ok(secret)
}

pub fn cmd_auth(ui: &mut Ui, subcommand: AuthCommand) -> Result<(), CommandError> {
    match subcommand {
        AuthCommand::Login { server, username } => {
            let server_url = ServersFile::load()
                .and_then(|servers| servers.server_url(server.as_deref()))
                .map_err(user_err)?;
            let credential = match username {
                Some(username) => Credential::Basic {
                    password: read_secret(ui, "Password")?,
                    username,
                },
                None => Credential::Bearer(read_secret(ui, "Token")?),
            };
            credentials::store(&server_url, credential).map_err(user_err)?;
            writeln!(ui.status(), "Stored credentials for {server_url}")?;
        }
        AuthCommand::Logout { server } => {
            let server_url = ServersFile::load()
                .and_then(|servers| servers.server_url(server.as_deref()))
                .map_err(user_err)?;
            if credentials::remove(&server_url).map_err(user_err)? {
                writeln!(ui.status(), "Removed credentials for {server_url}")?;
            } else {
                return Err(user_error(format!(
                    "No credentials stored for {server_url}"
                )));
            }
        }
        AuthCommand::List => {
            let mut stdout = ui.stdout();
            for server in credentials::list().map_err(user_err)? {
                writeln!(stdout, "{server}")?;
            }
        }
    }
    Ok(())
}
