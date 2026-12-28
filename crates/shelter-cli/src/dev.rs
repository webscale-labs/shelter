//! `shl dev` and `shl nix`: Nix with the binary cache and the credentials of a Shelter project.
//!
//! Resolves a local workspace or remote Shelter project, wires the project's signed binary cache
//! (`--extra-substituters` and `--extra-trusted-public-keys`) and the user's `shl` credentials, and
//! launches `nix develop` or `nix run`.
//!
//! Nix needs the credentials twice. `git`, which fetches flakes, gets them as a header for the
//! server's URLs from a Git config file. Downloads (the cache, and inputs pinned by URL) read a
//! `netrc-file`, which starts with the server's entry and goes on with the user's own. Both files
//! are in a private folder that is removed when Nix ends, or when a signal ends `shl`. The
//! environment that Nix passes on to a shell only has their paths.

use std::ffi::OsString;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};

use anyhow::{Context as _, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use jj_cli::cleanup_guard::CleanupGuard;
use jj_cli::cli_util::CommandHelper;
use jj_cli::command_error::{CommandError, user_error, user_error_with_message};
use jj_cli::ui::Ui;
use reqwest::Url;
use shelter_proto::rest::one_line;

use crate::RemoteArg;
use crate::client::Client;
use crate::credentials::{Credential, private_file_options};
use crate::display::{for_stderr, for_stdout, print_json, warn_truncated};
use crate::project::project_client;
use crate::remotes::RemotesFile;
use crate::runtime::{net, set_exit_code};

/// The flake that `nix` runs on.
#[derive(clap::Args, Clone, Debug)]
struct FlakeArgs {
    /// Local flake path (`.`, `.#attr`) or Shelter project (`owner/name[#attr]`, `ALIAS:owner/name`, URL)
    target: Option<String>,
    /// Pin a Shelter project to a revision: a commit or change ID, a bookmark, or a tag
    #[arg(long)]
    rev: Option<String>,
    /// Skip injecting Shelter's project binary cache
    #[arg(long)]
    no_cache: bool,
    #[command(flatten)]
    remote: RemoteArg,
}

#[derive(clap::Args, Clone, Debug)]
pub(crate) struct DevArgs {
    #[command(flatten)]
    flake: FlakeArgs,
    /// Optional command to run inside the devShell (after `--`)
    #[arg(last = true)]
    command: Vec<String>,
}

#[derive(clap::Args, Clone, Debug)]
pub(crate) struct RunArgs {
    #[command(flatten)]
    flake: FlakeArgs,
    /// Arguments passed through to the executed program (after `--`)
    #[arg(last = true)]
    args: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NixSubcommand {
    Develop,
    Run,
}

struct Invocation {
    flake_ref: String,
    /// The URL and the public key of the project's binary cache.
    cache: Option<(String, String)>,
    /// The Shelter server and the user's credentials for it.
    login: Option<(String, Credential)>,
}

/// Splits `target` into `(base, optional_fragment_without_hash)`.
fn split_target_and_attr(target: &str) -> (&str, Option<&str>) {
    match target.split_once('#') {
        Some((base, attr)) if !attr.is_empty() => (base, Some(attr)),
        Some((base, _)) => (base, None),
        None => (target, None),
    }
}

/// Whether `base` refers to a local flake path rather than a remote Shelter project reference.
fn is_local_target(base: &str) -> bool {
    if base.is_empty()
        || base == "."
        || base == ".."
        || base.starts_with("./")
        || base.starts_with("../")
        || base.starts_with('/')
        || base.starts_with("path:")
        || base.starts_with("git+file:")
    {
        return true;
    }
    if base.contains("://") {
        return false;
    }
    Path::new(base).exists()
}

fn remote_flake_ref(
    server: &str,
    project_path: &str,
    rev: Option<&str>,
    attr: Option<&str>,
) -> String {
    let mut reference = format!("git+{server}/{project_path}.git");
    if let Some(rev) = rev {
        reference.push_str("?rev=");
        reference.push_str(rev);
    }
    if let Some(attr) = attr {
        reference.push('#');
        reference.push_str(attr);
    }
    reference
}

fn local_flake_ref(base: &str, attr: Option<&str>) -> String {
    let base = if base.is_empty() { "." } else { base };
    // Nix looks a bare name up in its registry.
    let is_path = base.starts_with(['.', '/']) || base.contains(':');
    let prefix = if is_path { "" } else { "./" };
    match attr {
        Some(attr) => format!("{prefix}{base}#{attr}"),
        None => format!("{prefix}{base}"),
    }
}

fn format_netrc_entry(host: &str, credential: &Credential) -> anyhow::Result<String> {
    let (login, password, contains) = match credential {
        Credential::Bearer { token } => ("token", token, "credential token contains"),
        Credential::Basic { username, password } => {
            (username.as_str(), password, "basic credentials contain")
        }
    };
    if login
        .chars()
        .chain(password.chars())
        .any(char::is_whitespace)
    {
        bail!("{contains} whitespace and cannot be written to a netrc file");
    }
    Ok(format!(
        "machine {host}\n  login {login}\n  password {password}\n"
    ))
}

/// The Git config that sends `credential` with each request to `server`, and to nothing else.
fn format_git_config(server: &str, credential: &Credential) -> anyhow::Result<String> {
    let header = match credential {
        Credential::Bearer { token } => format!("Authorization: Bearer {token}"),
        Credential::Basic { username, password } => format!(
            "Authorization: Basic {}",
            BASE64_STD.encode(format!("{username}:{password}"))
        ),
    };
    if [server, &header]
        .iter()
        .any(|text| text.chars().any(char::is_control))
    {
        bail!("the credentials for {server} contain control characters");
    }
    let quoted = |text: &str| text.replace('\\', r"\\").replace('"', r#"\""#);
    Ok(format!(
        "[http \"{}/\"]\n\textraHeader = \"{}\"\n",
        quoted(server.trim_end_matches('/')),
        quoted(&header)
    ))
}

/// The host whose netrc entry stands for `server`. `None` for a server below a path: an entry
/// covers every path of its host, so others there would get the credentials.
fn netrc_host(server: &str) -> Option<String> {
    let url = Url::parse(server).ok()?;
    (url.path() == "/").then(|| url.host_str().map(str::to_owned))?
}

/// The `netrc-file` that Nix is configured with.
fn configured_netrc() -> PathBuf {
    let shown = Command::new("nix")
        .args(["--extra-experimental-features", "nix-command"])
        .args(["config", "show", "netrc-file"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let shown = shown.ok().filter(|output| output.status.success());
    let shown = shown.and_then(|output| String::from_utf8(output.stdout).ok());
    match shown.as_deref().map(str::trim) {
        Some(path) if path.starts_with('/') => PathBuf::from(path),
        _ => {
            let dir = std::env::var_os("NIX_CONF_DIR").unwrap_or_else(|| "/etc/nix".into());
            Path::new(&dir).join("netrc")
        }
    }
}

/// The files that give Nix the user's credentials, removed with the guard.
struct LoginFiles {
    git_config: PathBuf,
    netrc: Option<PathBuf>,
    _guard: CleanupGuard,
}

impl LoginFiles {
    fn create(ui: &Ui, server: &str, credential: &Credential) -> anyhow::Result<Self> {
        let git_config = format_git_config(server, credential)?;
        let netrc = match netrc_host(server) {
            Some(host) => {
                let entry = format_netrc_entry(&host, credential)?;
                let configured = configured_netrc();
                match fs::read_to_string(&configured) {
                    Ok(rest) => Some(entry + &rest),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(entry),
                    Err(err) => {
                        writeln!(
                            ui.warning_default(),
                            "Downloads from {server} are not signed in, since {} can't be read to \
                             keep its logins: {err}",
                            configured.display()
                        )?;
                        None
                    }
                }
            }
            None => {
                writeln!(
                    ui.warning_default(),
                    "Downloads from {server} are not signed in: a netrc file would give your \
                     credentials to everything on that host."
                )?;
                None
            }
        };
        let mut builder = tempfile::Builder::new();
        builder.prefix("shl-nix-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let dir = builder
            .tempdir()
            .context("failed to create a private folder")?
            .keep();
        let guard = {
            let dir = dir.clone();
            CleanupGuard::new(move || {
                let _ = fs::remove_dir_all(dir);
            })
        };
        let write = |name: &str, text: &str| -> anyhow::Result<PathBuf> {
            let path = dir.join(name);
            let written = private_file_options()
                .open(&path)
                .and_then(|mut file| file.write_all(text.as_bytes()));
            written.with_context(|| format!("failed to write {}", path.display()))?;
            Ok(path)
        };
        Ok(Self {
            git_config: write("gitconfig", &git_config)?,
            netrc: netrc.map(|netrc| write("netrc", &netrc)).transpose()?,
            _guard: guard,
        })
    }

    /// The environment that adds the Git config to whatever configuration `git` already gets.
    fn git_env(&self) -> [(String, OsString); 3] {
        let count = std::env::var("GIT_CONFIG_COUNT").ok();
        let count: u32 = count.and_then(|count| count.parse().ok()).unwrap_or(0);
        [
            (
                "GIT_CONFIG_COUNT".to_owned(),
                (count + 1).to_string().into(),
            ),
            (format!("GIT_CONFIG_KEY_{count}"), "include.path".into()),
            (
                format!("GIT_CONFIG_VALUE_{count}"),
                self.git_config.clone().into(),
            ),
        ]
    }
}

fn build_nix_args(
    subcommand: NixSubcommand,
    invocation: &Invocation,
    netrc: Option<&Path>,
    passthrough: &[String],
) -> Vec<OsString> {
    let (name, separator) = match subcommand {
        NixSubcommand::Develop => ("develop", "--command"),
        NixSubcommand::Run => ("run", "--"),
    };
    let mut args: Vec<OsString> = vec![name.into()];
    if let Some((url, public_key)) = &invocation.cache {
        args.extend(["--extra-substituters".into(), url.into()]);
        args.extend(["--extra-trusted-public-keys".into(), public_key.into()]);
    }
    if let Some(netrc) = netrc {
        args.extend(["--option".into(), "netrc-file".into(), netrc.into()]);
    }
    args.push((&invocation.flake_ref).into());
    if !passthrough.is_empty() {
        args.push(separator.into());
        args.extend(passthrough.iter().map(OsString::from));
    }
    args
}

/// The project of the workspace's Shelter remote. `None` outside a workspace or without a remote,
/// unless the user named one.
async fn workspace_shelter_client(
    ui: &mut Ui,
    command: &CommandHelper,
    remote_name: Option<&str>,
) -> Result<Option<Client>, CommandError> {
    let workspace = match command.workspace_helper_no_snapshot(ui).await {
        Ok(workspace) => workspace,
        Err(_) if remote_name.is_none() => return Ok(None),
        Err(err) => return Err(err),
    };
    match RemotesFile::for_workspace(&workspace)?.resolve(remote_name) {
        Ok((_, entry)) => Ok(Some(entry.client().map_err(user_error)?)),
        Err(_) if remote_name.is_none() => Ok(None),
        Err(err) => Err(user_error(err)),
    }
}

/// The full commit ID of the revision `rev` of the client's project, as Nix wants it.
async fn resolve_rev(client: &Client, rev: &str) -> Result<String, CommandError> {
    let is_commit = |id: &str| id.len() == 40 && id.bytes().all(|b| b.is_ascii_hexdigit());
    if is_commit(rev) {
        return Ok(rev.to_ascii_lowercase());
    }
    let commit = net(client.resolve(rev))
        .await
        .map_err(|err| user_error_with_message(format!("Failed to resolve {rev:?}"), err))?;
    match commit["commit"]["commitId"].as_str() {
        Some(id) if is_commit(id) => Ok(id.to_owned()),
        _ => Err(user_error(format!("The server gave no commit for {rev:?}"))),
    }
}

async fn resolve_invocation(
    ui: &mut Ui,
    command: &CommandHelper,
    flake: &FlakeArgs,
) -> Result<Invocation, CommandError> {
    let (base, attr) = split_target_and_attr(flake.target.as_deref().unwrap_or("."));
    let rev = flake.rev.as_deref().map(str::trim);
    let rev = rev.filter(|rev| !rev.is_empty());
    let (flake_ref, client) = if is_local_target(base) {
        if rev.is_some() {
            return Err(
                user_error("`--rev` needs a Shelter project, not a local flake")
                    .hinted("Run `jj new <revision>` to work on another revision here."),
            );
        }
        let client = workspace_shelter_client(ui, command, flake.remote.name()).await?;
        (local_flake_ref(base, attr), client)
    } else {
        let client = Client::for_reference(base).map_err(user_error)?;
        let rev = match rev {
            Some(rev) => Some(resolve_rev(&client, rev).await?),
            None => None,
        };
        let (server, path) = (client.server(), client.project_path());
        let reference = remote_flake_ref(server, path, rev.as_deref(), attr);
        (reference, Some(client))
    };
    let mut invocation = Invocation {
        flake_ref,
        cache: None,
        login: None,
    };
    let Some(client) = client else {
        return Ok(invocation);
    };
    let credential = client.credential().cloned();
    invocation.login = credential.map(|credential| (client.server().to_owned(), credential));
    if !flake.no_cache {
        match net(client.nix_cache_public_key()).await {
            Ok(key) => invocation.cache = Some((client.nix_cache_url(), key)),
            Err(err) => writeln!(
                ui.warning_default(),
                "Could not fetch Shelter binary cache key (continuing without project cache): {err:#}"
            )?,
        }
    }
    Ok(invocation)
}

/// Runs `child`, which shares the terminal, to its end. Ctrl-C and Ctrl-\\ are for the child:
/// `shl` ignores them meanwhile, since a REPL or a shell goes on after one.
fn wait_for(mut command: Command) -> std::io::Result<ExitStatus> {
    let mut child = command.spawn()?;
    #[cfg(unix)]
    let restore = {
        // After the spawn, since a child inherits what its parent ignores.
        // SAFETY: `signal` with `SIG_IGN` installs no handler.
        let ignore = |signal| (signal, unsafe { libc::signal(signal, libc::SIG_IGN) });
        [ignore(libc::SIGINT), ignore(libc::SIGQUIT)]
    };
    let status = child.wait();
    #[cfg(unix)]
    for (signal, handler) in restore {
        // SAFETY: `handler` is what `signal` gave for the same signal.
        unsafe { libc::signal(signal, handler) };
    }
    status
}

/// The exit code of `status` as a shell gives it.
fn shell_code(status: ExitStatus) -> u8 {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return u8::try_from(128 + signal).unwrap_or(1);
    }
    let code = status.code().and_then(|code| u8::try_from(code).ok());
    code.unwrap_or(1)
}

async fn run_nix(
    ui: &mut Ui,
    command: &CommandHelper,
    subcommand: NixSubcommand,
    flake: &FlakeArgs,
    passthrough: &[String],
) -> Result<(), CommandError> {
    let invocation = resolve_invocation(ui, command, flake).await?;
    let login = match &invocation.login {
        Some((server, credential)) => {
            let files = LoginFiles::create(ui, server, credential);
            Some(files.map_err(|err| {
                user_error_with_message("Failed to hand your credentials to Nix", err)
            })?)
        }
        None => None,
    };
    if let Some((url, _)) = &invocation.cache {
        writeln!(
            ui.status(),
            "Offering Nix the project's binary cache: {url}"
        )?;
    }

    let netrc = login.as_ref().and_then(|login| login.netrc.as_deref());
    let mut nix = Command::new("nix");
    nix.args(build_nix_args(subcommand, &invocation, netrc, passthrough));
    if let Some(login) = &login {
        nix.envs(login.git_env());
    }
    let status = wait_for(nix).map_err(|err| {
        user_error_with_message(
            "Failed to execute `nix` (is Nix installed and on PATH?)",
            err,
        )
    })?;
    // Nix, or the command that it ran, has said what is wrong.
    set_exit_code(shell_code(status));
    Ok(())
}

#[derive(clap::Args, Clone, Debug)]
pub(crate) struct EvalArgs {
    /// Flake attribute path to inspect (e.g. `nixosConfigurations.prod.config.services.nginx`)
    attr_path: String,
    /// Revision to inspect (defaults to `trunk()`)
    #[arg(short = 'r', long = "rev")]
    rev: Option<String>,
    /// Project reference (URL, `ALIAS:owner/name`, or `owner/name`; defaults to `$SHELTER_PROJECT`,
    /// else the current repo's remote)
    #[arg(long = "project", conflicts_with = "remote")]
    project: Option<String>,
    /// Emit raw JSON metadata wrapper instead of just the evaluated value JSON
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    remote: RemoteArg,
}

#[derive(clap::Subcommand, Clone, Debug)]
pub(crate) enum NixCommand {
    /// Enter a project's Nix devShell with Shelter's binary cache and scoped netrc wired in
    #[command(visible_alias = "dev")]
    Develop(DevArgs),
    /// Run a project's Nix app or package with Shelter's binary cache and scoped netrc wired in
    Run(RunArgs),
    /// Evaluate a single flake attribute strictly offline on the Shelter server
    Eval(EvalArgs),
}

pub(crate) async fn cmd_nix(
    ui: &mut Ui,
    command: &CommandHelper,
    subcommand: NixCommand,
) -> Result<(), CommandError> {
    match subcommand {
        NixCommand::Develop(args) => cmd_dev(ui, command, &args).await,
        NixCommand::Run(args) => {
            run_nix(ui, command, NixSubcommand::Run, &args.flake, &args.args).await
        }
        NixCommand::Eval(args) => cmd_eval(ui, command, &args).await,
    }
}

async fn cmd_eval(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &EvalArgs,
) -> Result<(), CommandError> {
    let client = project_client(ui, command, args.project.as_deref(), &args.remote).await?;
    let payload = serde_json::json!({
        "attrPath": args.attr_path,
        "rev": args.rev,
    });
    let res = net(client.flake_eval(&payload))
        .await
        .map_err(|err| user_error_with_message("Failed to evaluate flake attribute", err))?;

    if args.json {
        return print_json(ui, &res);
    }
    if let Some(diagnostics) = res["diagnostics"].as_str()
        && !diagnostics.trim().is_empty()
    {
        writeln!(ui.stderr(), "{}", for_stderr(diagnostics.trim_end()))?;
    }
    let value = res["valueJson"]
        .as_str()
        .ok_or_else(|| user_error("The server sent no value"))?;
    writeln!(ui.stdout(), "{}", for_stdout(value))?;
    let what = format!("the value of {}", one_line(&args.attr_path));
    warn_truncated(ui, &res, &what)?;
    Ok(())
}

pub(crate) async fn cmd_dev(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &DevArgs,
) -> Result<(), CommandError> {
    run_nix(
        ui,
        command,
        NixSubcommand::Develop,
        &args.flake,
        &args.command,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_targets_and_detects_local_vs_remote() {
        assert_eq!(split_target_and_attr("."), (".", None));
        assert_eq!(split_target_and_attr(".#backend"), (".", Some("backend")));
        assert_eq!(
            split_target_and_attr("alice/app#cli"),
            ("alice/app", Some("cli"))
        );
        assert_eq!(split_target_and_attr("#nightly"), ("", Some("nightly")));

        assert!(is_local_target(""));
        assert!(is_local_target("."));
        assert!(is_local_target("./subdir"));
        assert!(is_local_target("path:/tmp/foo"));
        assert!(!is_local_target("https://shelter.example/alice/app"));
        assert!(!is_local_target("work:alice/app"));
    }

    #[test]
    fn formats_remote_and_local_flake_refs() {
        assert_eq!(
            remote_flake_ref("https://shelter.example", "alice/app", None, None),
            "git+https://shelter.example/alice/app.git"
        );
        assert_eq!(
            remote_flake_ref(
                "https://shelter.example",
                "alice/app",
                Some("deadbeef"),
                Some("cli")
            ),
            "git+https://shelter.example/alice/app.git?rev=deadbeef#cli"
        );
        assert_eq!(local_flake_ref("", Some("backend")), ".#backend");
        assert_eq!(local_flake_ref("./pkg", None), "./pkg");
        assert_eq!(local_flake_ref("backend", Some("x")), "./backend#x");
        assert_eq!(local_flake_ref("path:/tmp/x", None), "path:/tmp/x");
    }

    #[test]
    fn a_netrc_entry_stands_only_for_a_whole_host() {
        assert_eq!(netrc_host("https://host").as_deref(), Some("host"));
        assert_eq!(netrc_host("http://host:8080").as_deref(), Some("host"));
        assert_eq!(netrc_host("https://host/shelter"), None);
    }

    #[test]
    fn builds_nix_develop_and_nix_run_args_with_cache_and_netrc() {
        let invocation = Invocation {
            flake_ref: "git+https://shelter.example/alice/app.git".to_owned(),
            cache: Some((
                "https://shelter.example/api/v1/projects/alice/app/nix-cache".to_owned(),
                "shelter-cache:AAAA==".to_owned(),
            )),
            login: None,
        };
        let dev_args = build_nix_args(
            NixSubcommand::Develop,
            &invocation,
            Some(Path::new("/tmp/test.netrc")),
            &["cargo".to_owned(), "test".to_owned()],
        );
        assert_eq!(
            dev_args,
            vec![
                "develop",
                "--extra-substituters",
                "https://shelter.example/api/v1/projects/alice/app/nix-cache",
                "--extra-trusted-public-keys",
                "shelter-cache:AAAA==",
                "--option",
                "netrc-file",
                "/tmp/test.netrc",
                "git+https://shelter.example/alice/app.git",
                "--command",
                "cargo",
                "test",
            ]
        );

        let run_args = build_nix_args(
            NixSubcommand::Run,
            &invocation,
            None,
            &["--help".to_owned()],
        );
        assert_eq!(
            run_args,
            vec![
                "run",
                "--extra-substituters",
                "https://shelter.example/api/v1/projects/alice/app/nix-cache",
                "--extra-trusted-public-keys",
                "shelter-cache:AAAA==",
                "git+https://shelter.example/alice/app.git",
                "--",
                "--help",
            ]
        );
    }
}
