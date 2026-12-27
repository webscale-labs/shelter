//! Cross-repo Nix ecosystem graph, one-click `follows` cleanup proposals, and downstream dry-run
//! checks (`agent-docs/nix-forge-ux-plan.md` §8.1).
//!
//! - [`sync_schema`] creates `shelter_input_dependents`, updated whenever a project's trunk moves
//!   (and lazily backfillable when viewing a project's dependents).
//! - [`project_dependents`] lists downstream Shelter projects pinning a project, strictly filtered
//!   through per-project read ACLs (`access::can_read`) so private dependents are never disclosed.
//! - [`open_follows_cleanup_proposal`] deduplicates redundant transitive lock nodes in `flake.lock`
//!   into `follows` edges and opens a server-signed proposal targeting trunk.
//! - [`run_downstream_dry_run`] rewrites a downstream Shelter project's lockfile to point at a
//!   specific commit of this project and queues an ephemeral scratch check on the downstream repo.

use std::collections::{BTreeMap, BTreeSet};

use bytes::Bytes;
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPathBuf;
use sea_orm::{
    ColumnTrait as _, ConnectionTrait as _, DatabaseConnection, DbErr, EntityTrait as _,
    FromQueryResult, QueryFilter as _,
};
use serde_json::Value as JsonValue;
use sha2::{Digest as _, Sha256};
use shelter_proto::pins::match_shelter_git_url;
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::{SignedIn, Visitor};
use crate::server::ci_scratch::{self, CreateScratchRunRequest};
use crate::server::entities::project;
use crate::server::error::{ApiError, ApiResult};
use crate::server::lock_update;
use crate::server::projects;
use crate::server::proposals::file_edit::{self, FileEdit, SaveTo};
use crate::server::query::statement;
use crate::server::repo::files::{self, EntryKind, PathRead};
use crate::server::server_commit::{self, NewCommit};
use crate::server::storage::{ProjectId as StorageProjectId, ProjectPath, now_millis};
use crate::server::typeid::ProjectId;
use crate::server::visitors;

const MAX_LOCK_BYTES: usize = 2 << 20;
const MAX_COUNTED_BEHIND: usize = 200;

/// One downstream Shelter project pinning the viewed project in its trunk lockfile.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DependentProjectView {
    pub project_path: String,
    pub input_name: String,
    pub pinned_commit_id: String,
    /// Commits on the dependency's trunk since `pinned_commit_id` (`None` if unrelated/unknown).
    pub commits_behind: Option<i64>,
    pub behind_more: bool,
    pub up_to_date: bool,
    /// Whether the current viewer may launch a downstream scratch dry-run on this dependent.
    pub can_dry_run: bool,
}

/// Reverse-dependency ("Used by") summary for a Shelter project's Flake page.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectDependentsView {
    pub trunk_commit: Option<String>,
    pub dependents: Vec<DependentProjectView>,
}

/// Outcome of opening a one-click `follows` cleanup proposal.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FollowsCleanupResult {
    pub proposal_number: i32,
    pub deduplicated_edges: i32,
    pub removed_nodes: i32,
    pub summary: String,
}

/// Outcome of launching a downstream dry-run scratch check against a dependency commit.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownstreamDryRunResult {
    pub dependent_path: String,
    pub scratch_run_id: i64,
    pub commit_id: String,
    pub dependency_commit_id: String,
}

/// Creates the `shelter_input_dependents` table if it does not already exist.
pub async fn sync_schema(db: &DatabaseConnection) -> Result<(), DbErr> {
    db.execute_raw(statement(
        "CREATE TABLE IF NOT EXISTS shelter_input_dependents (
             dependency_project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
             dependent_project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
             input_name TEXT NOT NULL,
             pinned_commit_id TEXT NOT NULL,
             updated_at INTEGER NOT NULL,
             PRIMARY KEY (dependency_project_id, dependent_project_id, input_name)
         ) WITHOUT ROWID",
        [],
    ))
    .await?;
    db.execute_raw(statement(
        "CREATE INDEX IF NOT EXISTS idx_shelter_input_dependents_dependent
         ON shelter_input_dependents (dependent_project_id)",
        [],
    ))
    .await?;
    Ok(())
}

/// Parsed Shelter-hosted lock edge `(target_project_path, input_name, pinned_rev)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LockDependencyEdge {
    pub target_project_path: String,
    pub input_name: String,
    pub pinned_rev: String,
}

/// Extracts Shelter-hosted dependency edges from `flake.lock` and/or `.tack/pins.lock.json`.
pub(crate) fn extract_shelter_edges(
    flake_lock: Option<&str>,
    tack_lock: Option<&str>,
    origin: &str,
) -> Vec<LockDependencyEdge> {
    let mut edges: BTreeMap<(String, String), String> = BTreeMap::new();

    if let Some(text) = flake_lock
        && let Ok(doc) = serde_json::from_str::<JsonValue>(text)
    {
        let root_key = doc
            .get("root")
            .and_then(JsonValue::as_str)
            .unwrap_or("root");
        let mut friendly_name: BTreeMap<String, String> = BTreeMap::new();
        if let Some(root_inputs) = doc
            .get("nodes")
            .and_then(|n| n.get(root_key))
            .and_then(|r| r.get("inputs"))
            .and_then(JsonValue::as_object)
        {
            for (input_name, target) in root_inputs {
                if let Some(node_key) = target.as_str() {
                    friendly_name
                        .entry(node_key.to_owned())
                        .or_insert_with(|| input_name.clone());
                }
            }
        }
        if let Some(nodes) = doc.get("nodes").and_then(JsonValue::as_object) {
            for (key, node) in nodes {
                if key == root_key {
                    continue;
                }
                let Some(locked) = node.get("locked").and_then(JsonValue::as_object) else {
                    continue;
                };
                if locked.get("type").and_then(JsonValue::as_str) != Some("git") {
                    continue;
                }
                let Some(url) = locked.get("url").and_then(JsonValue::as_str) else {
                    continue;
                };
                let Some(rev) = locked
                    .get("rev")
                    .and_then(JsonValue::as_str)
                    .filter(|r| !r.is_empty())
                else {
                    continue;
                };
                if let Some(project_path) = match_shelter_git_url(url, origin) {
                    let input_name = friendly_name
                        .get(key)
                        .cloned()
                        .unwrap_or_else(|| key.clone());
                    edges.insert((project_path, input_name), rev.to_ascii_lowercase());
                }
            }
        }
    }

    if let Some(text) = tack_lock
        && let Ok(doc) = serde_json::from_str::<JsonValue>(text)
        && let Some(pins) = doc.get("pins").and_then(JsonValue::as_object)
    {
        for (input_name, pin) in pins {
            let Some(obj) = pin.as_object() else {
                continue;
            };
            let url = obj
                .get("url")
                .or_else(|| obj.get("repository"))
                .and_then(JsonValue::as_str);
            let rev = obj
                .get("rev")
                .or_else(|| obj.get("revision"))
                .and_then(JsonValue::as_str)
                .filter(|r| !r.is_empty());
            if let (Some(url), Some(rev)) = (url, rev)
                && let Some(project_path) = match_shelter_git_url(url, origin)
            {
                edges
                    .entry((project_path, input_name.clone()))
                    .or_insert_with(|| rev.to_ascii_lowercase());
            }
        }
    }

    edges
        .into_iter()
        .map(
            |((target_project_path, input_name), pinned_rev)| LockDependencyEdge {
                target_project_path,
                input_name,
                pinned_rev,
            },
        )
        .collect()
}

/// Updates `shelter_input_dependents` for `dependent_project_id` from its `commit_hex` lockfiles.
pub(crate) async fn index_project_dependents(
    state: &AppState,
    dependent_project_id: &ProjectId,
    commit_hex: &str,
) -> anyhow::Result<usize> {
    let Some(commit_id) = CommitId::try_from_hex(commit_hex) else {
        return Ok(0);
    };
    let storage_pid = StorageProjectId::new(*dependent_project_id.uuid().as_bytes());
    let snapshot = state.registry.snapshot_by_id(storage_pid).await?;
    let read_text = async |rel: &str| -> Option<String> {
        let rp = RepoPathBuf::from_internal_string(rel).ok()?;
        match snapshot
            .read_path(&commit_id, &rp, Some(MAX_LOCK_BYTES))
            .await
            .ok()?
        {
            PathRead::File(file) if file.kind == EntryKind::File && !file.truncated => {
                files::text(&file.bytes).map(str::to_owned)
            }
            _ => None,
        }
    };
    let flake_lock = read_text("flake.lock").await;
    let tack_lock = read_text(".tack/pins.lock.json").await;
    let edges = extract_shelter_edges(
        flake_lock.as_deref(),
        tack_lock.as_deref(),
        &state.auth_runtime.origin,
    );

    // Replace existing edges for this dependent project.
    state
        .db
        .execute_raw(statement(
            "DELETE FROM shelter_input_dependents WHERE dependent_project_id = ?",
            [dependent_project_id.as_str().into()],
        ))
        .await?;

    let now = now_millis();
    let mut inserted = 0usize;
    for edge in edges {
        let Some(dep_row) = project::Entity::find()
            .filter(project::Column::Path.eq(&edge.target_project_path))
            .one(&state.db)
            .await?
        else {
            continue;
        };
        if dep_row.id == *dependent_project_id {
            continue;
        }
        state
            .db
            .execute_raw(statement(
                "INSERT INTO shelter_input_dependents
                     (dependency_project_id, dependent_project_id, input_name, pinned_commit_id, updated_at)
                 VALUES (?, ?, ?, ?, ?)
                 ON CONFLICT(dependency_project_id, dependent_project_id, input_name) DO UPDATE SET
                     pinned_commit_id = excluded.pinned_commit_id,
                     updated_at = excluded.updated_at",
                [
                    dep_row.id.as_str().into(),
                    dependent_project_id.as_str().into(),
                    edge.input_name.into(),
                    edge.pinned_rev.into(),
                    now.into(),
                ],
            ))
            .await?;
        inserted += 1;
    }
    Ok(inserted)
}

/// Lists Shelter projects that depend on `path` via their trunk lockfile, filtered by the viewer's
/// read permissions so private dependents are never disclosed.
#[treat::rpc]
pub async fn project_dependents(
    state: &AppState,
    visitor: Extract<Visitor>,
    path: String,
) -> ApiResult<ProjectDependentsView> {
    let (project_path, _permit) = visitors::page_read(state, &visitor, &path).await?;
    let Some(dep_row) = projects::find_by_path(&state.db, project_path.as_str()).await? else {
        return Err(ApiError::not_found(
            shelter_proto::http::error_code::PROJECT_NOT_FOUND,
            format!("project {project_path} not found"),
        ));
    };
    project_dependents_inner(state, visitor.user(), &project_path, &dep_row.id).await
}

pub(crate) async fn project_dependents_inner(
    state: &AppState,
    viewer: Option<&crate::server::entities::user::Model>,
    dep_path: &ProjectPath,
    dep_project_id: &ProjectId,
) -> ApiResult<ProjectDependentsView> {
    #[derive(FromQueryResult)]
    struct EdgeRow {
        dependent_project_id: ProjectId,
        input_name: String,
        pinned_commit_id: String,
    }
    let rows = EdgeRow::find_by_statement(statement(
        "SELECT dependent_project_id, input_name, pinned_commit_id
         FROM shelter_input_dependents
         WHERE dependency_project_id = ?
         ORDER BY updated_at DESC, input_name ASC",
        [dep_project_id.as_str().into()],
    ))
    .all(&state.db)
    .await?;

    let snapshot = state.registry.snapshot(dep_path).await.ok();
    let trunk = match snapshot.as_ref() {
        Some(snap) => snap.resolve("trunk()").await.ok(),
        None => None,
    };
    let trunk_hex = trunk.as_ref().map(|c| c.hex());

    let viewer_id = viewer.map(|u| &u.id);
    let readable_set = access::readable_ids(
        &state.db,
        viewer_id,
        rows.iter().map(|r| r.dependent_project_id.clone()),
    )
    .await?;

    let mut dependents = Vec::new();
    for row in rows {
        // Strict ACL check: only show downstream projects this viewer is allowed to read.
        if !readable_set.contains(&row.dependent_project_id) {
            continue;
        }
        let Some(dependent_model) = project::Entity::find_by_id(row.dependent_project_id.clone())
            .one(&state.db)
            .await?
        else {
            continue;
        };
        let up_to_date = trunk_hex
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case(&row.pinned_commit_id));
        let (commits_behind, behind_more) = if up_to_date {
            (Some(0), false)
        } else if let (Some(snap), Some(trunk_id)) = (snapshot.as_ref(), trunk.as_ref()) {
            let revset = format!(
                "commit_id({})..commit_id({})",
                row.pinned_commit_id,
                trunk_id.hex()
            );
            match snap.count(&revset, MAX_COUNTED_BEHIND).await {
                Ok((count, more)) => (Some(count as i64), more),
                Err(_) => (None, false),
            }
        } else {
            (None, false)
        };
        // Signed-in users with read access to the dependent can launch an isolated scratch run on it.
        let can_dry_run = viewer.is_some();
        dependents.push(DependentProjectView {
            project_path: dependent_model.path,
            input_name: row.input_name,
            pinned_commit_id: row.pinned_commit_id,
            commits_behind,
            behind_more,
            up_to_date,
            can_dry_run,
        });
    }
    dependents.sort_by(|a, b| {
        a.project_path
            .cmp(&b.project_path)
            .then_with(|| a.input_name.cmp(&b.input_name))
    });

    Ok(ProjectDependentsView {
        trunk_commit: trunk_hex,
        dependents,
    })
}

/// Canonical upstream identity key for duplicate input detection, mirroring `src/lib/flake.ts`.
fn canonical_lock_repo_key(locked: &serde_json::Map<String, JsonValue>) -> Option<String> {
    let kind = locked.get("type").and_then(JsonValue::as_str)?;
    if matches!(kind, "github" | "gitlab" | "sourcehut") {
        let owner = locked.get("owner").and_then(JsonValue::as_str)?;
        let repo = locked.get("repo").and_then(JsonValue::as_str)?;
        return Some(format!(
            "{kind}:{}/{}",
            owner.to_ascii_lowercase(),
            repo.to_ascii_lowercase()
        ));
    }
    if let Some(url) = locked.get("url").and_then(JsonValue::as_str) {
        return Some(url.split('?').next().unwrap_or(url).to_owned());
    }
    None
}

/// Deduplicates redundant transitive nodes in `flake.lock` JSON by converting non-root edges
/// targeting duplicate repositories into `follows` pointers to the canonical node (preferring the
/// root's own input when present), then pruning unreferenced duplicate nodes.
pub(crate) fn deduplicate_flake_lock(
    lock_text: &str,
) -> anyhow::Result<(String, usize, usize, Vec<String>)> {
    let mut doc: JsonValue = serde_json::from_str(lock_text)?;
    let root_key = doc
        .get("root")
        .and_then(JsonValue::as_str)
        .unwrap_or("root")
        .to_owned();
    let Some(nodes_obj) = doc.get("nodes").and_then(JsonValue::as_object) else {
        anyhow::bail!("flake.lock is missing a nodes object");
    };

    // Map root node targets -> their root input name (e.g. "nixpkgs" -> "nixpkgs").
    let mut root_target_to_input: BTreeMap<String, String> = BTreeMap::new();
    if let Some(root_inputs) = nodes_obj
        .get(&root_key)
        .and_then(|r| r.get("inputs"))
        .and_then(JsonValue::as_object)
    {
        for (input_name, target) in root_inputs {
            if let Some(node_key) = target.as_str() {
                root_target_to_input
                    .entry(node_key.to_owned())
                    .or_insert_with(|| input_name.clone());
            }
        }
    }

    // Group non-root lock nodes by canonical repository identity.
    let mut by_canonical: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (key, node) in nodes_obj {
        if key == &root_key {
            continue;
        }
        let Some(locked) = node.get("locked").and_then(JsonValue::as_object) else {
            continue;
        };
        if let Some(canon) = canonical_lock_repo_key(locked) {
            by_canonical.entry(canon).or_default().push(key.clone());
        }
    }

    // For each duplicated repository that has a root input, map every non-canonical duplicate node
    // key -> the root input name it should follow.
    let mut redirect_to_root_input: BTreeMap<String, String> = BTreeMap::new();
    for copies in by_canonical.values_mut() {
        if copies.len() < 2 {
            continue;
        }
        copies.sort();
        // Prefer a copy directly referenced by root; otherwise pick the lexicographically first
        // root-reachable key only if root references one (flake.lock `follows` paths start at root).
        let Some(canonical_key) = copies
            .iter()
            .find(|k| root_target_to_input.contains_key(*k))
            .cloned()
        else {
            continue;
        };
        let root_input_name = root_target_to_input[&canonical_key].clone();
        for copy in copies.iter() {
            if copy != &canonical_key {
                redirect_to_root_input.insert(copy.clone(), root_input_name.clone());
            }
        }
    }

    if redirect_to_root_input.is_empty() {
        return Ok((lock_text.to_owned(), 0, 0, Vec::new()));
    }

    let mut deduplicated_edges = 0usize;
    let mut suggestions = Vec::new();

    if let Some(nodes_mut) = doc.get_mut("nodes").and_then(JsonValue::as_object_mut) {
        let keys: Vec<String> = nodes_mut.keys().cloned().collect();
        for parent_key in keys {
            if parent_key == root_key {
                continue;
            }
            let Some(inputs) = nodes_mut
                .get_mut(&parent_key)
                .and_then(|n| n.get_mut("inputs"))
                .and_then(JsonValue::as_object_mut)
            else {
                continue;
            };
            let parent_root_name = root_target_to_input
                .get(&parent_key)
                .cloned()
                .unwrap_or_else(|| parent_key.clone());
            for (child_name, target_val) in inputs.iter_mut() {
                if let Some(target_key) = target_val.as_str()
                    && let Some(root_input) = redirect_to_root_input.get(target_key)
                {
                    *target_val = JsonValue::Array(vec![JsonValue::String(root_input.clone())]);
                    deduplicated_edges += 1;
                    suggestions.push(format!(
                        "inputs.{parent_root_name}.inputs.{child_name}.follows = \"{root_input}\";"
                    ));
                }
            }
        }

        // Remove duplicate nodes that are no longer directly referenced by any string edge.
        let mut still_referenced: BTreeSet<String> = BTreeSet::new();
        still_referenced.insert(root_key.clone());
        for node in nodes_mut.values() {
            if let Some(inputs) = node.get("inputs").and_then(JsonValue::as_object) {
                for target_val in inputs.values() {
                    if let Some(key) = target_val.as_str() {
                        still_referenced.insert(key.to_owned());
                    }
                }
            }
        }
        let mut removed_nodes = 0usize;
        let to_remove: Vec<String> = redirect_to_root_input
            .keys()
            .filter(|k| !still_referenced.contains(*k))
            .cloned()
            .collect();
        for key in to_remove {
            if nodes_mut.remove(&key).is_some() {
                removed_nodes += 1;
            }
        }

        let mut pretty = serde_json::to_string_pretty(&doc)?;
        pretty.push('\n');
        suggestions.sort();
        suggestions.dedup();
        return Ok((pretty, deduplicated_edges, removed_nodes, suggestions));
    }

    Ok((lock_text.to_owned(), 0, 0, Vec::new()))
}

/// Opens a server-signed proposal deduplicating redundant transitive inputs in `flake.lock` into
/// `follows` edges targeting the flake's root inputs.
#[treat::rpc(browser)]
pub async fn open_follows_cleanup_proposal(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> ApiResult<FollowsCleanupResult> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let Some(project_row) = projects::find_by_path(&state.db, project_path.as_str()).await? else {
        return Err(ApiError::not_found(
            shelter_proto::http::error_code::PROJECT_NOT_FOUND,
            format!("project {project_path} not found"),
        ));
    };
    if !projects::merge_rules(&state.db, &project_row)
        .await?
        .web_commits()
    {
        return Err(ApiError::conflict(
            "signature_required",
            format!(
                "{project_path} requires personal SSH signatures on every change, so Shelter \
                 cannot open server-signed follows cleanup proposals."
            ),
        ));
    }
    let snapshot = state.registry.snapshot(&project_path).await?;
    let trunk = snapshot.resolve("trunk()").await?;
    let rp = RepoPathBuf::from_internal_string("flake.lock")
        .map_err(|err| ApiError::internal(format!("invalid path: {err}")))?;
    let lock_text = match snapshot
        .read_path(&trunk, &rp, Some(MAX_LOCK_BYTES))
        .await?
    {
        PathRead::File(file) if file.kind == EntryKind::File && !file.truncated => {
            files::text(&file.bytes)
                .map(str::to_owned)
                .ok_or_else(|| ApiError::bad_request("invalid_lock", "flake.lock is not UTF-8"))?
        }
        _ => {
            return Err(ApiError::bad_request(
                "missing_lockfile",
                "This repository has no flake.lock on trunk.",
            ));
        }
    };

    let (rewritten, deduplicated_edges, removed_nodes, suggestions) =
        deduplicate_flake_lock(&lock_text)
            .map_err(|err| ApiError::bad_request("dedup_failed", err.to_string()))?;
    if deduplicated_edges == 0 {
        return Err(ApiError::conflict(
            "no_duplicates",
            "No deduplicatable transitive flake.lock inputs were found matching root inputs.",
        ));
    }

    let mut body = format!(
        "flake.lock: deduplicate {deduplicated_edges} transitive input{} via follows\n\n\
         Removed {removed_nodes} duplicate lock node(s) by pointing transitive inputs at root inputs.\n",
        if deduplicated_edges == 1 { "" } else { "s" }
    );
    if !suggestions.is_empty() {
        body.push_str("\nRecommended `flake.nix` declarations to keep future `nix flake update` runs deduplicated:\n\n```nix\n");
        for line in &suggestions {
            body.push_str(line);
            body.push('\n');
        }
        body.push_str("```\n");
    }

    let digest = hex::encode(&Sha256::digest(rewritten.as_bytes())[..8]);
    let saved = file_edit::save(
        state,
        &viewer.user().id,
        &project_path,
        FileEdit {
            file: rp,
            base: trunk.clone(),
            contents: rewritten,
            message: body,
            key: format!("follows-cleanup:{}:{digest}", trunk.hex()),
        },
        SaveTo::NewProposal(project_row.default_bookmark.clone()),
    )
    .await?;

    let proposal_number = saved
        .proposal
        .ok_or_else(|| ApiError::internal("proposal number missing after save"))?;
    Ok(FollowsCleanupResult {
        proposal_number,
        deduplicated_edges: deduplicated_edges as i32,
        removed_nodes: removed_nodes as i32,
        summary: format!(
            "Opened proposal #{proposal_number} deduplicating {deduplicated_edges} input edge(s) and removing {removed_nodes} node(s)."
        ),
    })
}

/// Rewrites a downstream project's `flake.lock` so any Shelter Git input targeting
/// `dependency_path` points at `(rev, nar_hash, last_modified, rev_count)`.
fn rewrite_downstream_flake_lock(
    lock_text: &str,
    origin: &str,
    dependency_path: &str,
    meta: &lock_update::ShelterCommitLockMeta,
) -> anyhow::Result<(String, usize)> {
    let mut doc: JsonValue = serde_json::from_str(lock_text)?;
    let root_key = doc
        .get("root")
        .and_then(JsonValue::as_str)
        .unwrap_or("root")
        .to_owned();
    let Some(nodes) = doc.get_mut("nodes").and_then(JsonValue::as_object_mut) else {
        anyhow::bail!("downstream flake.lock is missing nodes");
    };
    let mut rewritten = 0usize;
    for (key, node) in nodes.iter_mut() {
        if key == &root_key {
            continue;
        }
        let Some(locked) = node.get_mut("locked").and_then(JsonValue::as_object_mut) else {
            continue;
        };
        if locked.get("type").and_then(JsonValue::as_str) != Some("git") {
            continue;
        }
        let Some(url) = locked.get("url").and_then(JsonValue::as_str) else {
            continue;
        };
        let Some(matched) = match_shelter_git_url(url, origin) else {
            continue;
        };
        if matched != dependency_path {
            continue;
        }
        locked.insert("rev".into(), JsonValue::String(meta.rev.clone()));
        locked.insert("narHash".into(), JsonValue::String(meta.nar_hash.clone()));
        locked.insert(
            "lastModified".into(),
            JsonValue::Number(meta.last_modified.into()),
        );
        if let Some(rev_count) = meta.rev_count {
            locked.insert("revCount".into(), JsonValue::Number(rev_count.into()));
        }
        rewritten += 1;
    }
    let mut out = serde_json::to_string_pretty(&doc)?;
    out.push('\n');
    Ok((out, rewritten))
}

/// Launches an isolated scratch dry-run check on a downstream Shelter project with its `flake.lock`
/// temporarily pointed at `dependency_rev` (default `trunk()`) of `dependency_path`.
#[treat::rpc(browser)]
pub async fn run_downstream_dry_run(
    state: &AppState,
    viewer: Extract<SignedIn>,
    dependency_path: String,
    dependent_path: String,
    dependency_rev: Option<String>,
) -> ApiResult<DownstreamDryRunResult> {
    let dep_path = access::project_path(state, &viewer.user().id, &dependency_path).await?;
    let downstream_path = access::project_path(state, &viewer.user().id, &dependent_path).await?;

    let dep_snap = state.registry.snapshot(&dep_path).await?;
    let rev_expr = dependency_rev
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("trunk()");
    let dep_commit = dep_snap.resolve(rev_expr).await?;
    let meta = lock_update::compute_shelter_commit_lock_meta(state, &dep_path, &dep_commit)
        .await
        .map_err(|err| ApiError::internal(format!("failed to hash dependency commit: {err}")))?;

    let downstream_snap = state.registry.snapshot(&downstream_path).await?;
    let downstream_trunk = downstream_snap.resolve("trunk()").await?;
    let rp = RepoPathBuf::from_internal_string("flake.lock")
        .map_err(|err| ApiError::internal(format!("invalid path: {err}")))?;
    let lock_text = match downstream_snap
        .read_path(&downstream_trunk, &rp, Some(MAX_LOCK_BYTES))
        .await?
    {
        PathRead::File(file) if file.kind == EntryKind::File && !file.truncated => {
            files::text(&file.bytes).map(str::to_owned).ok_or_else(|| {
                ApiError::bad_request("invalid_lock", "downstream flake.lock is not UTF-8")
            })?
        }
        _ => {
            return Err(ApiError::bad_request(
                "missing_lockfile",
                format!("{downstream_path} has no flake.lock on trunk"),
            ));
        }
    };

    let (updated_lock, count) = rewrite_downstream_flake_lock(
        &lock_text,
        &state.auth_runtime.origin,
        dep_path.as_str(),
        &meta,
    )
    .map_err(|err| ApiError::bad_request("rewrite_failed", err.to_string()))?;
    if count == 0 {
        return Err(ApiError::bad_request(
            "dependency_not_pinned",
            format!("{downstream_path} does not pin {dep_path} in its flake.lock"),
        ));
    }

    let written = server_commit::write(
        state,
        &downstream_snap,
        viewer.user(),
        NewCommit {
            parent: downstream_trunk,
            files: vec![(rp, Bytes::from(updated_lock.into_bytes()))],
            description: format!(
                "downstream dry-run: test {} @ {}",
                dep_path,
                &meta.rev[..meta.rev.len().min(12)]
            ),
            change_id: None,
        },
    )
    .await?;

    let new_commit_hex = hex::encode(written.id.as_bytes());
    let new_change_hex = hex::encode(&Sha256::digest(written.id.as_bytes())[..16]);
    let scratch = ci_scratch::create_scratch_run(
        state,
        viewer.user(),
        &downstream_path,
        CreateScratchRunRequest {
            commit_id: new_commit_hex.clone(),
            change_id: new_change_hex,
            run_effects: false,
            pack_bytes: 0,
        },
    )
    .await?;

    Ok(DownstreamDryRunResult {
        dependent_path: downstream_path.as_str().to_owned(),
        scratch_run_id: scratch.id,
        commit_id: new_commit_hex,
        dependency_commit_id: meta.rev,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::enums::ProjectVisibility;
    use crate::server::proposals::rows;
    use crate::tests::fixture::ProjectFixture;
    use crate::tests::objects::Objects;
    use crate::tests::{create_project, update};
    use sea_orm::{ActiveModelTrait as _, IntoActiveModel as _, Set};

    #[test]
    fn deduplicates_transitive_flake_lock_nodes_into_root_follows() {
        let lock = r#"{
  "nodes": {
    "root": {
      "inputs": {
        "nixpkgs": "nixpkgs",
        "tool": "tool"
      }
    },
    "nixpkgs": {
      "locked": {
        "type": "github",
        "owner": "NixOS",
        "repo": "nixpkgs",
        "rev": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
      }
    },
    "nixpkgs_2": {
      "locked": {
        "type": "github",
        "owner": "NixOS",
        "repo": "nixpkgs",
        "rev": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
      }
    },
    "tool": {
      "inputs": {
        "nixpkgs": "nixpkgs_2"
      },
      "locked": {
        "type": "github",
        "owner": "org",
        "repo": "tool",
        "rev": "cccccccccccccccccccccccccccccccccccccccc"
      }
    }
  },
  "root": "root",
  "version": 7
}"#;
        let (out, edges, removed, suggestions) = deduplicate_flake_lock(lock).unwrap();
        assert_eq!(edges, 1);
        assert_eq!(removed, 1);
        assert_eq!(
            suggestions,
            vec!["inputs.tool.inputs.nixpkgs.follows = \"nixpkgs\";"]
        );
        let parsed: JsonValue = serde_json::from_str(&out).unwrap();
        assert!(parsed["nodes"].get("nixpkgs_2").is_none());
        assert_eq!(
            parsed["nodes"]["tool"]["inputs"]["nixpkgs"],
            serde_json::json!(["nixpkgs"])
        );
    }

    #[tokio::test]
    async fn reverse_dependency_index_respects_private_dependent_acls() {
        let f = ProjectFixture::new("alice/lib").await;
        create_project(&f.app, "alice/app-public").await;
        create_project(&f.app, "alice/app-private").await;
        crate::tests::set_owner(&f.state, "alice/app-public", &f.alice).await;
        crate::tests::set_owner(&f.state, "alice/app-private", &f.alice).await;

        // Make alice/app-private private.
        let priv_row = project::Entity::find()
            .filter(project::Column::Path.eq("alice/app-private"))
            .one(&f.state.db)
            .await
            .unwrap()
            .unwrap();
        let priv_id = priv_row.id.clone();
        let mut active = priv_row.into_active_model();
        active.visibility = Set(ProjectVisibility::Private);
        active.update(&f.state.db).await.unwrap();

        let pub_id = project::Entity::find()
            .filter(project::Column::Path.eq("alice/app-public"))
            .one(&f.state.db)
            .await
            .unwrap()
            .unwrap()
            .id;

        // Push a commit to alice/lib.
        let lib_commit = {
            let mut objs = Objects::new();
            let c = objs.commit_files(1, &[], "lib v1", &[("flake.nix", "{ outputs = _: {}; }")]);
            let req =
                crate::tests::push_request(objs.finish(), vec![update("main", None, Some(&c))]);
            let reply = crate::tests::send_as(
                &f.app,
                "POST",
                &format!("{}/push", crate::tests::project_uri("alice/lib")),
                Some(&f.alice.bearer()),
                prost::Message::encode_to_vec(&req),
            )
            .await;
            assert_eq!(reply.status, treat::axum::http::StatusCode::OK);
            hex::encode(c)
        };

        // Push flake.lock pinning alice/lib to both public and private apps.
        let origin = f.state.auth_runtime.origin.trim_end_matches('/');
        let lock_json = serde_json::json!({
            "root": "root",
            "version": 7,
            "nodes": {
                "root": { "inputs": { "mylib": "mylib" } },
                "mylib": {
                    "locked": {
                        "type": "git",
                        "url": format!("{origin}/alice/lib.git"),
                        "rev": lib_commit,
                        "narHash": "sha256-5AIVFLRcx8YAwbFTVPTs7YhwJH7JyHfAQsvXmpovcXI="
                    }
                }
            }
        })
        .to_string();

        for (proj_path, proj_id) in [
            ("alice/app-public", &pub_id),
            ("alice/app-private", &priv_id),
        ] {
            let mut objs = Objects::new();
            let c = objs.commit_files(2, &[], "pin lib", &[("flake.lock", lock_json.as_str())]);
            let req =
                crate::tests::push_request(objs.finish(), vec![update("main", None, Some(&c))]);
            let reply = crate::tests::send_as(
                &f.app,
                "POST",
                &format!("{}/push", crate::tests::project_uri(proj_path)),
                Some(&f.alice.bearer()),
                prost::Message::encode_to_vec(&req),
            )
            .await;
            assert_eq!(reply.status, treat::axum::http::StatusCode::OK);
            let indexed = index_project_dependents(&f.state, proj_id, &hex::encode(c))
                .await
                .unwrap();
            assert_eq!(indexed, 1);
        }

        let lib_id = rows::project_id(&*f.project().await);
        let lib_path = ProjectPath::parse("alice/lib").unwrap();

        // Alice sees both dependents.
        let alice_view =
            project_dependents_inner(&f.state, Some(&f.alice.user), &lib_path, &lib_id)
                .await
                .unwrap();
        assert_eq!(alice_view.dependents.len(), 2);
        assert!(alice_view.dependents.iter().all(|d| d.up_to_date));

        // Bob only sees the public dependent (private dependent is hidden).
        let bob_view = project_dependents_inner(&f.state, Some(&f.bob.user), &lib_path, &lib_id)
            .await
            .unwrap();
        assert_eq!(bob_view.dependents.len(), 1);
        assert_eq!(bob_view.dependents[0].project_path, "alice/app-public");
    }
}
