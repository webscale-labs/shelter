//! Resolving, authorizing, and exporting Shelter-hosted `flake.lock` / Tack Git inputs (C2 of
//! `agent-docs/combined-checks.md`).
//!
//! A locked `type = "git"` input targeting this server's origin is exported directly from Shelter's
//! storage as a pinned tree verified against its `narHash` inside the offline VM. A private target
//! project's tree is exported only when its maintainers granted explicit access to the consuming
//! project in `project_input_grants`; without the grant, checks fail without revealing the private
//! project's name.

use std::path::PathBuf;

use anyhow::{Context as _, bail};
use chrono::Utc;
use jj_lib::backend::CommitId;
use jj_lib::repo_path::RepoPathBuf;
use sea_orm::{ColumnTrait as _, EntityTrait as _, QueryFilter as _, Set};
use shelter_proto::pins::{self as shared_pins, ShelterPin};

use crate::AppState;
use crate::server::ci::{self, Checkout};
use crate::server::entities::{project, project_input_grant};
use crate::server::enums::ProjectVisibility;
use crate::server::repo::files::{EntryKind, PathRead};
use crate::server::storage::ProjectId as StorageProjectId;
use crate::server::typeid::{ProjectId, UserId};

/// Standard refusal when a flake pins a private Shelter project without an input grant.
pub(crate) const PRIVATE_INPUT_DENIED: &str =
    "Pins a commit of a private project that hasn't allowed this one";

/// A resolved, authorized Shelter pin ready to export from storage.
#[derive(Clone, Debug)]
pub(crate) struct ResolvedShelterPin {
    pub(crate) target_project_id: ProjectId,
    pub(crate) rev: String,
    pub(crate) nar_hash: String,
}

/// An exported Shelter pinned tree whose temporary directory stays alive as long as `checkout` does.
pub(super) struct ExportedShelterTree {
    pub(super) checkout: Checkout,
    pub(super) nar_hash: String,
}

impl ExportedShelterTree {
    pub(super) fn path(&self) -> PathBuf {
        self.checkout.source()
    }
}

/// Grants `consumer_project_id` permission to export pinned trees from private `target_project_id`.
pub(crate) async fn grant_input_access(
    state: &AppState,
    target_project_id: &ProjectId,
    consumer_project_id: &ProjectId,
    granted_by: &UserId,
) -> anyhow::Result<()> {
    project_input_grant::Entity::insert(project_input_grant::ActiveModel {
        target_project_id: Set(target_project_id.clone()),
        consumer_project_id: Set(consumer_project_id.clone()),
        granted_by_id: Set(Some(granted_by.clone())),
        created_at: Set(Utc::now()),
    })
    .on_conflict_do_nothing()
    .exec(&state.db)
    .await?;
    Ok(())
}

/// Revokes `consumer_project_id`'s permission to export pinned trees from `target_project_id`.
pub(crate) async fn revoke_input_access(
    state: &AppState,
    target_project_id: &ProjectId,
    consumer_project_id: &ProjectId,
) -> anyhow::Result<bool> {
    let res = project_input_grant::Entity::delete_many()
        .filter(project_input_grant::Column::TargetProjectId.eq(target_project_id.clone()))
        .filter(project_input_grant::Column::ConsumerProjectId.eq(consumer_project_id.clone()))
        .exec(&state.db)
        .await?;
    Ok(res.rows_affected > 0)
}

/// Effective visibility of `row` (subprojects inherit their parent's visibility).
async fn effective_visibility(
    state: &AppState,
    row: &project::Model,
) -> anyhow::Result<ProjectVisibility> {
    if let Some(parent_id) = &row.parent_id
        && let Some(parent) = project::Entity::find_by_id(parent_id.clone())
            .one(&state.db)
            .await?
    {
        return Ok(parent.visibility);
    }
    Ok(row.visibility)
}

/// Returns true if `consumer_project` is allowed to read/export commits from `target` (always
/// true for non-private targets and self-references; requires an explicit `project_input_grants`
/// row for private targets).
pub(crate) async fn consumer_allowed_private_target(
    state: &AppState,
    consumer_project: &ProjectId,
    target: &project::Model,
) -> anyhow::Result<bool> {
    if target.id == *consumer_project {
        return Ok(true);
    }
    if effective_visibility(state, target).await? != ProjectVisibility::Private {
        return Ok(true);
    }
    let grant = project_input_grant::Entity::find()
        .filter(project_input_grant::Column::TargetProjectId.eq(target.id.clone()))
        .filter(project_input_grant::Column::ConsumerProjectId.eq(consumer_project.clone()))
        .one(&state.db)
        .await?;
    Ok(grant.is_some())
}

/// Resolves and authorizes every `ShelterPin` for `consumer_project`.
pub(crate) async fn resolve_shelter_pins(
    state: &AppState,
    consumer_project: &ProjectId,
    pins: &[ShelterPin],
) -> anyhow::Result<Vec<ResolvedShelterPin>> {
    let mut resolved = Vec::with_capacity(pins.len());
    for pin in pins {
        let Some(target) = project::Entity::find()
            .filter(project::Column::Path.eq(&pin.project_path))
            .one(&state.db)
            .await?
        else {
            bail!("{PRIVATE_INPUT_DENIED}");
        };
        if target.id != *consumer_project {
            let vis = effective_visibility(state, &target).await?;
            if vis == ProjectVisibility::Private {
                // Subprojects follow their parent's grant boundary.
                let grant_target = target
                    .parent_id
                    .clone()
                    .unwrap_or_else(|| target.id.clone());
                let granted = project_input_grant::Entity::find_by_id((
                    grant_target,
                    consumer_project.clone(),
                ))
                .one(&state.db)
                .await?
                .is_some();
                if !granted {
                    bail!("{PRIVATE_INPUT_DENIED}");
                }
            }
        }
        resolved.push(ResolvedShelterPin {
            target_project_id: target.id,
            rev: pin.rev.clone(),
            nar_hash: pin.nar_hash.clone(),
        });
    }
    Ok(resolved)
}

/// Resolves, authorizes, and exports every `ShelterPin` into temporary directories for a local VM.
pub(super) async fn export_shelter_trees(
    state: &AppState,
    consumer_project: &ProjectId,
    pins: &[ShelterPin],
) -> anyhow::Result<Vec<ExportedShelterTree>> {
    if pins.is_empty() {
        return Ok(Vec::new());
    }
    let resolved = resolve_shelter_pins(state, consumer_project, pins).await?;
    let mut exported = Vec::with_capacity(resolved.len());
    for pin in resolved {
        let checkout = ci::export_source(state, &pin.target_project_id, &pin.rev)
            .await
            .context("could not export Shelter-hosted flake input commit")?;
        exported.push(ExportedShelterTree {
            checkout,
            nar_hash: pin.nar_hash,
        });
    }
    Ok(exported)
}

/// Extracts Shelter-hosted pins directly from a commit's lockfiles without a full tree export.
pub(crate) async fn extract_shelter_pins_from_commit(
    state: &AppState,
    project_id: &ProjectId,
    commit_hex: &str,
) -> anyhow::Result<Vec<ShelterPin>> {
    let Some(commit_id) = CommitId::try_from_hex(commit_hex) else {
        return Ok(Vec::new());
    };
    let storage_pid = StorageProjectId::new(*project_id.uuid().as_bytes());
    let snapshot = state.registry.snapshot_by_id(storage_pid).await?;
    let read_opt = async |rel: &str| -> Option<Vec<u8>> {
        let rp = RepoPathBuf::from_internal_string(rel).ok()?;
        match snapshot
            .read_path(&commit_id, &rp, Some(shared_pins::MAX_LOCK_FILE_BYTES))
            .await
            .ok()?
        {
            PathRead::File(file) if file.kind == EntryKind::File && !file.truncated => {
                Some(file.bytes.to_vec())
            }
            _ => None,
        }
    };

    let flake_lock = read_opt("flake.lock").await;
    let tack_lock = read_opt(".tack/pins.lock.json").await;
    let tack_toml = read_opt(".tack/pins.toml").await;
    if flake_lock.is_none() && tack_lock.is_none() {
        return Ok(Vec::new());
    }
    let origin = state.auth_runtime.origin.clone();
    tokio::task::spawn_blocking(move || {
        let tmp = tempfile::Builder::new()
            .prefix("shelter-lock-read-")
            .tempdir()?;
        if let Some(bytes) = flake_lock {
            std::fs::write(tmp.path().join("flake.lock"), bytes)?;
        }
        if tack_lock.is_some() || tack_toml.is_some() {
            std::fs::create_dir(tmp.path().join(".tack"))?;
            if let Some(bytes) = tack_lock {
                std::fs::write(tmp.path().join(".tack/pins.lock.json"), bytes)?;
            }
            if let Some(bytes) = tack_toml {
                std::fs::write(tmp.path().join(".tack/pins.toml"), bytes)?;
            }
        }
        Ok(shared_pins::extract_source_pins(tmp.path(), Some(&origin))?.shelter)
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::proposals::rows;
    use crate::tests::fixture::ProjectFixture;
    use crate::tests::objects::Objects;
    use crate::tests::{create_project, update};
    use sea_orm::ActiveModelTrait as _;
    use sea_orm::IntoActiveModel as _;

    const HASH_A: &str = "sha256-5AIVFLRcx8YAwbFTVPTs7YhwJH7JyHfAQsvXmpovcXI=";

    #[tokio::test]
    async fn private_project_tree_export_requires_explicit_grant_and_hides_name() {
        let f = ProjectFixture::new("alice/web").await;
        create_project(&f.app, "alice/secret-api").await;

        let web_id = rows::project_id(&*f.project().await);
        let api_row = project::Entity::find()
            .filter(project::Column::Path.eq("alice/secret-api"))
            .one(&f.state.db)
            .await
            .unwrap()
            .unwrap();
        let api_id = api_row.id.clone();

        // Push a commit to alice/secret-api through the protocol endpoint.
        crate::tests::set_owner(&f.state, "alice/secret-api", &f.alice).await;
        let mut objects = Objects::new();
        let api_commit = objects.commit_files(1, &[], "api init", &[("lib.nix", "{ v = 1; }")]);
        let api_rev = hex::encode(&api_commit);
        let push_req = crate::tests::push_request(
            objects.finish(),
            vec![update("main", None, Some(&api_commit))],
        );
        let reply = crate::tests::send_as(
            &f.app,
            "POST",
            &format!("{}/push", crate::tests::project_uri("alice/secret-api")),
            Some(&f.alice.bearer()),
            prost::Message::encode_to_vec(&push_req),
        )
        .await;
        assert_eq!(reply.status, treat::axum::http::StatusCode::OK);

        // Make alice/secret-api private.
        let mut active = api_row.into_active_model();
        active.visibility = Set(ProjectVisibility::Private);
        active.update(&f.state.db).await.unwrap();

        let pins = vec![ShelterPin {
            project_path: "alice/secret-api".into(),
            rev: api_rev.clone(),
            nar_hash: HASH_A.into(),
            dir: None,
        }];

        // Without grant: denied without mentioning "secret-api".
        let err = export_shelter_trees(&f.state, &web_id, &pins)
            .await
            .err()
            .expect("private pin without grant must fail")
            .to_string();
        assert_eq!(err, PRIVATE_INPUT_DENIED);
        assert!(!err.contains("secret-api"), "{err}");

        // Grant access from alice/secret-api to alice/web.
        grant_input_access(&f.state, &api_id, &web_id, &f.alice.user.id)
            .await
            .unwrap();

        let exported = export_shelter_trees(&f.state, &web_id, &pins)
            .await
            .unwrap();
        assert_eq!(exported.len(), 1);
        assert_eq!(
            std::fs::read_to_string(exported[0].path().join("lib.nix")).unwrap(),
            "{ v = 1; }"
        );

        // Revoking removes access again.
        assert!(
            revoke_input_access(&f.state, &api_id, &web_id)
                .await
                .unwrap()
        );
        assert!(
            export_shelter_trees(&f.state, &web_id, &pins)
                .await
                .is_err()
        );

        // Missing project also refuses without revealing existence.
        let missing = vec![ShelterPin {
            project_path: "alice/does-not-exist".into(),
            rev: api_rev,
            nar_hash: HASH_A.into(),
            dir: None,
        }];
        let err = resolve_shelter_pins(&f.state, &web_id, &missing)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(err, PRIVATE_INPUT_DENIED);
        let _ = update;
    }
}
