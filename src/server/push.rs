//! `POST .../push`: publishing uploaded packs and updating refs atomically.
//!
//! A push is a compare-and-swap over the whole view. Protocol pushes
//! ([`push`]) and the server's own ref changes (opening, closing, reopening
//! and merging proposals) share [`publish`]:
//!
//! 1. An inline `pack`, if any, is ingested exactly like `POST .../packs`
//!    and joins the named `packs`.
//!    A pushed commit with more than [`MAX_PARENTS`] parents or
//!    [`MAX_CONFLICT_SIDES`] conflict sides that the server doesn't already
//!    have ends the push here (`400 too_many_parents` and
//!    `400 too_many_sides`, [`check_commits`]), before anything follows its
//!    parents or trees.
//! 2. Every ref update is evaluated against the current view of its kind
//!    (bookmarks, tags, proposals), in this order: valid name, not updated
//!    twice; a bookmark created with a name reserved for proposal refs
//!    (`pr-N`, or `pr-N/...`: [`is_reserved_bookmark_name`]) is INVALID; a
//!    proposal ref must have the form `pr-N`, and a protocol push may only
//!    move an existing proposal ref the caller may update
//!    ([`PushContext::writable_proposals`]), never create, delete or force
//!    one; valid new target (a single commit on the server or in the pushed
//!    packs, not the root) else INVALID; already at the new target:
//!    UNCHANGED (so retrying a push whose response was lost succeeds);
//!    unless forced, `expected` must be the current target else STALE;
//!    otherwise UPDATED. Any STALE or INVALID result rejects the entire push
//!    (still HTTP 200). Finally, a ref created by the push is INVALID if, in
//!    the view after the push, its name is a path prefix of another ref of
//!    the same kind or vice versa (bookmark `a` and bookmark `a/b`): names
//!    must coexist as Git refs, which the CLI mirrors them to.
//! 3. The pushed packs are loaded as an *overlay* and every commit in them
//!    that the server doesn't already have is checked for closure: parents
//!    must exist, and every object the planner would send for the commit
//!    must exist. This keeps the invariant that the server has the complete
//!    closure of every commit it knows, which `has` and fetch negotiation
//!    rely on. The same walk refuses folders that nest too deep and paths
//!    that are too long (`400 tree_too_deep` and `400 path_too_long`), so
//!    nothing else sees them. No push can publish the packs with them, or
//!    with a commit that step 1 refuses, so they are released at once.
//! 4. The operation's `added_pins` are the commits of the old target of
//!    every changed proposal ref, of every changed bookmark in
//!    [`PushContext::source_bookmarks`] or [`PushContext::target_bookmarks`],
//!    that is deleted or moved to a commit that doesn't descend from it (a
//!    fast-forward keeps the old target reachable), plus the publisher's
//!    extra pins; only commits not pinned yet. Prune keeps pinned commits
//!    ([`Project::pinned_commits`]), so proposal history stays readable.
//! 5. The protected bookmarks are the project's default bookmark (trunk), the
//!    deploy bookmarks of its deploy settings, whose pushes run effects with the
//!    project's secrets, and in a wiki each bookmark that a release pins
//!    ([`release_pins`](crate::server::release_pins)). [`check_protected`]
//!    refuses a change of one that isn't allowed:
//!    - Nobody deletes a pinned bookmark (`409 bookmark_pinned`), neither with
//!      a push nor with a merge.
//!    - A protocol push that changes a protected bookmark follows
//!      [`PushContext::trunk`]: without the right to push it, the whole
//!      request fails with `403 trunk_push_forbidden`; a move whose landing
//!      commits (reachable from the new target, not from the old) break
//!      `trunk_merge_changes_signed` fails with `409 unsigned_commits`, and
//!      one that only breaks `trunk_merge_no_conflicts` with `409 trunk_rule`.
//!    - The server itself moves a pinned bookmark only as the target of a
//!      merge ([`PushContext::target_bookmarks`]), whose gates checked it. A
//!      merge doesn't move or delete trunk as its source either
//!      (`409 bookmark_in_use`). The server's other changes of trunk are
//!      exempt.
//! 6. A new operation `seq + 1` is written with create-if-absent. If another
//!    server process won the race, or a release set or dropped a pin since
//!    step 5 read them ([`Storage::publish_op_under`]), the push is
//!    re-evaluated against the new state and retried. So a pin protects its
//!    bookmark from the moment that it is stored. A change of the default
//!    bookmark is an operation too, and step 5 reads the one in storage, not
//!    that of the loaded project: so the bookmark that is trunk when the
//!    operation is written has the rules of trunk. The operation records its
//!    name, because the indexer may see the operation only after another
//!    bookmark became trunk.
//!
//! [`MAX_CONFLICT_SIDES`]: shelter_proto::walk::MAX_CONFLICT_SIDES
//! [`MAX_PARENTS`]: shelter_proto::walk::MAX_PARENTS
//! [`Storage::publish_op_under`]: crate::server::storage::Storage::publish_op_under

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::ops::Bound;
use std::sync::Arc;

use bytes::Bytes;
use shelter_proto::ObjectKind;
use shelter_proto::http::error_code;
use shelter_proto::http::is_valid_ref_name;
use shelter_proto::http::split_subproject_path;
use shelter_proto::pb;
use shelter_proto::pb::RefKind;
use shelter_proto::pb::ref_update_result::Outcome;
use shelter_proto::refs::is_proposal_ref_name;
use shelter_proto::refs::is_reserved_bookmark_name;
use shelter_proto::refs::validate_ref_target;
use shelter_proto::walk;
use shelter_proto::walk::Planner;
use shelter_proto::walk::WalkError;

use treat::axum::http::StatusCode;

use crate::server::db;
use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::graph::CommitGraph;
use crate::server::graph::NodeIndex;
use crate::server::ingest::ingest_pack;
use crate::server::project::Overlay;
use crate::server::project::Project;
use crate::server::project::ProjectSource;
use crate::server::proposals::rows;
use crate::server::server_signing;
use crate::server::signing::KeyRing;
use crate::server::storage::MAX_PUBLISH_ATTEMPTS;
use crate::server::storage::now_millis;
use crate::server::storage::{DeployBookmarks, PinnedBookmarks};

/// Facts from the database that a push needs, gathered before the write lock.
#[derive(Default)]
pub struct PushContext {
    /// Proposal refs (`pr-N`) the caller may update through the protocol.
    pub writable_proposals: HashSet<String>,
    /// Bookmarks that are an open proposal's `source_ref`: their old target is pinned on a non-fast-forward move.
    pub source_bookmarks: HashSet<String>,
    /// Bookmarks that are an open proposal's `to_bookmark`: their old target is pinned on a non-fast-forward move.
    pub target_bookmarks: HashSet<String>,
    /// The rules of protocol pushes to the protected bookmarks, which
    /// [`proposals::access::push_context`](crate::server::proposals::access::push_context)
    /// always sets for a protocol push. `None` applies none: server publishes, which
    /// [`Authority::Server`] exempts anyway, and tests of the push logic alone.
    pub trunk: Option<TrunkRules>,
    /// Write an operation also when it changes nothing: a merge is known by its operation, and may
    /// find all its changes on the target.
    pub always_record: bool,
}

/// The rules of a protocol push to the project's default bookmark (trunk), and to the bookmarks
/// that releases pin.
pub struct TrunkRules {
    /// Whether the caller may create, move, or delete such a bookmark:
    /// `trunk_moved_by_admin_push` is set and the caller is a project admin.
    pub may_push: bool,
    /// `trunk_merge_server_signed`: signatures by this server count as verified.
    pub server_signed: bool,
    /// `trunk_merge_no_conflicts`: no landing commit may be conflicted.
    pub no_conflicts: bool,
    /// The registered signing keys, set with `trunk_merge_changes_signed`: every landing commit
    /// needs a verified signature.
    pub keys: Option<KeyRing>,
}

/// Who asks for a [`publish`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Authority {
    /// A protocol push: proposal refs may only be moved, and only those in
    /// [`PushContext::writable_proposals`].
    Protocol,
    /// The server itself (opening, closing, reopening or merging a
    /// proposal): any proposal ref may be created, moved or deleted.
    Server,
}

/// A request to [`publish`]: packs to publish and ref updates to apply in
/// one operation.
pub struct Publish<'a> {
    pub packs: Vec<String>,
    /// An inline pack, ingested with `packs` as its bases; empty for none.
    pub pack: Bytes,
    /// Compare-and-swap updates, evaluated and reported in this order.
    pub updates: Vec<(RefKind, pb::RefUpdate)>,
    /// Extra commits to pin, e.g. the heads a merge rewrote. Each must be on
    /// the server or in the published packs.
    pub pins: Vec<Bytes>,
    /// Recorded in the operation log, a long one shortened; empty for a generated description.
    pub description: String,
    /// Recorded in the operation log, a long one shortened.
    pub client: String,
    pub context: &'a PushContext,
    pub authority: Authority,
}

/// Most bytes of the description and of the client of a push in the operation log, which keeps them.
const MAX_TEXT_BYTES: usize = 4096;

/// `text` for the operation log: the start of one over [`MAX_TEXT_BYTES`], with `…` for the rest.
/// Clients name every bookmark that they push, so a long one is no reason to refuse the push.
fn logged(mut text: String) -> String {
    const CUT: &str = "…";
    if text.len() > MAX_TEXT_BYTES {
        text.truncate(text.floor_char_boundary(MAX_TEXT_BYTES - CUT.len()));
        text.push_str(CUT);
    }
    text
}

/// `POST .../push`: a [`publish`] of the request's updates (bookmarks,
/// then tags, then proposals) with [`Authority::Protocol`].
pub async fn push(
    project: &Project,
    request: pb::PushRequest,
    context: &PushContext,
) -> ApiResult<pb::PushResponse> {
    let pb::PushRequest {
        packs,
        bookmarks,
        tags,
        description,
        client,
        pack,
        capabilities: _,
        proposals,
    } = request;
    let updates = bookmarks
        .into_iter()
        .map(|update| (RefKind::Bookmark, update))
        .chain(tags.into_iter().map(|update| (RefKind::Tag, update)))
        .chain(
            proposals
                .into_iter()
                .map(|update| (RefKind::Proposal, update)),
        )
        .collect();
    publish(
        project,
        Publish {
            packs,
            pack,
            updates,
            pins: Vec::new(),
            description,
            client,
            context,
            authority: Authority::Protocol,
        },
    )
    .await
}

/// Publishes `request.packs` (and the inline pack) and applies
/// `request.updates` atomically in operation `seq + 1`, as described in the
/// module documentation. With [`Authority::Server`], proposal refs may also
/// be created and deleted. Returns the push response: `accepted` and the
/// new operation's `op_seq`, or the rejection with per-update results (a
/// STALE result means a concurrent change; re-read and retry). Nothing is
/// written when every update is UNCHANGED and `request.pins` are all
/// pinned already, unless [`PushContext::always_record`] asks for it.
pub async fn publish(project: &Project, request: Publish<'_>) -> ApiResult<pb::PushResponse> {
    let id_len = project.id_len();
    for (kind, update) in &request.updates {
        for (field, target) in [
            ("expected", &update.expected),
            ("new_target", &update.new_target),
        ] {
            if let Some(target) = target {
                validate_ref_target(target, id_len).map_err(|err| {
                    ApiError::bad_request(
                        "bad_ref_target",
                        format!("{field} of {} {:?}: {err}", kind.noun(), update.name),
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
    for _ in 0..MAX_PUBLISH_ATTEMPTS {
        project.refresh_locked().await?;
        let current = project.current_op();
        let view = current.view.as_ref();
        let mut overlay = project.load_overlay(&request.packs).await?;
        if let Some((meta, index)) = &inline {
            project.add_loaded_to_overlay(&mut overlay, meta.clone(), index.clone())?;
        }
        check_commits(project, &overlay).await?;
        for id in &request.pins {
            if !knows_commit(project, &overlay, id) {
                return Err(ApiError::bad_request(
                    "unknown_commit",
                    format!(
                        "pinned commit {} is not on the server and not in the published packs",
                        hex::encode(id)
                    ),
                ));
            }
        }

        // Indexed by `RefKind`.
        let mut refs = [
            to_map(view.map_or(&[][..], |view| &view.bookmarks[..])),
            to_map(view.map_or(&[][..], |view| &view.tags[..])),
            to_map(view.map_or(&[][..], |view| &view.proposals[..])),
        ];
        let mut results = Vec::new();
        let mut changes = Vec::new();
        let mut seen = HashSet::new();
        for &(kind, ref update) in &request.updates {
            let actual = refs[kind as usize].get(&update.name).cloned();
            let (outcome, message) = check_update(
                project,
                &overlay,
                &request,
                kind,
                update,
                actual.as_ref(),
                &mut seen,
            );
            if outcome == Outcome::Updated {
                changes.push(pb::RefChange {
                    name: update.name.clone(),
                    kind: kind as i32,
                    old_target: actual.clone(),
                    new_target: update.new_target.clone(),
                });
            }
            results.push(pb::RefUpdateResult {
                name: update.name.clone(),
                kind: kind as i32,
                outcome: outcome as i32,
                actual,
                message,
            });
        }

        // The view after the push, used to check directory/file conflicts.
        for change in &changes {
            let kind_refs = &mut refs[change.kind() as usize];
            match &change.new_target {
                Some(target) => kind_refs.insert(change.name.clone(), target.clone()),
                None => kind_refs.remove(&change.name),
            };
        }
        for result in &mut results {
            if result.outcome() != Outcome::Updated || result.actual.is_some() {
                continue;
            }
            let kind_refs = &refs[result.kind() as usize];
            if !kind_refs.contains_key(&result.name) {
                continue;
            }
            if let Some(other) = path_conflict(kind_refs, &result.name) {
                result.message = format!("conflicts with {} {other}", result.kind().noun());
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

        let pinned = project.pinned_commits();
        let mut added_pins = BTreeSet::new();
        for change in &changes {
            if let Some(old) = pinned_old_target(project, &overlay, request.context, change) {
                added_pins.extend(old.added_ids().filter(|id| !pinned.contains(*id)).cloned());
            }
        }
        added_pins.extend(
            request
                .pins
                .iter()
                .filter(|id| !pinned.contains(*id))
                .cloned(),
        );
        if changes.is_empty() && added_pins.is_empty() && !request.context.always_record {
            return Ok(pb::PushResponse {
                accepted: true,
                op_seq: current.seq,
                results,
                message: "everything up to date".into(),
            });
        }

        if let Err(err) = verify_closure(project, &overlay).await {
            if matches!(
                err.code,
                error_code::TREE_TOO_DEEP | error_code::PATH_TOO_LONG
            ) {
                release(project, &overlay).await?;
            }
            return Err(err);
        }
        let pinned = pinned_bookmarks(project, &changes).await?;
        let mut default_bookmark = String::new();
        let mut deploy = None;
        if changes_bookmark(&changes) {
            let deploy = deploy.insert(project.storage.deploy_bookmarks(project.id).await?);
            // After the refresh: a later change makes the operation below lose its race.
            default_bookmark = project.storage.default_bookmark(project.id).await?;
            check_protected(
                project,
                &overlay,
                &request,
                &default_bookmark,
                pinned.as_ref(),
                deploy,
                &changes,
            )
            .await?;
        }

        let [bookmarks, tags, proposals] = refs;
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
            description: logged(description),
            client: logged(request.client.clone()),
            view: Some(pb::View {
                op_seq: seq,
                bookmarks: from_map(bookmarks),
                tags: from_map(tags),
                proposals: from_map(proposals),
            }),
            packs,
            changes,
            added_packs,
            added_pins: added_pins.into_iter().collect(),
            removed_pins: Vec::new(),
            default_bookmark,
            deploy_bookmarks: deploy.iter().flatten().cloned().collect(),
        };
        let published = project
            .storage
            .publish_op_under(project.id, &op, pinned.as_ref(), deploy.as_ref())
            .await?;
        if !published {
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

fn changes_bookmark(changes: &[pb::RefChange]) -> bool {
    changes
        .iter()
        .any(|change| change.kind() == RefKind::Bookmark)
}

/// The pinned bookmarks of the project, for a push whose `changes` include a
/// bookmark. `None` when no pin matters: releases pin only subprojects.
async fn pinned_bookmarks(
    project: &Project,
    changes: &[pb::RefChange],
) -> ApiResult<Option<PinnedBookmarks>> {
    if split_subproject_path(project.key.as_str()).is_none() || !changes_bookmark(changes) {
        return Ok(None);
    }
    project.storage.pinned_bookmarks(project.id).await.map(Some)
}

/// `the release v1`, or `the releases v1, v2`.
fn named_releases(tags: &[String]) -> String {
    let noun = if tags.len() == 1 {
        "release"
    } else {
        "releases"
    };
    format!("the {noun} {}", tags.join(", "))
}

/// The refusal to delete or move the bookmark `name`, or to rewrite it with a
/// merge, because the releases `tags` pin it. `why` says what was refused.
pub fn bookmark_pinned(name: &str, tags: &[String], why: &str) -> ApiError {
    ApiError::conflict(
        error_code::BOOKMARK_PINNED,
        format!(
            "the bookmark {name} is the wiki version of {}, {why}",
            named_releases(tags)
        ),
    )
}

/// The refusal to delete or rewrite the default bookmark `name` with a merge.
/// `why` says what was refused.
pub fn default_bookmark_in_use(name: &str, why: &str) -> ApiError {
    ApiError::conflict(
        "bookmark_in_use",
        format!("the bookmark {name} is the project's default bookmark, {why}"),
    )
}

/// The refusal to delete or rewrite the deploy bookmark `name` with a merge: a
/// move of it runs effects. `why` says what was refused.
pub fn deploy_bookmark_in_use(name: &str, why: &str) -> ApiError {
    ApiError::conflict(
        "bookmark_in_use",
        format!("the bookmark {name} deploys the project, {why}"),
    )
}

/// The protected bookmark `name` for a message; `None` if it isn't one: neither
/// the default bookmark `trunk`, nor one of the bookmarks `deploy`, nor pinned by
/// `releases`.
fn protected(
    name: &str,
    trunk: &str,
    deploy: &DeployBookmarks,
    releases: Option<&Vec<String>>,
) -> Option<String> {
    if name == trunk {
        return Some(format!("the default bookmark {name}"));
    }
    if deploy.contains(name) {
        return Some(format!("the deploy bookmark {name}"));
    }
    releases.map(|tags| format!("the bookmark {name}, pinned by {},", named_releases(tags)))
}

/// Why the caller of `context` may not move the bookmark `name` with a push,
/// whatever the commits; `None` if they may. [`publish`] checks it again, with
/// the commits.
pub async fn move_refusal(
    project: &Project,
    context: &PushContext,
    name: &str,
) -> ApiResult<Option<ApiError>> {
    if context.trunk.as_ref().is_none_or(|rules| rules.may_push) {
        return Ok(None);
    }
    let pinned = project.storage.pinned_bookmarks(project.id).await?;
    let trunk = project.storage.default_bookmark(project.id).await?;
    let deploy = project.storage.deploy_bookmarks(project.id).await?;
    Ok(
        protected(name, &trunk, &deploy, pinned.get(name))
            .map(|bookmark| push_forbidden(&bookmark)),
    )
}

/// The refusal to push the protected bookmark that `bookmark` describes.
fn push_forbidden(bookmark: &str) -> ApiError {
    ApiError::new(
        StatusCode::FORBIDDEN,
        error_code::TRUNK_PUSH_FORBIDDEN,
        format!(
            "pushing {bookmark} needs a project admin, with direct admin \
             pushes allowed in the project settings; open a proposal instead"
        ),
    )
}

/// Checks the changes of protected bookmarks among `changes`, as step 5 of the
/// module documentation says. `trunk` is the default bookmark.
async fn check_protected(
    project: &Project,
    overlay: &Overlay,
    request: &Publish<'_>,
    trunk: &str,
    pinned: Option<&PinnedBookmarks>,
    deploy: &DeployBookmarks,
    changes: &[pb::RefChange],
) -> ApiResult<()> {
    for change in changes
        .iter()
        .filter(|change| change.kind() == RefKind::Bookmark)
    {
        let name = &change.name;
        let releases = pinned.and_then(|pinned| pinned.get(name));
        if let Some(tags) = releases
            && change.new_target.is_none()
        {
            let why = "so nobody can delete it until no release shows it";
            return Err(bookmark_pinned(name, tags, why));
        }
        match request.authority {
            Authority::Protocol => {
                let Some(bookmark) = protected(name, trunk, deploy, releases) else {
                    continue;
                };
                if let Some(rules) = &request.context.trunk {
                    check_rules(project, overlay, rules, &bookmark, change).await?;
                }
            }
            Authority::Server => {
                let context = request.context;
                if context.target_bookmarks.contains(name) {
                    continue;
                }
                if let Some(tags) = releases {
                    let why = "so only a merge into it moves it; try again";
                    return Err(bookmark_pinned(name, tags, why));
                }
                // Only a merge has a source.
                if context.source_bookmarks.contains(name) {
                    let why = "so a merge leaves it where it is; try again";
                    if name == trunk {
                        return Err(default_bookmark_in_use(name, why));
                    }
                    if deploy.contains(name) {
                        return Err(deploy_bookmark_in_use(name, why));
                    }
                }
            }
        }
    }
    Ok(())
}

/// Applies `rules` to the `change` of the protected bookmark that `bookmark`
/// describes:
///
/// - without [`TrunkRules::may_push`], creating, moving, or deleting it fails
///   with `403 trunk_push_forbidden`;
/// - a create or move whose landing commits ([`landing_commits`]) include one
///   without a verified signature (with [`TrunkRules::keys`]) fails with
///   `409 unsigned_commits`, and otherwise one that is conflicted (with
///   `no_conflicts`) with `409 trunk_rule`; the message names the bookmark and
///   the commits of each broken rule.
async fn check_rules(
    project: &Project,
    overlay: &Overlay,
    rules: &TrunkRules,
    bookmark: &str,
    change: &pb::RefChange,
) -> ApiResult<()> {
    if !rules.may_push {
        return Err(push_forbidden(bookmark));
    }
    if rules.keys.is_none() && !rules.no_conflicts {
        return Ok(());
    }
    let Some(new) = change
        .new_target
        .as_ref()
        .and_then(pb::RefTarget::as_normal)
    else {
        // A delete lands nothing.
        return Ok(());
    };
    let landing = landing_commits(project, overlay, change.old_target.as_ref(), new);
    let mut signatures = Vec::new();
    let mut conflicted = Vec::new();
    for (id, commit) in &landing {
        if rules.no_conflicts && commit.root_tree.len() > 1 {
            conflicted.push(hex::encode(id));
        }
        if let Some(keys) = &rules.keys {
            let payload = project
                .read_payload(Some(overlay), ObjectKind::Commit, id)
                .await?;
            signatures.push((hex::encode(id), keys.verify_payload(&payload)));
        }
    }
    if let Some(keys) = &rules.keys {
        let db = db::connect_sqlite(project.storage.pool().clone());
        let made = signatures.iter_mut().map(|(id, sig)| (id.clone(), sig));
        server_signing::settle(&db, keys, &rows::project_id(project), made).await?;
    }
    let unverified: Vec<String> = signatures
        .into_iter()
        .filter(|(_, signature)| !signature.is_accepted(rules.server_signed))
        .map(|(id, _)| id)
        .collect();
    let mut reasons = Vec::new();
    if !unverified.is_empty() {
        reasons.push(format!(
            "not signed with a verified key: {}",
            unverified.join(", ")
        ));
    }
    if !conflicted.is_empty() {
        reasons.push(format!("conflicted: {}", conflicted.join(", ")));
    }
    if reasons.is_empty() {
        return Ok(());
    }
    let code = if unverified.is_empty() {
        error_code::TRUNK_RULE
    } else {
        error_code::UNSIGNED_COMMITS
    };
    Err(ApiError::conflict(
        code,
        format!(
            "{bookmark} only takes commits that follow its rules; {}",
            reasons.join("; ")
        ),
    ))
}

/// The commits that moving a bookmark from `old` (`None`: a create) to the
/// single commit `new` lands: those reachable from `new`, in the server's
/// graph or the push's `overlay`, and not from any commit of `old`. Not the
/// root commit.
fn landing_commits(
    project: &Project,
    overlay: &Overlay,
    old: Option<&pb::RefTarget>,
    new: &Bytes,
) -> Vec<(Bytes, Arc<pb::Commit>)> {
    project.with_graph(|graph| {
        // The pushed commits lead down to the graph, whose commits never have
        // a pushed commit as an ancestor, so none of them is reachable from `old`.
        let (frontier, mut landing) = walk_overlay(graph, overlay, new);
        let haves: Vec<_> = old
            .into_iter()
            .flat_map(pb::RefTarget::added_ids)
            .filter_map(|id| graph.lookup(id))
            .collect();
        for node in graph.missing(&frontier, &haves) {
            let id = graph.id(node);
            if let Some(commit) = graph.commit(id) {
                landing.push((id.clone(), commit.clone()));
            }
        }
        landing
    })
}

/// The old target of `change` when the push pins its commits: a proposal
/// ref, or a bookmark of an open proposal, deleted or moved off its history.
fn pinned_old_target<'a>(
    project: &Project,
    overlay: &Overlay,
    context: &PushContext,
    change: &'a pb::RefChange,
) -> Option<&'a pb::RefTarget> {
    let old = change.old_target.as_ref()?;
    let pins = match change.kind() {
        RefKind::Tag => false,
        RefKind::Proposal => true,
        RefKind::Bookmark => {
            context.source_bookmarks.contains(&change.name)
                || context.target_bookmarks.contains(&change.name)
        }
    };
    (pins && !is_fast_forward(project, overlay, old, change.new_target.as_ref())).then_some(old)
}

/// Whether moving a ref from `old` to `new` keeps `old` in its history:
/// both are single commits and `old` is an ancestor of `new` (or `new`
/// itself). `new` may be a commit of the overlay.
fn is_fast_forward(
    project: &Project,
    overlay: &Overlay,
    old: &pb::RefTarget,
    new: Option<&pb::RefTarget>,
) -> bool {
    let (Some(old), Some(new)) = (old.as_normal(), new.and_then(pb::RefTarget::as_normal)) else {
        return false;
    };
    project.with_graph(|graph| {
        let Some(old) = graph.lookup(old) else {
            return false;
        };
        let (from, _) = walk_overlay(graph, overlay, new);
        let targets = HashSet::from([old]);
        from.into_iter()
            .any(|node| graph.all_reach(&[node], &targets, usize::MAX))
    })
}

/// Walks from `start` down the pushed commits of `overlay` to the graph: the graph commits it
/// reaches, and the overlay commits on the way.
fn walk_overlay(
    graph: &CommitGraph,
    overlay: &Overlay,
    start: &Bytes,
) -> (Vec<NodeIndex>, Vec<(Bytes, Arc<pb::Commit>)>) {
    let mut frontier = Vec::new();
    let mut walked = Vec::new();
    let mut seen = HashSet::new();
    let mut stack = vec![start.clone()];
    while let Some(id) = stack.pop() {
        if !seen.insert(id.clone()) {
            continue;
        }
        if let Some(node) = graph.lookup(&id) {
            frontier.push(node);
        } else if let Some(commit) = overlay.commits.get(&id) {
            stack.extend(commit.parents.iter().cloned());
            walked.push((id, commit.clone()));
        }
    }
    (frontier, walked)
}

/// Whether `id` is a commit of the server or of the push's `overlay`.
fn knows_commit(project: &Project, overlay: &Overlay, id: &Bytes) -> bool {
    project.with_graph(|graph| graph.contains(id)) || overlay.commits.contains_key(id)
}

/// Returns a ref in `refs` whose name is a `/`-path prefix of `name`, or of
/// which `name` is a prefix: the two could not both exist as Git refs.
pub(crate) fn path_conflict<'a, T>(refs: &'a BTreeMap<String, T>, name: &str) -> Option<&'a str> {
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
    request: &Publish<'_>,
    kind: RefKind,
    update: &pb::RefUpdate,
    actual: Option<&pb::RefTarget>,
    seen: &mut HashSet<(RefKind, String)>,
) -> (Outcome, String) {
    let name = &update.name;
    if !is_valid_ref_name(name) {
        return (Outcome::Invalid, "invalid ref name".into());
    }
    if !seen.insert((kind, name.clone())) {
        return (Outcome::Invalid, "ref updated twice in one push".into());
    }
    match kind {
        RefKind::Bookmark
            if actual.is_none()
                && update.new_target.is_some()
                && is_reserved_bookmark_name(name) =>
        {
            return (
                Outcome::Invalid,
                format!("bookmark name {name} is reserved for proposal refs"),
            );
        }
        RefKind::Proposal => {
            if !is_proposal_ref_name(name) {
                return (
                    Outcome::Invalid,
                    "proposal ref names have the form pr-N".into(),
                );
            }
            if request.authority == Authority::Protocol {
                if actual.is_none() {
                    return (
                        Outcome::Invalid,
                        format!(
                            "proposal {name} does not exist; proposals are opened through the REST API"
                        ),
                    );
                }
                if update.new_target.is_none() {
                    return (
                        Outcome::Invalid,
                        "proposal refs cannot be deleted by a push; close the proposal instead"
                            .into(),
                    );
                }
                if !request.context.writable_proposals.contains(name) {
                    return (
                        Outcome::Invalid,
                        format!("not authorized to update proposal {name}"),
                    );
                }
                if update.force {
                    return (
                        Outcome::Invalid,
                        "proposal refs cannot be force-pushed; push with the expected target"
                            .into(),
                    );
                }
            }
        }
        _ => {}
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
        if !knows_commit(project, overlay, id) {
            return (
                Outcome::Invalid,
                format!(
                    "commit {} is not on the server and not in the pushed packs",
                    hex::encode(id)
                ),
            );
        }
    }
    if update.new_target.as_ref() == actual {
        return (Outcome::Unchanged, String::new());
    }
    if !update.force && update.expected.as_ref() != actual {
        return (
            Outcome::Stale,
            "the ref changed on the server; fetch first".into(),
        );
    }
    (Outcome::Updated, String::new())
}

/// Releases the packs of `overlay`, which no push can publish.
async fn release(project: &Project, overlay: &Overlay) -> ApiResult<()> {
    let packs = overlay.packs.iter().map(|(meta, _)| meta.id.as_str());
    project.storage.release_uploads(project.id, packs).await
}

/// The refusal of the pushed commit `id` for `err`, which says what is wrong with it.
fn refused_commit(id: &Bytes, err: WalkError) -> ApiError {
    ApiError {
        message: format!("commit {}: {err}", hex::encode(id)),
        ..err.into()
    }
}

/// Refuses a commit of `overlay` with too many parents or conflict sides
/// ([`walk::check_commit`]), unless the server has it, and releases the packs. To be called before
/// any work that follows the parents or trees of the pushed commits.
pub async fn check_commits(project: &Project, overlay: &Overlay) -> ApiResult<()> {
    let refused = overlay.commits.iter().find_map(|(id, commit)| {
        let err = walk::check_commit(commit).err()?;
        let new = !project.with_graph(|graph| graph.contains(id));
        new.then(|| refused_commit(id, err))
    });
    let Some(err) = refused else {
        return Ok(());
    };
    release(project, overlay).await?;
    Err(err)
}

/// Verifies that every new commit in the overlay is closed: its parents are
/// present and so is every object reachable from its trees. Refuses one that adds
/// a folder nested deeper than [`MAX_TREE_DEPTH`](shelter_proto::walk::MAX_TREE_DEPTH)
/// or a path longer than [`MAX_PATH_BYTES`](shelter_proto::walk::MAX_PATH_BYTES).
pub(crate) async fn verify_closure(project: &Project, overlay: &Overlay) -> ApiResult<()> {
    let order = new_commits(project, overlay)?;
    let source = ProjectSource {
        project,
        overlay: Some(overlay),
    };
    let mut planner =
        Planner::new(&source, project.root_commit_id(), project.empty_tree_id()).with_push_limits();
    for id in &order {
        planner.add_commit(id).await.map_err(|err| {
            let message = match &err {
                WalkError::NotFound { .. } => format!(
                    "push is incomplete: {err} (needed by commit {})",
                    hex::encode(id)
                ),
                WalkError::Missing { .. } => format!("push is incomplete: {err}"),
                WalkError::TooDeep { .. }
                | WalkError::TooManyEntries { .. }
                | WalkError::PathTooLong { .. } => {
                    return refused_commit(id, err);
                }
                _ => return err.into(),
            };
            ApiError {
                message,
                ..err.into()
            }
        })?;
    }
    Ok(())
}

/// The commits of `overlay` that are not published, parents first. Fails if a parent of one is
/// neither published nor in `overlay`.
pub(crate) fn new_commits(project: &Project, overlay: &Overlay) -> ApiResult<Vec<Bytes>> {
    let new: HashMap<&Bytes, &Arc<pb::Commit>> = project.with_graph(|graph| {
        let commits = overlay.commits.iter();
        commits.filter(|(id, _)| !graph.contains(id)).collect()
    });
    topo_order(project, &new)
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
                        error_code::MISSING_OBJECT,
                        format!(
                            "push is incomplete: commit {} has missing parent {}",
                            hex::encode(id),
                            hex::encode(parent)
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
    if changes.is_empty() {
        return "pin commits".into();
    }
    let names: Vec<String> = changes
        .iter()
        .map(|c| {
            let prefix = match c.kind() {
                RefKind::Bookmark => "",
                RefKind::Tag => "tag ",
                RefKind::Proposal => "proposal ",
            };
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
