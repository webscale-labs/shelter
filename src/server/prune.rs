//! `shelter-server prune`: removes everything a project's view can't reach;
//! `shelter-server unpin`: releases pinned commits so a later prune can remove
//! them.
//!
//! Prune plans a full clone of the current view (every term of every
//! bookmark, tag and proposal ref) and of the project's pinned commits
//! ([`Project::pinned_commits`]) and hidden refs
//! ([`HiddenRef`](crate::server::storage::HiddenRef)) with the shared [`Planner`], copies the
//! stored frames of every planned object into one new pack, and publishes an
//! operation that keeps the view and lists only that pack. Server processes
//! that pick the operation up rebuild their index from the new pack list. The
//! replaced packs stay readable for the superseded grace period, so in-flight
//! reads keep working; then the serving process releases them and the asset
//! collection removes their bytes. The packs of the hidden refs are not published, so they stay as
//! they are; only what those refs need of the published objects goes into the new pack.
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
use shelter_proto::pb;
use shelter_proto::walk::Planner;

use crate::server::database_backups;
use crate::server::pack_file::PackBuilder;
use crate::server::pack_file::PackFile;
use crate::server::project::Limits;
use crate::server::project::Overlay;
use crate::server::project::PackMeta;
use crate::server::project::Project;
use crate::server::project::ProjectSource;
use crate::server::push;
use crate::server::registry::Registry;
use crate::server::storage::HiddenRef;
use crate::server::storage::Known;
use crate::server::storage::MAX_PUBLISH_ATTEMPTS;
use crate::server::storage::ProjectPath;
use crate::server::storage::Storage;
use crate::server::storage::next_op;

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

/// Coalesce adjacent frames of a source pack into reads of at most this size.
const MAX_READ: u64 = 8 << 20;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PruneReport {
    /// The operation prune published; `None` for dry runs and when nothing
    /// was unreachable.
    pub op_seq: Option<u64>,
    /// The pack holding the retained objects; `None` when `op_seq` is.
    pub pack_id: Option<String>,
    pub retained_commits: u64,
    pub retained_objects: u64,
    pub removed_commits: u64,
    pub removed_objects: u64,
    /// Size of the replaced packs minus the frames that the new pack keeps of them.
    pub removed_bytes: u64,
    /// Clone-cache entries deleted.
    pub removed_cache_entries: u64,
}

pub async fn run(storage: Arc<Storage>, args: PruneArgs) -> anyhow::Result<()> {
    let key = ProjectPath::parse(&args.project)
        .with_context(|| format!("invalid project path {:?}", args.project))?;
    let report = prune(storage.clone(), &key, args.dry_run).await?;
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
    if report.op_seq.is_some() && !database_backups::rows(&storage).await?.is_empty() {
        println!(
            "Nobody can read them any more, but the backups of the database keep them in the store for up to 7 \
             days. `shelter-server backups delete` deletes these backups now."
        );
    }
    Ok(())
}

/// Prunes `key`, starting over (up to [`MAX_PUBLISH_ATTEMPTS`] times) when another
/// writer publishes an operation in the meantime.
pub async fn prune(
    storage: Arc<Storage>,
    key: &ProjectPath,
    dry_run: bool,
) -> anyhow::Result<PruneReport> {
    for attempt in 1..=MAX_PUBLISH_ATTEMPTS {
        // A fresh registry loads the latest state from storage.
        let registry = Registry::new(storage.clone(), limits());
        let project = registry.get(key).await?;
        let hidden = storage.hidden_refs(project.id).await?;
        let rewrite = plan_rewrite(&project, &hidden).await?;
        let mut report = rewrite.report.clone();
        // Neither needs a copy of the project.
        if dry_run || report.removed_objects == 0 {
            return Ok(report);
        }
        let current = project.current_op();
        let file = copy_frames(&project, rewrite).await?;
        let pack_id = storage.put_pack(project.id, &file, None).await?.id;
        report.pack_id = Some(pack_id.clone());
        let mut op = next_op(&current, "prune".into(), "shelter-server prune".into());
        op.packs = vec![pack_id.clone()];
        op.added_packs = vec![pack_id];
        let seq = op.seq;
        let published = storage.publish_checked(project.id, &op, Known::Hidden(&hidden));
        if !published.await? {
            tracing::info!(project = %key, attempt, "another writer published operation {seq}; starting over");
            continue;
        }
        report.op_seq = Some(seq);
        report.removed_cache_entries = storage.drop_clones(project.id).await?;
        return Ok(report);
    }
    bail!("project {key} kept changing; gave up after {MAX_PUBLISH_ATTEMPTS} attempts")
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
    for attempt in 1..=MAX_PUBLISH_ATTEMPTS {
        let registry = Registry::new(storage.clone(), limits());
        let project = registry.get(key).await?;
        let pinned = project.pinned_commits();
        if let Some(id) = commits.iter().find(|id| !pinned.contains(*id)) {
            bail!("commit {} is not pinned in {key}", hex::encode(id));
        }
        let current = project.current_op();
        let mut op = next_op(
            &current,
            format!("unpin {} commits", commits.len()),
            "shelter-server unpin".into(),
        );
        op.removed_pins = commits.to_vec();
        let seq = op.seq;
        if storage.publish_op(project.id, &op).await? {
            return Ok(seq);
        }
        tracing::info!(project = %key, attempt, "another writer published operation {seq}; starting over");
    }
    bail!("project {key} kept changing; gave up after {MAX_PUBLISH_ATTEMPTS} attempts")
}

/// A prune loads every project, as it is what makes a large one smaller.
fn limits() -> Limits {
    Limits {
        max_index: 1 << 40,
        ..Limits::default()
    }
}

/// The pack that a prune writes.
struct Rewrite {
    report: PruneReport,
    /// Its index; the offsets are still to come.
    entries: Vec<pb::PackIndexEntry>,
    commits: Vec<pb::IndexedCommit>,
    /// The frames to copy, by source pack.
    copies: Vec<(Arc<PackMeta>, Vec<FrameCopy>)>,
}

/// A frame to copy from a source pack into the new pack.
struct FrameCopy {
    offset: u64,
    len: u32,
    /// Index into the new pack's entries.
    entry: usize,
    delta: bool,
}

/// Plans the pack of every published object reachable from the current view, the pins and the
/// `hidden` refs.
async fn plan_rewrite(project: &Project, hidden: &[HiddenRef]) -> anyhow::Result<Rewrite> {
    let op = project.current_op();
    let refs = op.view.iter().flat_map(|view| {
        view.bookmarks
            .iter()
            .chain(&view.tags)
            .chain(&view.proposals)
    });
    let packs = hidden.iter().flat_map(|hidden| &hidden.packs);
    let packs: Vec<String> = packs.cloned().collect();
    let overlay = project.load_admitted(&packs).await?;
    // Of the commits in the hidden packs, only those that the refs reach. Another one can build on what a
    // prune removed before.
    let mut needed = Overlay::default();
    let mut commit_ids: Vec<Bytes> = project.with_graph(|graph| -> anyhow::Result<Vec<Bytes>> {
        let mut wants = Vec::new();
        for target in refs.filter_map(|r| r.target.as_ref()) {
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
        // The published history that the hidden commits build on.
        let mut pending: Vec<&Bytes> = hidden.iter().map(|hidden| &hidden.commit).collect();
        while let Some(id) = pending.pop() {
            if let Some(node) = graph.lookup(id) {
                wants.push(node);
            } else if !needed.commits.contains_key(id) {
                let commit = overlay.commits.get(id).with_context(|| {
                    format!("hidden commit {} is not in its packs", hex::encode(id))
                })?;
                needed.commits.insert(id.clone(), commit.clone());
                pending.extend(&commit.parents);
            }
        }
        Ok(graph
            .missing(&wants, &[])
            .into_iter()
            .map(|node| graph.id(node).clone())
            .collect())
    })?;

    commit_ids.extend(push::new_commits(project, &needed)?);
    let source = ProjectSource {
        project,
        overlay: Some(&overlay),
    };
    let mut planner = Planner::new(&source, project.root_commit_id(), project.empty_tree_id());
    for id in &commit_ids {
        planner.add_commit(id).await?;
    }
    let retained: HashSet<(ObjectKind, Bytes)> = planner
        .into_items()
        .into_iter()
        .map(|item| (item.kind, item.id))
        // The rest is only in the packs of the hidden refs, which stay.
        .filter(|(kind, id)| project.has_object(*kind, id))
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
        copies.push((Arc::new(meta), pack_copies));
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

    let kept: u64 = copies
        .iter()
        .flat_map(|(_, copies)| copies)
        .map(|copy| u64::from(copy.len))
        .sum();
    let report = PruneReport {
        op_seq: None,
        pack_id: None,
        retained_commits,
        retained_objects: retained.len() as u64,
        removed_commits: total_commits - retained_commits,
        removed_objects: total_objects - retained.len() as u64,
        removed_bytes: old_size.saturating_sub(kept),
        removed_cache_entries: 0,
    };
    Ok(Rewrite {
        report,
        entries,
        commits,
        copies,
    })
}

/// Copies the frames of `rewrite` into its pack, through a file on the local disk.
async fn copy_frames(project: &Project, rewrite: Rewrite) -> anyhow::Result<PackFile> {
    let mut entries = rewrite.entries;
    let mut pack = PackBuilder::new(project.storage.local_dir())?;
    for (meta, pack_copies) in &rewrite.copies {
        for run in runs(pack_copies) {
            let start = run[0].offset;
            let last = &run[run.len() - 1];
            let end = last.offset + u64::from(last.len);
            let bytes = project
                .read_pack_range(meta, start, u32::try_from(end - start)?)
                .await?;
            for copy in run {
                let at = (copy.offset - start) as usize;
                let offset = pack.push_frame(&bytes[at..at + copy.len as usize])?;
                let entry = &mut entries[copy.entry];
                if copy.delta {
                    entry.delta_offset = offset;
                } else {
                    entry.offset = offset;
                }
            }
        }
    }
    Ok(pack.finish(entries, rewrite.commits)?.0)
}

/// Splits `copies`, sorted by offset, into runs of adjacent frames to read at once. A run stops
/// growing once it reaches [`MAX_READ`] bytes.
fn runs(copies: &[FrameCopy]) -> impl Iterator<Item = &[FrameCopy]> {
    let mut rest = copies;
    std::iter::from_fn(move || {
        let first = rest.first()?;
        let mut end = first.offset + u64::from(first.len);
        let mut len = 1;
        while let Some(next) = rest.get(len)
            && next.offset == end
            && end - first.offset < MAX_READ
        {
            end += u64::from(next.len);
            len += 1;
        }
        let (run, tail) = rest.split_at(len);
        rest = tail;
        Some(run)
    })
}
