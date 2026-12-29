//! The hosted sites of projects: which **environment** a host belongs to (production, or the preview of
//! one proposal), and which **deployment** it shows.
//!
//! `site_environments.active_id` alone says what is online. [`site_listener`] serves it.
//!
//! [`site_listener`]: crate::server::site_listener

use sea_orm::{DatabaseConnection, DbErr, FromQueryResult};

use crate::server::query::statement;
use crate::server::typeid::{self, ProjectId};

pub(crate) const SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS site_environments (
         id INTEGER PRIMARY KEY AUTOINCREMENT,
         project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
         proposal_id TEXT UNIQUE REFERENCES proposals (id) ON DELETE CASCADE, -- NULL: production
         label TEXT NOT NULL UNIQUE,          -- first part of the host; the domain is configuration
         domain TEXT UNIQUE,                  -- custom, production only
         system TEXT NOT NULL,                -- whose job builds the site
         everyone INTEGER NOT NULL DEFAULT 0,
         open_inputs TEXT NOT NULL DEFAULT '[]', -- private inputs that a maintainer allowed for everyone
         active_id INTEGER REFERENCES site_deployments (id) ON DELETE SET NULL,
         last_job_id INTEGER NOT NULL DEFAULT 0,
         created_at INTEGER NOT NULL
     )",
    "CREATE UNIQUE INDEX IF NOT EXISTS site_production
         ON site_environments (project_id) WHERE proposal_id IS NULL",
    "CREATE INDEX IF NOT EXISTS site_environments_project ON site_environments (project_id)",
    "CREATE INDEX IF NOT EXISTS site_environments_active ON site_environments (active_id)",
    "CREATE TABLE IF NOT EXISTS site_deployments (
         id INTEGER PRIMARY KEY AUTOINCREMENT,
         environment_id INTEGER NOT NULL REFERENCES site_environments (id) ON DELETE CASCADE,
         job_id INTEGER NOT NULL,
         commit_id TEXT NOT NULL,
         store_path TEXT NOT NULL,
         nar_id TEXT,                         -- NULL if it failed
         spa INTEGER NOT NULL,
         private_inputs TEXT NOT NULL,        -- JSON: project IDs and `source_fetch`
         state TEXT NOT NULL CHECK (state IN ('pending', 'waiting', 'ready', 'failed')),
         reason TEXT,                         -- why it waits or failed
         approved_by TEXT REFERENCES users (id) ON DELETE SET NULL,
         created_at INTEGER NOT NULL
     )",
    "CREATE INDEX IF NOT EXISTS site_deployments_environment ON site_deployments (environment_id)",
    "CREATE INDEX IF NOT EXISTS site_deployments_approved_by ON site_deployments (approved_by)",
];

/// Characters of the project's name in a [`label`].
const LABEL_NAME: usize = 40;

/// Random characters at the end of a [`label`], each of 5 bits.
const LABEL_ID: usize = 10;

/// A new label for the environment of the project `name`, or of its proposal `number`:
/// `<name>-<number>-<id>` or `<name>-<id>`. It has at most 62 characters, one less than DNS allows,
/// and no double hyphen, which names such as `xn--` give a meaning.
pub fn label(name: &str, number: Option<i32>) -> Result<String, getrandom::Error> {
    let mut label = String::with_capacity(63);
    for char in name.chars() {
        let char = char.to_ascii_lowercase();
        if char.is_ascii_alphanumeric() {
            label.push(char);
        } else if !label.is_empty() && !label.ends_with('-') {
            label.push('-');
        }
        if label.len() == LABEL_NAME {
            break;
        }
    }
    label.truncate(label.trim_end_matches('-').len());
    if label.is_empty() {
        label.push_str("site");
    }
    label.push('-');
    if let Some(number) = number {
        label.push_str(&format!("{number}-"));
    }
    let mut id = [0; LABEL_ID];
    getrandom::fill(&mut id)?;
    label.extend(id.map(|byte| char::from(typeid::ALPHABET[usize::from(byte & 31)])));
    Ok(label)
}

/// What a host names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Address<'a> {
    /// The label of a preview.
    Preview(&'a str),
    /// The label of a production site.
    Production(&'a str),
    /// Any other host, which may be the custom domain of a production site.
    Custom(&'a str),
}

/// An environment, as a request to its host sees it.
#[derive(Debug)]
pub struct Site {
    pub environment: i64,
    pub project: ProjectId,
    pub preview: bool,
    /// Whether everyone may open it, also without an account.
    pub everyone: bool,
    pub content: Content,
}

#[derive(Debug)]
pub enum Content {
    /// No deployment is online yet.
    Nothing,
    /// The proposal of the preview is closed or merged.
    Ended,
    /// The files in the NAR with this asset ID.
    Files { nar_id: String, spa: bool },
}

/// The site at `address`.
///
/// Everyone may open production if the project is public or its switch "Everyone" is on, and a preview
/// if the project is public and has previews on. A private input closes both, unless a maintainer
/// allowed it for production. A subproject has no site.
pub async fn find(db: &DatabaseConnection, address: Address<'_>) -> Result<Option<Site>, DbErr> {
    #[derive(FromQueryResult)]
    struct Row {
        id: i64,
        project_id: ProjectId,
        preview: bool,
        everyone: bool,
        ended: bool,
        nar_id: Option<String>,
        spa: Option<bool>,
    }
    let (at, value) = match address {
        Address::Preview(label) => ("e.label = ? AND e.proposal_id IS NOT NULL", label),
        Address::Production(label) => ("e.label = ? AND e.proposal_id IS NULL", label),
        Address::Custom(domain) => ("e.domain = ? AND e.proposal_id IS NULL", domain),
    };
    let sql = format!(
        "SELECT e.id, e.project_id, e.proposal_id IS NOT NULL AS preview, d.nar_id, d.spa,
             coalesce(q.state NOT IN ('draft', 'open'), 0) AS ended,
             CASE WHEN e.proposal_id IS NULL THEN p.visibility = 'public' OR e.everyone
                 ELSE p.visibility = 'public' AND p.site_previews END
             AND NOT EXISTS (SELECT 1 FROM json_each(d.private_inputs) i
                 WHERE e.proposal_id IS NOT NULL OR NOT EXISTS (
                     SELECT 1 FROM json_each(e.open_inputs) o WHERE o.value = i.value)) AS everyone
         FROM site_environments e
         JOIN projects p ON p.id = e.project_id AND p.parent_id IS NULL
         LEFT JOIN proposals q ON q.id = e.proposal_id
         LEFT JOIN site_deployments d
             ON d.id = e.active_id AND d.environment_id = e.id AND d.state = 'ready'
         WHERE {at}"
    );
    let row = Row::find_by_statement(statement(sql, [value.into()]));
    Ok(row.one(db).await?.map(|row| Site {
        environment: row.id,
        project: row.project_id,
        preview: row.preview,
        everyone: row.everyone,
        content: match (row.ended, row.nar_id, row.spa) {
            (true, ..) => Content::Ended,
            (false, Some(nar_id), Some(spa)) => Content::Files { nar_id, spa },
            _ => Content::Nothing,
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_valid_in_dns() {
        for (name, number, start) in [
            ("web", None, "web-"),
            ("web", Some(7), "web-7-"),
            ("My__Site--2.0", None, "my-site-2-0-"),
            ("--x--", None, "x-"),
            ("___", Some(1), "site-1-"),
            ("wéb", None, "w-b-"),
        ] {
            let label = label(name, number).unwrap();
            let id = label.strip_prefix(start);
            assert_eq!(id.map(str::len), Some(LABEL_ID), "{name}: {label}");
        }
        let longest = label(&"a".repeat(LABEL_NAME + 1), Some(i32::MAX)).unwrap();
        assert_eq!(longest.len(), 62);
        // The cut leaves no hyphen before the next one.
        let cut = format!("{}-b", "a".repeat(LABEL_NAME - 1));
        let cut = label(&cut, None).unwrap();
        assert!(!cut.contains("--"), "{cut}");
        assert_ne!(label("web", None), label("web", None));
    }
}
