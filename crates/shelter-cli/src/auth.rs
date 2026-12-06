//! `shl auth`: credentials for Shelter servers.

use std::io::BufRead as _;
use std::io::IsTerminal as _;
use std::io::Write as _;
use std::process::Stdio;

use jj_cli::command_error::CommandError;
use jj_cli::command_error::user_error;
use jj_cli::ui::Ui;
use treat_auth::device::Login;
use treat_auth::device::LoginError;

use crate::client;
use crate::client::Client;
use crate::client::strip_controls;
use crate::credentials;
use crate::credentials::Credential;
use crate::runtime::net;
use crate::servers::ServersFile;
use crate::user_err;

/// The device client of `shl` on Shelter servers, and its one scope.
const DEVICE_CLIENT_ID: &str = "shl";
const DEVICE_SCOPE: &str = "api";

#[derive(clap::Subcommand, Clone, Debug)]
pub enum AuthCommand {
    /// Sign in to a server and store the credential
    ///
    /// By default this signs in through the browser (the device
    /// authorization grant): it shows a code, opens the server's `/device`
    /// page, and stores the API token issued once you approve. With
    /// `--with-token`, the API token is read from stdin instead; with
    /// `--username`, the password for HTTP basic authentication is (for an
    /// authenticating proxy). Credentials are stored for the server's root
    /// URL and apply to every request whose URL starts with it.
    Login {
        /// Server alias or root URL, e.g. https://shelter.example.com
        /// (default: the default server)
        server: Option<String>,
        /// Read an API token from stdin instead of signing in through the
        /// browser
        #[arg(long, conflicts_with = "username")]
        with_token: bool,
        /// Use HTTP basic authentication with this user name (password from
        /// stdin)
        #[arg(long)]
        username: Option<String>,
        /// Don't try to open the verification page in a browser
        #[arg(long, conflicts_with_all = ["with_token", "username"])]
        no_browser: bool,
    },
    /// Check whether the credential for a server works
    ///
    /// Sends an authenticated request and reports whether the server
    /// accepts the credential (from `$SHELTER_TOKEN` or the credentials
    /// file). Fails if it is missing or rejected.
    Status {
        /// Server alias or root URL (default: the default server)
        server: Option<String>,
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

fn server_url(server: Option<&str>) -> Result<String, CommandError> {
    ServersFile::load()
        .and_then(|servers| servers.server_url(server))
        .map_err(user_err)
}

fn login_error(server_url: &str, err: LoginError) -> CommandError {
    let hint = match &err {
        LoginError::Denied | LoginError::Expired => {
            format!("Run `shl auth login {server_url}` to try again.")
        }
        _ => format!(
            "If the server doesn't offer browser sign-in, create an API token in its web UI and \
             run `shl auth login --with-token {server_url}`."
        ),
    };
    user_error(format!("Signing in to {server_url} failed: {err}")).hinted(hint)
}

/// Signs in to `server_url` with the device authorization grant and returns
/// the API token.
async fn device_login(ui: &Ui, server_url: &str, open: bool) -> Result<String, CommandError> {
    let mut login = Login::new(
        &format!("{server_url}/api/device/code"),
        &format!("{server_url}/api/device/token"),
        DEVICE_CLIENT_ID,
    )
    .map_err(|err| login_error(server_url, err))?
    .http_client(client::http_client().map_err(user_err)?);
    let verification = net(login.start([DEVICE_SCOPE]))
        .await
        .map_err(|err| login_error(server_url, err))?;
    let uri = strip_controls(&verification.uri);
    let user_code = strip_controls(&verification.user_code);
    writeln!(
        ui.status(),
        "To sign in, open {uri} and enter the code {user_code}"
    )?;
    if open {
        let target = verification
            .complete_uri
            .as_deref()
            .map(strip_controls)
            .unwrap_or_else(|| uri.clone());
        if let Err(err) = open_browser(&target) {
            writeln!(ui.warning_default(), "Could not open a browser: {err}")?;
        }
    }
    writeln!(
        ui.status(),
        "Waiting for approval (the code expires in {} minutes)...",
        verification.expires_in.as_secs().div_ceil(60)
    )?;
    let token = net(login.finish())
        .await
        .map_err(|err| login_error(server_url, err))?;
    Ok(token.access_token().to_owned())
}

/// Opens `url` (http or https only) in the user's browser without waiting
/// for it.
fn open_browser(url: &str) -> std::io::Result<()> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err(std::io::Error::other(format!("not a web URL: {url}")));
    }
    let mut command = if cfg!(target_os = "macos") {
        std::process::Command::new("open")
    } else if cfg!(windows) {
        let mut command = std::process::Command::new("rundll32");
        command.arg("url.dll,FileProtocolHandler");
        command
    } else {
        std::process::Command::new("xdg-open")
    };
    command
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

pub async fn cmd_auth(ui: &mut Ui, subcommand: AuthCommand) -> Result<(), CommandError> {
    match subcommand {
        AuthCommand::Login {
            server,
            with_token,
            username,
            no_browser,
        } => {
            let server_url = server_url(server.as_deref())?;
            let credential = match username {
                Some(username) => Credential::Basic {
                    password: read_secret(ui, "Password")?,
                    username,
                },
                None if with_token => Credential::Bearer(read_secret(ui, "Token")?),
                None => Credential::Bearer(device_login(ui, &server_url, !no_browser).await?),
            };
            credentials::store(&server_url, credential).map_err(user_err)?;
            writeln!(ui.status(), "Stored credentials for {server_url}")?;
            if credentials::env_token_set() {
                writeln!(
                    ui.warning_default(),
                    "$SHELTER_TOKEN is set and overrides the stored credentials"
                )?;
            }
        }
        AuthCommand::Status { server } => {
            let server_url = server_url(server.as_deref())?;
            let client = Client::for_server(&server_url).map_err(user_err)?;
            let source = if credentials::env_token_set() {
                "$SHELTER_TOKEN"
            } else {
                "the stored credential"
            };
            if !client.has_credential() {
                return Err(user_error(format!("Not signed in to {server_url}"))
                    .hinted(format!("Sign in with `shl auth login {server_url}`.")));
            }
            if net(client.check_auth()).await.map_err(user_err)? {
                writeln!(
                    ui.stdout(),
                    "{server_url}: signed in ({source} is accepted)"
                )?;
            } else {
                return Err(user_error(format!(
                    "{server_url} rejected {source} (HTTP 401)"
                ))
                .hinted(format!("Sign in again with `shl auth login {server_url}`.")));
            }
        }
        AuthCommand::Logout { server } => {
            let server_url = server_url(server.as_deref())?;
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
