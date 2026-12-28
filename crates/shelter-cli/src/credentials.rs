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
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context as _;
use anyhow::anyhow;
use anyhow::bail;
use serde::Deserialize;
use serde::Serialize;

use crate::fsutil;

const FILE_ENV: &str = "SHELTER_CREDENTIALS";
const TOKEN_ENV: &str = "SHELTER_TOKEN";

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum Credential {
    Bearer { token: String },
    Basic { username: String, password: String },
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bearer { .. } => f.write_str("Bearer(<redacted>)"),
            Self::Basic { username, .. } => write!(f, "Basic({username}, <redacted>)"),
        }
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CredentialsFile {
    /// Keyed by server root URL without a trailing slash.
    #[serde(default)]
    servers: BTreeMap<String, Credential>,
}

impl CredentialsFile {
    fn parse(path: &Path, text: &str) -> anyhow::Result<Self> {
        // The message of the parser can quote the file, which holds secrets.
        let file: Self = toml::from_str(text).map_err(|err| {
            let end = err.span().map_or(0, |span| span.start.min(text.len()));
            let before = &text.as_bytes()[..end];
            let line = before.iter().filter(|byte| **byte == b'\n').count() + 1;
            let column = before
                .iter()
                .rev()
                .take_while(|byte| **byte != b'\n')
                .count()
                + 1;
            anyhow!(
                "failed to parse {} at line {line}, column {column}: each server there has \
                 either `token` or both `username` and `password`, in quotes",
                path.display()
            )
        })?;
        let servers = file
            .servers
            .into_iter()
            .map(|(server, credential)| (normalize_server(&server), credential))
            .collect();
        Ok(Self { servers })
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
    let Some(text) = fsutil::read_if_exists(&path)? else {
        return Ok(CredentialsFile::default());
    };
    check_permissions(&path)?;
    CredentialsFile::parse(&path, &text)
}

#[cfg(unix)]
fn check_permissions(path: &Path) -> anyhow::Result<()> {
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
fn check_permissions(_path: &Path) -> anyhow::Result<()> {
    Ok(())
}

fn write_file(file: &CredentialsFile) -> anyhow::Result<()> {
    let path = path()?;
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    create_private_dir(dir)?;
    let text = toml::to_string(file)?;
    fsutil::write_atomic_with(&path, text.as_bytes(), &private_file_options())
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("failed to create {}", dir.display()))
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> anyhow::Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))
}

/// Options to make a file that only the user can read.
pub fn private_file_options() -> fs::OpenOptions {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options
}

fn covers(server: &str, url: &str) -> bool {
    url.strip_prefix(server)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn select(file: &CredentialsFile, env_token: Option<String>, url: &str) -> Option<Credential> {
    if let Some(token) = env_token {
        return Some(Credential::Bearer { token });
    }
    file.servers
        .iter()
        .filter(|(server, _)| covers(server, url))
        .max_by_key(|(server, _)| server.len())
        .map(|(_, credential)| credential.clone())
}

/// `$SHELTER_TOKEN`, unless unset or empty.
fn env_token() -> Option<String> {
    std::env::var(TOKEN_ENV)
        .ok()
        .filter(|token| !token.is_empty())
}

pub fn lookup(url: &str) -> anyhow::Result<Option<Credential>> {
    let env_token = env_token();
    let file = match env_token {
        Some(_) => CredentialsFile::default(),
        None => read_file()?,
    };
    Ok(select(&file, env_token, url))
}

/// Whether `$SHELTER_TOKEN` is set, which overrides the credentials file.
pub fn env_token_set() -> bool {
    env_token().is_some()
}

/// Stores `credential` for the server root URL `server`, replacing any
/// previous entry.
pub fn store(server: &str, credential: Credential) -> anyhow::Result<()> {
    let mut file = read_file()?;
    file.servers.insert(normalize_server(server), credential);
    write_file(&file)
}

/// Fails if [`store`] would, because the file can't be read as it is.
pub fn check() -> anyhow::Result<()> {
    read_file().map(drop)
}

/// Removes the entry for `server` and returns it.
pub fn remove(server: &str) -> anyhow::Result<Option<Credential>> {
    let mut file = read_file()?;
    let removed = file.servers.remove(&normalize_server(server));
    if removed.is_some() {
        write_file(&file)?;
    }
    Ok(removed)
}

pub fn list() -> anyhow::Result<Vec<String>> {
    Ok(read_file()?.servers.into_keys().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(text: &str) -> CredentialsFile {
        CredentialsFile::parse(Path::new("credentials.toml"), text).unwrap()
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

    fn bearer(token: &str) -> Option<Credential> {
        Some(Credential::Bearer {
            token: token.into(),
        })
    }

    #[test]
    fn longest_prefix_wins() {
        let file = file(FILE);
        assert_eq!(
            select(
                &file,
                None,
                "https://host/prefix/api/shelter/v1/projects/a/b"
            ),
            Some(Credential::Basic {
                username: "alice".into(),
                password: "secret".into()
            })
        );
        assert_eq!(
            select(&file, None, "https://host/api/shelter/v1/info"),
            bearer("root")
        );
        assert_eq!(
            select(&file, None, "https://host/prefixed/api/shelter/v1/info"),
            bearer("root")
        );
    }

    #[test]
    fn prefix_respects_boundaries() {
        let file = file(FILE);
        assert_eq!(
            select(&file, None, "https://hostile.example/api/shelter/v1/info"),
            None
        );
        assert_eq!(select(&file, None, "https://other.example.net/api"), None);
        assert_eq!(
            select(&file, None, "https://other.example"),
            bearer("other")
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
            ),
            bearer("env")
        );
    }

    #[test]
    fn incomplete_entry_is_an_error() {
        let text = r#"
            [servers."https://host"]
            username = "alice"
        "#;
        let Err(err) = CredentialsFile::parse(Path::new("credentials.toml"), text) else {
            panic!("an entry with only a username parsed");
        };
        assert!(
            format!("{err:#}").contains("either `token` or both"),
            "{err:#}"
        );
    }

    #[test]
    fn an_error_does_not_quote_the_file() {
        for text in [
            "[servers.\"https://host\"]\ntoken = \"s3cret\n",
            "servers = \"s3cret\"\n",
            "[servers]\nhost = \"s3cret\"\n",
            "[servers.\"https://host\"]\ntoken = s3cret\n",
            "s3cret",
        ] {
            let Err(err) = CredentialsFile::parse(Path::new("credentials.toml"), text) else {
                panic!("{text:?} parsed");
            };
            let message = format!("{err:?}");
            assert!(!message.contains("s3cret"), "{message}");
            assert!(message.contains("line "), "{message}");
        }
    }

    #[test]
    fn round_trip() {
        let mut file = CredentialsFile::default();
        let credential = Credential::Basic {
            username: "u".into(),
            password: "p".into(),
        };
        file.servers
            .insert("https://host".into(), credential.clone());
        let parsed = self::file(&toml::to_string(&file).unwrap());
        assert_eq!(select(&parsed, None, "https://host/x"), Some(credential));
    }
}
