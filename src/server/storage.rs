//! Storage of hosted projects: Treat Assets for the bytes, SQLite for the records.
//!
//! ```text
//! shelter_store        the store ID (`store_id.rs`)
//! shelter_projects     path → project_id, ProjectConfig
//! shelter_operations   (project_id, seq) → StoredOperation, inserted once
//! shelter_pins         the pinned commits of a project (the deltas of its operations, applied)
//! shelter_packs        the pack files of a project and when each may be released
//! shelter_uploads      who uploaded a pack that is not published, and its size
//! shelter_hidden_refs  commits kept for a while that no view shows ([`HiddenRef`])
//! shelter_hidden_packs the packs of each hidden ref
//! shelter_clones       cached full-clone responses and the view each one answers
//! shelter_archives     the release archives of a project
//! shelter_nars         the NAR bytes and metadata of a project's Nix binary cache
//! shelter_exports      which derivations trunk jobs added to the binary cache, or tried to
//! shelter_nar_derivers which derivations each path of the binary cache is an output of
//! Assets               pack files, clone snapshots, release archives, and NARs, one namespace per project
//!
//! A pack file is an Asset whose ID, the SHA-256 of its bytes, is the pack ID. Each project has
//! its own asset namespace, the hex of its `project_id`. A pack is referenced by the referrer
//! [`PACKS`] from its upload until [`Storage::release_expired`] releases it: an upload that no
//! operation published after [`UPLOAD_GRACE`] (or at once, if a push finds that no push can ever
//! publish it: [`Storage::release_uploads`]), or a pack that the latest operation stopped
//! listing (compaction, prune) after [`SUPERSEDED_GRACE`]. A pack of a hidden ref is kept for as
//! long as that ref, too. Clone snapshots work the same way with
//! the referrer [`CLONES`]; each snapshot has a `kind`, the protocol it answers ([`CloneKind`]). A
//! release archive is referenced by [`ARCHIVES`], and the NAR bytes of the binary cache by
//! [`NARS`], for as long as the project lives or until the cache is cleaned
//! ([`Storage::clean_cache`]). The collection of the asset service then removes
//! the bytes that nothing references.
//!
//! Publishing an operation is an insert of `(project_id, seq)`: exactly one writer creates a
//! given sequence number, and a writer that loses the race reloads and retries (at most
//! [`MAX_PUBLISH_ATTEMPTS`] times). The insert also records which packs the operation lists, and
//! applies the operation's `added_pins` and `removed_pins` to `shelter_pins`, in the same
//! transaction.
//!
//! The path of a subproject (`owner/name+slug`) names its parent, and no record says it a second
//! time. The records never hold a subproject without its parent: creating one requires the parent
//! in the same statement, and a move or a deletion of the parent takes its subprojects along in
//! one transaction.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::future::Future;
use std::ops::Range;
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::Context as _;
use bytes::{Bytes, BytesMut};
use futures::{Stream, StreamExt as _, TryStreamExt as _};
use parking_lot::Mutex;
use prost::Message as _;
use shelter_proto::http::error_code;
use shelter_proto::http::is_valid_project_path;
use shelter_proto::http::split_subproject_path;
use shelter_proto::pb;
use tokio::io::{AsyncRead, ReadBuf};
use tokio::time::Instant;
use treat::assets::AssetBytes;
use treat::assets::AssetId;
use treat::assets::AssetNamespace;
use treat::assets::AssetPart;
use treat::assets::AssetService;
use treat::assets::ByteRange;
use treat::assets::DirectoryStore;
use treat::assets::S3Store;
use treat::assets::sqlx;
use treat::assets::sqlx::SqliteConnection;
use treat::assets::sqlx::SqlitePool;
use treat::assets::sqlx::sqlite::SqliteConnectOptions;
use treat::assets::sqlx::sqlite::SqliteJournalMode;
use treat::axum::body::Body;
use treat::axum::http::{StatusCode, header};
use treat::axum::response::{IntoResponse as _, Response};
use treat::sqlite::{WriteQueue, WriteTx};
use uuid::Uuid;

use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::nix_diff::parse_narinfo_references;
use crate::server::nix_store;
use crate::server::num::saturating_i64;
use crate::server::pack_file::PackFile;
use crate::server::project::MOVE_PREFIX;
use crate::server::project::PackMeta;
use crate::server::project::SERVER_CLIENT;
use crate::server::store_id::Places;
use crate::server::typeid;

pub const PACKS: &str = "packs";
pub const CLONES: &str = "clones";
pub const ARCHIVES: &str = "archives";
pub const NARS: &str = "nars";

/// How many times a writer tries to publish an operation while other writers take its sequence
/// number first.
pub const MAX_PUBLISH_ATTEMPTS: usize = 5;

/// How many closure snapshots of one output a project keeps, each at most 512 KiB.
pub const MAX_CLOSURE_SNAPSHOTS: i64 = 64;

/// How many a project keeps of all outputs together.
pub const MAX_PROJECT_CLOSURE_SNAPSHOTS: i64 = 1024;

/// How often a derivation may fail to get into the binary cache before the next jobs leave it alone, such
/// as one whose closure is too large.
const MAX_EXPORT_TRIES: i64 = 3;

/// The protocol a clone snapshot answers. Each kind keeps its own snapshot of the latest view.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CloneKind {
    /// A Shelter fetch response.
    Shelter,
    /// A Git packfile (`git-upload-pack`).
    Git,
}

impl CloneKind {
    /// The value of the `kind` column of `shelter_clones`.
    fn as_str(self) -> &'static str {
        match self {
            Self::Shelter => "shelter",
            Self::Git => "git",
        }
    }
}

/// How long an uploaded pack stays readable without an operation that lists it, so clients can
/// push packs they uploaded earlier (the CLI reuses pending uploads for 24 hours).
pub const UPLOAD_GRACE: Duration = Duration::from_secs(24 * 60 * 60);

/// How long a pack or a clone snapshot stays readable after the latest operation stopped
/// listing it, so reads that started before the change can finish.
pub const SUPERSEDED_GRACE: Duration = Duration::from_secs(10 * 60);

/// The grace horizon of the asset collection: an Asset without a reference is removed once its
/// last put is older than this. It is longer than the longest upload.
const COLLECT_AFTER: Duration = Duration::from_secs(60 * 60);

/// The tables of the records. Each statement is idempotent, so every start runs them.
const TABLES: &str = r#"
-- One row: the store ID (`store_id.rs`).
CREATE TABLE IF NOT EXISTS shelter_store (
    one INTEGER NOT NULL PRIMARY KEY CHECK (one = 1),
    id TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS shelter_projects (
    project_id BLOB NOT NULL PRIMARY KEY,
    path TEXT NOT NULL UNIQUE,
    -- The path with each `/` as U+0001, so the bytewise order is the segment order.
    sort_key TEXT NOT NULL UNIQUE,
    config BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS shelter_operations (
    project_id BLOB NOT NULL REFERENCES shelter_projects (project_id),
    seq INTEGER NOT NULL,
    operation BLOB NOT NULL,
    PRIMARY KEY (project_id, seq)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS shelter_pins (
    project_id BLOB NOT NULL REFERENCES shelter_projects (project_id),
    commit_id BLOB NOT NULL,
    PRIMARY KEY (project_id, commit_id)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS shelter_packs (
    project_id BLOB NOT NULL REFERENCES shelter_projects (project_id),
    pack_id TEXT NOT NULL,
    -- The last upload, in milliseconds since the epoch.
    uploaded_at INTEGER NOT NULL,
    -- 1 once an operation listed the pack.
    published INTEGER NOT NULL DEFAULT 0,
    -- When the latest operation stopped listing the pack.
    retired_at INTEGER,
    PRIMARY KEY (project_id, pack_id)
) WITHOUT ROWID;
-- Who uploaded a pack that no operation has published: their uploads together have a limit.
CREATE TABLE IF NOT EXISTS shelter_uploads (
    project_id BLOB NOT NULL,
    pack_id TEXT NOT NULL,
    user_id TEXT NOT NULL,
    bytes INTEGER NOT NULL,
    PRIMARY KEY (project_id, pack_id, user_id),
    FOREIGN KEY (project_id, pack_id) REFERENCES shelter_packs (project_id, pack_id) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS shelter_uploads_by_user ON shelter_uploads (user_id);
CREATE TABLE IF NOT EXISTS shelter_hidden_refs (
    project_id BLOB NOT NULL REFERENCES shelter_projects (project_id),
    name TEXT NOT NULL,
    commit_id BLOB NOT NULL,
    -- When the ref goes away, in milliseconds since the epoch.
    expires_at INTEGER NOT NULL,
    PRIMARY KEY (project_id, name)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS shelter_hidden_refs_by_commit ON shelter_hidden_refs (project_id, commit_id);
CREATE TABLE IF NOT EXISTS shelter_hidden_packs (
    project_id BLOB NOT NULL,
    pack_id TEXT NOT NULL,
    name TEXT NOT NULL,
    PRIMARY KEY (project_id, pack_id, name),
    FOREIGN KEY (project_id, name) REFERENCES shelter_hidden_refs (project_id, name) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS shelter_hidden_packs_by_ref ON shelter_hidden_packs (project_id, name);
CREATE TABLE IF NOT EXISTS shelter_clones (
    project_id BLOB NOT NULL REFERENCES shelter_projects (project_id),
    clone_id TEXT NOT NULL,
    -- The protocol the snapshot answers: `shelter` or `git`.
    kind TEXT NOT NULL,
    -- The view the snapshot answers; NULL once a newer snapshot replaced it.
    view_key TEXT,
    -- When a newer snapshot replaced it.
    retired_at INTEGER,
    PRIMARY KEY (project_id, clone_id)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS shelter_large_clones (
    -- The full clones that are too large for a snapshot, until a prune or until the refs shrink.
    project_id BLOB NOT NULL REFERENCES shelter_projects (project_id),
    kind TEXT NOT NULL,
    -- The clone has more bytes than this, the limit back then,
    bytes INTEGER NOT NULL,
    -- and had this many commits. One with fewer may fit.
    commits INTEGER NOT NULL,
    PRIMARY KEY (project_id, kind)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS shelter_archives (
    project_id BLOB NOT NULL REFERENCES shelter_projects (project_id),
    -- The asset ID: the SHA-256 of the archive, hex.
    archive_id TEXT NOT NULL,
    PRIMARY KEY (project_id, archive_id)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS shelter_nars (
    project_id BLOB NOT NULL REFERENCES shelter_projects (project_id),
    -- The 32-character hash prefix of the store path: the `.narinfo` name Nix requests.
    path_hash TEXT NOT NULL,
    -- Nix's base32 hash of the NAR: the name of the `.nar` file a narinfo's URL points at.
    nar_hash TEXT NOT NULL,
    -- The `.narinfo` text. It is signed when it is served, so a signature in it means nothing.
    narinfo TEXT NOT NULL,
    -- The asset ID of the NAR bytes (the SHA-256 of their bytes, hex).
    nar_id TEXT NOT NULL,
    -- When the NAR entered the cache, in milliseconds since the epoch.
    created_at INTEGER NOT NULL,
    PRIMARY KEY (project_id, path_hash)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS shelter_nars_by_nar ON shelter_nars (project_id, nar_hash);
-- The flake outputs a trunk CI build produced, by exact commit: what a release may pin as a
-- package download. The NAR itself lives in `shelter_nars`: no row here is without one.
CREATE TABLE IF NOT EXISTS shelter_builds (
    project_id BLOB NOT NULL REFERENCES shelter_projects (project_id),
    -- The commit the build was of, lower-case hex.
    commit_id TEXT NOT NULL,
    -- The flake output kind (`packages`) and its attribute name.
    kind TEXT NOT NULL,
    attr TEXT NOT NULL,
    -- The Nix system the output was built for (`x86_64-linux`).
    system TEXT NOT NULL,
    -- The store path of the output, the Nix base32 hash of its NAR, and the hex SHA-256 of the
    -- NAR bytes (the download's checksum).
    store_path TEXT NOT NULL,
    nar_hash TEXT NOT NULL,
    nar_sha256 TEXT NOT NULL,
    -- The NAR's size in bytes.
    nar_size INTEGER NOT NULL,
    -- When the build recorded it, in milliseconds since the epoch.
    created_at INTEGER NOT NULL,
    PRIMARY KEY (project_id, commit_id, kind, system, attr)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS shelter_builds_by_commit ON shelter_builds (project_id, commit_id);
-- What jobs of trunk add to the binary cache: a derivation with all its outputs and their closures. A
-- derivation of trunk that is not `published` here gets a few tries.
CREATE TABLE IF NOT EXISTS shelter_exports (
    project_id BLOB NOT NULL REFERENCES shelter_projects (project_id),
    derivation TEXT NOT NULL,
    published INTEGER NOT NULL DEFAULT 0,
    -- The attempts that failed since it was last published or changed.
    tries INTEGER NOT NULL DEFAULT 0,
    -- When the last attempt was, in milliseconds since the epoch.
    tried_at INTEGER NOT NULL DEFAULT 0,
    -- Why it failed.
    error TEXT,
    PRIMARY KEY (project_id, derivation)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS shelter_closure_snapshots (
    project_id BLOB NOT NULL REFERENCES shelter_projects (project_id),
    commit_id TEXT NOT NULL,
    attr TEXT NOT NULL,
    system TEXT NOT NULL,
    snapshot_json TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (project_id, commit_id, system, attr)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS shelter_closure_snapshots_by_commit ON shelter_closure_snapshots (project_id, commit_id);
CREATE INDEX IF NOT EXISTS shelter_closure_snapshots_by_output ON shelter_closure_snapshots (project_id, system, attr, created_at);
CREATE TABLE IF NOT EXISTS shelter_deletions (
    project_id BLOB NOT NULL PRIMARY KEY REFERENCES shelter_projects (project_id) ON DELETE CASCADE,
    -- When the project is permanently deleted, in milliseconds since the epoch.
    delete_at INTEGER NOT NULL,
    -- The user who asked for it last; NULL for the server itself.
    requested_by TEXT
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS shelter_deletions_by_due ON shelter_deletions (delete_at);
"#;

/// Drops a `shelter_large_clones` without the column `commits`. The server finds out again what it
/// said.
async fn migrate_large_clones(pool: &SqlitePool) -> anyhow::Result<()> {
    let columns: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('shelter_large_clones')")
            .fetch_all(pool)
            .await?;
    if !columns.is_empty() && !columns.iter().any(|name| name == "commits") {
        sqlx::raw_sql("DROP TABLE shelter_large_clones")
            .execute(pool)
            .await?;
    }
    Ok(())
}

/// Gives the `shelter_clones` of an older database its `kind` column, which the `git:` prefix of
/// the view key of a Git snapshot used to stand for, then indexes the column. Idempotent.
async fn migrate_clone_kind(pool: &SqlitePool) -> anyhow::Result<()> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let has_kind: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('shelter_clones') WHERE name = 'kind')",
    )
    .fetch_one(&mut *tx)
    .await?;
    if !has_kind {
        sqlx::raw_sql(
            "ALTER TABLE shelter_clones ADD COLUMN kind TEXT NOT NULL DEFAULT 'shelter';
             UPDATE shelter_clones SET kind = 'git', view_key = substr(view_key, 5)
               WHERE view_key GLOB 'git:*';
             DROP INDEX IF EXISTS shelter_clones_by_view;",
        )
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS shelter_clones_by_view \
         ON shelter_clones (project_id, kind, view_key)",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Gives the `shelter_deletions` of an older database its `requested_by` column.
async fn migrate_deletions(pool: &SqlitePool) -> anyhow::Result<()> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let old: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT 1 FROM pragma_table_info('shelter_deletions') \
                            WHERE name = 'requested_by')",
    )
    .fetch_one(&mut *tx)
    .await?;
    if old {
        sqlx::query("ALTER TABLE shelter_deletions ADD COLUMN requested_by TEXT")
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Drops the `shelter_exports` of servers that didn't note why a derivation failed. What it says is
/// found again from what the cache holds.
async fn drop_old_exports(pool: &SqlitePool) -> anyhow::Result<()> {
    let old: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('shelter_exports')) \
             AND NOT EXISTS (SELECT 1 FROM pragma_table_info('shelter_exports') \
                             WHERE name = 'error')",
    )
    .fetch_one(pool)
    .await?;
    if old {
        sqlx::query("DROP TABLE shelter_exports")
            .execute(pool)
            .await?;
    }
    Ok(())
}

/// Creates `shelter_nar_derivers` in an older database, with the derivation that each narinfo
/// names, and corrects the builds of older servers: those whose NAR a cleanup removed go, and those
/// recorded with a NAR that the cache didn't take, as it had another one for the path, get the hash
/// of the one it has. Idempotent.
async fn migrate_nar_derivers(pool: &SqlitePool) -> anyhow::Result<()> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE name = 'shelter_nar_derivers')",
    )
    .fetch_one(&mut *tx)
    .await?;
    if !exists {
        sqlx::raw_sql(
            "CREATE TABLE shelter_nar_derivers (
                 project_id BLOB NOT NULL REFERENCES shelter_projects (project_id),
                 path_hash TEXT NOT NULL,
                 -- The store path of the derivation. A path can be the output of several, when only
                 -- how their sources are fetched differs.
                 derivation TEXT NOT NULL,
                 PRIMARY KEY (project_id, path_hash, derivation)
             ) WITHOUT ROWID;
             INSERT INTO shelter_nar_derivers
             SELECT project_id, path_hash,
                 '/nix/store/' || substr(rest, 1, instr(rest || char(10), char(10)) - 1)
             FROM (SELECT project_id, path_hash,
                       substr(narinfo, instr(narinfo, char(10) || 'Deriver: ') + 10) AS rest
                   FROM shelter_nars WHERE instr(narinfo, char(10) || 'Deriver: ') > 0);
             DELETE FROM shelter_builds AS b WHERE NOT EXISTS (
                 SELECT 1 FROM shelter_nars n
                 WHERE n.project_id = b.project_id AND n.path_hash = substr(b.store_path, 12, 32));
             UPDATE shelter_builds AS b
             SET nar_hash = n.nar_hash, nar_sha256 = n.nar_id,
                 nar_size =
                     CAST(substr(n.narinfo, instr(n.narinfo, char(10) || 'NarSize: ') + 10) AS INTEGER)
             FROM shelter_nars n
             WHERE n.project_id = b.project_id AND n.path_hash = substr(b.store_path, 12, 32)
                 AND n.nar_hash <> b.nar_hash;",
        )
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// A validated project path: `owner/name`, or `owner/name+slug` for a subproject.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ProjectPath(String);

impl ProjectPath {
    /// Parses a project path, returning `None` unless it satisfies
    /// [`is_valid_project_path`].
    pub fn parse(path: &str) -> Option<Self> {
        is_valid_project_path(path).then(|| Self(path.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn owner(&self) -> &str {
        self.0.split_once('/').map_or(&self.0, |(owner, _)| owner)
    }

    pub fn name(&self) -> &str {
        self.0.rsplit_once('/').map_or(&self.0, |(_, name)| name)
    }

    /// The path of the parent project, when this path names a subproject.
    pub fn parent(&self) -> Option<&str> {
        split_subproject_path(&self.0).map(|(parent, _)| parent)
    }

    /// The path of the project whose pages show this one: the parent of a subproject, else this
    /// path.
    pub fn root(&self) -> Self {
        Self(self.parent().unwrap_or(&self.0).to_owned())
    }

    /// The path of the subproject `slug` of this project. `None` if the slug is invalid, or if
    /// this path names a subproject itself.
    pub fn subproject(&self, slug: &str) -> Option<Self> {
        Self::parse(&format!("{self}+{slug}"))
    }
}

impl std::fmt::Display for ProjectPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Gives the sort key of a path, or of a listing cursor: each `/` becomes U+0001, which sorts
/// before every character of a segment, so paths sort segment by segment
/// (`a/b` < `a/b-c` < `a-b/c`, which bytewise would sort first).
fn sort_key(path: &str) -> String {
    path.replace('/', "\u{1}")
}

/// The 16 random bytes that identify a project (`ProjectInfo.project_id`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ProjectId([u8; 16]);

impl ProjectId {
    pub fn new(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        bytes.try_into().ok().map(Self)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn uuid(&self) -> Uuid {
        Uuid::from_bytes(self.0)
    }

    /// The asset namespace of the project's packs and clone snapshots.
    fn namespace(&self) -> AssetNamespace {
        AssetNamespace::new(hex::encode(self.0))
    }
}

/// A flake output a trunk CI build produced at a commit: its identity for a release manifest,
/// and the NAR the cache holds for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildArtifact {
    /// The flake output kind (`packages`).
    pub kind: String,
    /// The output's attribute name (`hello`).
    pub attr: String,
    pub system: String,
    pub store_path: String,
    /// The Nix base32 hash of the NAR, which names its `.nar` file in the cache.
    pub nar_hash: String,
    /// The hex SHA-256 of the NAR bytes: the checksum of a download.
    pub nar_sha256: String,
    pub nar_size: i64,
}

/// Where the asset service keeps the bytes.
pub enum Blobs {
    /// A local directory.
    Directory(PathBuf),
    /// A bucket of an S3-compatible server, with path-style URLs.
    S3 {
        endpoint: String,
        bucket: String,
        region: String,
        access_key: String,
        secret_key: String,
    },
}

/// Which projects [`Storage::list_projects`] lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Listing {
    /// Ordinary projects only, as in every list that people and clients get.
    Projects,
    /// Subprojects too, each after its parent.
    WithSubprojects,
}

/// A project that [`Storage::update_project`] edited or moved.
pub struct Updated {
    /// The path before the update.
    pub from: ProjectPath,
    pub path: ProjectPath,
    pub config: pb::ProjectConfig,
    /// The operation that records the update.
    pub op: pb::StoredOperation,
}

/// The bookmarks of a subproject that releases of its parent pin
/// ([`release_pins`](crate::server::release_pins)), each with the tags of those releases.
pub type PinnedBookmarks = BTreeMap<String, Vec<String>>;

/// The bookmarks whose pushes run a project's effects.
pub type DeployBookmarks = BTreeSet<String>;

/// A commit that the server keeps until `expires_at` and that no view, clone or revset shows.
///
/// The objects that the published packs lack are in `packs`, so the ref needs nothing but those and
/// what is published.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HiddenRef {
    pub name: String,
    pub commit: Bytes,
    pub packs: Vec<String>,
    /// In milliseconds since the epoch.
    pub expires_at: i64,
}

/// What [`Storage::release_expired`] released.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Released {
    pub packs: u64,
    pub clones: u64,
}

pub struct Storage {
    pool: SqlitePool,
    /// Each write transaction takes a turn of the file's write queue, which the asset service and
    /// treat-auth share, so none of them fails with `database is locked`.
    queue: WriteQueue,
    assets: AssetService,
    description: String,
    /// The local directory of the database, which also holds the jj caches (`jj/`).
    local_dir: PathBuf,
}

/// A NAR for [`Storage::put_nar`].
pub struct NewNar<'a> {
    /// The hash part of the store path: the `.narinfo` name Nix requests.
    pub path_hash: &'a str,
    /// The name of the `.nar` file that the narinfo's `URL:` points at.
    pub nar_hash: &'a str,
    /// The metadata, unsigned.
    pub narinfo: &'a str,
    /// The derivation that the path is an output of, if known.
    pub deriver: Option<&'a str>,
    pub body: &'a [u8],
}

/// What a cleanup of a binary cache keeps, with all that it references.
#[derive(Default)]
pub struct CacheRoots {
    /// The builds of these commits.
    pub commits: HashSet<String>,
    /// All outputs of these derivations.
    pub derivations: HashSet<String>,
    /// The newest build of each of these flake outputs: its kind, system, and attribute.
    pub outputs: HashSet<(String, String, String)>,
    pub paths: HashSet<String>,
}

/// A derivation whose outputs a binary cache has with their closures, although no job recorded that, and the
/// narinfo and the asset ID of each of these paths.
pub type HeldExport = (String, Vec<(String, String)>);

/// What a binary cache has: the narinfo and the asset ID of each path, by its hash part.
struct HeldPaths(HashMap<String, (String, String)>);

impl HeldPaths {
    async fn read(tx: &mut SqliteConnection, project: ProjectId) -> ApiResult<Self> {
        let rows: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT path_hash, narinfo, nar_id FROM shelter_nars WHERE project_id = ?",
        )
        .bind(project.as_bytes())
        .fetch_all(tx)
        .await?;
        Ok(Self(
            rows.into_iter()
                .map(|(hash, narinfo, nar)| (hash, (narinfo, nar)))
                .collect(),
        ))
    }

    /// `paths` and everything they need at run time, if it has all of that.
    fn closures(&self, paths: &[String]) -> Option<Vec<(String, String)>> {
        let hash = |path: &String| nix_store::parse(path).map(|(hash, _)| hash.to_owned());
        let mut pending = paths.iter().map(hash).collect::<Option<Vec<_>>>()?;
        let mut seen: HashSet<String> = pending.iter().cloned().collect();
        let mut found = Vec::new();
        while let Some(path) = pending.pop() {
            let entry = self.0.get(&path)?;
            let references = parse_narinfo_references(&entry.0);
            pending.extend(
                references
                    .iter()
                    .filter_map(hash)
                    .filter(|path| seen.insert(path.clone())),
            );
            found.push(entry.clone());
        }
        Some(found)
    }
}

pub struct CacheCleanup {
    /// The path hash and the asset ID of each NAR to remove.
    pub remove: Vec<(String, String)>,
    /// How many NARs stay.
    pub kept: usize,
}

impl Storage {
    /// Opens the SQLite database at `database`, creating it if needed, and the asset service on
    /// `blobs`, then creates the tables. With `collect`, the asset service removes unreferenced
    /// Assets after its grace horizon; only the serving process collects. It fails, and changes
    /// nothing, if `blobs` belongs to another database ([`Places`]).
    pub async fn open(database: &Path, blobs: Blobs, collect: bool) -> anyhow::Result<Self> {
        if let Some(parent) = database.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        let local_dir = database
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
        let places = Places::new(database, &local_dir, &blobs)?;
        if collect && !database.try_exists()? {
            places.check_new().await?;
        }
        // WAL lets reads run beside each write (and each live commit). Foreign keys make a write
        // of a deleted project fail (`project_not_found`) instead of leaving orphaned rows.
        let options = SqliteConnectOptions::new()
            .filename(database)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .foreign_keys(true);
        let pool = SqlitePool::connect_with(options)
            .await
            .with_context(|| format!("failed to open {}", database.display()))?;
        let (builder, location) = match blobs {
            Blobs::Directory(root) => {
                std::fs::create_dir_all(&root)
                    .with_context(|| format!("failed to create {}", root.display()))?;
                let root = std::fs::canonicalize(&root)?;
                let location = root.display().to_string();
                (AssetService::builder(DirectoryStore::new(root)), location)
            }
            Blobs::S3 {
                endpoint,
                bucket,
                region,
                access_key,
                secret_key,
            } => {
                let location = format!("s3://{bucket} at {endpoint}");
                let store = S3Store::new(&endpoint, bucket, region, access_key, secret_key)?;
                (AssetService::builder(store), location)
            }
        };
        let builder = if collect {
            builder.collect_after(COLLECT_AFTER)
        } else {
            builder
        };
        let assets = builder.database(pool.clone()).build();
        drop_old_exports(&pool).await?;
        migrate_large_clones(&pool).await?;
        sqlx::raw_sql(TABLES).execute(&pool).await?;
        migrate_clone_kind(&pool).await?;
        migrate_deletions(&pool).await?;
        migrate_nar_derivers(&pool).await?;
        // Before the migration of the assets, which starts the collection.
        if collect && let Err(err) = places.bind(&pool).await {
            pool.close().await;
            return Err(err);
        }
        assets.migrate().await?;
        let description = format!("{location} (records in {})", database.display());
        Ok(Self {
            queue: WriteQueue::new(pool.clone()),
            pool,
            assets,
            description,
            local_dir,
        })
    }

    /// Makes the files in `blobs`, and those beside the `database`, the ones of this database: the
    /// next server deletes all that it doesn't list.
    pub async fn adopt(database: &Path, blobs: Blobs) -> anyhow::Result<()> {
        let local_dir = database.parent().unwrap_or(Path::new("."));
        let places = Places::new(database, local_dir, &blobs)?;
        let storage = Self::open(database, blobs, false).await?;
        places.adopt(&storage.pool).await?;
        storage.pool.close().await;
        Ok(())
    }

    pub fn description(&self) -> &str {
        &self.description
    }

    /// The directory of a project's jj repository, a cache of derived data (see
    /// `crate::server::repo::jj_repo`). It stays local, next to the database, also when the
    /// packs are in S3.
    pub fn jj_dir(&self, project: ProjectId) -> PathBuf {
        self.jj_root().join(hex::encode(project.as_bytes()))
    }

    fn jj_root(&self) -> PathBuf {
        self.local_dir.join("jj")
    }

    /// The jj repositories of projects that don't exist any more.
    pub async fn ownerless_jj_dirs(&self) -> anyhow::Result<Vec<PathBuf>> {
        let root = self.jj_root();
        let mut entries = match tokio::fs::read_dir(&root).await {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => {
                return Err(err).with_context(|| format!("could not list {}", root.display()));
            }
        };
        let mut ownerless = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            let id = entry
                .file_name()
                .to_str()
                .and_then(|name| hex::decode(name).ok());
            if let Some(id) = id.and_then(|id| ProjectId::from_bytes(&id))
                && !self.project_exists(id).await?
            {
                ownerless.push(entry.path());
            }
        }
        Ok(ownerless)
    }

    /// The directory of the server's own metadata files (auth and cache keys), next to the
    /// database.
    pub fn local_dir(&self) -> &Path {
        &self.local_dir
    }

    /// The database, which SeaORM shares.
    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// The asset service, which `treat::serve` closes at shutdown.
    pub fn assets(&self) -> &AssetService {
        &self.assets
    }

    /// Creates a project with its first operation. Returns `false` if a project with that path
    /// (or ID) exists. The insert of a subproject requires its parent in the same statement, so
    /// it fails with `project_not_found` once the parent is moved or deleted.
    pub async fn create_project(
        &self,
        path: &ProjectPath,
        config: &pb::ProjectConfig,
        op: &pb::StoredOperation,
    ) -> ApiResult<bool> {
        let id = config_id(config)?;
        let mut tx = self.queue.begin().await?;
        let created = sqlx::query(
            "INSERT INTO shelter_projects (project_id, path, sort_key, config) \
             SELECT ?1, ?2, ?3, ?4 \
             WHERE ?5 IS NULL OR EXISTS (SELECT 1 FROM shelter_projects WHERE path = ?5) \
             ON CONFLICT DO NOTHING",
        )
        .bind(id.as_bytes())
        .bind(path.as_str())
        .bind(sort_key(path.as_str()))
        .bind(config.encode_to_vec())
        .bind(path.parent())
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if created == 0 {
            if let Some(parent) = path.parent() {
                let exists: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM shelter_projects WHERE path = ?)",
                )
                .bind(parent)
                .fetch_one(&mut *tx)
                .await?;
                if !exists {
                    return Err(ApiError::project_not_found(parent));
                }
            }
            return Ok(false);
        }
        insert_op(&mut *tx, id, op).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Reads the configuration of a project. `None` if it doesn't exist.
    pub async fn project(&self, path: &ProjectPath) -> ApiResult<Option<pb::ProjectConfig>> {
        let config: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT config FROM shelter_projects WHERE path = ?")
                .bind(path.as_str())
                .fetch_optional(&self.pool)
                .await?;
        config.map(|bytes| decode_config(&bytes)).transpose()
    }

    pub async fn project_exists(&self, project: ProjectId) -> ApiResult<bool> {
        project_exists(&mut *self.pool.acquire().await?, project).await
    }

    /// The paths of the subprojects of `project`.
    pub async fn subprojects(&self, project: ProjectId) -> ApiResult<Vec<ProjectPath>> {
        let family = family(&mut *self.pool.acquire().await?, project).await?;
        Ok(family.into_iter().skip(1).map(|(_, path)| path).collect())
    }

    /// When the pending permanent deletion of `project` is due, whoever asked for it.
    #[cfg(test)]
    pub async fn deletion_at(&self, project: ProjectId) -> ApiResult<Option<i64>> {
        let at: Option<i64> =
            sqlx::query_scalar("SELECT delete_at FROM shelter_deletions WHERE project_id = ?")
                .bind(project.as_bytes())
                .fetch_optional(&self.pool)
                .await?;
        Ok(at)
    }

    /// Schedules the permanent deletion of `project` for `delete_at` (milliseconds since the
    /// epoch), and returns when it is due: a pending schedule keeps its date, so a repeated
    /// request doesn't extend the delay, but is then the request of `requested_by`. Fails with
    /// `project_not_found` if the project doesn't exist.
    pub async fn schedule_deletion(
        &self,
        project: ProjectId,
        delete_at: i64,
        requested_by: Option<&str>,
    ) -> ApiResult<i64> {
        let mut tx = self.queue.begin().await?;
        if !project_exists(&mut tx, project).await? {
            return Err(gone(project));
        }
        let due = sqlx::query_scalar(
            "INSERT INTO shelter_deletions (project_id, delete_at, requested_by) VALUES (?, ?, ?) \
             ON CONFLICT DO UPDATE SET requested_by = excluded.requested_by \
             RETURNING delete_at",
        )
        .bind(project.as_bytes())
        .bind(delete_at)
        .bind(requested_by)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(due)
    }

    /// Cancels the pending permanent deletion of `project`, if any, in one transaction that
    /// checks the project still exists. A cancel and a due deletion both take the write lock
    /// from their start, so one of them wins: the cancel keeps the project, or the deletion
    /// removes it and the cancel fails with `project_not_found`.
    pub async fn cancel_deletion(&self, project: ProjectId) -> ApiResult<()> {
        let mut tx = self.queue.begin().await?;
        if !project_exists(&mut tx, project).await? {
            return Err(gone(project));
        }
        sqlx::query("DELETE FROM shelter_deletions WHERE project_id = ?")
            .bind(project.as_bytes())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// The IDs of the projects whose permanent deletion is due at `now`.
    pub async fn due_deletions(&self, now: i64) -> ApiResult<Vec<ProjectId>> {
        let ids: Vec<Vec<u8>> = sqlx::query_scalar(
            "SELECT project_id FROM shelter_deletions WHERE delete_at <= ? ORDER BY delete_at",
        )
        .bind(now)
        .fetch_all(&self.pool)
        .await?;
        ids.into_iter()
            .map(|id| {
                ProjectId::from_bytes(&id)
                    .ok_or_else(|| ApiError::internal("stored project_id has the wrong length"))
            })
            .collect()
    }

    /// Moves a project to `path` and replaces its configuration, and records the change as an
    /// operation after the latest one, with its view and pack list: `move project from {old
    /// path}` for a move, `edit project` otherwise. The subprojects of a moved project move with
    /// it, each with an operation of its own. All of it is one transaction. Returns the project,
    /// then its moved subprojects.
    ///
    /// Fails with `project_exists`, and moves nothing, if another project has `path` or a new
    /// path of a subproject, and with `project_not_found` if the project no longer exists.
    ///
    /// The transaction holds the database's write lock from its start, so no other writer can
    /// take a sequence number; a push that read an earlier operation loses its insert and
    /// retries on top of this one.
    pub async fn update_project(
        &self,
        project: ProjectId,
        path: &ProjectPath,
        config: &pb::ProjectConfig,
    ) -> ApiResult<Vec<Updated>> {
        let mut tx = self.queue.begin().await?;
        let mut members = family(&mut tx, project).await?;
        match members.first() {
            None => return Err(gone(project)),
            // Not a move: the subprojects stay as they are.
            Some((_, from)) if from == path => members.truncate(1),
            Some(_) => {}
        }
        let mut updated = Vec::with_capacity(members.len());
        for (id, from) in members {
            let (to, config) = if id == project {
                (path.clone(), Some(config.encode_to_vec()))
            } else {
                let to = split_subproject_path(from.as_str())
                    .and_then(|(_, slug)| path.subproject(slug))
                    .ok_or_else(|| {
                        ApiError::internal(format!("{from} can't follow its parent to {path}"))
                    })?;
                (to, None)
            };
            let config: Vec<u8> = sqlx::query_scalar(
                "UPDATE shelter_projects SET path = ?, sort_key = ?, config = coalesce(?, config) \
                 WHERE project_id = ? RETURNING config",
            )
            .bind(to.as_str())
            .bind(sort_key(to.as_str()))
            .bind(config)
            .bind(id.as_bytes())
            .fetch_one(&mut *tx)
            .await
            .map_err(|err| match err.as_database_error() {
                Some(db) if db.is_unique_violation() => ApiError::conflict(
                    error_code::PROJECT_EXISTS,
                    format!("project {to} already exists"),
                ),
                _ => err.into(),
            })?;
            let latest = read_latest_op(&mut tx, id)
                .await?
                .ok_or_else(|| ApiError::internal(format!("project {to} has no operation")))?;
            let description = if from == to {
                "edit project".to_owned()
            } else {
                format!("{MOVE_PREFIX}{from}")
            };
            let op = next_op(&latest, description, SERVER_CLIENT.into());
            if !insert_op(&mut tx, id, &op).await? {
                return Err(ApiError::internal(format!(
                    "operation {} of project {to} appeared during the update",
                    op.seq
                )));
            }
            updated.push(Updated {
                from,
                path: to,
                config: decode_config(&config)?,
                op,
            });
        }
        tx.commit().await?;
        Ok(updated)
    }

    /// Deletes a project and its subprojects with everything they have, in one transaction:
    /// their clone snapshots and packs (published or not) are released, so the asset collection
    /// removes their bytes, and their operations and records are deleted. Returns what it
    /// deleted, the project first; empty if the project doesn't exist.
    pub async fn delete_project(
        &self,
        project: ProjectId,
    ) -> ApiResult<Vec<(ProjectId, ProjectPath)>> {
        let mut tx = self.queue.begin().await?;
        let deleted = self.delete_family(&mut tx, project).await?;
        tx.commit().await?;
        Ok(deleted)
    }

    /// Deletes `project` and its subprojects when the project's scheduled deletion is due at
    /// `now`. A subproject's own schedule, or its cancellation, doesn't matter here: it never
    /// outlives its parent. The schedule is claimed in the same transaction that removes the
    /// project, so a cancel that wins the race keeps the project, and a cancel that loses it
    /// changes nothing. Returns what it deleted, the project first; empty when nothing is
    /// scheduled, the schedule isn't due, or a cancel claimed it first.
    pub async fn delete_due(
        &self,
        project: ProjectId,
        now: i64,
    ) -> ApiResult<Vec<(ProjectId, ProjectPath)>> {
        let mut tx = self.queue.begin().await?;
        let due: Option<i64> = sqlx::query_scalar(
            "DELETE FROM shelter_deletions WHERE project_id = ? AND delete_at <= ? \
             RETURNING delete_at",
        )
        .bind(project.as_bytes())
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        if due.is_none() {
            return Ok(Vec::new());
        }
        let deleted = self.delete_family(&mut tx, project).await?;
        tx.commit().await?;
        Ok(deleted)
    }

    /// The body of [`Storage::delete_project`] and [`Storage::delete_due`], in the open
    /// transaction `tx`.
    async fn delete_family(
        &self,
        tx: &mut WriteTx,
        project: ProjectId,
    ) -> ApiResult<Vec<(ProjectId, ProjectPath)>> {
        let members = family(&mut *tx, project).await?;
        for (id, _) in &members {
            self.delete_records(tx, *id).await?;
        }
        Ok(members)
    }

    /// Releases the assets of `project` and removes its rows, in the open transaction `tx`.
    async fn delete_records(&self, tx: &mut WriteTx, project: ProjectId) -> ApiResult<()> {
        let namespace = project.namespace();
        for (referrer, delete) in [
            (
                CLONES,
                "DELETE FROM shelter_clones WHERE project_id = ? RETURNING clone_id",
            ),
            (
                ARCHIVES,
                "DELETE FROM shelter_archives WHERE project_id = ? RETURNING archive_id",
            ),
            (
                PACKS,
                "DELETE FROM shelter_packs WHERE project_id = ? RETURNING pack_id",
            ),
            (
                NARS,
                "DELETE FROM shelter_nars WHERE project_id = ? RETURNING nar_id",
            ),
        ] {
            let ids: Vec<String> = sqlx::query_scalar(delete)
                .bind(project.as_bytes())
                .fetch_all(&mut **tx)
                .await?;
            for id in ids {
                let id: AssetId = id.parse().map_err(ApiError::internal)?;
                self.assets
                    .unreference(&mut *tx, &namespace, &id, referrer)
                    .await?;
            }
        }
        for delete in [
            "DELETE FROM shelter_large_clones WHERE project_id = ?",
            "DELETE FROM shelter_hidden_packs WHERE project_id = ?",
            "DELETE FROM shelter_hidden_refs WHERE project_id = ?",
            "DELETE FROM shelter_operations WHERE project_id = ?",
            "DELETE FROM shelter_pins WHERE project_id = ?",
            "DELETE FROM shelter_builds WHERE project_id = ?",
            "DELETE FROM shelter_nar_derivers WHERE project_id = ?",
            "DELETE FROM shelter_exports WHERE project_id = ?",
            "DELETE FROM shelter_closure_snapshots WHERE project_id = ?",
            "DELETE FROM shelter_projects WHERE project_id = ?",
        ] {
            sqlx::query(delete)
                .bind(project.as_bytes())
                .execute(&mut **tx)
                .await?;
        }
        Ok(())
    }

    /// Lists up to `limit` of the projects that `listing` selects, whose path starts with
    /// `prefix` and sorts after `after` ("" = from the start), in segment order, each with the
    /// sequence number of its latest operation.
    pub async fn list_projects(
        &self,
        listing: Listing,
        prefix: &str,
        after: &str,
        limit: usize,
    ) -> ApiResult<Vec<(ProjectPath, pb::ProjectConfig, u64)>> {
        let rows: Vec<(String, Vec<u8>, i64)> = sqlx::query_as(
            "SELECT path, config, \
               (SELECT MAX(seq) FROM shelter_operations o WHERE o.project_id = p.project_id) \
             FROM shelter_projects p \
             WHERE substr(path, 1, length(?1)) = ?1 AND sort_key > ?2 \
               AND (?4 OR instr(path, '+') = 0) \
             ORDER BY sort_key LIMIT ?3",
        )
        .bind(prefix)
        .bind(sort_key(after))
        .bind(saturating_i64(limit))
        .bind(listing == Listing::WithSubprojects)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|(path, config, seq)| {
                let path = ProjectPath::parse(&path).ok_or_else(|| {
                    ApiError::internal(format!("stored path {path:?} is invalid"))
                })?;
                Ok((path, decode_config(&config)?, seq as u64))
            })
            .collect()
    }

    pub async fn read_op(
        &self,
        project: ProjectId,
        seq: u64,
    ) -> ApiResult<Option<pb::StoredOperation>> {
        let bytes: Option<Vec<u8>> = sqlx::query_scalar(
            "SELECT operation FROM shelter_operations WHERE project_id = ? AND seq = ?",
        )
        .bind(project.as_bytes())
        .bind(seq as i64)
        .fetch_optional(&self.pool)
        .await?;
        bytes.map(|bytes| decode_op(&bytes)).transpose()
    }

    pub async fn latest_op(&self, project: ProjectId) -> ApiResult<Option<pb::StoredOperation>> {
        read_latest_op(&mut *self.pool.acquire().await?, project).await
    }

    /// Reads the latest operation of a project and its pinned commits as of that operation, in
    /// one read transaction.
    pub async fn latest_op_with_pins(
        &self,
        project: ProjectId,
    ) -> ApiResult<Option<(pb::StoredOperation, BTreeSet<Bytes>)>> {
        let mut tx = self.pool.begin().await?;
        let Some(op) = read_latest_op(&mut tx, project).await? else {
            return Ok(None);
        };
        let pins: Vec<Vec<u8>> =
            sqlx::query_scalar("SELECT commit_id FROM shelter_pins WHERE project_id = ?")
                .bind(project.as_bytes())
                .fetch_all(&mut *tx)
                .await?;
        tx.commit().await?;
        Ok(Some((op, pins.into_iter().map(Bytes::from).collect())))
    }

    pub async fn latest_seq(&self, project: ProjectId) -> ApiResult<Option<u64>> {
        let seq: Option<i64> =
            sqlx::query_scalar("SELECT MAX(seq) FROM shelter_operations WHERE project_id = ?")
                .bind(project.as_bytes())
                .fetch_one(&self.pool)
                .await?;
        Ok(seq.map(|seq| seq as u64))
    }

    /// Publishes an operation. Returns `false` if operation `op.seq` already exists (another
    /// writer won the race).
    ///
    /// In the same transaction, every pack the operation lists is marked published, and every
    /// published pack it no longer lists is retired, so [`Storage::release_expired`] releases it
    /// after [`SUPERSEDED_GRACE`]. Listing a pack that was never uploaded, or that was already
    /// released, fails with `unknown_pack` and publishes nothing.
    pub async fn publish_op(
        &self,
        project: ProjectId,
        op: &pb::StoredOperation,
    ) -> ApiResult<bool> {
        self.publish_op_under(project, op, None, None).await
    }

    /// The path of `project` now.
    pub async fn path(&self, project: ProjectId) -> ApiResult<ProjectPath> {
        let path: Option<String> =
            sqlx::query_scalar("SELECT path FROM shelter_projects WHERE project_id = ?")
                .bind(project.as_bytes())
                .fetch_optional(&self.pool)
                .await?;
        let path = path.ok_or_else(|| gone(project))?;
        ProjectPath::parse(&path)
            .ok_or_else(|| ApiError::internal(format!("bad stored project path {path:?}")))
    }

    /// The default bookmark of `project`.
    pub async fn default_bookmark(&self, project: ProjectId) -> ApiResult<String> {
        let config: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT config FROM shelter_projects WHERE project_id = ?")
                .bind(project.as_bytes())
                .fetch_optional(&self.pool)
                .await?;
        let config = config.ok_or_else(|| gone(project))?;
        Ok(decode_config(&config)?.default_bookmark)
    }

    /// The bookmarks of `project` that releases pin.
    pub async fn pinned_bookmarks(&self, project: ProjectId) -> ApiResult<PinnedBookmarks> {
        read_pinned_bookmarks(&mut *self.pool.acquire().await?, project).await
    }

    /// The bookmarks of `project` whose pushes deploy, as its deploy settings list them.
    pub async fn deploy_bookmarks(&self, project: ProjectId) -> ApiResult<DeployBookmarks> {
        read_deploy_bookmarks(&mut *self.pool.acquire().await?, project).await
    }

    /// The commits among `commits` (hex) that merges of proposals of `project` replaced with
    /// another commit, each with that one, as [`proposal_landed_commit`] has them.
    ///
    /// [`proposal_landed_commit`]: crate::server::entities::proposal_landed_commit
    pub async fn landed_commits(
        &self,
        project: ProjectId,
        commits: &[String],
    ) -> ApiResult<Vec<(String, String)>> {
        let commits = serde_json::to_string(commits).map_err(ApiError::internal)?;
        // The few commits come first, each a lookup in the primary key.
        let rows = sqlx::query_as(
            "SELECT l.commit_id, l.landed_commit_id FROM json_each(?) wanted \
             CROSS JOIN proposal_landed_commits l ON l.commit_id = wanted.value \
             JOIN proposal_merge_groups g ON g.id = l.group_id \
             JOIN proposals p ON p.id = g.proposal_id \
             JOIN work_items w ON w.id = p.work_item_id WHERE w.project_id = ?",
        )
        .bind(commits)
        .bind(typeid::ProjectId::from_uuid(project.uuid()).into_string())
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// [`Storage::publish_op`] of an operation that was checked against the release pins
    /// `pinned` and the deploy bookmarks `deploy`: when either has changed since, it also returns
    /// `false` and publishes nothing, so that the caller checks again.
    pub async fn publish_op_under(
        &self,
        project: ProjectId,
        op: &pb::StoredOperation,
        pinned: Option<&PinnedBookmarks>,
        deploy: Option<&DeployBookmarks>,
    ) -> ApiResult<bool> {
        self.publish_checked(project, op, pinned, deploy, None)
            .await
    }

    /// [`Storage::publish_op`] of a prune that kept what the hidden refs `hidden` need: when they
    /// have changed since, it returns `false` and publishes nothing.
    pub async fn publish_prune(
        &self,
        project: ProjectId,
        op: &pb::StoredOperation,
        hidden: &[HiddenRef],
    ) -> ApiResult<bool> {
        self.publish_checked(project, op, None, None, Some(hidden))
            .await
    }

    async fn publish_checked(
        &self,
        project: ProjectId,
        op: &pb::StoredOperation,
        pinned: Option<&PinnedBookmarks>,
        deploy: Option<&DeployBookmarks>,
        hidden: Option<&[HiddenRef]>,
    ) -> ApiResult<bool> {
        let mut tx = self.queue.begin().await?;
        if !insert_op(&mut *tx, project, op).await? {
            return Ok(false);
        }
        if let Some(hidden) = hidden
            && read_hidden_refs(&mut tx, project).await? != hidden
        {
            return Ok(false);
        }
        if let Some(pinned) = pinned
            && read_pinned_bookmarks(&mut *tx, project).await? != *pinned
        {
            return Ok(false);
        }
        if let Some(deploy) = deploy
            && read_deploy_bookmarks(&mut *tx, project).await? != *deploy
        {
            return Ok(false);
        }
        for pack_id in &op.packs {
            let listed = sqlx::query(
                "UPDATE shelter_packs SET published = 1, retired_at = NULL \
                 WHERE project_id = ? AND pack_id = ?",
            )
            .bind(project.as_bytes())
            .bind(pack_id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if listed == 0 {
                return Err(unknown_pack(pack_id));
            }
        }
        for pack_id in &op.added_packs {
            sqlx::query("DELETE FROM shelter_uploads WHERE project_id = ? AND pack_id = ?")
                .bind(project.as_bytes())
                .bind(pack_id)
                .execute(&mut *tx)
                .await?;
        }
        let published: Vec<String> = sqlx::query_scalar(
            "SELECT pack_id FROM shelter_packs \
             WHERE project_id = ? AND published = 1 AND retired_at IS NULL",
        )
        .bind(project.as_bytes())
        .fetch_all(&mut *tx)
        .await?;
        for pack_id in published.iter().filter(|id| !op.packs.contains(id)) {
            sqlx::query(
                "UPDATE shelter_packs SET retired_at = ? WHERE project_id = ? AND pack_id = ?",
            )
            .bind(op.timestamp_millis)
            .bind(project.as_bytes())
            .bind(pack_id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Every hidden ref of `project`, by name.
    pub async fn hidden_refs(&self, project: ProjectId) -> ApiResult<Vec<HiddenRef>> {
        read_hidden_refs(&mut *self.pool.acquire().await?, project).await
    }

    /// The packs of a hidden ref of `project` to `commit`. `None` without such a ref.
    pub async fn hidden_packs(
        &self,
        project: ProjectId,
        commit: &[u8],
    ) -> ApiResult<Option<Vec<String>>> {
        let mut conn = self.pool.acquire().await?;
        let name: Option<String> = sqlx::query_scalar(
            "SELECT name FROM shelter_hidden_refs WHERE project_id = ? AND commit_id = ? LIMIT 1",
        )
        .bind(project.as_bytes())
        .bind(commit)
        .fetch_optional(&mut *conn)
        .await?;
        match name {
            Some(name) => Ok(Some(read_hidden_packs(&mut conn, project, &name).await?)),
            None => Ok(None),
        }
    }

    /// The IDs of the packs that the hidden refs of `project` hold.
    pub async fn held_packs(&self, project: ProjectId) -> ApiResult<BTreeSet<String>> {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT pack_id FROM shelter_hidden_packs WHERE project_id = ?",
        )
        .bind(project.as_bytes())
        .fetch_all(&self.pool)
        .await?;
        Ok(ids.into_iter().collect())
    }

    /// Stores a hidden ref that was checked against operation `seq`. Returns `false`, and stores
    /// nothing, once another operation is the latest: a prune may have removed what the ref needs.
    /// A pack that was never uploaded, or already released, is `unknown_pack`.
    pub async fn put_hidden_ref(
        &self,
        project: ProjectId,
        seq: u64,
        hidden: &HiddenRef,
    ) -> ApiResult<bool> {
        let mut tx = self.queue.begin().await?;
        let latest: Option<i64> =
            sqlx::query_scalar("SELECT MAX(seq) FROM shelter_operations WHERE project_id = ?")
                .bind(project.as_bytes())
                .fetch_one(&mut *tx)
                .await?;
        let Some(latest) = latest else {
            return Err(gone(project));
        };
        if latest as u64 != seq {
            return Ok(false);
        }
        sqlx::query(
            "INSERT INTO shelter_hidden_refs (project_id, name, commit_id, expires_at) \
             VALUES (?, ?, ?, ?)",
        )
        .bind(project.as_bytes())
        .bind(&hidden.name)
        .bind(&hidden.commit[..])
        .bind(hidden.expires_at)
        .execute(&mut *tx)
        .await
        .map_err(|err| written(err, project))?;
        for pack in &hidden.packs {
            let inserted = sqlx::query(
                "INSERT INTO shelter_hidden_packs (project_id, pack_id, name) \
                 SELECT project_id, pack_id, ? FROM shelter_packs \
                 WHERE project_id = ? AND pack_id = ?",
            )
            .bind(&hidden.name)
            .bind(project.as_bytes())
            .bind(pack)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if inserted == 0 {
                return Err(unknown_pack(pack));
            }
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Drops the hidden ref `name`, if it is there. [`Storage::release_expired`] then releases its
    /// packs, unless something else needs them.
    pub async fn drop_hidden_ref(&self, project: ProjectId, name: &str) -> ApiResult<()> {
        let mut tx = self.queue.begin().await?;
        sqlx::query("DELETE FROM shelter_hidden_refs WHERE project_id = ? AND name = ?")
            .bind(project.as_bytes())
            .bind(name)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Stores a pack file and keeps it readable for [`UPLOAD_GRACE`], or until an operation
    /// stops listing it. Storing the same file again restarts the grace period. The pack ID is in
    /// the result. An upload that takes its `uploader` over the quota fails with `upload_quota`
    /// ([`over_quota`]).
    pub async fn put_pack(
        &self,
        project: ProjectId,
        file: &PackFile,
        uploader: Option<Uploader<'_>>,
    ) -> ApiResult<PackMeta> {
        let namespace = project.namespace();
        let bytes = file.reader().await?;
        let id = self.put(&namespace, bytes).await?;
        let meta = file.meta(id.to_string());
        let mut tx = self.queue.begin().await?;
        sqlx::query(
            "INSERT INTO shelter_packs (project_id, pack_id, uploaded_at) VALUES (?, ?, ?) \
             ON CONFLICT (project_id, pack_id) DO UPDATE SET \
               uploaded_at = excluded.uploaded_at, \
               published = CASE WHEN retired_at IS NULL THEN published ELSE 0 END, \
               retired_at = NULL",
        )
        .bind(project.as_bytes())
        .bind(&meta.id)
        .bind(now_millis())
        .execute(&mut *tx)
        .await
        .map_err(|err| written(err, project))?;
        if let Some(Uploader { user, quota }) = uploader {
            sqlx::query(
                "INSERT INTO shelter_uploads (project_id, pack_id, user_id, bytes) \
                 SELECT project_id, pack_id, ?, ? FROM shelter_packs \
                 WHERE project_id = ? AND pack_id = ? AND published = 0 ON CONFLICT DO NOTHING",
            )
            .bind(user.as_str())
            .bind(saturating_i64(file.size()))
            .bind(project.as_bytes())
            .bind(&meta.id)
            .execute(&mut *tx)
            .await?;
            if read_uploaded_bytes(&mut *tx, user).await? > quota {
                return Err(over_quota(quota));
            }
        }
        self.assets
            .reference(&mut tx, &namespace, &id, PACKS)
            .await?;
        tx.commit().await?;
        Ok(meta)
    }

    /// Bytes of the packs that `user` uploaded and that are stored, but not published.
    pub async fn uploaded_bytes(&self, user: &typeid::UserId) -> ApiResult<u64> {
        read_uploaded_bytes(&mut *self.pool.acquire().await?, user).await
    }

    /// Reads bytes of a pack file: all of it, or the part of the non-empty `range` inside the
    /// file. Returns them with the size of the whole file, or `None` if the project has no such
    /// pack.
    pub async fn read_pack(
        &self,
        project: ProjectId,
        pack_id: &str,
        range: Option<Range<u64>>,
    ) -> ApiResult<Option<(Bytes, u64)>> {
        let Ok(id) = pack_id.parse::<AssetId>() else {
            return Ok(None);
        };
        let byte_range = match range {
            Some(range) if range.is_empty() => {
                return Err(ApiError::internal("empty read of a pack file"));
            }
            Some(range) => Some(ByteRange::Closed(range.start, range.end - 1)),
            None => None,
        };
        let namespace = project.namespace();
        let read = self.assets.read(&namespace, &id, PACKS, byte_range);
        let Some(read) = in_time(read).await?? else {
            return Ok(None);
        };
        let length = read.length();
        if matches!(read.part(), AssetPart::Unsatisfiable) {
            return Err(ApiError::internal(format!(
                "pack file {pack_id} is truncated"
            )));
        }
        Ok(Some((read_all(read).await?, length)))
    }

    /// The cached full clone of a view, if one exists.
    pub async fn clone_for_view(
        &self,
        project: ProjectId,
        kind: CloneKind,
        view_key: &str,
    ) -> ApiResult<Option<String>> {
        Ok(sqlx::query_scalar(
            "SELECT clone_id FROM shelter_clones WHERE project_id = ? AND kind = ? AND view_key = ?",
        )
        .bind(project.as_bytes())
        .bind(kind.as_str())
        .bind(view_key)
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Puts the bytes of `body` into the store. Fails when the store takes nothing for
    /// [`STORE_PUT_IDLE`].
    async fn put(
        &self,
        namespace: &AssetNamespace,
        body: impl AsyncRead + Unpin,
    ) -> ApiResult<AssetId> {
        let put = |body| async move { Ok(self.assets.put(namespace, None, body).await?) };
        put_in_time(STORE_PUT_IDLE, body, put).await
    }

    /// Whether the full clone of `kind`, with now `commits` commits, is known to have more than
    /// `most` bytes.
    pub async fn clone_exceeds(
        &self,
        project: ProjectId,
        kind: CloneKind,
        most: u64,
        commits: usize,
    ) -> ApiResult<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM shelter_large_clones \
             WHERE project_id = ? AND kind = ? AND bytes >= ? AND commits <= ?)",
        )
        .bind(project.as_bytes())
        .bind(kind.as_str())
        .bind(saturating_i64(most))
        .bind(saturating_i64(commits as u64))
        .fetch_one(&self.pool)
        .await?)
    }

    /// Records that the full clone of `kind`, of `commits` commits, has more than `bytes` bytes, until
    /// [`Self::drop_clones`].
    pub async fn set_clone_exceeds(
        &self,
        project: ProjectId,
        kind: CloneKind,
        bytes: u64,
        commits: usize,
    ) -> ApiResult<()> {
        let mut tx = self.queue.begin().await?;
        sqlx::query(
            "INSERT INTO shelter_large_clones (project_id, kind, bytes, commits) \
             VALUES (?, ?, ?, ?) ON CONFLICT (project_id, kind) \
             DO UPDATE SET bytes = excluded.bytes, commits = excluded.commits",
        )
        .bind(project.as_bytes())
        .bind(kind.as_str())
        .bind(saturating_i64(bytes))
        .bind(saturating_i64(commits as u64))
        .execute(&mut *tx)
        .await
        .map_err(|err| written(err, project))?;
        tx.commit().await?;
        Ok(())
    }

    /// Stores the snapshot `body` of the full clone of `kind`; gives its ID. As the clone of
    /// `view_key` it replaces that of every other view. Without a `view_key`, it is of a view that
    /// is over: it only serves those who wait for it, and goes like a replaced one.
    pub async fn put_clone(
        &self,
        project: ProjectId,
        kind: CloneKind,
        view_key: Option<&str>,
        body: impl AsyncRead + Unpin,
    ) -> ApiResult<String> {
        let namespace = project.namespace();
        let id = self.put(&namespace, body).await?;
        let clone_id = id.to_string();
        let now = now_millis();
        let mut tx = self.queue.begin().await?;
        if view_key.is_some() {
            sqlx::query(
                "UPDATE shelter_clones SET view_key = NULL, retired_at = ? \
                 WHERE project_id = ? AND kind = ? AND view_key IS NOT NULL AND clone_id != ?",
            )
            .bind(now)
            .bind(project.as_bytes())
            .bind(kind.as_str())
            .bind(&clone_id)
            .execute(&mut *tx)
            .await?;
        }
        // The same bytes can be the clone of the present view already, which then stays.
        sqlx::query(
            "INSERT INTO shelter_clones (project_id, clone_id, kind, view_key, retired_at) \
             VALUES (?, ?, ?, ?, ?) \
             ON CONFLICT (project_id, clone_id) DO UPDATE SET \
               kind = excluded.kind, view_key = excluded.view_key, \
               retired_at = excluded.retired_at \
             WHERE excluded.view_key IS NOT NULL OR shelter_clones.view_key IS NULL",
        )
        .bind(project.as_bytes())
        .bind(&clone_id)
        .bind(kind.as_str())
        .bind(view_key)
        .bind(view_key.is_none().then_some(now))
        .execute(&mut *tx)
        .await
        .map_err(|err| written(err, project))?;
        self.assets
            .reference(&mut tx, &namespace, &id, CLONES)
            .await?;
        tx.commit().await?;
        Ok(clone_id)
    }

    /// Opens a clone snapshot. `None` if it was never stored or has been released.
    pub async fn read_clone(
        &self,
        project: ProjectId,
        clone_id: &str,
    ) -> ApiResult<Option<AssetBytes>> {
        let Ok(id) = clone_id.parse::<AssetId>() else {
            return Ok(None);
        };
        let namespace = project.namespace();
        Ok(in_time(self.assets.read(&namespace, &id, CLONES, None)).await??)
    }

    /// Stores a release archive and keeps it for as long as the project lives; gives its ID, the
    /// SHA-256 of its bytes (hex). Storing the same bytes again changes nothing.
    pub async fn put_archive(&self, project: ProjectId, body: &[u8]) -> ApiResult<String> {
        let namespace = project.namespace();
        let id = self.put(&namespace, body).await?;
        let archive_id = id.to_string();
        let mut tx = self.queue.begin().await?;
        let inserted = sqlx::query(
            "INSERT INTO shelter_archives (project_id, archive_id) VALUES (?, ?) \
             ON CONFLICT DO NOTHING",
        )
        .bind(project.as_bytes())
        .bind(&archive_id)
        .execute(&mut *tx)
        .await
        .map_err(|err| written(err, project))?
        .rows_affected();
        if inserted == 1 {
            self.assets
                .reference(&mut tx, &namespace, &id, ARCHIVES)
                .await?;
        }
        tx.commit().await?;
        Ok(archive_id)
    }

    /// Opens a release archive. `None` if the project has none with this ID.
    pub async fn read_archive(
        &self,
        project: ProjectId,
        archive_id: &str,
    ) -> ApiResult<Option<AssetBytes>> {
        let Ok(id) = archive_id.parse::<AssetId>() else {
            return Ok(None);
        };
        let namespace = project.namespace();
        Ok(in_time(self.assets.read(&namespace, &id, ARCHIVES, None)).await??)
    }

    /// Stores a validated NAR and its `.narinfo` in the project's binary cache, unless the cache has
    /// one for the store path already. Gives the `.narinfo` and the asset ID of the NAR that it
    /// holds then. The NAR bytes are referenced from the asset service, so the collection keeps them
    /// until [`Self::clean_cache`] or the end of the project.
    pub async fn put_nar(
        &self,
        project: ProjectId,
        nar: NewNar<'_>,
        now: i64,
    ) -> ApiResult<(String, String)> {
        let namespace = project.namespace();
        let id = self.put(&namespace, nar.body).await?;
        let mut tx = self.queue.begin().await?;
        let inserted = sqlx::query(
            "INSERT INTO shelter_nars (project_id, path_hash, nar_hash, narinfo, nar_id, created_at) \
             VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT DO NOTHING",
        )
        .bind(project.as_bytes())
        .bind(nar.path_hash)
        .bind(nar.nar_hash)
        .bind(nar.narinfo)
        .bind(id.to_string())
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|err| written(err, project))?
        .rows_affected();
        if inserted == 1 {
            self.assets
                .reference(&mut tx, &namespace, &id, NARS)
                .await?;
        }
        if let Some(derivation) = nar.deriver {
            sqlx::query(
                "INSERT INTO shelter_nar_derivers (project_id, path_hash, derivation) \
                 VALUES (?, ?, ?) ON CONFLICT DO NOTHING",
            )
            .bind(project.as_bytes())
            .bind(nar.path_hash)
            .bind(derivation)
            .execute(&mut *tx)
            .await?;
        }
        let held = sqlx::query_as(
            "SELECT narinfo, nar_id FROM shelter_nars WHERE project_id = ? AND path_hash = ?",
        )
        .bind(project.as_bytes())
        .bind(nar.path_hash)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(held)
    }

    /// The unsigned `.narinfo` of the store path with prefix `path_hash`: its text and the asset ID
    /// of its NAR. `None` if the cache has no such path.
    pub async fn read_narinfo(
        &self,
        project: ProjectId,
        path_hash: &str,
    ) -> ApiResult<Option<(String, String)>> {
        let row: Option<(String, String)> = sqlx::query_as(
            "SELECT narinfo, nar_id FROM shelter_nars WHERE project_id = ? AND path_hash = ?",
        )
        .bind(project.as_bytes())
        .bind(path_hash)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    /// Reads all `(path_hash, narinfo)` entries of `project` to hydrate runtime reference graphs
    /// for older closure snapshots that did not store `references` inline.
    pub async fn read_all_narinfos(&self, project: ProjectId) -> ApiResult<Vec<(String, String)>> {
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT path_hash, narinfo FROM shelter_nars WHERE project_id = ?")
                .bind(project.as_bytes())
                .fetch_all(&self.pool)
                .await?;
        Ok(rows)
    }

    /// Opens the NAR bytes named `nar_hash` in the project's cache with `range`. `None` if the
    /// cache has no NAR with that hash.
    pub async fn read_nar(
        &self,
        project: ProjectId,
        nar_hash: &str,
        range: Option<ByteRange>,
    ) -> ApiResult<Option<AssetBytes>> {
        let nar_id: Option<String> = sqlx::query_scalar(
            "SELECT nar_id FROM shelter_nars WHERE project_id = ? AND nar_hash = ? LIMIT 1",
        )
        .bind(project.as_bytes())
        .bind(nar_hash)
        .fetch_optional(&self.pool)
        .await?;
        let Some(nar_id) = nar_id else {
            return Ok(None);
        };
        let id: AssetId = nar_id.parse().map_err(ApiError::internal)?;
        let namespace = project.namespace();
        Ok(in_time(self.assets.read(&namespace, &id, NARS, range)).await??)
    }

    /// Records the flake outputs a trunk build of `commit` produced, replacing earlier records of
    /// the same outputs. The others of the commit stay: each system has a job of its own. A build
    /// whose NAR the cache doesn't hold is not recorded. A release pins them by commit, system and
    /// attribute, so a later build of another commit never becomes this one's artifact.
    pub async fn record_builds(
        &self,
        project: ProjectId,
        commit: &str,
        builds: &[BuildArtifact],
        now: i64,
    ) -> ApiResult<()> {
        let mut tx = self.queue.begin().await?;
        for build in builds {
            sqlx::query(
                "INSERT INTO shelter_builds (project_id, commit_id, kind, attr, system, store_path, \
                 nar_hash, nar_sha256, nar_size, created_at) \
                 SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10 WHERE EXISTS (\
                     SELECT 1 FROM shelter_nars WHERE project_id = ?1 \
                     AND path_hash = substr(?6, 12, 32) AND nar_hash = ?7) \
                 ON CONFLICT (project_id, commit_id, kind, system, attr) DO UPDATE SET \
                 store_path = excluded.store_path, nar_hash = excluded.nar_hash, \
                 nar_sha256 = excluded.nar_sha256, nar_size = excluded.nar_size, \
                 created_at = excluded.created_at",
            )
            .bind(project.as_bytes())
            .bind(commit)
            .bind(&build.kind)
            .bind(&build.attr)
            .bind(&build.system)
            .bind(&build.store_path)
            .bind(&build.nar_hash)
            .bind(&build.nar_sha256)
            .bind(build.nar_size)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(|err| written(err, project))?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// The package artifacts a trunk build of `commit` produced, ordered by attribute.
    pub async fn read_builds(
        &self,
        project: ProjectId,
        commit: &str,
    ) -> ApiResult<Vec<BuildArtifact>> {
        let mut builds = self.read_all_builds(project, commit).await?;
        builds.retain(|build| build.kind == "packages");
        Ok(builds)
    }

    /// Like [`Self::read_builds`], with the default dev shells.
    pub async fn read_all_builds(
        &self,
        project: ProjectId,
        commit: &str,
    ) -> ApiResult<Vec<BuildArtifact>> {
        let rows: Vec<(String, String, String, String, String, String, i64)> = sqlx::query_as(
            "SELECT kind, attr, system, store_path, nar_hash, nar_sha256, nar_size FROM \
             shelter_builds WHERE project_id = ? AND commit_id = ? ORDER BY attr, system",
        )
        .bind(project.as_bytes())
        .bind(commit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(
                |(kind, attr, system, store_path, nar_hash, nar_sha256, nar_size)| BuildArtifact {
                    kind,
                    attr,
                    system,
                    store_path,
                    nar_hash,
                    nar_sha256,
                    nar_size,
                },
            )
            .collect())
    }

    /// A transaction that sees the database as it is now.
    pub async fn read_tx(&self) -> ApiResult<sqlx::Transaction<'static, sqlx::Sqlite>> {
        Ok(self.pool.begin().await?)
    }

    /// A transaction that no other writer can come between.
    pub async fn write_tx(&self) -> ApiResult<WriteTx> {
        Ok(self.queue.begin().await?)
    }

    /// What [`Self::clean_cache`] would remove from the binary cache of `project`: all that `roots`
    /// doesn't name and that nothing it names needs at run time.
    pub async fn plan_cache_cleanup(
        tx: &mut SqliteConnection,
        project: ProjectId,
        roots: &CacheRoots,
    ) -> ApiResult<CacheCleanup> {
        let nars: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT path_hash, narinfo, nar_id FROM shelter_nars WHERE project_id = ?",
        )
        .bind(project.as_bytes())
        .fetch_all(&mut *tx)
        .await?;
        let derivers: Vec<(String, String)> = sqlx::query_as(
            "SELECT path_hash, derivation FROM shelter_nar_derivers WHERE project_id = ?",
        )
        .bind(project.as_bytes())
        .fetch_all(&mut *tx)
        .await?;
        let builds: Vec<(String, String, String, String, String)> = sqlx::query_as(
            "SELECT commit_id, kind, system, attr, store_path FROM shelter_builds \
             WHERE project_id = ? ORDER BY created_at DESC",
        )
        .bind(project.as_bytes())
        .fetch_all(&mut *tx)
        .await?;

        let path_hash = |path: &str| nix_store::parse(path).map(|(hash, _)| hash.to_owned());
        let mut kept: HashSet<String> = roots
            .paths
            .iter()
            .filter_map(|path| path_hash(path))
            .collect();
        let mut newest = HashSet::new();
        for (commit, kind, system, attr, store_path) in builds {
            let output = (kind, system, attr);
            // The first one of an output is its newest.
            let wanted = !newest.contains(&output) && roots.outputs.contains(&output);
            newest.insert(output);
            if wanted || roots.commits.contains(&commit) {
                kept.extend(path_hash(&store_path));
            }
        }
        // A build names one output of its derivation. The others belong to it.
        let derivations: HashSet<&str> = derivers
            .iter()
            .filter(|(path, derivation)| {
                kept.contains(path) || roots.derivations.contains(derivation)
            })
            .map(|(_, derivation)| derivation.as_str())
            .collect();
        kept.extend(
            derivers
                .iter()
                .filter(|(_, derivation)| derivations.contains(derivation.as_str()))
                .map(|(path, _)| path.clone()),
        );

        let narinfos: HashMap<&str, &str> = nars
            .iter()
            .map(|(hash, narinfo, _)| (hash.as_str(), narinfo.as_str()))
            .collect();
        let mut pending: Vec<String> = kept.iter().cloned().collect();
        while let Some(path) = pending.pop() {
            let Some(narinfo) = narinfos.get(path.as_str()) else {
                continue;
            };
            for reference in parse_narinfo_references(narinfo) {
                if let Some(hash) = path_hash(&reference)
                    && kept.insert(hash.clone())
                {
                    pending.push(hash);
                }
            }
        }
        let total = nars.len();
        let remove: Vec<(String, String)> = nars
            .into_iter()
            .filter(|(hash, _, _)| !kept.contains(hash))
            .map(|(hash, _, nar_id)| (hash, nar_id))
            .collect();
        Ok(CacheCleanup {
            kept: total - remove.len(),
            remove,
        })
    }

    /// Removes what `cleanup`, planned in `tx`, says from the binary cache of `project`, with the
    /// records of the builds that it was. The asset collection then removes the bytes.
    pub async fn clean_cache(
        &self,
        tx: &mut WriteTx,
        project: ProjectId,
        cleanup: &CacheCleanup,
    ) -> ApiResult<()> {
        let paths: Vec<&str> = cleanup
            .remove
            .iter()
            .map(|(hash, _)| hash.as_str())
            .collect();
        let paths = serde_json::to_string(&paths).map_err(ApiError::internal)?;
        for delete in [
            // Trunk may name one of them again.
            "DELETE FROM shelter_exports WHERE project_id = ?1 AND derivation IN (\
                 SELECT derivation FROM shelter_nar_derivers WHERE project_id = ?1 \
                 AND path_hash IN (SELECT value FROM json_each(?2)))",
            "DELETE FROM shelter_nars WHERE project_id = ? \
             AND path_hash IN (SELECT value FROM json_each(?))",
            "DELETE FROM shelter_nar_derivers WHERE project_id = ? \
             AND path_hash IN (SELECT value FROM json_each(?))",
        ] {
            sqlx::query(delete)
                .bind(project.as_bytes())
                .bind(&paths)
                .execute(&mut **tx)
                .await?;
        }
        sqlx::query(
            "DELETE FROM shelter_builds AS b WHERE project_id = ? AND NOT EXISTS (\
                 SELECT 1 FROM shelter_nars n WHERE n.project_id = b.project_id \
                 AND n.path_hash = substr(b.store_path, 12, 32))",
        )
        .bind(project.as_bytes())
        .execute(&mut **tx)
        .await?;
        // Two store paths can have the same bytes.
        let held: Vec<String> =
            sqlx::query_scalar("SELECT DISTINCT nar_id FROM shelter_nars WHERE project_id = ?")
                .bind(project.as_bytes())
                .fetch_all(&mut **tx)
                .await?;
        let held: HashSet<&str> = held.iter().map(String::as_str).collect();
        let removed: HashSet<&str> = cleanup.remove.iter().map(|(_, id)| id.as_str()).collect();
        for id in removed.difference(&held) {
            let id: AssetId = id.parse().map_err(ApiError::internal)?;
            self.assets
                .unreference(&mut *tx, &project.namespace(), &id, NARS)
                .await?;
        }
        Ok(())
    }

    /// Those of the derivations `wanted` that the binary cache of `project` lacks and that no longer
    /// failed too often, in the order to try them: the ones with the fewest failed tries first, and of
    /// these the ones that waited longest, so that slow ones don't hold up the others.
    ///
    /// `wanted` has the store paths of all outputs of each derivation, if known. A job that was interrupted
    /// recorded nothing of what it added. A derivation that the cache holds with all outputs and their
    /// closures is given apart, for the caller to record.
    pub async fn missing_exports(
        &self,
        project: ProjectId,
        wanted: &BTreeMap<String, Option<Vec<String>>>,
    ) -> ApiResult<(Vec<String>, Vec<HeldExport>)> {
        let mut tx = self.pool.begin().await?;
        let names: Vec<&String> = wanted.keys().collect();
        let known: Vec<(String, Option<bool>, Option<i64>, Option<i64>)> = sqlx::query_as(
            "SELECT wanted.value, e.published, e.tries, e.tried_at \
             FROM json_each(?2) wanted LEFT JOIN shelter_exports e \
                 ON e.project_id = ?1 AND e.derivation = wanted.value",
        )
        .bind(project.as_bytes())
        .bind(serde_json::to_string(&names).map_err(ApiError::internal)?)
        .fetch_all(&mut *tx)
        .await?;
        let mut missing: Vec<(i64, i64, String)> = Vec::new();
        let mut unrecorded = Vec::new();
        let mut held: Option<HeldPaths> = None;
        for (derivation, published, tries, tried_at) in known {
            if published == Some(true) {
                continue;
            }
            if let Some(outputs) = wanted.get(&derivation).and_then(Option::as_ref) {
                let held = match &mut held {
                    Some(held) => held,
                    None => held.insert(HeldPaths::read(&mut tx, project).await?),
                };
                if let Some(paths) = held.closures(outputs) {
                    unrecorded.push((derivation, paths));
                    continue;
                }
            }
            let tries = tries.unwrap_or(0);
            if tries < MAX_EXPORT_TRIES {
                missing.push((tries, tried_at.unwrap_or(0), derivation));
            }
        }
        missing.sort_unstable();
        let missing = missing.into_iter().map(|(_, _, drv)| drv).collect();
        Ok((missing, unrecorded))
    }

    /// Records that a job starts with `derivation`.
    pub async fn start_export(
        &self,
        project: ProjectId,
        derivation: &str,
        now: i64,
    ) -> ApiResult<()> {
        let mut tx = self.queue.begin().await?;
        sqlx::query(
            "INSERT INTO shelter_exports (project_id, derivation, tried_at) VALUES (?, ?, ?) \
             ON CONFLICT DO UPDATE SET tried_at = excluded.tried_at",
        )
        .bind(project.as_bytes())
        .bind(derivation)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|err| written(err, project))?;
        tx.commit().await?;
        Ok(())
    }

    /// Records that the cache now holds `published` completely, and that an attempt to add each of
    /// `failed` came to nothing, and why. What another job published meanwhile stays published.
    pub async fn record_exports(
        &self,
        project: ProjectId,
        published: &BTreeSet<&str>,
        failed: &BTreeMap<&str, &str>,
        now: i64,
    ) -> ApiResult<()> {
        let mut tx = self.queue.begin().await?;
        for (derivations, sql) in [
            (
                serde_json::to_string(published),
                "INSERT INTO shelter_exports (project_id, derivation, published, tried_at) \
                 SELECT ?1, value, 1, ?3 FROM json_each(?2) WHERE true \
                 ON CONFLICT DO UPDATE SET published = 1, tries = 0, error = NULL",
            ),
            (
                serde_json::to_string(failed),
                "INSERT INTO shelter_exports (project_id, derivation, tries, tried_at, error) \
                 SELECT ?1, key, 1, ?3, value FROM json_each(?2) WHERE true \
                 ON CONFLICT DO UPDATE SET tries = tries + 1, \
                     tried_at = excluded.tried_at, error = excluded.error WHERE published = 0",
            ),
        ] {
            sqlx::query(sql)
                .bind(project.as_bytes())
                .bind(derivations.map_err(ApiError::internal)?)
                .bind(now)
                .execute(&mut *tx)
                .await
                .map_err(|err| written(err, project))?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Why each of `derivations` that the binary cache of `project` lacks failed when a job last tried to
    /// add it.
    pub async fn export_errors(
        &self,
        project: ProjectId,
        derivations: &BTreeSet<&str>,
    ) -> ApiResult<HashMap<String, String>> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT derivation, error FROM shelter_exports \
             WHERE project_id = ? AND published = 0 AND error IS NOT NULL \
             AND derivation IN (SELECT value FROM json_each(?))",
        )
        .bind(project.as_bytes())
        .bind(serde_json::to_string(derivations).map_err(ApiError::internal)?)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().collect())
    }

    /// Lets the next jobs of `project` try again what others failed to add to the cache.
    pub async fn retry_exports(&self, project: ProjectId) -> ApiResult<()> {
        let mut tx = self.queue.begin().await?;
        sqlx::query("UPDATE shelter_exports SET tries = 0 WHERE project_id = ? AND published = 0")
            .bind(project.as_bytes())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// The latest `limit` commits of `project` that trunk jobs recorded builds of.
    pub async fn recent_build_commits(
        tx: &mut SqliteConnection,
        project: ProjectId,
        limit: i64,
    ) -> ApiResult<Vec<String>> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT commit_id FROM shelter_builds WHERE project_id = ? \
             GROUP BY commit_id ORDER BY MAX(created_at) DESC LIMIT ?",
        )
        .bind(project.as_bytes())
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?;
        Ok(rows)
    }

    /// Reads binary-cache summary counts and the most recently published trunk package builds.
    pub async fn read_cache_summary(
        &self,
        project: ProjectId,
        recent_limit: i64,
    ) -> ApiResult<(
        i64,
        i64,
        i64,
        Vec<(String, String, String, String, i64, i64)>,
    )> {
        let (nar_count,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM shelter_nars WHERE project_id = ?")
                .bind(project.as_bytes())
                .fetch_one(&self.pool)
                .await?;
        let (build_count, builds_bytes): (i64, i64) = sqlx::query_as(
            "SELECT COUNT(*), COALESCE(SUM(nar_size), 0) FROM shelter_builds \
             WHERE project_id = ? AND kind = 'packages'",
        )
        .bind(project.as_bytes())
        .fetch_one(&self.pool)
        .await?;
        let recent: Vec<(String, String, String, String, i64, i64)> = sqlx::query_as(
            "SELECT commit_id, attr, system, store_path, nar_size, created_at \
             FROM shelter_builds WHERE project_id = ? AND kind = 'packages' \
             ORDER BY created_at DESC, attr ASC LIMIT ?",
        )
        .bind(project.as_bytes())
        .bind(recent_limit)
        .fetch_all(&self.pool)
        .await?;
        Ok((nar_count, build_count, builds_bytes, recent))
    }

    /// Records `dix` v1 JSON closure snapshots for the package outputs built at `commit`. Of each
    /// output, the newest [`MAX_CLOSURE_SNAPSHOTS`] stay, the newest of trunk, and those of releases. Of all
    /// together the newest [`MAX_PROJECT_CLOSURE_SNAPSHOTS`] stay, with the same exceptions, for the
    /// outputs that trunk still has.
    pub async fn record_closure_snapshots(
        &self,
        project: ProjectId,
        commit: &str,
        snapshots: &[(String, String, String)],
        now: i64,
    ) -> ApiResult<()> {
        if snapshots.is_empty() {
            return Ok(());
        }
        let mut tx = self.queue.begin().await?;
        for (attr, system, snapshot_json) in snapshots {
            sqlx::query(
                "INSERT INTO shelter_closure_snapshots (project_id, commit_id, attr, system, \
                 snapshot_json, created_at) VALUES (?, ?, ?, ?, ?, ?) \
                 ON CONFLICT (project_id, commit_id, system, attr) \
                 DO UPDATE SET snapshot_json = excluded.snapshot_json, created_at = excluded.created_at",
            )
            .bind(project.as_bytes())
            .bind(commit)
            .bind(attr)
            .bind(system)
            .bind(snapshot_json)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(|err| written(err, project))?;
            // A release shows how its packages changed since the one before, and an unchanged
            // package has the closure of the last trunk job that built it.
            sqlx::query(
                "WITH recorded AS (
                     SELECT s.commit_id, s.created_at,
                         EXISTS (SELECT 1 FROM sandbox_jobs j WHERE j.project_id = ?4
                                 AND j.commit_id = s.commit_id AND j.kind = 'trunk') AS trunk
                     FROM shelter_closure_snapshots s
                     WHERE s.project_id = ?1 AND s.system = ?2 AND s.attr = ?3)
                 DELETE FROM shelter_closure_snapshots
                 WHERE project_id = ?1 AND system = ?2 AND attr = ?3
                     AND commit_id NOT IN
                         (SELECT commit_id FROM recorded ORDER BY created_at DESC LIMIT ?5)
                     AND commit_id NOT IN (SELECT commit_id FROM recorded WHERE trunk
                                           ORDER BY created_at DESC LIMIT 1)
                     AND commit_id NOT IN (SELECT commit_id FROM releases
                                           WHERE project_id = ?4 AND commit_id IS NOT NULL)",
            )
            .bind(project.as_bytes())
            .bind(system)
            .bind(attr)
            .bind(typeid::ProjectId::from_uuid(project.uuid()).as_str())
            .bind(MAX_CLOSURE_SNAPSHOTS)
            .execute(&mut *tx)
            .await?;
        }
        // Outputs come and go under ever new names. Those that trunk has now keep their newest closure.
        sqlx::query(
            "WITH extra AS MATERIALIZED (
                 SELECT system, attr, commit_id FROM shelter_closure_snapshots
                 WHERE project_id = ?1 ORDER BY created_at DESC, commit_id, system, attr
                 LIMIT -1 OFFSET ?3),
             trunk AS MATERIALIZED (
                 SELECT output.value ->> '$.system' AS system,
                     CASE output.value ->> '$.kind' WHEN 'devShells' THEN 'devShells.' ELSE '' END
                         || (output.value ->> '$.name') AS attr
                 FROM (SELECT max(id) AS id FROM sandbox_jobs
                       WHERE project_id = ?2 AND kind = 'trunk' AND manifest IS NOT NULL
                           AND EXISTS (SELECT 1 FROM extra)
                       GROUP BY target_system) newest
                     CROSS JOIN sandbox_jobs j ON j.id = newest.id
                     CROSS JOIN json_each(j.manifest, '$.outputs') output
                 WHERE output.value ->> '$.kind' IN ('packages', 'devShells'))
             DELETE FROM shelter_closure_snapshots AS s
             WHERE project_id = ?1 AND (system, attr, commit_id) IN extra
                 AND commit_id NOT IN (SELECT commit_id FROM releases
                                       WHERE project_id = ?2 AND commit_id IS NOT NULL)
                 AND NOT ((system, attr) IN trunk AND commit_id = (
                     SELECT n.commit_id FROM shelter_closure_snapshots n
                     WHERE n.project_id = ?1 AND n.system = s.system AND n.attr = s.attr
                         AND EXISTS (SELECT 1 FROM sandbox_jobs j WHERE j.project_id = ?2
                                     AND j.commit_id = n.commit_id AND j.kind = 'trunk')
                     ORDER BY n.created_at DESC LIMIT 1))",
        )
        .bind(project.as_bytes())
        .bind(typeid::ProjectId::from_uuid(project.uuid()).as_str())
        .bind(MAX_PROJECT_CLOSURE_SNAPSHOTS)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// All stored closure snapshots for `commit`, keyed by `(system, attr)`.
    pub async fn read_closure_snapshots(
        &self,
        project: ProjectId,
        commit: &str,
    ) -> ApiResult<std::collections::BTreeMap<(String, String), String>> {
        let rows: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT system, attr, snapshot_json FROM shelter_closure_snapshots \
             WHERE project_id = ? AND commit_id = ? ORDER BY system, attr",
        )
        .bind(project.as_bytes())
        .bind(commit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(system, attr, json)| ((system, attr), json))
            .collect())
    }

    /// Stored closure snapshot JSON for one `(system, attr)` at `commit`.
    pub async fn read_closure_snapshot(
        &self,
        project: ProjectId,
        commit: &str,
        system: &str,
        attr: &str,
    ) -> ApiResult<Option<String>> {
        let row: Option<String> = sqlx::query_scalar(
            "SELECT snapshot_json FROM shelter_closure_snapshots \
             WHERE project_id = ? AND commit_id = ? AND system = ? AND attr = ?",
        )
        .bind(project.as_bytes())
        .bind(commit)
        .bind(system)
        .bind(attr)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    /// The commits that recorded a closure snapshot for `(system, attr)`, newest first, of those that
    /// a trunk job built.
    pub async fn closure_commits(
        &self,
        project: ProjectId,
        system: &str,
        attr: &str,
        limit: i64,
    ) -> ApiResult<Vec<String>> {
        Ok(sqlx::query_scalar(
            "SELECT commit_id FROM shelter_closure_snapshots s \
             WHERE project_id = ?1 AND system = ?2 AND attr = ?3 AND EXISTS ( \
                 SELECT 1 FROM sandbox_jobs j \
                 WHERE j.project_id = ?5 AND j.commit_id = s.commit_id AND j.kind = 'trunk') \
             ORDER BY created_at DESC LIMIT ?4",
        )
        .bind(project.as_bytes())
        .bind(system)
        .bind(attr)
        .bind(limit)
        .bind(typeid::ProjectId::from_uuid(project.uuid()).as_str())
        .fetch_all(&self.pool)
        .await?)
    }

    /// Releases every clone snapshot of a project at once (prune: they may hold pruned
    /// objects). Returns how many there were.
    pub async fn drop_clones(&self, project: ProjectId) -> ApiResult<u64> {
        let namespace = project.namespace();
        let mut tx = self.queue.begin().await?;
        let clones: Vec<String> = sqlx::query_scalar(
            "DELETE FROM shelter_clones WHERE project_id = ? RETURNING clone_id",
        )
        .bind(project.as_bytes())
        .fetch_all(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM shelter_large_clones WHERE project_id = ?")
            .bind(project.as_bytes())
            .execute(&mut *tx)
            .await?;
        for clone_id in &clones {
            let id: AssetId = clone_id.parse().map_err(ApiError::internal)?;
            self.assets
                .unreference(&mut tx, &namespace, &id, CLONES)
                .await?;
        }
        tx.commit().await?;
        Ok(clones.len() as u64)
    }

    /// Releases those of the packs `ids` of `project` that no operation has published and no hidden
    /// ref holds, before their grace period ends.
    pub async fn release_uploads(
        &self,
        project: ProjectId,
        ids: impl Iterator<Item = &str>,
    ) -> ApiResult<()> {
        let mut tx = self.queue.begin().await?;
        for pack_id in ids {
            let released = sqlx::query(
                "DELETE FROM shelter_packs AS p \
                 WHERE project_id = ? AND pack_id = ? AND published = 0 \
                   AND NOT EXISTS (SELECT 1 FROM shelter_hidden_packs h \
                                   WHERE h.project_id = p.project_id AND h.pack_id = p.pack_id)",
            )
            .bind(project.as_bytes())
            .bind(pack_id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if released > 0 {
                let id: AssetId = pack_id.parse().map_err(ApiError::internal)?;
                self.assets
                    .unreference(&mut tx, &project.namespace(), &id, PACKS)
                    .await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }

    /// Drops the hidden refs that expired by `now` (milliseconds since the epoch), then releases the
    /// packs and clone snapshots whose grace period ended and that no hidden ref holds: uploads that no operation published within [`UPLOAD_GRACE`], and packs
    /// and snapshots superseded more than [`SUPERSEDED_GRACE`] ago. The asset collection then
    /// removes their bytes.
    pub async fn release_expired(&self, now: i64) -> ApiResult<Released> {
        let upload_cutoff = now - saturating_i64(UPLOAD_GRACE.as_millis());
        let superseded_cutoff = now - saturating_i64(SUPERSEDED_GRACE.as_millis());
        let mut tx = self.queue.begin().await?;
        sqlx::query("DELETE FROM shelter_hidden_refs WHERE expires_at <= ?")
            .bind(now)
            .execute(&mut *tx)
            .await?;
        let packs: Vec<(Vec<u8>, String)> = sqlx::query_as(
            "DELETE FROM shelter_packs AS p \
             WHERE ((published = 0 AND uploaded_at < ?) OR retired_at < ?) \
               AND NOT EXISTS (SELECT 1 FROM shelter_hidden_packs h \
                               WHERE h.project_id = p.project_id AND h.pack_id = p.pack_id) \
             RETURNING project_id, pack_id",
        )
        .bind(upload_cutoff)
        .bind(superseded_cutoff)
        .fetch_all(&mut *tx)
        .await?;
        let clones: Vec<(Vec<u8>, String)> = sqlx::query_as(
            "DELETE FROM shelter_clones WHERE retired_at < ? RETURNING project_id, clone_id",
        )
        .bind(superseded_cutoff)
        .fetch_all(&mut *tx)
        .await?;
        for (referrer, rows) in [(PACKS, &packs), (CLONES, &clones)] {
            for (project, id) in rows {
                let project = ProjectId::from_bytes(project)
                    .ok_or_else(|| ApiError::internal("stored project_id has the wrong length"))?;
                let id: AssetId = id.parse().map_err(ApiError::internal)?;
                self.assets
                    .unreference(&mut tx, &project.namespace(), &id, referrer)
                    .await?;
            }
        }
        tx.commit().await?;
        Ok(Released {
            packs: packs.len() as u64,
            clones: clones.len() as u64,
        })
    }
}

/// The user whose upload a pack is, with the most bytes that their unpublished packs may have.
#[derive(Clone, Copy)]
pub struct Uploader<'a> {
    pub user: &'a typeid::UserId,
    pub quota: u64,
}

/// The refusal of an upload of a user whose unpublished packs would have more than `quota` bytes.
pub fn over_quota(quota: u64) -> ApiError {
    ApiError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        error_code::UPLOAD_QUOTA,
        format!(
            "your uploads that no push has published may have {quota} bytes together; push what you \
             uploaded, or wait until the server drops it after 24 hours"
        ),
    )
}

async fn read_uploaded_bytes(conn: &mut SqliteConnection, user: &typeid::UserId) -> ApiResult<u64> {
    let bytes: i64 =
        sqlx::query_scalar("SELECT COALESCE(SUM(bytes), 0) FROM shelter_uploads WHERE user_id = ?")
            .bind(user.as_str())
            .fetch_one(conn)
            .await?;
    Ok(u64::try_from(bytes).unwrap_or_default())
}

/// The operation after `current`, with its view and pack list, made now by `client`.
pub fn next_op(
    current: &pb::StoredOperation,
    description: String,
    client: String,
) -> pb::StoredOperation {
    let seq = current.seq + 1;
    pb::StoredOperation {
        seq,
        timestamp_millis: now_millis(),
        description,
        client,
        view: current.view.as_ref().map(|view| pb::View {
            op_seq: seq,
            ..view.clone()
        }),
        packs: current.packs.clone(),
        ..Default::default()
    }
}

async fn project_exists(conn: &mut sqlx::SqliteConnection, project: ProjectId) -> ApiResult<bool> {
    let found: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM shelter_projects WHERE project_id = ?")
            .bind(project.as_bytes())
            .fetch_optional(conn)
            .await?;
    Ok(found.is_some())
}

/// The IDs and paths of `project` and its subprojects, the project first. Empty if the project
/// doesn't exist.
async fn family(
    conn: &mut sqlx::SqliteConnection,
    project: ProjectId,
) -> ApiResult<Vec<(ProjectId, ProjectPath)>> {
    // `,` follows `+`, so the range holds exactly the paths that start with `{path}+`.
    let rows: Vec<(Vec<u8>, String)> = sqlx::query_as(
        "SELECT m.project_id, m.path FROM shelter_projects p JOIN shelter_projects m \
           ON m.path = p.path OR (m.path > p.path || '+' AND m.path < p.path || ',') \
         WHERE p.project_id = ? ORDER BY m.path",
    )
    .bind(project.as_bytes())
    .fetch_all(conn)
    .await?;
    rows.into_iter()
        .map(|(id, path)| {
            let id = ProjectId::from_bytes(&id)
                .ok_or_else(|| ApiError::internal("stored project_id has the wrong length"))?;
            let path = ProjectPath::parse(&path)
                .ok_or_else(|| ApiError::internal(format!("stored path {path:?} is invalid")))?;
            Ok((id, path))
        })
        .collect()
}

async fn read_latest_op(
    conn: &mut sqlx::SqliteConnection,
    project: ProjectId,
) -> ApiResult<Option<pb::StoredOperation>> {
    let bytes: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT operation FROM shelter_operations WHERE project_id = ? \
         ORDER BY seq DESC LIMIT 1",
    )
    .bind(project.as_bytes())
    .fetch_optional(conn)
    .await?;
    bytes.map(|bytes| decode_op(&bytes)).transpose()
}

async fn read_hidden_refs(
    conn: &mut sqlx::SqliteConnection,
    project: ProjectId,
) -> ApiResult<Vec<HiddenRef>> {
    let rows: Vec<(String, Vec<u8>, i64)> = sqlx::query_as(
        "SELECT name, commit_id, expires_at FROM shelter_hidden_refs \
         WHERE project_id = ? ORDER BY name",
    )
    .bind(project.as_bytes())
    .fetch_all(&mut *conn)
    .await?;
    let mut refs = Vec::with_capacity(rows.len());
    for (name, commit, expires_at) in rows {
        let packs = read_hidden_packs(&mut *conn, project, &name).await?;
        refs.push(HiddenRef {
            name,
            commit: commit.into(),
            packs,
            expires_at,
        });
    }
    Ok(refs)
}

async fn read_hidden_packs(
    conn: &mut sqlx::SqliteConnection,
    project: ProjectId,
    name: &str,
) -> ApiResult<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT pack_id FROM shelter_hidden_packs WHERE project_id = ? AND name = ? \
         ORDER BY pack_id",
    )
    .bind(project.as_bytes())
    .bind(name)
    .fetch_all(conn)
    .await?)
}

async fn read_deploy_bookmarks(
    conn: &mut sqlx::SqliteConnection,
    project: ProjectId,
) -> ApiResult<DeployBookmarks> {
    let json: Option<String> = sqlx::query_scalar(
        "SELECT deploy_bookmarks FROM project_deploy_settings WHERE project_id = ?",
    )
    .bind(typeid::ProjectId::from_uuid(project.uuid()).into_string())
    .fetch_optional(conn)
    .await?;
    json.map_or_else(
        || Ok(DeployBookmarks::new()),
        |json| {
            serde_json::from_str(&json)
                .map_err(|err| ApiError::internal(format!("bad stored deploy bookmarks: {err}")))
        },
    )
}

async fn read_pinned_bookmarks(
    conn: &mut sqlx::SqliteConnection,
    project: ProjectId,
) -> ApiResult<PinnedBookmarks> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT p.bookmark, r.tag FROM release_subproject_pins p \
         JOIN releases r ON r.id = p.release_id \
         WHERE p.subproject_id = ? AND p.bookmark IS NOT NULL ORDER BY p.bookmark, r.tag",
    )
    .bind(typeid::ProjectId::from_uuid(project.uuid()).into_string())
    .fetch_all(conn)
    .await?;
    let mut pinned = PinnedBookmarks::new();
    for (bookmark, tag) in rows {
        pinned.entry(bookmark).or_default().push(tag);
    }
    Ok(pinned)
}

/// Inserts an operation and applies its pin deltas to `shelter_pins`. Returns `false` (and
/// changes nothing) if operation `op.seq` already exists.
async fn insert_op(
    tx: &mut sqlx::SqliteConnection,
    project: ProjectId,
    op: &pb::StoredOperation,
) -> ApiResult<bool> {
    let inserted = sqlx::query(
        "INSERT INTO shelter_operations (project_id, seq, operation) VALUES (?, ?, ?) \
         ON CONFLICT DO NOTHING",
    )
    .bind(project.as_bytes())
    .bind(op.seq as i64)
    .bind(op.encode_to_vec())
    .execute(&mut *tx)
    .await
    .map_err(|err| written(err, project))?
    .rows_affected();
    if inserted != 1 {
        return Ok(false);
    }
    for id in &op.removed_pins {
        sqlx::query("DELETE FROM shelter_pins WHERE project_id = ? AND commit_id = ?")
            .bind(project.as_bytes())
            .bind(&id[..])
            .execute(&mut *tx)
            .await?;
    }
    for id in &op.added_pins {
        sqlx::query(
            "INSERT INTO shelter_pins (project_id, commit_id) VALUES (?, ?) ON CONFLICT DO NOTHING",
        )
        .bind(project.as_bytes())
        .bind(&id[..])
        .execute(&mut *tx)
        .await?;
    }
    Ok(true)
}

/// The error of a write for `project`: a foreign key violation means the project was deleted
/// while the request was in flight.
fn written(err: sqlx::Error, project: ProjectId) -> ApiError {
    match err.as_database_error() {
        Some(db) if db.is_foreign_key_violation() => gone(project),
        _ => err.into(),
    }
}

fn gone(project: ProjectId) -> ApiError {
    ApiError::not_found(
        error_code::PROJECT_NOT_FOUND,
        format!("project {} no longer exists", hex::encode(project.0)),
    )
}

/// How long the store may send nothing during a read. The S3 client has no limit of its own.
const STORE_IDLE: Duration = Duration::from_secs(30);

/// Fails once `work` of the store takes longer than [`STORE_IDLE`].
async fn in_time<T>(work: impl Future<Output = T>) -> ApiResult<T> {
    tokio::time::timeout(STORE_IDLE, work).await.map_err(|_| {
        let seconds = STORE_IDLE.as_secs();
        ApiError::internal(format!("the store sent nothing for {seconds} seconds"))
    })
}

/// How long the store may take for one part of what it stores, which has 8 MiB up to 8 GiB in all.
const STORE_PUT_IDLE: Duration = Duration::from_secs(5 * 60);

/// Runs `put` with `body`. Fails once it neither reads on nor ends for `idle`, not counting the
/// time that it waits for `body` itself.
async fn put_in_time<R, F>(
    idle: Duration,
    body: R,
    put: impl FnOnce(TimedReader<R>) -> F,
) -> ApiResult<AssetId>
where
    F: Future<Output = ApiResult<AssetId>>,
{
    let busy_since = Arc::new(Mutex::new(Some(Instant::now())));
    let mut put = std::pin::pin!(put(TimedReader {
        body,
        busy_since: busy_since.clone(),
    }));
    loop {
        let since = *busy_since.lock();
        let deadline = since.unwrap_or_else(Instant::now) + idle;
        if let Ok(done) = tokio::time::timeout_at(deadline, &mut put).await {
            return done;
        }
        if since.is_some() && *busy_since.lock() == since {
            let seconds = idle.as_secs();
            return Err(ApiError::internal(format!(
                "the store took nothing for {seconds} seconds"
            )));
        }
    }
}

/// The body of a [`put_in_time`].
struct TimedReader<R> {
    body: R,
    /// Since when the store works on what it has read; `None` while it waits for the body.
    busy_since: Arc<Mutex<Option<Instant>>>,
}

impl<R: AsyncRead + Unpin> AsyncRead for TimedReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let read = Pin::new(&mut self.body).poll_read(context, buffer);
        *self.busy_since.lock() = read.is_ready().then(Instant::now);
        read
    }
}

/// The bytes of `read` in pieces. A store that sends nothing for [`STORE_IDLE`] ends them with an
/// error.
pub fn pieces(read: AssetBytes) -> impl Stream<Item = ApiResult<Bytes>> + Send + 'static {
    let stream = read.into_body().into_data_stream();
    futures::stream::unfold(Some(stream), |stream| async move {
        let mut stream = stream?;
        let piece = match in_time(stream.next()).await {
            Ok(piece) => {
                piece?.map_err(|err| ApiError::internal(format!("asset read failed: {err}")))
            }
            Err(err) => Err(err),
        };
        let rest = piece.is_ok().then_some(stream);
        Some((piece, rest))
    })
}

/// A response with all the bytes of `read`, from [`pieces`].
pub fn stored_response(read: AssetBytes) -> Response {
    let length = [(header::CONTENT_LENGTH, read.length())];
    let pieces = pieces(read).inspect_err(|err| tracing::error!("a download broke off: {err}"));
    (length, Body::from_stream(pieces)).into_response()
}

async fn read_all(read: AssetBytes) -> ApiResult<Bytes> {
    let mut pieces: Vec<Bytes> = pieces(read).try_collect().await?;
    if pieces.len() == 1 {
        return Ok(pieces.remove(0));
    }
    let mut bytes = BytesMut::with_capacity(pieces.iter().map(Bytes::len).sum());
    for piece in pieces {
        bytes.extend_from_slice(&piece);
    }
    Ok(bytes.freeze())
}

fn config_id(config: &pb::ProjectConfig) -> ApiResult<ProjectId> {
    ProjectId::from_bytes(&config.project_id)
        .ok_or_else(|| ApiError::internal("project config has a bad project_id"))
}

fn decode_config(bytes: &[u8]) -> ApiResult<pb::ProjectConfig> {
    pb::ProjectConfig::decode(bytes).map_err(ApiError::internal)
}

fn decode_op(bytes: &[u8]) -> ApiResult<pb::StoredOperation> {
    pb::StoredOperation::decode(bytes).map_err(ApiError::internal)
}

pub fn unknown_pack(pack_id: &str) -> ApiError {
    ApiError::bad_request(
        error_code::UNKNOWN_PACK,
        format!("pack {pack_id} has not been uploaded"),
    )
}

pub fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map_or(0, |since| saturating_i64(since.as_millis()))
}

#[cfg(test)]
mod store_tests {
    use tokio::io::AsyncReadExt as _;

    use super::*;

    #[tokio::test]
    async fn a_put_fails_when_the_store_stops_but_not_when_its_body_is_slow() {
        let id: AssetId = "0".repeat(64).parse().unwrap();
        let idle = Duration::from_millis(100);
        let stuck = put_in_time(idle, &b"abc"[..], |mut body| async move {
            body.read_u8().await?;
            std::future::pending().await
        });
        assert!(stuck.await.is_err());

        let (mut writer, reader) = tokio::io::duplex(8);
        let slow = put_in_time(idle, reader, |mut body| async move {
            body.read_to_end(&mut Vec::new()).await?;
            Ok(id)
        });
        let write = async move {
            tokio::time::sleep(3 * idle).await;
            tokio::io::AsyncWriteExt::write_all(&mut writer, b"abc")
                .await
                .unwrap();
        };
        let (stored, ()) = tokio::join!(slow, write);
        stored.unwrap();
    }
}
