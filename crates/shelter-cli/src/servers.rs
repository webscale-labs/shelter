//! Server aliases, project references and the `shl server` commands.
//!
//! Aliases live in `$SHELTER_SERVERS` or `<config dir>/shelter/servers.toml`:
//!
//! ```toml
//! default = "work"
//!
//! [servers.work]
//! url = "https://shelter.example.com"
//! ```
//!
//! A project reference names a project on a server:
//!
//! - a URL (contains `://`), e.g. `https://shelter.example.com/alice/project`;
//! - `ALIAS:PATH`, the project `PATH` on the server `ALIAS`;
//! - `owner/name`, a project on the default server.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::Path;

use anyhow::Context as _;
use anyhow::bail;
use jj_cli::command_error::CommandError;
use jj_cli::ui::Ui;
use serde::Deserialize;
use serde::Serialize;
use shelter_proto::http::is_valid_project_path;
use shelter_proto::http::is_valid_project_segment;

use crate::client::normalize_server_url;
use crate::credentials::config_path;
use crate::remotes::is_valid_remote_name;
use crate::remotes::write_atomic;
use crate::user_err;

const FILE_ENV: &str = "SHELTER_SERVERS";

const NO_DEFAULT_HINT: &str = "use a full URL or add a server with `shl server add <name> <url>`";

#[derive(Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ServersFile {
    /// Alias of the default server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(default)]
    pub servers: BTreeMap<String, ServerEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ServerEntry {
    /// Server root URL, without a trailing slash.
    pub url: String,
}

/// What `shl project list` lists: the projects on `server` of `owner`
/// (empty: all), or those under a URL that still needs discovery.
#[derive(Debug, PartialEq, Eq)]
pub enum ListScope {
    Server { server: String, owner: String },
    Url(String),
}

impl ServersFile {
    pub fn load_from(path: &Path) -> anyhow::Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                toml::from_str(&text).with_context(|| format!("failed to parse {}", path.display()))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err).with_context(|| format!("failed to read {}", path.display())),
        }
    }

    pub fn save_to(&self, path: &Path) -> anyhow::Result<()> {
        let text = toml::to_string_pretty(self)?;
        write_atomic(path, text.as_bytes())
    }

    /// Loads the user's servers file.
    pub fn load() -> anyhow::Result<Self> {
        Self::load_from(&config_path(FILE_ENV, "servers.toml")?)
    }

    pub fn save(&self) -> anyhow::Result<()> {
        self.save_to(&config_path(FILE_ENV, "servers.toml")?)
    }

    /// Adds the alias `name` for the server root `url`. The first server
    /// becomes the default. Returns the normalized URL.
    pub fn add(&mut self, name: &str, url: &str, make_default: bool) -> anyhow::Result<String> {
        if !is_valid_remote_name(name) {
            bail!("invalid server name {name:?}");
        }
        if self.servers.contains_key(name) {
            bail!("server {name} already exists");
        }
        let url = normalize_server_url(url)?;
        self.servers
            .insert(name.to_owned(), ServerEntry { url: url.clone() });
        if make_default || self.default.is_none() {
            self.default = Some(name.to_owned());
        }
        Ok(url)
    }

    /// Removes the alias `name`, and the default if it was the default.
    pub fn remove(&mut self, name: &str) -> anyhow::Result<()> {
        if self.servers.remove(name).is_none() {
            bail!("no server named {name:?}");
        }
        if self.default.as_deref() == Some(name) {
            self.default = None;
        }
        Ok(())
    }

    pub fn set_default(&mut self, name: &str) -> anyhow::Result<()> {
        if !self.servers.contains_key(name) {
            bail!("no server named {name:?}");
        }
        self.default = Some(name.to_owned());
        Ok(())
    }

    /// The URL of the server alias `name`.
    pub fn url(&self, name: &str) -> anyhow::Result<&str> {
        match self.servers.get(name) {
            Some(entry) => Ok(&entry.url),
            None => bail!("no server named {name:?}; add it with `shl server add {name} <url>`"),
        }
    }

    /// The URL of the default server, if there is one.
    pub fn default_url(&self) -> anyhow::Result<Option<&str>> {
        self.default
            .as_deref()
            .map(|name| self.url(name))
            .transpose()
    }

    fn require_default_url(&self, what: &str) -> anyhow::Result<&str> {
        self.default_url()?.with_context(|| {
            format!("{what} needs a default server, but none is set; {NO_DEFAULT_HINT}")
        })
    }

    /// Resolves an optional server alias or URL, defaulting to the default
    /// server, to a server root URL.
    pub fn server_url(&self, server: Option<&str>) -> anyhow::Result<String> {
        match server {
            Some(server) if server.contains("://") => normalize_server_url(server),
            Some(name) => Ok(self.url(name)?.to_owned()),
            None => self
                .default_url()?
                .map(str::to_owned)
                .with_context(|| format!("no default server is set; {NO_DEFAULT_HINT}")),
        }
    }

    /// Resolves a project reference to a project URL.
    pub fn project_url(&self, reference: &str) -> anyhow::Result<String> {
        if reference.contains("://") {
            return Ok(reference.to_owned());
        }
        let (server, path) = match reference.split_once(':') {
            Some((alias, path)) => (self.url(alias)?, path),
            None if reference.contains('/') => (
                self.require_default_url(&format!("project {reference}"))?,
                reference,
            ),
            None => bail!(
                "{reference:?} is not a project reference (expected a URL, `ALIAS:owner/name` or \
                 `owner/name`)"
            ),
        };
        if !is_valid_project_path(path) {
            bail!("invalid project path {path:?} (expected `owner/name`)");
        }
        Ok(format!("{server}/{path}"))
    }

    /// Resolves the SCOPE argument of `shl project list`.
    pub fn list_scope(&self, scope: &str) -> anyhow::Result<ListScope> {
        if scope.contains("://") {
            return Ok(ListScope::Url(scope.to_owned()));
        }
        let (server, owner) = match scope.split_once(':') {
            Some((alias, owner)) => (self.url(alias)?, owner),
            None if self.servers.contains_key(scope) => (self.url(scope)?, ""),
            None => (self.require_default_url(&format!("scope {scope}"))?, scope),
        };
        let owner = owner.trim_end_matches('/');
        if !owner.is_empty() && !is_valid_project_segment(owner) {
            bail!("invalid owner {owner:?}");
        }
        Ok(ListScope::Server {
            server: server.to_owned(),
            owner: owner.to_owned(),
        })
    }
}

/// Resolves a project reference using the user's servers file.
pub fn project_url(reference: &str) -> anyhow::Result<String> {
    ServersFile::load()?.project_url(reference)
}

#[derive(clap::Subcommand, Clone, Debug)]
pub enum ServerCommand {
    /// Add a server alias
    ///
    /// The alias can be used in project references (`NAME:owner/project`)
    /// and with `shl auth login`. The first server added becomes the
    /// default, used for references without a server (`owner/project`).
    Add {
        /// Alias of the server
        name: String,
        /// Server root URL, e.g. https://shelter.example.com
        url: String,
        /// Make this the default server
        #[arg(long)]
        default: bool,
    },
    /// Remove a server alias
    Remove { name: String },
    /// List server aliases (`*` marks the default)
    List,
    /// Set the default server
    Default { name: String },
}

pub fn cmd_server(ui: &mut Ui, subcommand: ServerCommand) -> Result<(), CommandError> {
    let mut servers = ServersFile::load().map_err(user_err)?;
    match subcommand {
        ServerCommand::Add { name, url, default } => {
            let url = servers.add(&name, &url, default).map_err(user_err)?;
            servers.save().map_err(user_err)?;
            writeln!(ui.status(), "Added server {name} -> {url}")?;
            if servers.default.as_deref() == Some(name.as_str()) {
                writeln!(ui.status(), "{name} is the default server")?;
            }
            writeln!(
                ui.hint_default(),
                "If the server requires authentication, log in with `shl auth login {name}`."
            )?;
        }
        ServerCommand::Remove { name } => {
            servers.remove(&name).map_err(user_err)?;
            servers.save().map_err(user_err)?;
            writeln!(ui.status(), "Removed server {name}")?;
        }
        ServerCommand::List => {
            let mut stdout = ui.stdout();
            for (name, entry) in &servers.servers {
                let mark = if servers.default.as_deref() == Some(name.as_str()) {
                    '*'
                } else {
                    ' '
                };
                writeln!(stdout, "{mark} {name} {}", entry.url)?;
            }
        }
        ServerCommand::Default { name } => {
            servers.set_default(&name).map_err(user_err)?;
            servers.save().map_err(user_err)?;
            writeln!(ui.status(), "{name} is now the default server")?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn servers() -> ServersFile {
        let mut file = ServersFile::default();
        file.add("work", "https://shelter.example.com/", false)
            .unwrap();
        file.add("home", "http://127.0.0.1:8080/prefix", false)
            .unwrap();
        file
    }

    #[test]
    fn first_server_is_default() {
        let mut file = servers();
        assert_eq!(file.default.as_deref(), Some("work"));
        assert_eq!(file.url("work").unwrap(), "https://shelter.example.com");
        file.add("third", "https://third.example", true).unwrap();
        assert_eq!(file.default.as_deref(), Some("third"));
        file.set_default("home").unwrap();
        assert_eq!(
            file.default_url().unwrap(),
            Some("http://127.0.0.1:8080/prefix")
        );
        assert!(file.set_default("missing").is_err());
        file.remove("home").unwrap();
        assert_eq!(file.default, None);
        assert_eq!(file.default_url().unwrap(), None);
        file.remove("work").unwrap();
        assert!(file.remove("work").is_err());
    }

    #[test]
    fn add_validates() {
        let mut file = servers();
        assert!(file.add("work", "https://other.example", false).is_err());
        assert!(file.add("a/b", "https://other.example", false).is_err());
        assert!(file.add("-x", "https://other.example", false).is_err());
        assert!(
            file.add("x", "https://user:pw@other.example", false)
                .is_err()
        );
        assert!(file.add("x", "https://other.example/?q=1", false).is_err());
        assert!(file.add("x", "ssh://other.example", false).is_err());
        assert!(!file.servers.contains_key("x"));
    }

    #[test]
    fn servers_file_round_trip() {
        let dir = std::env::temp_dir().join(format!("shelter-servers-test-{}", std::process::id()));
        let path = dir.join("servers.toml");
        assert_eq!(
            ServersFile::load_from(&path).unwrap(),
            ServersFile::default()
        );
        let file = servers();
        file.save_to(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("default = \"work\""), "{text}");
        assert!(text.contains("[servers.work]"), "{text}");
        assert!(
            text.contains("url = \"https://shelter.example.com\""),
            "{text}"
        );
        assert_eq!(ServersFile::load_from(&path).unwrap(), file);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn project_references() {
        let file = servers();
        assert_eq!(
            file.project_url("https://elsewhere.example/a/b").unwrap(),
            "https://elsewhere.example/a/b"
        );
        assert_eq!(
            file.project_url("home:alice/demo").unwrap(),
            "http://127.0.0.1:8080/prefix/alice/demo"
        );
        assert!(file.project_url("acme/tools/demo").is_err());
        let err = file.project_url("nope:alice/demo").unwrap_err().to_string();
        assert!(err.contains("shl server add nope"), "{err}");
        assert!(file.project_url("work:alice").is_err());
        assert!(file.project_url("work:alice//demo").is_err());
        assert!(file.project_url("alice").is_err());
        assert!(file.project_url("alice/.hidden").is_err());
        let err = ServersFile::default()
            .project_url("alice/demo")
            .unwrap_err()
            .to_string();
        assert!(err.contains("shl server add"), "{err}");
    }

    #[test]
    fn server_urls() {
        let file = servers();
        assert_eq!(
            file.server_url(None).unwrap(),
            "https://shelter.example.com"
        );
        assert_eq!(
            file.server_url(Some("home")).unwrap(),
            "http://127.0.0.1:8080/prefix"
        );
        assert_eq!(
            file.server_url(Some("https://x.example/")).unwrap(),
            "https://x.example"
        );
        assert!(file.server_url(Some("missing")).is_err());
        assert!(ServersFile::default().server_url(None).is_err());
    }

    #[test]
    fn list_scopes() {
        let file = servers();
        let server = |server: &str, owner: &str| ListScope::Server {
            server: server.to_owned(),
            owner: owner.to_owned(),
        };
        assert_eq!(
            file.list_scope("home").unwrap(),
            server("http://127.0.0.1:8080/prefix", "")
        );
        assert_eq!(
            file.list_scope("alice").unwrap(),
            server("https://shelter.example.com", "alice")
        );
        assert_eq!(
            file.list_scope("home:acme").unwrap(),
            server("http://127.0.0.1:8080/prefix", "acme")
        );
        assert_eq!(
            file.list_scope("home:").unwrap(),
            server("http://127.0.0.1:8080/prefix", "")
        );
        assert_eq!(
            file.list_scope("acme/").unwrap(),
            server("https://shelter.example.com", "acme")
        );
        assert_eq!(
            file.list_scope("https://x.example/acme").unwrap(),
            ListScope::Url("https://x.example/acme".into())
        );
        assert!(file.list_scope("nope:acme").is_err());
        assert!(file.list_scope("acme/tools").is_err());
        assert!(file.list_scope("home:acme/tools").is_err());
        assert!(ServersFile::default().list_scope("alice").is_err());
    }
}
