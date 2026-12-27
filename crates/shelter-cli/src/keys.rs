//! `shl key`: the SSH signing keys of the caller's Shelter account.
//!
//! The server counts a signed commit as verified when its SSH signature is
//! valid and made by a key registered to an active user. These commands
//! manage the caller's keys over the REST API
//! (`/api/v1/user/signing-keys`). Whoever adds a key signs a challenge of the
//! server with it, for which `shl` runs `ssh-keygen` like jj does.

use std::fs;
use std::io::Write as _;
use std::net::IpAddr;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;

use anyhow::Context as _;
use anyhow::bail;
use itertools::Itertools as _;
use jj_cli::cli_util::CommandHelper;
use jj_cli::command_error::CommandError;
use jj_cli::command_error::user_error;
use jj_cli::ui::Ui;
use jj_lib::config::ConfigGetResultExt as _;
use reqwest::Url;
use shelter_proto::http::SIGNING_KEY_NAMESPACE;
use shelter_proto::http::error_code;
use shelter_proto::rest::AddSigningKey;
use shelter_proto::rest::SigningKey;

use crate::client::Client;
use crate::client::is_server_error;
use crate::display::date;
use crate::display::print_table;
use crate::project::has_workspace;
use crate::remotes::RemotesFile;
use crate::runtime::net;
use crate::servers;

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
    /// Register an SSH key for signing commits
    ///
    /// Without PATH, uses jj's signing key: `signing.key` when
    /// `signing.backend` is `ssh` (a public key, or a path to a key file).
    /// Signs a challenge of the server with the key, through `ssh-keygen`:
    /// it needs the private key in its file or in the SSH agent.
    Add {
        /// A private key file, or a public key file whose private key is
        /// next to it or in the SSH agent
        #[arg(value_hint = clap::ValueHint::FilePath)]
        path: Option<PathBuf>,
        /// A title for the key (default: the key's comment, or its type)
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
            bail!(
                "jj's `signing.backend` is {backend:?}, but Shelter verifies SSH signatures only; {HINT}"
            )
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

fn pub_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".pub");
    PathBuf::from(name)
}

/// The longest title of a key that the server takes.
const MAX_TITLE_CHARS: usize = 100;

/// The title of the key of `spec` that the server gets without `--title`: its
/// comment, or an empty one, which the server fills in.
fn default_title(spec: &KeySpec) -> String {
    let text = match spec {
        KeySpec::Inline(key) => key.clone(),
        KeySpec::File(path) => {
            // A private key file has no readable comment.
            let texts = [path.clone(), pub_path(path)]
                .map(|path| fs::read(path).unwrap_or_default())
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
            let [own, public] = texts;
            if public_key_line(&own).is_some() {
                own
            } else {
                public
            }
        }
    };
    let comment = public_key_line(&text)
        .unwrap_or_default()
        .split_whitespace()
        .skip(2)
        .join(" ");
    comment.chars().take(MAX_TITLE_CHARS).collect()
}

/// Signs `text` with the key of `spec` through `program` (`ssh-keygen`), which
/// finds the private key and asks for its passphrase.
fn sign(program: &str, spec: &KeySpec, text: &str) -> anyhow::Result<String> {
    let mut command = Command::new(program);
    command.args(["-Y", "sign", "-n", SIGNING_KEY_NAMESPACE, "-f"]);
    let mut inline = None;
    match spec {
        KeySpec::File(path) => {
            fs::metadata(path).with_context(|| format!("failed to read {}", path.display()))?;
            command.arg(path);
        }
        KeySpec::Inline(key) => {
            let Some(key) = public_key_line(key) else {
                bail!(
                    "jj's `signing.key` is neither an absolute path nor an OpenSSH public key: \
                     {key:?}"
                );
            };
            let file = inline.insert(tempfile::NamedTempFile::new()?);
            writeln!(file, "{key}")?;
            // The key is in the SSH agent.
            command.arg(file.path()).arg("-U");
        }
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to run {program}"))?;
    let mut stdin = child.stdin.take().context("no input of ssh-keygen")?;
    // If it stopped early, its status says so.
    let _ = stdin.write_all(text.as_bytes());
    drop(stdin);
    let output = child.wait_with_output()?;
    if !output.status.success() {
        bail!("{program} could not sign with the key ({})", output.status);
    }
    Ok(String::from_utf8(output.stdout)?)
}

/// Fails if `challenge` is of another server than the one at `server`: a
/// server could pass on what another one asked, and register the key there for
/// someone else. A server on this machine may go by any name.
fn check_challenge(server: &str, challenge: &str) -> anyhow::Result<()> {
    let ours = Url::parse(server).with_context(|| format!("invalid server URL {server}"))?;
    let host = ours.host_str().unwrap_or_default();
    let local = host == "localhost"
        || host.ends_with(".localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    let named = challenge.split(' ').next().unwrap_or_default();
    let same = Url::parse(named).is_ok_and(|named| named.origin() == ours.origin());
    if local || same {
        return Ok(());
    }
    bail!(
        "the server at {server} says that it is {:?}; add the key under that URL",
        shelter_proto::rest::one_line(named)
    )
}

/// A client for the server that `args` choose.
pub async fn server_client(
    ui: &Ui,
    command: &CommandHelper,
    args: &ServerArgs,
) -> Result<Client, CommandError> {
    let server_url = match (&args.remote, &args.server) {
        (_, Some(server)) => servers::server_url(Some(server)).map_err(user_error)?,
        (Some(remote), None) => {
            let workspace_command = command.workspace_helper_no_snapshot(ui).await?;
            let remotes = RemotesFile::for_workspace(&workspace_command)?;
            remotes.resolve(Some(remote)).map_err(user_error)?.1.server
        }
        (None, None) => {
            let mut from_remote = None;
            if has_workspace(command) {
                let workspace_command = command.workspace_helper_no_snapshot(ui).await?;
                let remotes = RemotesFile::for_workspace(&workspace_command)?;
                if !remotes.remotes.is_empty() {
                    from_remote = Some(remotes.resolve(None).map_err(user_error)?.1.server);
                }
            }
            match from_remote {
                Some(server) => server,
                None => servers::server_url(None).map_err(user_error)?,
            }
        }
    };
    Client::for_server(&server_url).map_err(user_error)
}

fn print_keys(ui: &Ui, keys: &[SigningKey]) -> std::io::Result<()> {
    let rows = keys.iter().map(|key| {
        [
            key.fingerprint.to_string(),
            key.key_type.to_string(),
            key.title.to_string(),
            date(&key.created_at),
        ]
    });
    print_table(ui, ["FINGERPRINT", "TYPE", "TITLE", "ADDED"], rows)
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
                    configured_key(backend.as_deref(), key.as_deref()).map_err(user_error)?
                }
            };
            let program = command
                .settings()
                .get_string("signing.backends.ssh.program")
                .optional()?;
            let client = server_client(ui, command, &server).await?;
            let challenge = net(client.signing_key_challenge())
                .await
                .map_err(user_error)?
                .challenge;
            check_challenge(client.server(), &challenge).map_err(user_error)?;
            let program = program.as_deref().unwrap_or("ssh-keygen");
            let added = AddSigningKey {
                title: title.unwrap_or_else(|| default_title(&spec)),
                signature: sign(program, &spec, &challenge).map_err(user_error)?,
                challenge,
            };
            let key = match net(client.add_signing_key(&added)).await {
                Ok(key) => key,
                Err(err) if is_server_error(&err, error_code::KEY_EXISTS) => {
                    return Err(user_error(err).hinted(
                        "A key is registered to one account only. List yours with `shl key list`.",
                    ));
                }
                Err(err) => return Err(user_error(err)),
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
            let client = server_client(ui, command, &server).await?;
            let keys = net(client.signing_keys()).await.map_err(user_error)?;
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
            let client = server_client(ui, command, &server).await?;
            let keys = net(client.signing_keys()).await.map_err(user_error)?;
            let Some(found) = keys
                .iter()
                .find(|candidate| *candidate.id == *key || *candidate.fingerprint == *key)
            else {
                return Err(
                    user_error(format!("No signing key {key:?} on {}", client.server()))
                        .hinted("List your keys with `shl key list`."),
                );
            };
            net(client.remove_signing_key(&found.id))
                .await
                .map_err(user_error)?;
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
        let dir =
            std::env::temp_dir().join(format!("shl-keys-test-{}-{label}", std::process::id()));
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
        let title = |key: &str| default_title(&KeySpec::Inline(key.to_owned()));
        assert_eq!(title(KEY), "alice@laptop");
        assert_eq!(title("ssh-ed25519 AAAAC3"), "");
        assert_eq!(title(&format!("{KEY} {}", "x".repeat(200))).len(), 100);
    }

    #[test]
    fn a_key_file_has_the_title_of_its_public_key() {
        let dir = temp_dir("files");
        let private = dir.join("id_ed25519");
        fs::write(&private, "-----BEGIN OPENSSH PRIVATE KEY-----\n").unwrap();
        let title = |path: &Path| default_title(&KeySpec::File(path.to_owned()));
        assert_eq!(title(&private), "");
        let public = dir.join("id_ed25519.pub");
        fs::write(&public, format!("{KEY}\n")).unwrap();
        assert_eq!(title(&public), "alice@laptop");
        assert_eq!(title(&private), "alice@laptop");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_challenge_names_the_server_it_is_for() {
        let server = "https://shelter.example.com/prefix";
        let of = |origin: &str| format!("{origin} alice 1 00");
        check_challenge(server, &of("https://shelter.example.com")).unwrap();
        check_challenge("http://127.0.0.1:7070", &of("https://shelter.example.com")).unwrap();
        for other in [
            "https://other.example.com",
            "http://shelter.example.com",
            "https://shelter.example.com:8443",
            "",
        ] {
            assert!(check_challenge(server, &of(other)).is_err(), "{other}");
        }
    }
}
