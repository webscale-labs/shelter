//! Stored server credentials.
//!
//! Credentials live in `$SHELTER_CREDENTIALS` or
//! `<config dir>/shelter/credentials.toml` (mode 0600), keyed by server root
//! URL:
//!
//! ```toml
//! [servers."https://shelter.example.com"]
//! token = "…"
//!
//! [servers."https://example.com/shelter"]
//! username = "alice"
//! password = "…"
//! ```
//!
//! A request uses the entry with the longest key that is a prefix of the
//! request URL (on a `/` boundary). `SHELTER_TOKEN` (a bearer token)
//! overrides the file.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::path::PathBuf;

use anyhow::Context as _;
use anyhow::bail;
use serde::Deserialize;
use serde::Serialize;

const FILE_ENV: &str = "SHELTER_CREDENTIALS";
const TOKEN_ENV: &str = "SHELTER_TOKEN";

#[derive(Clone, PartialEq, Eq)]
pub enum Credential {
    Bearer(String),
    Basic { username: String, password: String },
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bearer(_) => f.write_str("Bearer(<redacted>)"),
            Self::Basic { username, .. } => write!(f, "Basic({username}, <redacted>)"),
        }
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CredentialsFile {
    #[serde(default)]
    servers: BTreeMap<String, Entry>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    password: Option<String>,
}

impl Entry {
    fn credential(&self, server: &str) -> anyhow::Result<Credential> {
        match (&self.token, &self.username, &self.password) {
            (Some(token), None, None) => Ok(Credential::Bearer(token.clone())),
            (None, Some(username), Some(password)) => Ok(Credential::Basic {
                username: username.clone(),
                password: password.clone(),
            }),
            _ => bail!(
                "credentials for {server} must have either `token` or both `username` and \
                 `password`"
            ),
        }
    }
}

impl From<Credential> for Entry {
    fn from(credential: Credential) -> Self {
        match credential {
            Credential::Bearer(token) => Self {
                token: Some(token),
                username: None,
                password: None,
            },
            Credential::Basic { username, password } => Self {
                token: None,
                username: Some(username),
                password: Some(password),
            },
        }
    }
}

fn path() -> anyhow::Result<PathBuf> {
    config_path(FILE_ENV, "credentials.toml")
}

/// Path of a Shelter configuration file: `$env` if set and non-empty,
/// otherwise `<config dir>/shelter/<file_name>`.
pub fn config_path(env: &str, file_name: &str) -> anyhow::Result<PathBuf> {
    if let Some(path) = std::env::var_os(env).filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    let dir = dirs::config_dir().context("cannot determine the user configuration directory")?;
    Ok(dir.join("shelter").join(file_name))
}

fn normalize_server(server: &str) -> String {
    server.trim_end_matches('/').to_owned()
}

fn read_file() -> anyhow::Result<CredentialsFile> {
    let path = path()?;
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(CredentialsFile::default());
        }
        Err(err) => return Err(err).with_context(|| format!("failed to read {}", path.display())),
    };
    check_permissions(&path)?;
    toml::from_str(&text).with_context(|| format!("failed to parse {}", path.display()))
}

#[cfg(unix)]
fn check_permissions(path: &std::path::Path) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let mode = fs::metadata(path)
        .with_context(|| format!("failed to stat {}", path.display()))?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        bail!(
            "{} is accessible by other users (mode {:o}); run `chmod 600 {}`",
            path.display(),
            mode & 0o777,
            path.display()
        );
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_permissions(_path: &std::path::Path) -> anyhow::Result<()> {
    Ok(())
}

fn write_file(file: &CredentialsFile) -> anyhow::Result<()> {
    let path = path()?;
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."));
    create_private_dir(dir)?;
    let text = toml::to_string(file)?;
    let tmp = dir.join(format!(
        ".{}.tmp{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    let result = (|| -> anyhow::Result<()> {
        let mut out = private_file_options().open(&tmp)?;
        out.write_all(text.as_bytes())?;
        out.sync_all()?;
        fs::rename(&tmp, &path)?;
        Ok(())
    })();
    if result.is_err() {
        fs::remove_file(&tmp).ok();
    }
    result.with_context(|| format!("failed to write {}", path.display()))
}

#[cfg(unix)]
fn create_private_dir(dir: &std::path::Path) -> anyhow::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("failed to create {}", dir.display()))
}

#[cfg(not(unix))]
fn create_private_dir(dir: &std::path::Path) -> anyhow::Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))
}

fn private_file_options() -> fs::OpenOptions {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options
}

/// Whether `server` (a normalized key) covers `url`.
fn covers(server: &str, url: &str) -> bool {
    url.strip_prefix(server)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn select(
    file: &CredentialsFile,
    env_token: Option<String>,
    url: &str,
) -> anyhow::Result<Option<Credential>> {
    if let Some(token) = env_token.filter(|token| !token.is_empty()) {
        return Ok(Some(Credential::Bearer(token)));
    }
    file.servers
        .iter()
        .filter(|(server, _)| covers(&normalize_server(server), url))
        .max_by_key(|(server, _)| normalize_server(server).len())
        .map(|(server, entry)| entry.credential(server))
        .transpose()
}

/// Returns the credential to use for a request to `url`.
pub fn lookup(url: &str) -> anyhow::Result<Option<Credential>> {
    let env_token = std::env::var(TOKEN_ENV)
        .ok()
        .filter(|token| !token.is_empty());
    let file = match env_token {
        Some(_) => CredentialsFile::default(),
        None => read_file()?,
    };
    select(&file, env_token, url)
}

/// Whether `$SHELTER_TOKEN` is set, which overrides the credentials file.
pub fn env_token_set() -> bool {
    std::env::var_os(TOKEN_ENV).is_some_and(|token| !token.is_empty())
}

/// Stores `credential` for the server root URL `server`, replacing any
/// previous entry.
pub fn store(server: &str, credential: Credential) -> anyhow::Result<()> {
    let mut file = read_file()?;
    file.servers
        .insert(normalize_server(server), Entry::from(credential));
    write_file(&file)
}

/// Removes the entry for `server`. Returns whether there was one.
pub fn remove(server: &str) -> anyhow::Result<bool> {
    let mut file = read_file()?;
    if file.servers.remove(&normalize_server(server)).is_none() {
        return Ok(false);
    }
    write_file(&file)?;
    Ok(true)
}

/// Lists the server root URLs that have stored credentials.
pub fn list() -> anyhow::Result<Vec<String>> {
    Ok(read_file()?.servers.into_keys().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(text: &str) -> CredentialsFile {
        toml::from_str(text).unwrap()
    }

    const FILE: &str = r#"
        [servers."https://host"]
        token = "root"

        [servers."https://host/prefix/"]
        username = "alice"
        password = "secret"

        [servers."https://other.example"]
        token = "other"
    "#;

    #[test]
    fn longest_prefix_wins() {
        let file = file(FILE);
        assert_eq!(
            select(
                &file,
                None,
                "https://host/prefix/api/shelter/v1/projects/a/b"
            )
            .unwrap(),
            Some(Credential::Basic {
                username: "alice".into(),
                password: "secret".into()
            })
        );
        assert_eq!(
            select(&file, None, "https://host/api/shelter/v1/info").unwrap(),
            Some(Credential::Bearer("root".into()))
        );
        assert_eq!(
            select(&file, None, "https://host/prefixed/api/shelter/v1/info").unwrap(),
            Some(Credential::Bearer("root".into()))
        );
    }

    #[test]
    fn prefix_respects_boundaries() {
        let file = file(FILE);
        assert_eq!(
            select(&file, None, "https://hostile.example/api/shelter/v1/info").unwrap(),
            None
        );
        assert_eq!(
            select(&file, None, "https://other.example.net/api").unwrap(),
            None
        );
        assert_eq!(
            select(&file, None, "https://other.example").unwrap(),
            Some(Credential::Bearer("other".into()))
        );
    }

    #[test]
    fn env_token_overrides_file() {
        let file = file(FILE);
        assert_eq!(
            select(
                &file,
                Some("env".into()),
                "https://host/prefix/api/shelter/v1/info"
            )
            .unwrap(),
            Some(Credential::Bearer("env".into()))
        );
        assert_eq!(
            select(
                &file,
                Some(String::new()),
                "https://host/api/shelter/v1/info"
            )
            .unwrap(),
            Some(Credential::Bearer("root".into()))
        );
    }

    #[test]
    fn incomplete_entry_is_an_error() {
        let file = file(
            r#"
            [servers."https://host"]
            username = "alice"
            "#,
        );
        assert!(select(&file, None, "https://host/api").is_err());
    }

    #[test]
    fn round_trip() {
        let mut file = CredentialsFile::default();
        file.servers.insert(
            "https://host".into(),
            Entry::from(Credential::Basic {
                username: "u".into(),
                password: "p".into(),
            }),
        );
        let parsed: CredentialsFile = toml::from_str(&toml::to_string(&file).unwrap()).unwrap();
        assert_eq!(
            select(&parsed, None, "https://host/x").unwrap(),
            Some(Credential::Basic {
                username: "u".into(),
                password: "p".into()
            })
        );
    }
}
