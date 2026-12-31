//! Storage of hosted projects: Treat Assets for the bytes, SQLite for the records.
//!
//! ```text
//! shelter_store        the store ID, and shelter_store_owner who may delete there (`store_id.rs`)
//! shelter_restored     which backup this database is from (`restore.rs`)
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
//! shelter_site_nars    the NARs of a project's hosted sites, each with the index of its files, and the
//!                      compressed closures of its apps
//! shelter_database_backups  the backups of this database (`database_backups.rs`)
//! shelter_kept_packs   packs that only these still need
//! Assets               pack files, clone snapshots, release archives, and NARs, one namespace per project
//!
//! A pack file is an Asset whose ID, the SHA-256 of its bytes, is the pack ID. Each project has
//! its own asset namespace, the hex of its `project_id`. A pack is referenced by the referrer
//! [`PACKS`] from its upload until [`Storage::release_expired`] releases it: an upload that no
//! operation published after [`UPLOAD_GRACE`] (or at once, if a push finds that no push can ever
//! publish it: [`Storage::release_uploads`]), or a pack that the latest operation stopped
//! listing (compaction, prune) after [`SUPERSEDED_GRACE`]. A pack of a hidden ref is kept for as
//! long as that ref, too. When an operation stops listing a pack, [`KEPT`] references it as well, until no backup of
//! the database is left from before. Requests only read what [`PACKS`] references, so nobody can read such a pack after
//! the grace, or push it again by its ID. Clone snapshots work the same way with
//! the referrer [`CLONES`]; each snapshot has a `kind`, the protocol it answers ([`CloneKind`]). A
//! release archive is referenced by [`ARCHIVES`], and the NAR bytes of the binary cache by
//! [`NARS`], for as long as the project lives or until the cache is cleaned
//! ([`Storage::clean_cache`]). [`SITES`] references the NARs of hosted sites until
//! [`Storage::trim_sites`], so neither removes what the other keeps. [`Storage::clean_up`] then removes the bytes that
//! nothing references. The rest of the time, the collection of the asset service is on hold.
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
use treat::assets::AssetError;
use treat::assets::AssetId;
use treat::assets::AssetNamespace;
use treat::assets::AssetPart;
use treat::assets::AssetService;
use treat::assets::ByteRange;
use treat::assets::CollectionHold;
use treat::assets::DirectoryStore;
use treat::assets::S3Store;
use treat::assets::sqlx::SqliteConnection;
use treat::assets::sqlx::SqlitePool;
use treat::assets::sqlx::query::Query;
use treat::assets::sqlx::sqlite::SqliteArguments;
use treat::assets::sqlx::sqlite::SqliteConnectOptions;
use treat::assets::sqlx::sqlite::SqliteJournalMode;
use treat::assets::sqlx::{self, Sqlite};
use treat::axum::body::Body;
use treat::axum::http::{StatusCode, header};
use treat::axum::response::{IntoResponse as _, Response};
use treat::sqlite::{WriteQueue, WriteTx};
use uuid::Uuid;

use crate::server::background::Background;
use crate::server::data_lock;
use crate::server::database_backups;
use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::num::saturating_i64;
use crate::server::pack_file::PackFile;
use crate::server::project::MOVE_PREFIX;
use crate::server::project::PackMeta;
use crate::server::project::SERVER_CLIENT;
use crate::server::store_id::{self, Places, TakeOver};
use crate::server::stored_files::StoredFiles;
use crate::server::typeid;

pub const PACKS: &str = "packs";
pub const KEPT: &str = "kept";
pub const CLONES: &str = "clones";
pub const ARCHIVES: &str = "archives";
pub const NARS: &str = "nars";
pub const SITES: &str = "sites";
pub const APP_DATA: &str = "app-data";

/// How many times a writer tries to publish an operation while other writers take its sequence
/// number first.
pub const MAX_PUBLISH_ATTEMPTS: usize = 5;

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

/// The tables of the records, which every start creates if they are missing.
const TABLES: &str = r#"
-- One row: the store ID (`store_id.rs`).
CREATE TABLE IF NOT EXISTS shelter_store (
    one INTEGER NOT NULL PRIMARY KEY CHECK (one = 1),
    id TEXT NOT NULL
);
-- One row: the value that the store has too, as long as this database is the one that may delete files there.
CREATE TABLE IF NOT EXISTS shelter_store_owner (
    one INTEGER NOT NULL PRIMARY KEY CHECK (one = 1),
    owner TEXT NOT NULL,
    -- When it took the store over from another copy, in milliseconds since the epoch, and the highest number of a backup
    -- that was there then. 0 if it never did.
    taken_at INTEGER NOT NULL DEFAULT 0,
    last_number INTEGER NOT NULL DEFAULT 0
);
-- One row, if the database is from a backup (`restore.rs`). Times are in milliseconds since the epoch.
CREATE TABLE IF NOT EXISTS shelter_restored (
    one INTEGER NOT NULL PRIMARY KEY CHECK (one = 1),
    -- The number of the backup, and when the database was as in it.
    number INTEGER NOT NULL,
    made_at INTEGER NOT NULL,
    restored_at INTEGER NOT NULL,
    -- The restore in `shelter_restores`.
    restore TEXT NOT NULL,
    -- 1 until an admin has looked (`restore::is_held`).
    held INTEGER NOT NULL DEFAULT 1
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
CREATE INDEX IF NOT EXISTS shelter_clones_by_view ON shelter_clones (project_id, kind, view_key);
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
    -- The `.narinfo` text, unsigned. The signature is added when it is served.
    narinfo TEXT NOT NULL,
    -- The asset ID of the NAR bytes (the SHA-256 of their bytes, hex).
    nar_id TEXT NOT NULL,
    -- When the NAR entered the cache, in milliseconds since the epoch.
    created_at INTEGER NOT NULL,
    PRIMARY KEY (project_id, path_hash)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS shelter_nars_by_nar ON shelter_nars (project_id, nar_hash);
CREATE TABLE IF NOT EXISTS shelter_nar_derivers (
    project_id BLOB NOT NULL REFERENCES shelter_projects (project_id),
    path_hash TEXT NOT NULL,
    -- The store path of the derivation. A path can be the output of several, when only how their
    -- sources are fetched differs.
    derivation TEXT NOT NULL,
    PRIMARY KEY (project_id, path_hash, derivation)
) WITHOUT ROWID;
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
-- The NARs of hosted sites and the compressed closures of apps, each referenced by `SITES`. Not
-- `WITHOUT ROWID`, where a search by the key reads whole rows.
CREATE TABLE IF NOT EXISTS shelter_site_nars (
    project_id BLOB NOT NULL REFERENCES shelter_projects (project_id),
    -- The asset ID of the bytes.
    nar_id TEXT NOT NULL,
    -- Their number, with those of `files`.
    size INTEGER NOT NULL,
    -- The `site_files::Index` of a site, JSON. `{}` for an app. Last, so that the others are read without it.
    files TEXT NOT NULL,
    PRIMARY KEY (project_id, nar_id)
);
-- The backups of the data of apps, each referenced by `APP_DATA`. `project_app_backups` says what they are.
CREATE TABLE IF NOT EXISTS shelter_app_backups (
    project_id BLOB NOT NULL REFERENCES shelter_projects (project_id),
    asset_id TEXT NOT NULL,
    PRIMARY KEY (project_id, asset_id)
) WITHOUT ROWID;
-- One row: a value that only the right `secrets.key` opens (`secrets.rs`).
CREATE TABLE IF NOT EXISTS shelter_secrets_key (
    one INTEGER NOT NULL PRIMARY KEY CHECK (one = 1),
    sealed BLOB NOT NULL
);
-- The backups of this database in the store, also one that is being made.
CREATE TABLE IF NOT EXISTS shelter_database_backups (
    -- No number comes twice.
    number INTEGER NOT NULL PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    -- When the database was as in the backup, in milliseconds since the epoch.
    made_at INTEGER NOT NULL,
    -- Bytes in the store. NULL until all of it is there, and once it has to go.
    bytes INTEGER,
    -- When a test could restore it.
    tested_at INTEGER,
    -- What a test found.
    error TEXT,
    -- It has to go. Until its files are gone, its packs stay, too.
    is_deleted INTEGER NOT NULL DEFAULT 0
);
-- One row, once the first backup began, or an admin answered.
CREATE TABLE IF NOT EXISTS shelter_backup_state (
    one INTEGER NOT NULL PRIMARY KEY CHECK (one = 1),
    last_number INTEGER NOT NULL DEFAULT 0,
    -- The minutes between two backups, as the server was started last. 0 makes none.
    minutes INTEGER NOT NULL DEFAULT 0,
    -- Since when no backup or test succeeds, in milliseconds since the epoch, and why the last one failed.
    failing_since INTEGER,
    error TEXT,
    -- The start of the SHA-256 of the `secrets.key` that an admin has a copy of, and when they said so.
    key_copied TEXT,
    key_copied_at INTEGER
);
-- Packs that no operation lists any more, each referenced by `KEPT` for the backups that may name it.
CREATE TABLE IF NOT EXISTS shelter_kept_packs (
    project_id BLOB NOT NULL REFERENCES shelter_projects (project_id),
    pack_id TEXT NOT NULL,
    -- The last backup that began before the operation that dropped it.
    backup INTEGER NOT NULL,
    PRIMARY KEY (project_id, pack_id)
) WITHOUT ROWID;
-- Not `WITHOUT ROWID` either.
CREATE TABLE IF NOT EXISTS shelter_closure_snapshots (
    project_id BLOB NOT NULL REFERENCES shelter_projects (project_id),
    commit_id TEXT NOT NULL,
    attr TEXT NOT NULL,
    system TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    -- Up to 512 KiB. Last, so that the others are read without it.
    snapshot_json TEXT NOT NULL,
    PRIMARY KEY (project_id, commit_id, system, attr)
);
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
-- Each time that this database may have gone back to an older one, with each project that it had. The operations after
-- `seq` that the project had are lost, and the next ones got their numbers again. What `seq` or one before it started
-- outside of this server may have happened since.
CREATE TABLE IF NOT EXISTS shelter_restores (
    project_id BLOB NOT NULL REFERENCES shelter_projects (project_id) ON DELETE CASCADE,
    -- From 1 for each project.
    nth INTEGER NOT NULL,
    -- Random hex, the same for all projects.
    id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    PRIMARY KEY (project_id, nth)
) WITHOUT ROWID;
"#;

/// Notes that the database goes back to an older one, or may. Takes the ID in `shelter_restores`.
pub(crate) const GOES_BACK: &str = "INSERT INTO shelter_restores (project_id, nth, id, seq)
     SELECT o.project_id,
            1 + (SELECT count(*) FROM shelter_restores r WHERE r.project_id = o.project_id),
            ?, max(o.seq)
     FROM shelter_operations o GROUP BY o.project_id";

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

    /// The ID of its row in `projects`.
    pub(super) fn row_id(&self) -> String {
        typeid::ProjectId::from_uuid(self.uuid()).into_string()
    }

    /// The asset namespace of the project's packs and clone snapshots.
    pub(super) fn namespace(&self) -> AssetNamespace {
        AssetNamespace::new(hex::encode(self.0))
    }
}

/// Where the asset service keeps the bytes.
#[derive(Clone)]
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

/// The bookmarks that only some pushes and merges may move ([`crate::server::push`]).
#[derive(Debug, PartialEq, Eq)]
pub struct ProtectedBookmarks {
    /// The default bookmark.
    pub trunk: String,
    /// Those whose pushes run the project's effects, as its deploy settings list them.
    pub deploy: BTreeSet<String>,
    /// Those that releases of the parent of a subproject pin
    /// ([`release_pins`](crate::server::release_pins)), each with the tags of these releases.
    pub pinned: BTreeMap<String, Vec<String>>,
}

/// What an operation was checked against, besides the operation before it.
#[derive(Clone, Copy)]
pub enum Known<'a> {
    Nothing,
    /// The protected bookmarks, for a push that changes a bookmark.
    Protected(&'a ProtectedBookmarks),
    /// The hidden refs, for a prune that kept what they need.
    Hidden(&'a [HiddenRef]),
}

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

/// The latest operation of a project, with what belongs to it.
#[derive(Default)]
pub struct Latest {
    pub op: pb::StoredOperation,
    /// The commits that are pinned after it.
    pub pins: BTreeSet<Bytes>,
    /// The restores of the server from a backup before it, the first one first.
    pub restores: Vec<pb::Restore>,
}

pub struct Storage {
    pub(super) pool: SqlitePool,
    /// Each write transaction takes a turn of the file's write queue, which the asset service and
    /// treat-auth share, so none of them fails with `database is locked`.
    pub(super) queue: WriteQueue,
    pub(super) assets: AssetService,
    description: String,
    /// The local directory of the database, which also holds the jj caches (`jj/`).
    local_dir: PathBuf,
    places: Places,
    /// Where the bytes of the assets are, if that is a local directory.
    assets_dir: Option<PathBuf>,
    /// The other files in the same store.
    files: StoredFiles,
    /// Whether the collection of the assets only runs in [`Self::clean_up`], as in a server.
    holds: bool,
    hold: tokio::sync::Mutex<Option<CollectionHold>>,
}

/// The directory of the `database`.
pub(crate) fn data_dir(database: &Path) -> PathBuf {
    let dir = database.parent().filter(|dir| !dir.as_os_str().is_empty());
    dir.unwrap_or(Path::new(".")).to_owned()
}

impl Storage {
    /// Opens the SQLite database at `database`, creating it if needed, and the asset service on
    /// `blobs`, then creates the tables. With `collect`, [`Self::clean_up`] removes unreferenced
    /// Assets after their grace horizon; only the serving process collects. It fails, and changes
    /// nothing, if `blobs` belongs to another database ([`Places`]).
    pub async fn open(database: &Path, blobs: Blobs, collect: bool) -> anyhow::Result<Self> {
        let local_dir = data_dir(database);
        std::fs::create_dir_all(&local_dir)
            .with_context(|| format!("failed to create {}", local_dir.display()))?;
        let places = Places::new(database, &local_dir, &blobs)?;
        let files = StoredFiles::new(&blobs)?;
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
        let mut assets_dir = None;
        let (builder, location) = match blobs {
            Blobs::Directory(root) => {
                std::fs::create_dir_all(&root)
                    .with_context(|| format!("failed to create {}", root.display()))?;
                let root = std::fs::canonicalize(&root)?;
                let location = root.display().to_string();
                assets_dir = Some(root.clone());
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
        let builder = match collect {
            true => builder.collect_after(COLLECT_AFTER),
            false => builder,
        };
        let assets = builder.database(pool.clone()).build();
        sqlx::raw_sql(TABLES).execute(&pool).await?;
        // Before the migration of the assets, which starts the collection.
        if collect && let Err(err) = places.bind(&pool).await {
            pool.close().await;
            return Err(err);
        }
        // `treat dev` starts the next server while the last one would still have it.
        let holds = collect && !data_lock::in_dev_session();
        let hold = match holds {
            true => Some(assets.hold_collection().await?),
            false => None,
        };
        assets.migrate().await?;
        let description = format!("{location} (records in {})", database.display());
        Ok(Self {
            queue: WriteQueue::new(pool.clone()),
            pool,
            assets,
            description,
            local_dir,
            places,
            assets_dir,
            files,
            holds,
            hold: hold.into(),
        })
    }

    /// Fails if this server must not delete anything in the store, with [`TakenOver`](store_id::TakenOver) if another
    /// one took it over.
    pub(crate) async fn check_owner(&self) -> anyhow::Result<()> {
        self.places.check_owner(&self.pool).await
    }

    /// Deletes the bytes that nothing references any more, until the server stops. Call [`Self::check_owner`] right
    /// before: they may be those of another server.
    pub(crate) async fn clean_up(&self, background: &Background) -> anyhow::Result<()> {
        if !self.holds {
            return Ok(());
        }
        let mut hold = self.hold.lock().await;
        drop(hold.take());
        let collected = background.until_stop(self.assets.collect(None, None));
        let collected = collected.await;
        // Also after a stop. The store can be that of another server by now, and what still runs here can take long.
        *hold = Some(self.assets.hold_collection().await?);
        collected.transpose()?;
        Ok(())
    }

    /// Makes the files in `blobs`, and those beside the `database`, the ones of this database: after a day, the server
    /// deletes all that it doesn't list.
    pub async fn adopt(database: &Path, blobs: Blobs) -> anyhow::Result<()> {
        let places = Places::new(database, &data_dir(database), &blobs)?;
        let storage = Self::open(database, blobs, false).await?;
        // This may be an older copy than the one that clients know.
        let goes_back = sqlx::query(GOES_BACK).bind(store_id::random()?);
        goes_back.execute(&storage.pool).await?;
        let mut taken = TakeOver::read(&storage.pool).await?;
        taken.at = now_millis();
        places.adopt(&storage.pool, &taken).await?;
        // Until here, a server that used the files could still make more.
        taken.last_number = database_backups::skip_newer(&storage).await?;
        taken.write(&storage.pool).await?;
        storage.pool.close().await;
        Ok(())
    }

    /// Checks that `blobs` and the files beside the `database` belong to it, as the server does before it starts, and
    /// marks those that are empty. For a command that makes files there.
    pub async fn bind(&self, database: &Path, blobs: &Blobs) -> anyhow::Result<()> {
        let places = Places::new(database, &self.local_dir, blobs)?;
        places.bind(&self.pool).await
    }

    /// The directory with the bytes of the assets, unless they are in S3.
    pub fn assets_dir(&self) -> Option<&Path> {
        self.assets_dir.as_deref()
    }

    /// The files with names of their own beside the assets.
    pub(crate) fn files(&self) -> &StoredFiles {
        &self.files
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
        insert_op(&mut tx, id, op).await?;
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
        ids.into_iter().map(|id| stored_id(&id)).collect()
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
                KEPT,
                "DELETE FROM shelter_kept_packs WHERE project_id = ? RETURNING pack_id",
            ),
            (
                NARS,
                "DELETE FROM shelter_nars WHERE project_id = ? RETURNING nar_id",
            ),
            (
                SITES,
                "DELETE FROM shelter_site_nars WHERE project_id = ? RETURNING nar_id",
            ),
            (
                APP_DATA,
                "DELETE FROM shelter_app_backups WHERE project_id = ? RETURNING asset_id",
            ),
        ] {
            let ids: Vec<String> = sqlx::query_scalar(delete)
                .bind(project.as_bytes())
                .fetch_all(&mut **tx)
                .await?;
            for id in ids {
                self.unreference(tx, project, &id, referrer).await?;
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
                Ok((stored_path(&path)?, decode_config(&config)?, seq as u64))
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

    /// Reads the latest operation of a project, with what belongs to it, in one read
    /// transaction.
    pub async fn latest(&self, project: ProjectId) -> ApiResult<Option<Latest>> {
        let mut tx = self.pool.begin().await?;
        let Some(op) = read_latest_op(&mut tx, project).await? else {
            return Ok(None);
        };
        let pins: Vec<Vec<u8>> =
            sqlx::query_scalar("SELECT commit_id FROM shelter_pins WHERE project_id = ?")
                .bind(project.as_bytes())
                .fetch_all(&mut *tx)
                .await?;
        let restores: Vec<(String, i64)> = sqlx::query_as(
            "SELECT id, seq FROM shelter_restores WHERE project_id = ? ORDER BY nth",
        )
        .bind(project.as_bytes())
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let restores = restores.into_iter().map(|(id, seq)| {
            let id = hex::decode(id).map_err(ApiError::internal)?.into();
            let op_seq = seq as u64;
            Ok(pb::Restore { id, op_seq })
        });
        Ok(Some(Latest {
            op,
            pins: pins.into_iter().map(Bytes::from).collect(),
            restores: restores.collect::<ApiResult<_>>()?,
        }))
    }

    pub async fn latest_seq(&self, project: ProjectId) -> ApiResult<Option<u64>> {
        read_latest_seq(&mut *self.pool.acquire().await?, project).await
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
        self.publish_checked(project, op, Known::Nothing).await
    }

    /// The path of `project` now.
    pub async fn path(&self, project: ProjectId) -> ApiResult<ProjectPath> {
        let path: Option<String> =
            sqlx::query_scalar("SELECT path FROM shelter_projects WHERE project_id = ?")
                .bind(project.as_bytes())
                .fetch_optional(&self.pool)
                .await?;
        stored_path(&path.ok_or_else(|| gone(project))?)
    }

    /// The default bookmark of `project`.
    pub async fn default_bookmark(&self, project: ProjectId) -> ApiResult<String> {
        read_default_bookmark(&mut *self.pool.acquire().await?, project).await
    }

    /// The protected bookmarks of `project` now.
    pub async fn protected_bookmarks(&self, project: ProjectId) -> ApiResult<ProtectedBookmarks> {
        read_protected_bookmarks(&mut *self.pool.acquire().await?, project).await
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
        .bind(project.row_id())
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// [`Storage::publish_op`] of an operation that was checked against `known`: when that has
    /// changed since, it also returns `false` and publishes nothing, so that the caller checks again.
    pub async fn publish_checked(
        &self,
        project: ProjectId,
        op: &pb::StoredOperation,
        known: Known<'_>,
    ) -> ApiResult<bool> {
        let mut tx = self.queue.begin().await?;
        if !insert_op(&mut tx, project, op).await? {
            return Ok(false);
        }
        let holds = match known {
            Known::Nothing => true,
            Known::Protected(protected) => {
                read_protected_bookmarks(&mut tx, project).await? == *protected
            }
            Known::Hidden(hidden) => read_hidden_refs(&mut tx, project).await? == hidden,
        };
        if !holds {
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
        let mut dropped = published;
        dropped.retain(|id| !op.packs.contains(id));
        for pack_id in &dropped {
            sqlx::query(
                "UPDATE shelter_packs SET retired_at = ? WHERE project_id = ? AND pack_id = ?",
            )
            .bind(op.timestamp_millis)
            .bind(project.as_bytes())
            .bind(pack_id)
            .execute(&mut *tx)
            .await?;
        }
        self.keep_packs(&mut tx, project, &dropped).await?;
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
        let latest = read_latest_seq(&mut tx, project).await?;
        if latest.ok_or_else(|| gone(project))? != seq {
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
        let delete =
            sqlx::query("DELETE FROM shelter_hidden_refs WHERE project_id = ? AND name = ?")
                .bind(project.as_bytes())
                .bind(name);
        self.write(project, delete).await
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
            if read_uploaded_bytes(&mut tx, user).await? > quota {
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
        let byte_range = match range {
            Some(range) if range.is_empty() => {
                return Err(ApiError::internal("empty read of a pack file"));
            }
            Some(range) => Some(ByteRange::Closed(range.start, range.end - 1)),
            None => None,
        };
        let Some(read) = self.read_asset(project, pack_id, PACKS, byte_range).await? else {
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

    /// Opens the asset `id`, or `range` of it. `None` if `referrer` has none with that ID.
    pub(crate) async fn read_asset(
        &self,
        project: ProjectId,
        id: &str,
        referrer: &str,
        range: Option<ByteRange>,
    ) -> ApiResult<Option<AssetBytes>> {
        let Ok(id) = id.parse::<AssetId>() else {
            return Ok(None);
        };
        let namespace = project.namespace();
        Ok(in_time(self.assets.read(&namespace, &id, referrer, range)).await??)
    }

    /// Opens the backup `id`. `None` if it is gone, though the rest of the store is there.
    pub(super) async fn read_backup(
        &self,
        project: ProjectId,
        id: &str,
    ) -> ApiResult<Option<AssetBytes>> {
        let Ok(id) = id.parse::<AssetId>() else {
            return Ok(None);
        };
        let namespace = project.namespace();
        let read = in_time(self.assets.read(&namespace, &id, APP_DATA, None)).await?;
        if let Err(AssetError::Store(error)) = &read
            && (error.kind() == std::io::ErrorKind::NotFound
                // The answer of an S3 server, of which the asset service keeps only the text.
                || error.to_string().contains(" gave status 404"))
            // As with a file system that isn't mounted, or a bucket that is gone.
            && in_time(self.places.has_assets(&self.pool))
                .await?
                .map_err(ApiError::internal)?
        {
            return Ok(None);
        }
        Ok(read?)
    }

    pub(super) async fn unreference(
        &self,
        tx: &mut WriteTx,
        project: ProjectId,
        id: &str,
        referrer: &str,
    ) -> ApiResult<()> {
        let id: AssetId = id.parse().map_err(ApiError::internal)?;
        let namespace = project.namespace();
        self.assets
            .unreference(tx, &namespace, &id, referrer)
            .await?;
        Ok(())
    }

    /// Runs one statement that writes to `project`.
    pub(super) async fn write(
        &self,
        project: ProjectId,
        statement: Query<'_, Sqlite, SqliteArguments>,
    ) -> ApiResult<()> {
        let mut tx = self.queue.begin().await?;
        let written = statement.execute(&mut *tx).await;
        written.map_err(|err| self::written(err, project))?;
        tx.commit().await?;
        Ok(())
    }

    /// Puts the bytes of `body` into the store. Fails when the store takes nothing for
    /// [`STORE_PUT_IDLE`].
    pub(super) async fn put(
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
        let large = sqlx::query(
            "INSERT INTO shelter_large_clones (project_id, kind, bytes, commits) \
             VALUES (?, ?, ?, ?) ON CONFLICT (project_id, kind) \
             DO UPDATE SET bytes = excluded.bytes, commits = excluded.commits",
        )
        .bind(project.as_bytes())
        .bind(kind.as_str())
        .bind(saturating_i64(bytes))
        .bind(saturating_i64(commits as u64));
        self.write(project, large).await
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
        self.read_asset(project, clone_id, CLONES, None).await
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
        self.read_asset(project, archive_id, ARCHIVES, None).await
    }

    /// A transaction that sees the database as it is now.
    /// Puts the bytes of a backup into the store. They stay only if [`Self::reference_backup`] follows.
    pub(crate) async fn put_backup(
        &self,
        project: ProjectId,
        body: impl AsyncRead + Unpin,
    ) -> ApiResult<String> {
        Ok(self.put(&project.namespace(), body).await?.to_string())
    }

    /// The open transaction that keeps the backup `asset`, for the caller to write its row in.
    pub(crate) async fn reference_backup(
        &self,
        project: ProjectId,
        asset: &str,
    ) -> ApiResult<WriteTx> {
        let mut tx = self.queue.begin().await?;
        sqlx::query("INSERT INTO shelter_app_backups (project_id, asset_id) VALUES (?, ?)")
            .bind(project.as_bytes())
            .bind(asset)
            .execute(&mut *tx)
            .await
            .map_err(|err| written(err, project))?;
        let id: AssetId = asset.parse().map_err(ApiError::internal)?;
        let namespace = project.namespace();
        (self.assets)
            .reference(&mut tx, &namespace, &id, APP_DATA)
            .await?;
        Ok(tx)
    }

    /// Lets the bytes of the backup `asset` go once `tx` is committed.
    pub(super) async fn drop_backup(
        &self,
        tx: &mut WriteTx,
        project: ProjectId,
        asset: &str,
    ) -> ApiResult<()> {
        sqlx::query("DELETE FROM shelter_app_backups WHERE project_id = ? AND asset_id = ?")
            .bind(project.as_bytes())
            .bind(asset)
            .execute(&mut **tx)
            .await?;
        self.unreference(tx, project, asset, APP_DATA).await
    }

    /// Lets the backups go whose rows are gone, as after `secrets.key` was lost.
    pub(super) async fn drop_lost_backups(&self) -> ApiResult<()> {
        let mut tx = self.queue.begin().await?;
        let lost: Vec<(Vec<u8>, String)> = sqlx::query_as(
            "SELECT project_id, asset_id FROM shelter_app_backups
             WHERE asset_id NOT IN (SELECT asset_id FROM project_app_backups WHERE asset_id IS NOT NULL)",
        )
        .fetch_all(&mut *tx)
        .await?;
        for (project, asset) in lost {
            self.drop_backup(&mut tx, stored_id(&project)?, &asset)
                .await?;
        }
        Ok(tx.commit().await?)
    }

    pub async fn read_tx(&self) -> ApiResult<sqlx::Transaction<'static, sqlx::Sqlite>> {
        Ok(self.pool.begin().await?)
    }

    /// A transaction that no other writer can come between.
    pub async fn write_tx(&self) -> ApiResult<WriteTx> {
        Ok(self.queue.begin().await?)
    }

    /// Releases every clone snapshot of a project at once (prune: they may hold pruned
    /// objects). Returns how many there were.
    pub async fn drop_clones(&self, project: ProjectId) -> ApiResult<u64> {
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
        for id in &clones {
            self.unreference(&mut tx, project, id, CLONES).await?;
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
                self.unreference(&mut tx, project, pack_id, PACKS).await?;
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
                let project = stored_id(project)?;
                self.unreference(&mut tx, project, id, referrer).await?;
            }
        }
        self.release_kept_in(&mut tx).await?;
        tx.commit().await?;
        Ok(Released {
            packs: packs.len() as u64,
            clones: clones.len() as u64,
        })
    }

    /// Keeps the bytes of `packs`, which the operation in `tx` drops, for the backups of the database that began before.
    /// One that begins later copies a database that doesn't list them any more. So this is the place that knows, and not
    /// the release: that is minutes later.
    async fn keep_packs(
        &self,
        tx: &mut WriteTx,
        project: ProjectId,
        packs: &[String],
    ) -> ApiResult<()> {
        if packs.is_empty() {
            return Ok(());
        }
        let last = "SELECT max(number) FROM shelter_database_backups";
        let last: Option<i64> = sqlx::query_scalar(last).fetch_one(&mut **tx).await?;
        let Some(last) = last else {
            return Ok(());
        };
        for id in packs {
            sqlx::query(
                "INSERT INTO shelter_kept_packs (project_id, pack_id, backup) VALUES (?, ?, ?) \
                 ON CONFLICT DO UPDATE SET backup = excluded.backup",
            )
            .bind(project.as_bytes())
            .bind(id)
            .bind(last)
            .execute(&mut **tx)
            .await?;
            let asset: AssetId = id.parse().map_err(ApiError::internal)?;
            let namespace = project.namespace();
            self.assets.reference(tx, &namespace, &asset, KEPT).await?;
        }
        Ok(())
    }

    /// Lets the kept packs go for which no backup is left that may name them.
    pub(crate) async fn release_kept(&self) -> ApiResult<()> {
        let mut tx = self.queue.begin().await?;
        self.release_kept_in(&mut tx).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn release_kept_in(&self, tx: &mut WriteTx) -> ApiResult<()> {
        let gone: Vec<(Vec<u8>, String)> = sqlx::query_as(
            "DELETE FROM shelter_kept_packs AS p \
             WHERE NOT EXISTS (SELECT 1 FROM shelter_database_backups b WHERE b.number <= p.backup) \
             RETURNING project_id, pack_id",
        )
        .fetch_all(&mut **tx)
        .await?;
        for (project, id) in &gone {
            self.unreference(tx, stored_id(project)?, id, KEPT).await?;
        }
        Ok(())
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

async fn project_exists(conn: &mut SqliteConnection, project: ProjectId) -> ApiResult<bool> {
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
    conn: &mut SqliteConnection,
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
        .map(|(id, path)| Ok((stored_id(&id)?, stored_path(&path)?)))
        .collect()
}

async fn read_latest_seq(
    conn: &mut SqliteConnection,
    project: ProjectId,
) -> ApiResult<Option<u64>> {
    let seq: Option<i64> =
        sqlx::query_scalar("SELECT MAX(seq) FROM shelter_operations WHERE project_id = ?")
            .bind(project.as_bytes())
            .fetch_one(conn)
            .await?;
    Ok(seq.map(|seq| seq as u64))
}

async fn read_latest_op(
    conn: &mut SqliteConnection,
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
    conn: &mut SqliteConnection,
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
    conn: &mut SqliteConnection,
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

async fn read_default_bookmark(
    conn: &mut SqliteConnection,
    project: ProjectId,
) -> ApiResult<String> {
    let config: Option<Vec<u8>> =
        sqlx::query_scalar("SELECT config FROM shelter_projects WHERE project_id = ?")
            .bind(project.as_bytes())
            .fetch_optional(conn)
            .await?;
    let config = config.ok_or_else(|| gone(project))?;
    Ok(decode_config(&config)?.default_bookmark)
}

async fn read_protected_bookmarks(
    conn: &mut SqliteConnection,
    project: ProjectId,
) -> ApiResult<ProtectedBookmarks> {
    let trunk = read_default_bookmark(conn, project).await?;
    let deploy: Option<String> = sqlx::query_scalar(
        "SELECT deploy_bookmarks FROM project_deploy_settings WHERE project_id = ?",
    )
    .bind(project.row_id())
    .fetch_optional(&mut *conn)
    .await?;
    let deploy = deploy.map_or_else(|| Ok(BTreeSet::new()), |json| serde_json::from_str(&json));
    let deploy =
        deploy.map_err(|err| ApiError::internal(format!("bad stored deploy bookmarks: {err}")))?;
    let pins: Vec<(String, String)> = sqlx::query_as(
        "SELECT p.bookmark, r.tag FROM release_subproject_pins p \
         JOIN releases r ON r.id = p.release_id \
         WHERE p.subproject_id = ? AND p.bookmark IS NOT NULL ORDER BY p.bookmark, r.tag",
    )
    .bind(project.row_id())
    .fetch_all(conn)
    .await?;
    let mut pinned: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (bookmark, tag) in pins {
        pinned.entry(bookmark).or_default().push(tag);
    }
    Ok(ProtectedBookmarks {
        trunk,
        deploy,
        pinned,
    })
}

/// Inserts an operation and applies its pin deltas to `shelter_pins`. Returns `false` (and
/// changes nothing) if operation `op.seq` already exists.
async fn insert_op(
    tx: &mut SqliteConnection,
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
pub(super) fn written(err: sqlx::Error, project: ProjectId) -> ApiError {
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

pub(crate) async fn read_all(read: AssetBytes) -> ApiResult<Bytes> {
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

fn stored_id(bytes: &[u8]) -> ApiResult<ProjectId> {
    ProjectId::from_bytes(bytes)
        .ok_or_else(|| ApiError::internal("stored project_id has the wrong length"))
}

fn stored_path(path: &str) -> ApiResult<ProjectPath> {
    ProjectPath::parse(path)
        .ok_or_else(|| ApiError::internal(format!("stored path {path:?} is invalid")))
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
