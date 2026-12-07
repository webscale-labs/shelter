//! `shelter-server prune`: removes everything a project's view can't reach;
//! `shelter-server unpin`: releases pinned commits so a later prune can remove
//! them.
//!
//! Prune plans a full clone of the current view (every term of every
//! bookmark, tag and proposal ref) and of the project's pinned commits
//! ([`Project::pinned_commits`]) with the shared [`Planner`], copies the
//! stored frames of every planned object into one new pack, and publishes an
//! operation that keeps the view and lists only that pack. Server processes
//! that pick the operation up rebuild their index from the new pack list. The
//! replaced packs stay readable for the superseded grace period, so in-flight
//! reads keep working; then the serving process releases them and the asset
//! collection removes their bytes.
//!
//! Pins keep proposal history forever (D4 of `agent-docs/proposals.md`). Unpin
//! is the operator's way out, e.g. for a secret that was pushed by mistake: it
//! publishes an operation whose `removed_pins` are the given commits. Proposal
//! revisions and threads that refer to them become unreadable once a prune
//! removed them.

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::Context as _;
use anyhow::bail;
use bytes::Bytes;
use shelter_proto::ObjectKind;
use shelter_proto::pack::HEADER_LEN;
use shelter_proto::pack::PackWriter;
use shelter_proto::pb;
use shelter_proto::walk::Planner;

use crate::server::pack_file::PackFile;
use crate::server::project::Limits;
use crate::server::project::PackMeta;
use crate::server::project::Project;
use crate::server::project::ProjectSource;
use crate::server::project::Registry;
use crate::server::storage::ProjectPath;
use crate::server::storage::Storage;
use crate::server::storage::now_millis;

/// Removes objects that are unreachable from a project's bookmarks, tags,
/// proposal refs and pinned commits.
#[derive(clap::Args, Debug)]
pub struct PruneArgs {
    /// Project path, e.g. `alice/project`.
    pub project: String,

    /// Report what would be removed without changing anything.
    #[arg(long)]
    pub dry_run: bool,
}

/// Releases pinned commits (kept for proposal history), so that the next
/// prune removes them unless a ref still reaches them.
#[derive(clap::Args, Debug)]
pub struct UnpinArgs {
    /// Project path, e.g. `alice/project`.
    #[arg(long)]
    pub project: String,

    /// Full commit IDs (hex) to unpin.
    #[arg(required = true)]
    pub commits: Vec<String>,
}

/// How often prune starts over after another writer published an operation
/// first.
const MAX_ATTEMPTS: usize = 5;

/// Coalesce adjacent frames of a source pack into reads of at most this size.
const MAX_READ: u64 = 8 << 20;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PruneReport {
    /// The operation prune published; `None` for dry runs and when nothing
    /// was unreachable.
    pub op_seq: Option<u64>,
    /// The pack holding the retained objects (also computed for dry runs).
    pub pack_id: Option<String>,
    pub retained_commits: u64,
    pub retained_objects: u64,
    pub removed_commits: u64,
    pub removed_objects: u64,
    /// Size of the replaced packs minus the size of the new pack.
    pub removed_bytes: u64,
    /// Clone-cache entries deleted.
    pub removed_cache_entries: u64,
}

pub async fn run(storage: Arc<Storage>, args: PruneArgs) -> anyhow::Result<()> {
    let key = ProjectPath::parse(&args.project)
        .with_context(|| format!("invalid project path {:?}", args.project))?;
    let report = prune(storage, &key, args.dry_run).await?;
    let removed = format!(
        "{} commits, {} objects, {} bytes",
        report.removed_commits, report.removed_objects, report.removed_bytes
    );
    let kept = format!(
        "{} commits, {} objects",
        report.retained_commits, report.retained_objects
    );
    match (report.op_seq, args.dry_run) {
        (_, true) if report.removed_objects == 0 => println!("{key}: nothing to prune"),
        (_, true) => println!("{key}: would remove {removed}; would keep {kept}"),
        (None, false) => println!("{key}: nothing to prune"),
        (Some(seq), false) => println!(
            "{key}: removed {removed} at operation {seq}; kept {kept} in pack {}; \
             dropped {} cached clones. The server deletes the replaced packs 10 minutes \
             after it sees the operation.",
            report.pack_id.as_deref().unwrap_or_default(),
            report.removed_cache_entries
        ),
    }
    Ok(())
}

/// Prunes `key`, starting over (up to [`MAX_ATTEMPTS`] times) when another
/// writer publishes an operation in the meantime.
pub async fn prune(
    storage: Arc<Storage>,
    key: &ProjectPath,
    dry_run: bool,
) -> anyhow::Result<PruneReport> {
    for attempt in 1..=MAX_ATTEMPTS {
        // A fresh registry loads the latest state from storage.
        let registry = Registry::new(storage.clone(), Limits::default());
        let project = registry.get(key).await?;
        let rewrite = plan_rewrite(&project).await?;
        let mut report = rewrite.report.clone();
        if dry_run || report.removed_objects == 0 {
            return Ok(report);
        }
        let current = project.current_op();
        storage.put_pack(project.id, &rewrite.file).await?;
        let pack_id = rewrite.file.id.clone();
        let seq = current.seq + 1;
        let op = pb::StoredOperation {
            seq,
            timestamp_millis: now_millis(),
            description: "prune".into(),
            client: "shelter-server prune".into(),
            view: current.view.clone().map(|view| pb::View {
                op_seq: seq,
                ..view
            }),
            packs: vec![pack_id.clone()],
            added_packs: vec![pack_id],
            ..Default::default()
        };
        if !storage.publish_op(project.id, &op).await? {
            tracing::info!(project = %key, attempt, "another writer published operation {seq}; starting over");
            continue;
        }
        report.op_seq = Some(seq);
        report.removed_cache_entries = storage.drop_clones(project.id).await?;
        return Ok(report);
    }
    bail!("project {key} kept changing; gave up after {MAX_ATTEMPTS} attempts")
}

pub async fn run_unpin(storage: Arc<Storage>, args: UnpinArgs) -> anyhow::Result<()> {
    let key = ProjectPath::parse(&args.project)
        .with_context(|| format!("invalid project path {:?}", args.project))?;
    let commits = args
        .commits
        .iter()
        .map(|id| {
            hex::decode(id)
                .map(Bytes::from)
                .with_context(|| format!("invalid commit ID {id:?}"))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let seq = unpin(storage, &key, &commits).await?;
    println!(
        "{key}: unpinned {} commits at operation {seq}; run `shelter-server prune {key}` to \
         remove those no ref reaches",
        commits.len()
    );
    Ok(())
}

/// Unpins `commits` of `key` in a new operation and returns its sequence
/// number. Fails, changing nothing, if one of them isn't pinned.
pub async fn unpin(
    storage: Arc<Storage>,
    key: &ProjectPath,
    commits: &[Bytes],
) -> anyhow::Result<u64> {
    for attempt in 1..=MAX_ATTEMPTS {
        let registry = Registry::new(storage.clone(), Limits::default());
        let project = registry.get(key).await?;
        let pinned = project.pinned_commits();
        if let Some(id) = commits.iter().find(|id| !pinned.contains(*id)) {
            bail!("commit {} is not pinned in {key}", hex::encode(id));
        }
        let current = project.current_op();
        let seq = current.seq + 1;
        let op = pb::StoredOperation {
            seq,
            timestamp_millis: now_millis(),
            description: format!("unpin {} commits", commits.len()),
            client: "shelter-server unpin".into(),
            view: current.view.clone().map(|view| pb::View {
                op_seq: seq,
                ..view
            }),
            packs: current.packs.clone(),
            removed_pins: commits.to_vec(),
            ..Default::default()
        };
        if storage.publish_op(project.id, &op).await? {
            return Ok(seq);
        }
        tracing::info!(project = %key, attempt, "another writer published operation {seq}; starting over");
    }
    bail!("project {key} kept changing; gave up after {MAX_ATTEMPTS} attempts")
}

struct Rewrite {
    report: PruneReport,
    file: PackFile,
}

/// A frame to copy from a source pack into the new pack.
struct FrameCopy {
    offset: u64,
    len: u32,
    /// Index into the new pack's entries.
    entry: usize,
    delta: bool,
}

/// Builds the pack of every object reachable from the current view and pins.
async fn plan_rewrite(project: &Project) -> anyhow::Result<Rewrite> {
    let op = project.current_op();
    let view = op.view.clone().unwrap_or_default();
    let commit_ids: Vec<Bytes> = project.with_graph(|graph| -> anyhow::Result<Vec<Bytes>> {
        let mut wants = Vec::new();
        for target in view
            .bookmarks
            .iter()
            .chain(&view.tags)
            .chain(&view.proposals)
            .filter_map(|r| r.target.as_ref())
        {
            for id in target.terms.iter().filter(|id| !id.is_empty()) {
                let node = graph.lookup(id).with_context(|| {
                    format!("ref target {} is not in the commit graph", hex::encode(id))
                })?;
                wants.push(node);
            }
        }
        for id in project.pinned_commits().iter() {
            let node = graph.lookup(id).with_context(|| {
                format!(
                    "pinned commit {} is not in the commit graph",
                    hex::encode(id)
                )
            })?;
            wants.push(node);
        }
        Ok(graph
            .missing(&wants, &[])
            .into_iter()
            .map(|node| graph.id(node).clone())
            .collect())
    })?;

    let source = ProjectSource {
        project,
        overlay: None,
    };
    let mut planner = Planner::new(&source, project.root_commit_id(), project.empty_tree_id());
    for id in &commit_ids {
        planner.add_commit(id).await?;
    }
    let retained: HashSet<(ObjectKind, Bytes)> = planner
        .into_items()
        .into_iter()
        .map(|item| (item.kind, item.id))
        .collect();

    // Pick one stored copy of every retained object, in pack-list order.
    let mut stored: HashSet<(u32, Bytes)> = HashSet::new();
    let mut entries: Vec<pb::PackIndexEntry> = Vec::new();
    let mut commits: Vec<pb::IndexedCommit> = Vec::new();
    let mut seen_commits: HashSet<Bytes> = HashSet::new();
    let mut copies: Vec<(Arc<PackMeta>, Vec<FrameCopy>)> = Vec::new();
    let mut old_size = 0u64;
    for pack_id in &op.packs {
        let (meta, index) = project.load_pack_index(pack_id).await?;
        old_size += meta.size;
        let mut pack_copies = Vec::new();
        for entry in &index.entries {
            let kind = u8::try_from(entry.kind)
                .ok()
                .and_then(|kind| ObjectKind::try_from(kind).ok())
                .with_context(|| format!("pack {pack_id} has an entry of unknown kind"))?;
            if !stored.insert((entry.kind, entry.id.clone())) {
                continue;
            }
            if !retained.contains(&(kind, entry.id.clone())) {
                continue;
            }
            let mut entry = entry.clone();
            let keep_delta = !entry.delta_base_id.is_empty()
                && retained.contains(&(kind, entry.delta_base_id.clone()));
            pack_copies.push(FrameCopy {
                offset: entry.offset,
                len: entry.length,
                entry: entries.len(),
                delta: false,
            });
            if keep_delta {
                pack_copies.push(FrameCopy {
                    offset: entry.delta_offset,
                    len: entry.delta_length,
                    entry: entries.len(),
                    delta: true,
                });
            } else {
                entry.delta_base_id = Bytes::new();
                entry.delta_offset = 0;
                entry.delta_length = 0;
            }
            entries.push(entry);
        }
        for commit in &index.commits {
            if retained.contains(&(ObjectKind::Commit, commit.id.clone()))
                && seen_commits.insert(commit.id.clone())
            {
                commits.push(commit.clone());
            }
        }
        pack_copies.sort_by_key(|copy| copy.offset);
        copies.push((meta, pack_copies));
    }
    let retained_commits = retained
        .iter()
        .filter(|(kind, _)| *kind == ObjectKind::Commit)
        .count() as u64;
    if entries.len() != retained.len() || commits.len() as u64 != retained_commits {
        bail!(
            "project {} is inconsistent: {} reachable objects ({retained_commits} commits) \
             but {} stored ({} commits)",
            project.key,
            retained.len(),
            entries.len(),
            commits.len()
        );
    }
    let total_objects = stored.len() as u64;
    let total_commits = stored
        .iter()
        .filter(|(kind, _)| *kind == ObjectKind::Commit as u32)
        .count() as u64;

    let mut writer = PackWriter::new();
    let mut offset = HEADER_LEN as u64;
    for (meta, pack_copies) in &copies {
        let mut i = 0;
        while i < pack_copies.len() {
            let start = pack_copies[i].offset;
            let mut end = start + u64::from(pack_copies[i].len);
            let mut j = i + 1;
            while j < pack_copies.len() && pack_copies[j].offset == end && end - start < MAX_READ {
                end += u64::from(pack_copies[j].len);
                j += 1;
            }
            let run = project
                .read_pack_range(meta, start, u32::try_from(end - start)?)
                .await?;
            for copy in &pack_copies[i..j] {
                let at = (copy.offset - start) as usize;
                writer.push_encoded_frame(&run[at..at + copy.len as usize]);
                let entry = &mut entries[copy.entry];
                if copy.delta {
                    entry.delta_offset = offset;
                } else {
                    entry.offset = offset;
                }
                offset += u64::from(copy.len);
            }
            i = j;
        }
    }
    let (bytes, _) = writer.finish_to_vec();
    entries.sort_by(|a, b| (a.kind, &a.id).cmp(&(b.kind, &b.id)));
    let index = pb::PackIndex {
        version: 1,
        pack_size: bytes.len() as u64,
        entries,
        commits,
    };
    let file = PackFile::new(&index, Bytes::from(bytes));
    let report = PruneReport {
        op_seq: None,
        pack_id: Some(file.id.clone()),
        retained_commits,
        retained_objects: retained.len() as u64,
        removed_commits: total_commits - retained_commits,
        removed_objects: total_objects - retained.len() as u64,
        removed_bytes: old_size.saturating_sub(index.pack_size),
        removed_cache_entries: 0,
    };
    Ok(Rewrite { report, file })
}
