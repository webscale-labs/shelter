//! `POST .../-/push`: publishing uploaded packs and updating refs atomically.
//!
//! A push is a compare-and-swap over the whole view:
//!
//! 1. An inline `pack`, if any, is ingested exactly like `POST .../-/packs`
//!    and joins the named `packs`.
//! 2. Every ref update is evaluated against the current view, in this
//!    order: valid name, not updated twice, valid new target (a single
//!    commit on the server or in the pushed packs, not the root) else
//!    INVALID; already at the new target: UNCHANGED (so retrying a push
//!    whose response was lost succeeds); unless forced, `expected` must be
//!    the current target else STALE; otherwise UPDATED. Any STALE or
//!    INVALID result rejects the entire push (still HTTP 200).
//!    Finally, a ref created by the push is INVALID if, in the view after
//!    the push, its name is a path prefix of another ref of the same kind
//!    or vice versa (bookmark `a` and bookmark `a/b`): names must coexist
//!    as Git refs, which the CLI mirrors them to.
//! 3. The pushed packs are loaded as an *overlay* and every commit in them
//!    that the server doesn't already have is checked for closure: parents
//!    must exist, and every object the planner would send for the commit
//!    must exist. This keeps the invariant that the server has the complete
//!    closure of every commit it knows, which `has` and fetch negotiation
//!    rely on.
//! 4. A new operation `seq + 1` is written with create-if-absent. If another
//!    server process won the race, the push is re-evaluated against the new
//!    state and retried.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::ops::Bound;
use std::sync::Arc;

use bytes::Bytes;
use shelter_proto::ObjectKind;
use shelter_proto::http::is_valid_ref_name;
use shelter_proto::ids::to_hex;
use shelter_proto::pb;
use shelter_proto::pb::ref_update_result::Outcome;
use shelter_proto::refs::same_target;
use shelter_proto::refs::validate_ref_target;
use shelter_proto::walk::Planner;
use shelter_proto::walk::WalkError;

use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::ingest::ingest_pack;
use crate::server::project::Overlay;
use crate::server::project::Project;
use crate::server::project::ProjectSource;
use crate::server::storage::now_millis;

const MAX_ATTEMPTS: usize = 5;

pub async fn push(project: &Project, request: pb::PushRequest) -> ApiResult<pb::PushResponse> {
    let id_len = project.id_len();
    for (is_tag, update) in all_updates(&request) {
        for (field, target) in [
            ("expected", &update.expected),
            ("new_target", &update.new_target),
        ] {
            if let Some(target) = target {
                validate_ref_target(target, id_len).map_err(|err| {
                    let kind = if is_tag { "tag" } else { "bookmark" };
                    ApiError::bad_request(
                        "bad_ref_target",
                        format!("{field} of {kind} {:?}: {err}", update.name),
                    )
                })?;
            }
        }
    }
    let inline = if request.pack.is_empty() {
        None
    } else {
        if request.pack.len() as u64 > project.limits().max_inline_pack_size {
            return Err(ApiError::too_large(format!(
                "inline pack of {} bytes exceeds the limit of {} bytes; upload it separately",
                request.pack.len(),
                project.limits().max_inline_pack_size
            )));
        }
        ingest_pack(project, request.pack.clone(), &request.packs)
            .await?
            .pack
    };

    let _guard = project.write_lock.lock().await;
    for _ in 0..MAX_ATTEMPTS {
        project.refresh_locked().await?;
        let current = project.current_op();
        let view = current.view.clone().unwrap_or_default();
        let mut overlay = project.load_overlay(&request.packs).await?;
        if let Some((meta, index)) = &inline {
            project.add_loaded_to_overlay(&mut overlay, meta.clone(), index.clone())?;
        }

        let bookmarks = to_map(&view.bookmarks);
        let tags = to_map(&view.tags);
        let mut results = Vec::new();
        let mut changes = Vec::new();
        let mut seen = HashSet::new();
        for (is_tag, update) in all_updates(&request) {
            let refs = if is_tag { &tags } else { &bookmarks };
            let actual = refs.get(&update.name).cloned();
            let (outcome, message) = check_update(
                project,
                &overlay,
                update,
                actual.as_ref(),
                &mut seen,
                is_tag,
            );
            if outcome == Outcome::Updated {
                changes.push(pb::RefChange {
                    name: update.name.clone(),
                    is_tag,
                    old_target: actual.clone(),
                    new_target: update.new_target.clone(),
                });
            }
            results.push(pb::RefUpdateResult {
                name: update.name.clone(),
                is_tag,
                outcome: outcome as i32,
                actual,
                message,
            });
        }

        // The view after the push, used to check directory/file conflicts.
        let mut after = [bookmarks, tags];
        for change in &changes {
            let refs = &mut after[usize::from(change.is_tag)];
            match &change.new_target {
                Some(target) => refs.insert(change.name.clone(), target.clone()),
                None => refs.remove(&change.name),
            };
        }
        for result in &mut results {
            if result.outcome() != Outcome::Updated || result.actual.is_some() {
                continue;
            }
            let refs = &after[usize::from(result.is_tag)];
            if !refs.contains_key(&result.name) {
                continue;
            }
            if let Some(other) = path_conflict(refs, &result.name) {
                let kind = if result.is_tag { "tag" } else { "bookmark" };
                result.message = format!("conflicts with {kind} {other}");
                result.set_outcome(Outcome::Invalid);
            }
        }

        let rejected = results
            .iter()
            .any(|r| matches!(r.outcome(), Outcome::Stale | Outcome::Invalid));
        if rejected {
            for result in &mut results {
                if matches!(result.outcome(), Outcome::Updated | Outcome::Unchanged) {
                    result.set_outcome(Outcome::NotAttempted);
                }
            }
            return Ok(pb::PushResponse {
                accepted: false,
                op_seq: current.seq,
                results,
                message: "push rejected; no refs were updated".into(),
            });
        }
        if changes.is_empty() {
            return Ok(pb::PushResponse {
                accepted: true,
                op_seq: current.seq,
                results,
                message: "everything up to date".into(),
            });
        }

        verify_closure(project, &overlay).await?;

        let [bookmarks, tags] = after;
        let seq = current.seq + 1;
        let added_packs: Vec<String> = overlay
            .packs
            .iter()
            .map(|(meta, _)| meta.id.clone())
            .collect();
        let mut packs = current.packs.clone();
        packs.extend(added_packs.iter().cloned());
        let description = if request.description.is_empty() {
            default_description(&changes)
        } else {
            request.description.clone()
        };
        let op = pb::StoredOperation {
            seq,
            timestamp_millis: now_millis(),
            description,
            client: request.client.clone(),
            view: Some(pb::View {
                op_seq: seq,
                bookmarks: from_map(bookmarks),
                tags: from_map(tags),
            }),
            packs,
            changes,
            added_packs,
        };
        if !project.storage.publish_op(project.id, &op).await? {
            tracing::info!(project = %project.key, seq, "lost race for operation; retrying push");
            continue;
        }
        project.apply_overlay(&overlay)?;
        let change_count = op.changes.len();
        project.set_op(op);
        tracing::info!(project = %project.key, seq, changes = change_count, "push accepted");
        return Ok(pb::PushResponse {
            accepted: true,
            op_seq: seq,
            results,
            message: String::new(),
        });
    }
    Err(ApiError::conflict(
        "concurrent_push",
        "the project is being updated concurrently; try again",
    ))
}

fn all_updates(request: &pb::PushRequest) -> impl Iterator<Item = (bool, &pb::RefUpdate)> {
    request
        .bookmarks
        .iter()
        .map(|u| (false, u))
        .chain(request.tags.iter().map(|u| (true, u)))
}

/// Returns a ref in `refs` whose name is a `/`-path prefix of `name`, or of
/// which `name` is a prefix: the two could not both exist as Git refs.
fn path_conflict<'a>(refs: &'a BTreeMap<String, pb::RefTarget>, name: &str) -> Option<&'a str> {
    for (i, _) in name.match_indices('/') {
        if let Some((other, _)) = refs.get_key_value(&name[..i]) {
            return Some(other);
        }
    }
    let dir = format!("{name}/");
    refs.range::<str, _>((Bound::Included(dir.as_str()), Bound::Unbounded))
        .next()
        .map(|(other, _)| other.as_str())
        .filter(|other| other.starts_with(&dir))
}

fn check_update(
    project: &Project,
    overlay: &Overlay,
    update: &pb::RefUpdate,
    actual: Option<&pb::RefTarget>,
    seen: &mut HashSet<(bool, String)>,
    is_tag: bool,
) -> (Outcome, String) {
    if !is_valid_ref_name(&update.name) {
        return (Outcome::Invalid, "invalid ref name".into());
    }
    if !seen.insert((is_tag, update.name.clone())) {
        return (Outcome::Invalid, "ref updated twice in one push".into());
    }
    if let Some(target) = &update.new_target {
        let Some(id) = target.as_normal() else {
            return (
                Outcome::Invalid,
                "conflicted ref targets cannot be pushed".into(),
            );
        };
        if *id == project.root_commit_id() {
            return (
                Outcome::Invalid,
                "refs cannot point at the root commit".into(),
            );
        }
        let exists =
            project.with_graph(|graph| graph.contains(id)) || overlay.commits.contains_key(id);
        if !exists {
            return (
                Outcome::Invalid,
                format!(
                    "commit {} is not on the server and not in the pushed packs",
                    to_hex(id)
                ),
            );
        }
    }
    if same_target(update.new_target.as_ref(), actual) {
        return (Outcome::Unchanged, String::new());
    }
    if !update.force && !same_target(update.expected.as_ref(), actual) {
        return (
            Outcome::Stale,
            "the ref changed on the server; fetch first".into(),
        );
    }
    (Outcome::Updated, String::new())
}

/// Verifies that every new commit in the overlay is closed: its parents are
/// present and so is every object reachable from its trees.
async fn verify_closure(project: &Project, overlay: &Overlay) -> ApiResult<()> {
    let new_commits: HashMap<&Bytes, &Arc<pb::Commit>> = overlay
        .commits
        .iter()
        .filter(|(id, _)| !project.with_graph(|graph| graph.contains(id)))
        .collect();
    let order = topo_order(project, &new_commits)?;
    let source = ProjectSource {
        project,
        overlay: Some(overlay),
    };
    let mut planner = Planner::new(&source, project.root_commit_id(), project.empty_tree_id());
    for id in &order {
        planner.add_commit(id).await.map_err(|err| match err {
            WalkError::NotFound { .. } => ApiError::bad_request(
                "missing_object",
                format!(
                    "push is incomplete: {err} (needed by commit {})",
                    to_hex(id)
                ),
            ),
            err => err.into(),
        })?;
    }
    for item in planner.items() {
        if !project.has_object_in(Some(overlay), item.kind, &item.id) {
            let at = if item.path.is_empty() {
                String::new()
            } else {
                format!(" (at {})", item.path)
            };
            return Err(ApiError::bad_request(
                "missing_object",
                format!(
                    "push is incomplete: {} {}{at} is missing",
                    item.kind,
                    to_hex(&item.id)
                ),
            ));
        }
    }
    Ok(())
}

/// Orders new commits parents-first, checking that every parent exists.
fn topo_order(
    project: &Project,
    new_commits: &HashMap<&Bytes, &Arc<pb::Commit>>,
) -> ApiResult<Vec<Bytes>> {
    let mut order = Vec::with_capacity(new_commits.len());
    let mut done: HashSet<&Bytes> = HashSet::new();
    for &start in new_commits.keys() {
        let mut stack = vec![(start, false)];
        while let Some((id, parents_done)) = stack.pop() {
            if done.contains(id) {
                continue;
            }
            let commit = new_commits[id];
            if parents_done {
                done.insert(id);
                order.push(id.clone());
                continue;
            }
            stack.push((id, true));
            for parent in &commit.parents {
                if let Some((parent_id, _)) = new_commits.get_key_value(parent) {
                    if !done.contains(*parent_id) {
                        stack.push((parent_id, false));
                    }
                } else if !project.has_object(ObjectKind::Commit, parent) {
                    return Err(ApiError::bad_request(
                        "missing_object",
                        format!(
                            "push is incomplete: commit {} has missing parent {}",
                            to_hex(id),
                            to_hex(parent)
                        ),
                    ));
                }
            }
        }
    }
    Ok(order)
}

fn to_map(refs: &[pb::Ref]) -> BTreeMap<String, pb::RefTarget> {
    refs.iter()
        .filter_map(|r| r.target.clone().map(|target| (r.name.clone(), target)))
        .collect()
}

fn from_map(refs: BTreeMap<String, pb::RefTarget>) -> Vec<pb::Ref> {
    refs.into_iter()
        .map(|(name, target)| pb::Ref {
            name,
            target: Some(target),
        })
        .collect()
}

fn default_description(changes: &[pb::RefChange]) -> String {
    let names: Vec<String> = changes
        .iter()
        .map(|c| {
            let prefix = if c.is_tag { "tag " } else { "" };
            let verb = match (&c.old_target, &c.new_target) {
                (None, Some(_)) => "create",
                (Some(_), None) => "delete",
                _ => "move",
            };
            format!("{verb} {prefix}{}", c.name)
        })
        .collect();
    format!("push: {}", names.join(", "))
}
