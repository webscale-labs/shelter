//! `shl dev` and `shl run`: zero-config Nix onboarding (`agent-docs/nix-forge-ux-plan.md` §7.4).
//!
//! Resolves a local workspace or remote Shelter project, wires the project's signed binary cache
//! (`--extra-substituters` and `--extra-trusted-public-keys`) plus a temporary `0600` `netrc-file`
//! (deleted on exit) from the user's `shl` credentials, and launches `nix develop` or `nix run`.

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context as _, bail};
use jj_cli::cli_util::CommandHelper;
use jj_cli::command_error::{CommandError, user_error, user_error_with_message};
use jj_cli::ui::Ui;
use reqwest::Url;

use crate::RemoteArg;
use crate::client::{Client, split_project_url};
use crate::credentials::Credential;
use crate::remotes::RemotesFile;
use crate::runtime::net;
use crate::servers;

#[derive(clap::Args, Clone, Debug)]
pub(crate) struct DevArgs {
    /// Local flake path (`.`, `.#attr`) or Shelter project (`owner/name[#attr]`, `ALIAS:owner/name`, URL)
    target: Option<String>,
    /// Pin a remote Shelter flake to a specific commit or rev
    #[arg(long)]
    rev: Option<String>,
    /// Skip injecting Shelter's project binary cache
    #[arg(long)]
    no_cache: bool,
    #[command(flatten)]
    remote: RemoteArg,
    /// Optional command to run inside the devShell (after `--`)
    #[arg(last = true)]
    command: Vec<String>,
}

#[derive(clap::Args, Clone, Debug)]
pub(crate) struct RunArgs {
    /// Local flake path (`.`, `.#attr`) or Shelter project (`owner/name[#attr]`, `ALIAS:owner/name`, URL)
    target: Option<String>,
    /// Pin a remote Shelter flake to a specific commit or rev
    #[arg(long)]
    rev: Option<String>,
    /// Skip injecting Shelter's project binary cache
    #[arg(long)]
    no_cache: bool,
    #[command(flatten)]
    remote: RemoteArg,
    /// Arguments passed through to the executed program (after `--`)
    #[arg(last = true)]
    args: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NixSubcommand {
    Develop,
    Run,
}

impl NixSubcommand {
    fn as_str(self) -> &'static str {
        match self {
            Self::Develop => "develop",
            Self::Run => "run",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ResolvedInvocation {
    flake_ref: String,
    cache_url: Option<String>,
    cache_public_key: Option<String>,
    netrc_host: Option<String>,
    credential: Option<Credential>,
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

fn remote_flake_ref(server: &str, project_path: &str, rev: Option<&str>, attr: Option<&str>) -> String {
    let mut reference = format!(
        "git+{}/{}.git",
        server.trim_end_matches('/'),
        project_path.trim_start_matches('/')
    );
    if let Some(rev) = rev.map(str::trim).filter(|r| !r.is_empty()) {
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
    match attr {
        Some(attr) => format!("{base}#{attr}"),
        None => base.to_owned(),
    }
}

fn format_netrc_entry(host: &str, credential: &Credential) -> anyhow::Result<String> {
    if host.is_empty() || host.chars().any(char::is_whitespace) {
        bail!("invalid host for netrc entry: {host:?}");
    }
    match credential {
        Credential::Bearer { token } => {
            if token.chars().any(char::is_whitespace) {
                bail!("credential token contains whitespace and cannot be written to a netrc file");
            }
            Ok(format!("machine {host}\n  login token\n  password {token}\n"))
        }
        Credential::Basic { username, password } => {
            if username.chars().any(char::is_whitespace)
                || password.chars().any(char::is_whitespace)
            {
                bail!(
                    "basic credentials contain whitespace and cannot be written to a netrc file"
                );
            }
            Ok(format!(
                "machine {host}\n  login {username}\n  password {password}\n"
            ))
        }
    }
}

/// Temporary `0600` netrc file removed automatically when dropped.
struct TempNetrc {
    path: PathBuf,
}

impl TempNetrc {
    fn create(host: &str, credential: &Credential) -> anyhow::Result<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let content = format_netrc_entry(host, credential)?;
        let dir = std::env::temp_dir();
        let pid = std::process::id();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);

        for _ in 0..32 {
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = dir.join(format!("shl-netrc-{pid}-{nanos:x}-{seq}.netrc"));
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                opts.mode(0o600);
            }
            match opts.open(&candidate) {
                Ok(mut file) => {
                    if let Err(err) = file
                        .write_all(content.as_bytes())
                        .and_then(|()| file.flush())
                    {
                        let _ = fs::remove_file(&candidate);
                        return Err(err).context("failed to write temporary netrc file");
                    }
                    return Ok(Self { path: candidate });
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    return Err(err).context("failed to create temporary netrc file");
                }
            }
        }
        bail!("could not allocate a unique temporary netrc file path");
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempNetrc {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn build_nix_args(
    subcommand: NixSubcommand,
    invocation: &ResolvedInvocation,
    netrc_path: Option<&Path>,
    passthrough: &[String],
) -> Vec<String> {
    let mut args = vec![subcommand.as_str().to_owned()];
    if let (Some(cache_url), Some(pubkey)) = (
        invocation.cache_url.as_deref(),
        invocation.cache_public_key.as_deref(),
    ) {
        args.push("--extra-substituters".to_owned());
        args.push(cache_url.to_owned());
        args.push("--extra-trusted-public-keys".to_owned());
        args.push(pubkey.to_owned());
    }
    if let Some(netrc) = netrc_path {
        args.push("--option".to_owned());
        args.push("netrc-file".to_owned());
        args.push(netrc.display().to_string());
    }
    args.push(invocation.flake_ref.clone());
    if !passthrough.is_empty() {
        match subcommand {
            NixSubcommand::Develop => {
                args.push("--command".to_owned());
                args.extend(passthrough.iter().cloned());
            }
            NixSubcommand::Run => {
                args.push("--".to_owned());
                args.extend(passthrough.iter().cloned());
            }
        }
    }
    args
}

async fn workspace_shelter_client(
    ui: &mut Ui,
    command: &CommandHelper,
    remote_name: Option<&str>,
) -> Option<Client> {
    let workspace = command.workspace_helper_no_snapshot(ui).await.ok()?;
    let remotes = RemotesFile::for_workspace(&workspace).ok()?;
    let (_name, entry) = remotes.resolve(remote_name).ok()?;
    Client::new(&entry.server, &entry.path).ok()
}

async fn resolve_invocation(
    ui: &mut Ui,
    command: &CommandHelper,
    target: Option<&str>,
    rev: Option<&str>,
    no_cache: bool,
    remote: &RemoteArg,
) -> Result<ResolvedInvocation, CommandError> {
    let (flake_ref, client) = match target {
        None => {
            let client = workspace_shelter_client(ui, command, remote.name()).await;
            (".".to_owned(), client)
        }
        Some(raw) => {
            let (base, attr) = split_target_and_attr(raw);
            if is_local_target(base) {
                let client = workspace_shelter_client(ui, command, remote.name()).await;
                (local_flake_ref(base, attr), client)
            } else {
                let url = servers::project_url(base).map_err(user_error)?;
                let (server, path) = split_project_url(&url).map_err(user_error)?;
                let client = Client::new(&server, &path).map_err(user_error)?;
                let reference = remote_flake_ref(&server, &path, rev, attr);
                (reference, Some(client))
            }
        }
    };

    let Some(client) = client else {
        return Ok(ResolvedInvocation {
            flake_ref,
            cache_url: None,
            cache_public_key: None,
            netrc_host: None,
            credential: None,
        });
    };

    let netrc_host = Url::parse(client.server())
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned));
    let credential = client.credential().cloned();

    let (cache_url, cache_public_key) = if no_cache {
        (None, None)
    } else {
        match net(client.nix_cache_public_key()).await {
            Ok(pubkey) => (Some(client.nix_cache_url()), Some(pubkey)),
            Err(err) => {
                writeln!(
                    ui.warning_default(),
                    "Could not fetch Shelter binary cache key (continuing without project cache): {err:#}"
                )?;
                (None, None)
            }
        }
    };

    Ok(ResolvedInvocation {
        flake_ref,
        cache_url,
        cache_public_key,
        netrc_host,
        credential,
    })
}

async fn run_nix(
    ui: &mut Ui,
    command: &CommandHelper,
    subcommand: NixSubcommand,
    target: Option<&str>,
    rev: Option<&str>,
    no_cache: bool,
    remote: &RemoteArg,
    passthrough: &[String],
) -> Result<(), CommandError> {
    let invocation = resolve_invocation(ui, command, target, rev, no_cache, remote).await?;
    let temp_netrc = match (
        invocation.netrc_host.as_deref(),
        invocation.credential.as_ref(),
    ) {
        (Some(host), Some(cred)) => Some(
            TempNetrc::create(host, cred)
                .map_err(|err| user_error_with_message("Failed to prepare scoped netrc file", err))?,
        ),
        _ => None,
    };

    if let Some(cache_url) = invocation.cache_url.as_deref() {
        writeln!(ui.status(), "Using Shelter binary cache: {cache_url}")?;
    }

    let args = build_nix_args(
        subcommand,
        &invocation,
        temp_netrc.as_ref().map(TempNetrc::path),
        passthrough,
    );
    let status = Command::new("nix")
        .args(&args)
        .status()
        .map_err(|err| {
            user_error_with_message(
                "Failed to execute `nix` (is Nix installed and on PATH?)",
                err,
            )
        })?;
    drop(temp_netrc);

    if status.success() {
        Ok(())
    } else {
        let code = status
            .code()
            .map(|c| format!("exit code {c}"))
            .unwrap_or_else(|| "terminated by signal".to_owned());
        Err(user_error(format!(
            "`nix {}` failed ({code})",
            subcommand.as_str()
        )))
    }
}

#[derive(clap::Args, Clone, Debug)]
pub(crate) struct EvalArgs {
    /// Flake attribute path to inspect (e.g. `nixosConfigurations.prod.config.services.nginx`)
    attr_path: String,
    /// Revision to inspect (defaults to `trunk()`)
    #[arg(short = 'r', long = "rev")]
    rev: Option<String>,
    /// Project reference (URL, `ALIAS:owner/name`, or `owner/name`; defaults to current repo remote)
    #[arg(long = "project", env = "SHELTER_PROJECT")]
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
        NixCommand::Run(args) => cmd_run(ui, command, &args).await,
        NixCommand::Eval(args) => cmd_eval(ui, command, &args).await,
    }
}

async fn cmd_eval(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &EvalArgs,
) -> Result<(), CommandError> {
    let client = if let Some(ref project_ref) = args.project {
        let url = servers::project_url(project_ref).map_err(user_error)?;
        let (server, path) = split_project_url(&url).map_err(user_error)?;
        Client::new(&server, &path).map_err(user_error)?
    } else {
        let ws = command.workspace_helper_no_snapshot(ui).await?;
        let (_, entry) = RemotesFile::for_workspace(&ws)?
            .resolve(args.remote.name())
            .map_err(user_error)?;
        entry.client().map_err(user_error)?
    };
    let payload = serde_json::json!({
        "attrPath": args.attr_path,
        "rev": args.rev,
    });
    let res = net(client.post_project_json("flake/eval", &payload))
        .await
        .map_err(|err| user_error_with_message("Failed to evaluate flake attribute", err))?;

    if args.json {
        writeln!(
            ui.stdout(),
            "{}",
            serde_json::to_string_pretty(&res).unwrap_or_else(|_| "{}".to_owned())
        )?;
        return Ok(());
    }
    if let Some(val) = res.get("valueJson").and_then(serde_json::Value::as_str) {
        writeln!(ui.stdout(), "{val}")?;
    } else {
        writeln!(
            ui.stdout(),
            "{}",
            serde_json::to_string_pretty(&res).unwrap_or_else(|_| "{}".to_owned())
        )?;
    }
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
        args.target.as_deref(),
        args.rev.as_deref(),
        args.no_cache,
        &args.remote,
        &args.command,
    )
    .await
}

pub(crate) async fn cmd_run(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &RunArgs,
) -> Result<(), CommandError> {
    run_nix(
        ui,
        command,
        NixSubcommand::Run,
        args.target.as_deref(),
        args.rev.as_deref(),
        args.no_cache,
        &args.remote,
        &args.args,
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
        assert_eq!(split_target_and_attr("alice/app#cli"), ("alice/app", Some("cli")));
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
            remote_flake_ref("https://shelter.example/", "alice/app", None, None),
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
    }

    #[test]
    fn temp_netrc_has_0600_permissions_and_cleans_up_on_drop() {
        let cred = Credential::Bearer {
            token: "shl_secret_token".to_owned(),
        };
        let path = {
            let netrc = TempNetrc::create("shelter.example", &cred).unwrap();
            let path = netrc.path().to_path_buf();
            let body = fs::read_to_string(&path).unwrap();
            assert!(body.contains("machine shelter.example"));
            assert!(body.contains("login token"));
            assert!(body.contains("password shl_secret_token"));
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600);
            }
            path
        };
        assert!(!path.exists(), "temp netrc should be removed on drop");
    }

    #[test]
    fn builds_nix_develop_and_nix_run_args_with_cache_and_netrc() {
        let invocation = ResolvedInvocation {
            flake_ref: "git+https://shelter.example/alice/app.git".to_owned(),
            cache_url: Some(
                "https://shelter.example/api/v1/projects/alice/app/nix-cache".to_owned(),
            ),
            cache_public_key: Some("shelter-cache:AAAA==".to_owned()),
            netrc_host: Some("shelter.example".to_owned()),
            credential: None,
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
