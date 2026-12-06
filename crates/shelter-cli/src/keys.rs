//! `shl key`: the SSH signing keys of the caller's Shelter account.
//!
//! The server counts a signed commit as verified when its SSH signature is
//! valid and made by a key registered to an active user. These commands
//! manage the caller's keys over the REST API
//! (`/api/v1/user/signing-keys`).

use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context as _;
use anyhow::bail;
use jj_cli::cli_util::CommandHelper;
use jj_cli::command_error::CommandError;
use jj_cli::command_error::user_error;
use jj_cli::ui::Ui;
use jj_lib::config::ConfigGetResultExt as _;

use crate::client::Client;
use crate::client::SigningKey;
use crate::client::is_server_error;
use crate::project::has_workspace;
use crate::remotes::RemotesFile;
use crate::runtime::net;
use crate::servers::ServersFile;
use crate::user_err;

/// Which server a key command talks to.
#[derive(clap::Args, Clone, Debug)]
pub struct ServerArgs {
    /// The Shelter remote whose server to use (default: the workspace's
    /// default remote, or the default server outside a workspace)
    #[arg(long, conflicts_with = "server")]
    remote: Option<String>,
    /// Server alias or root URL
    #[arg(long)]
    server: Option<String>,
}

#[derive(clap::Subcommand, Clone, Debug)]
pub enum KeyCommand {
    /// Register an SSH public key for signing commits
    ///
    /// Without PATH, uses jj's signing key: `signing.key` when
    /// `signing.backend` is `ssh` (a public key, a path to one, or a path to
    /// a private key whose `.pub` file is read).
    Add {
        /// An OpenSSH public key file, or a private key file next to its
        /// `.pub` file
        #[arg(value_hint = clap::ValueHint::FilePath)]
        path: Option<PathBuf>,
        /// A title for the key (default: the key's comment)
        #[arg(long)]
        title: Option<String>,
        #[command(flatten)]
        server: ServerArgs,
    },
    /// List your signing keys
    List {
        #[command(flatten)]
        server: ServerArgs,
    },
    /// Remove one of your signing keys
    Remove {
        /// The key's ID or fingerprint (`SHA256:…`)
        key: String,
        #[command(flatten)]
        server: ServerArgs,
    },
}

/// Where a key comes from, following jj's rule for `signing.key`: after
/// expanding a leading `~/`, an absolute path names a key file; anything
/// else is the key itself.
#[derive(Debug, PartialEq, Eq)]
enum KeySpec {
    File(PathBuf),
    Inline(String),
}

fn jj_key_spec(value: &str) -> KeySpec {
    let value = value.trim();
    let path = jj_lib::file_util::expand_home_path(value);
    if path.is_absolute() {
        KeySpec::File(path)
    } else {
        KeySpec::Inline(value.to_owned())
    }
}

/// The key of jj's settings `signing.backend` and `signing.key`.
fn configured_key(backend: Option<&str>, key: Option<&str>) -> anyhow::Result<KeySpec> {
    const HINT: &str = "pass the public key file (`shl key add ~/.ssh/id_ed25519.pub`), or \
                        configure jj to sign with it: `jj config set --user signing.backend ssh` \
                        and `jj config set --user signing.key ~/.ssh/id_ed25519.pub`";
    match (backend, key) {
        (Some("ssh"), Some(key)) if !key.trim().is_empty() => Ok(jj_key_spec(key)),
        (Some("ssh"), _) => bail!("jj's `signing.key` is not set; {HINT}"),
        (Some(backend), _) => {
            bail!("jj's `signing.backend` is {backend:?}, but Shelter verifies SSH signatures only; {HINT}")
        }
        (None, _) => bail!("jj's `signing.backend` is not set; {HINT}"),
    }
}

/// Whether `line` is an OpenSSH public key: `<type> <base64> [comment]`.
fn is_public_key(line: &str) -> bool {
    let mut parts = line.split_whitespace();
    let (Some(kind), Some(data)) = (parts.next(), parts.next()) else {
        return false;
    };
    (kind.starts_with("ssh-") || kind.starts_with("ecdsa-sha2-") || kind.starts_with("sk-"))
        && data.starts_with("AAAA")
}

/// The first line of `text` that is an OpenSSH public key.
fn public_key_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| is_public_key(line))
}

/// `<path>.pub`.
fn pub_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".pub");
    PathBuf::from(name)
}

/// Reads the public key in `path`; when `path` holds no public key (a
/// private key), reads `<path>.pub`.
fn read_public_key(path: &Path) -> anyhow::Result<String> {
    let bytes = fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
    if let Some(line) = public_key_line(&String::from_utf8_lossy(&bytes)) {
        return Ok(line.to_owned());
    }
    let public = pub_path(path);
    let text = fs::read_to_string(&public).with_context(|| {
        format!(
            "{} is not an OpenSSH public key, and its public key {} can't be read",
            path.display(),
            public.display()
        )
    })?;
    public_key_line(&text)
        .map(str::to_owned)
        .with_context(|| format!("{} holds no OpenSSH public key", public.display()))
}

fn load_key(spec: KeySpec) -> anyhow::Result<String> {
    match spec {
        KeySpec::File(path) => read_public_key(&path),
        KeySpec::Inline(key) => match public_key_line(&key) {
            Some(line) => Ok(line.to_owned()),
            None => bail!(
                "jj's `signing.key` is neither an absolute path nor an OpenSSH public key: {key:?}"
            ),
        },
    }
}

/// The default title: the key's comment, else its type.
fn default_title(public_key: &str) -> String {
    let mut parts = public_key.split_whitespace();
    let kind = parts.next().unwrap_or_default();
    let comment = parts.skip(1).collect::<Vec<_>>().join(" ");
    if comment.is_empty() {
        kind.to_owned()
    } else {
        comment
    }
}

/// The client for the server of `args`.
async fn key_client(
    ui: &Ui,
    command: &CommandHelper,
    args: &ServerArgs,
) -> Result<Client, CommandError> {
    let server_url = match (&args.remote, &args.server) {
        (_, Some(server)) => ServersFile::load()
            .and_then(|servers| servers.server_url(Some(server)))
            .map_err(user_err)?,
        (Some(remote), None) => {
            let workspace_command = command.workspace_helper_no_snapshot(ui).await?;
            let remotes = RemotesFile::load(workspace_command.repo_path()).map_err(user_err)?;
            remotes.resolve(Some(remote)).map_err(user_err)?.1.server
        }
        (None, None) => {
            let mut from_remote = None;
            if has_workspace(command) {
                let workspace_command = command.workspace_helper_no_snapshot(ui).await?;
                let remotes = RemotesFile::load(workspace_command.repo_path()).map_err(user_err)?;
                if !remotes.remotes.is_empty() {
                    from_remote = Some(remotes.resolve(None).map_err(user_err)?.1.server);
                }
            }
            match from_remote {
                Some(server) => server,
                None => ServersFile::load()
                    .and_then(|servers| servers.server_url(None))
                    .map_err(user_err)?,
            }
        }
    };
    Client::for_server(&server_url).map_err(user_err)
}

/// The date of an RFC 3339 time, or the time as given.
fn added_date(created_at: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(created_at)
        .map(|time| time.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|_| created_at.to_owned())
}

fn print_keys(ui: &Ui, keys: &[SigningKey]) -> std::io::Result<()> {
    let rows: Vec<[String; 4]> = keys
        .iter()
        .map(|key| {
            [
                key.fingerprint.clone(),
                key.key_type.clone(),
                key.title.clone(),
                added_date(&key.created_at),
            ]
        })
        .collect();
    let header = ["FINGERPRINT", "TYPE", "TITLE", "ADDED"].map(str::to_owned);
    let mut widths = [0; 4];
    for row in std::iter::once(&header).chain(&rows) {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let mut stdout = ui.stdout();
    for row in std::iter::once(&header).chain(&rows) {
        let line = row
            .iter()
            .zip(widths)
            .map(|(cell, width)| format!("{cell:width$}"))
            .collect::<Vec<_>>()
            .join("  ");
        writeln!(stdout, "{}", line.trim_end())?;
    }
    Ok(())
}

pub async fn cmd_key(
    ui: &mut Ui,
    command: &CommandHelper,
    subcommand: KeyCommand,
) -> Result<(), CommandError> {
    match subcommand {
        KeyCommand::Add {
            path,
            title,
            server,
        } => {
            let spec = match path {
                Some(path) => KeySpec::File(command.cwd().join(path)),
                None => {
                    let settings = command.settings();
                    let backend = settings.get_string("signing.backend").optional()?;
                    let key = settings.get_string("signing.key").optional()?;
                    configured_key(backend.as_deref(), key.as_deref()).map_err(user_err)?
                }
            };
            let public_key = load_key(spec).map_err(user_err)?;
            let title = title.unwrap_or_else(|| default_title(&public_key));
            let client = key_client(ui, command, &server).await?;
            let key = match net(client.add_signing_key(&title, &public_key)).await {
                Ok(key) => key,
                Err(err) if is_server_error(&err, "key_exists") => {
                    return Err(user_err(err).hinted(
                        "A key is registered to one account only. List yours with `shl key list`.",
                    ));
                }
                Err(err) => return Err(user_err(err)),
            };
            writeln!(
                ui.status(),
                "Added signing key {} ({}) \"{}\" on {}",
                key.fingerprint,
                key.key_type,
                key.title,
                client.server()
            )?;
        }
        KeyCommand::List { server } => {
            let client = key_client(ui, command, &server).await?;
            let keys = net(client.signing_keys()).await.map_err(user_err)?;
            if keys.is_empty() {
                writeln!(ui.status(), "No signing keys on {}", client.server())?;
                writeln!(
                    ui.hint_default(),
                    "Add one with `shl key add` (jj's signing key) or `shl key add <file.pub>`."
                )?;
            } else {
                print_keys(ui, &keys)?;
            }
        }
        KeyCommand::Remove { key, server } => {
            let client = key_client(ui, command, &server).await?;
            let keys = net(client.signing_keys()).await.map_err(user_err)?;
            let Some(found) = keys
                .iter()
                .find(|candidate| candidate.id == key || candidate.fingerprint == key)
            else {
                return Err(user_error(format!(
                    "No signing key {key:?} on {}",
                    client.server()
                ))
                .hinted("List your keys with `shl key list`."));
            };
            net(client.remove_signing_key(&found.id))
                .await
                .map_err(user_err)?;
            writeln!(
                ui.status(),
                "Removed signing key {} \"{}\"",
                found.fingerprint,
                found.title
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOmc5Bl0Wy2Ty0hiqI1n5MaUgP2ZZbS0cAquJ0F1k4Vd alice@laptop";

    /// A fresh directory under the system temporary directory.
    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "shl-keys-test-{}-{label}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn signing_key_follows_jj_rules() {
        let absolute = std::env::temp_dir().join("id_ed25519.pub");
        assert_eq!(
            jj_key_spec(absolute.to_str().unwrap()),
            KeySpec::File(absolute.clone())
        );
        assert_eq!(jj_key_spec(KEY), KeySpec::Inline(KEY.to_owned()));
        if let Some(home) = dirs::home_dir() {
            assert_eq!(
                jj_key_spec("~/.ssh/id_ed25519.pub"),
                KeySpec::File(home.join(".ssh/id_ed25519.pub"))
            );
        }
        assert_eq!(
            configured_key(Some("ssh"), Some(KEY)).unwrap(),
            KeySpec::Inline(KEY.to_owned())
        );
        assert!(configured_key(Some("ssh"), None).is_err());
        assert!(configured_key(Some("gpg"), Some("ABCDEF")).is_err());
        assert!(configured_key(None, Some(KEY)).is_err());
    }

    #[test]
    fn recognizes_public_keys() {
        assert!(is_public_key(KEY));
        assert!(is_public_key("ecdsa-sha2-nistp256 AAAAE2Vj"));
        assert!(is_public_key("sk-ssh-ed25519@openssh.com AAAAGnNr"));
        assert!(!is_public_key("-----BEGIN OPENSSH PRIVATE KEY-----"));
        assert!(!is_public_key("ssh-ed25519"));
        assert!(!is_public_key("ABCDEF0123456789"));
        assert_eq!(load_key(KeySpec::Inline(KEY.to_owned())).unwrap(), KEY);
        assert!(load_key(KeySpec::Inline("id_ed25519.pub".to_owned())).is_err());
        assert_eq!(default_title(KEY), "alice@laptop");
        assert_eq!(default_title("ssh-ed25519 AAAAC3"), "ssh-ed25519");
    }

    #[test]
    fn reads_public_key_files_and_private_key_neighbors() {
        let dir = temp_dir("files");
        let public = dir.join("id_ed25519.pub");
        fs::write(&public, format!("{KEY}\n")).unwrap();
        assert_eq!(read_public_key(&public).unwrap(), KEY);

        // A private key path reads `<path>.pub`.
        let private = dir.join("id_ed25519");
        fs::write(
            &private,
            "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAA\n-----END OPENSSH PRIVATE KEY-----\n",
        )
        .unwrap();
        assert_eq!(read_public_key(&private).unwrap(), KEY);
        assert_eq!(load_key(KeySpec::File(private)).unwrap(), KEY);

        // A private key without its public key fails.
        let lonely = dir.join("id_lonely");
        fs::write(&lonely, "-----BEGIN OPENSSH PRIVATE KEY-----\n").unwrap();
        let err = read_public_key(&lonely).unwrap_err().to_string();
        assert!(err.contains("id_lonely.pub"), "{err}");
        assert!(read_public_key(&dir.join("missing.pub")).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }
}
