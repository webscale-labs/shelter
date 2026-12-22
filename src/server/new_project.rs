//! Creating a project from the web UI (`/new`).
//!
//! The project is created as the protocol's `POST …/projects/{owner}/{name}` creates it, with the
//! Git (SHA-1) object format of a new jj repository, and the signed-in user owns its live row, so
//! they maintain it. With `trunk`, the server then writes one commit on the root commit (with the
//! starter files the form asked for, or none) and publishes the project's default bookmark at it,
//! so the project starts with a trunk to clone and push onto.

use bytes::Bytes;
use jj_lib::backend::{CopyId, TreeValue};
use jj_lib::merge::Merge;
use jj_lib::merged_tree_builder::MergedTreeBuilder;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::signing::SignBehavior;
use shelter_proto::ObjectKind;
use shelter_proto::http::error_code;
use shelter_proto::http::is_valid_project_segment;
use shelter_proto::pack::PackWriter;
use shelter_proto::pb;
use shelter_proto::pb::ref_update_result::Outcome;
use treat::extract::Extract;
use treat::form::{ActionResult, ValidatedForm};
use treat::schema::issue;

use crate::AppState;
use crate::server::auth::SignedIn;
use crate::server::entities::user;
use crate::server::enums::ProjectVisibility;
use crate::server::error::{ApiError, ApiResult};
use crate::server::ingest::ingest_pack;
use crate::server::project::SERVER_CLIENT;
use crate::server::projects;
use crate::server::proposals::merge::signature;
use crate::server::proposals::rows::project_id;
use crate::server::push::{self, Authority, PushContext};
use crate::server::repo::jj_repo::backend_err;
use crate::server::repo::job;
use crate::server::server_signing;
use crate::server::storage::ProjectPath;

#[treat::schema]
pub struct NewProjectForm {
    /// The first path segment; only the viewer's own username for now.
    pub owner: String,
    pub name: String,
    /// At most what project settings allow.
    #[check(max_bytes(2048))]
    pub description: String,
    /// Start with a commit on the project's default bookmark.
    pub trunk: bool,
    /// Put a `flake.nix` with a `checks` output in the first commit.
    pub flake: bool,
    pub readme: bool,
}

#[treat::rpc(browser)]
pub async fn create_project(
    state: &AppState,
    viewer: Extract<SignedIn>,
    form: ValidatedForm<NewProjectForm>,
) -> ActionResult<()> {
    let viewer = viewer.user();
    let form = form.into_inner();
    let name = form.name.trim();
    let description = form.description.trim();
    let mut issues = Vec::new();
    if form.owner != viewer.username {
        issues.push(
            issue(
                "bad_owner",
                "You can create projects only under your own name",
            )
            .at(treat::field!(NewProjectForm.owner)),
        );
    }
    if !is_valid_project_segment(name) {
        issues.push(
            issue(
                "bad_name",
                "Use up to 100 letters, digits, '.', '_' or '-', not starting with '.' or ending \
                 in '.git'",
            )
            .at(treat::field!(NewProjectForm.name)),
        );
    }
    if !form.trunk && (form.flake || form.readme) {
        issues.push(
            issue(
                "files_need_trunk",
                "Starter files go in the first commit on the trunk bookmark",
            )
            .at(treat::field!(NewProjectForm.trunk)),
        );
    }
    if !issues.is_empty() {
        return Err(issues.into());
    }
    let path = ProjectPath::parse(&format!("{}/{name}", viewer.username)).ok_or_else(|| {
        ApiError::bad_request("bad_project_path", format!("invalid project path {name:?}"))
    })?;

    if form.trunk {
        // For the first commit. Afterwards it would leave a project without its trunk.
        state.signer.ensure_current(&state.db).await?;
    }
    let request = pb::CreateProjectRequest {
        object_format: Some(git_format()),
        // The server's default bookmark, `main`.
        default_bookmark: String::new(),
        description: description.to_owned(),
    };
    let project = match state.registry.create(&path, request).await {
        Ok(project) => project,
        Err(err) if err.code == error_code::PROJECT_EXISTS => {
            return Err(
                issue(error_code::PROJECT_EXISTS, format!("{path} already exists"))
                    .at(treat::field!(NewProjectForm.name))
                    .into(),
            );
        }
        Err(err) => return Err(err.into()),
    };
    tracing::info!(project = %path, user = %viewer.id, "created project");
    let mut row = projects::from_info(&project.info(), project.config.created_at_millis)
        .ok_or_else(|| treat::Error::internal(format!("project {path} has a bad record")))?;
    row.owner_id = Some(viewer.id.clone());
    row.visibility = ProjectVisibility::Members;
    projects::insert(state, row).await.map_err(ApiError::from)?;

    if form.trunk {
        let mut files = Vec::new();
        if form.readme {
            files.push(("README.md", readme(name, description)));
        }
        if form.flake {
            files.push(("flake.nix", flake(name, description)));
        }
        first_commit(state, &path, viewer, files).await?;
    }
    let href = treat::href!(
        "/[owner]/[project]",
        owner = path.owner(),
        project = path.name()
    )?;
    Err(treat::redirect_local(href).into())
}

/// The object format of a new jj repository with a SHA-1 Git backend, as `shl project create`
/// gives a project outside a workspace.
fn git_format() -> pb::ObjectFormat {
    pb::ObjectFormat {
        name: "git".into(),
        object_id_length: 20,
        change_id_length: 16,
        root_commit_id: Bytes::from(vec![0u8; 20]),
        root_change_id: Bytes::from(vec![0u8; 16]),
        empty_tree_id: Bytes::from(
            shelter_proto::git::object_id(ObjectKind::Tree, &[], 20)
                .expect("the empty tree has an ID"),
        ),
    }
}

/// Writes one commit with `files` on the root commit of the new project at `path`, authored by
/// `author` and signed by the server, and publishes the project's default bookmark at it.
async fn first_commit(
    state: &AppState,
    path: &ProjectPath,
    author: &user::Model,
    files: Vec<(&'static str, String)>,
) -> ApiResult<()> {
    let snapshot = state.registry.snapshot(path).await?;
    let project = snapshot.project().clone();
    let repo = snapshot.repo().clone();
    let signature = signature(author);
    let signer = state.signer.clone();
    let (commit_id, objects) = job::run(&project, None, move || {
        futures::executor::block_on(async move {
            let store = repo.store().clone();
            let mut tree = MergedTreeBuilder::new(store.empty_merged_tree());
            for (name, contents) in files {
                let file = RepoPathBuf::from_internal_string(name)
                    .map_err(|err| ApiError::internal(err.to_string()))?;
                let id = store
                    .write_file(&file, &mut contents.as_bytes())
                    .await
                    .map_err(backend_err)?;
                tree.set_or_remove(
                    file,
                    Merge::normal(TreeValue::File {
                        id,
                        executable: false,
                        copy_id: CopyId::placeholder(),
                    }),
                );
            }
            let tree = tree.write_tree().await.map_err(backend_err)?;
            let mut tx = repo.start_transaction();
            let _signing = job::sign_with(&signer);
            let commit = tx
                .repo_mut()
                .new_commit(vec![store.root_commit_id().clone()], tree)
                .set_description("Initial commit\n")
                .set_author(signature.clone())
                .set_committer(signature)
                .set_sign_behavior(SignBehavior::Drop)
                .write()
                .await
                .map_err(backend_err)?;
            let objects = job::current()
                .map(|job| job.scratch().objects())
                .unwrap_or_default();
            Ok::<_, ApiError>((commit.id().clone(), objects))
        })
    })
    .await?;

    let signed = server_signing::Signed {
        commit_id: commit_id.hex(),
        originals: Vec::new(),
    };
    server_signing::record(&state.db, &project_id(&project), &author.id, &[signed]).await?;
    let level = project.limits().compression_level;
    let mut writer = PackWriter::new();
    for (kind, id, payload) in &objects {
        writer.push_object(*kind, id, payload, None, level)?;
    }
    let pack_id = ingest_pack(&project, Bytes::from(writer.finish_to_vec().0), &[])
        .await?
        .response
        .pack_id;
    let bookmark = project.config.default_bookmark.clone();
    let response = push::publish(
        &project,
        push::Publish {
            packs: if pack_id.is_empty() {
                Vec::new()
            } else {
                vec![pack_id]
            },
            pack: Bytes::new(),
            updates: vec![(
                pb::RefKind::Bookmark,
                pb::RefUpdate {
                    name: bookmark.clone(),
                    expected: None,
                    new_target: Some(pb::RefTarget::normal(Bytes::copy_from_slice(
                        commit_id.as_bytes(),
                    ))),
                    force: false,
                },
            )],
            pins: Vec::new(),
            description: format!("create bookmark {bookmark}"),
            client: SERVER_CLIENT.to_owned(),
            context: &PushContext::default(),
            authority: Authority::Server,
        },
    )
    .await?;
    if !response.accepted {
        let stale = response
            .results
            .iter()
            .any(|result| result.outcome() == Outcome::Stale);
        return Err(ApiError::conflict(
            "stale_state",
            if stale {
                format!("{bookmark} was pushed while the project was being created")
            } else {
                response.message
            },
        ));
    }
    if let Some(row) = projects::from_info(&project.info(), project.current_op().timestamp_millis)
        && let Err(err) = projects::advance(state, row).await
    {
        tracing::warn!(project = %path, "the projects table missed the first commit: {err}");
    }
    Ok(())
}

fn readme(name: &str, description: &str) -> String {
    if description.is_empty() {
        format!("# {name}\n")
    } else {
        format!("# {name}\n\n{description}\n")
    }
}

/// A flake whose `checks` build on each common system, for `nix flake check`.
fn flake(name: &str, description: &str) -> String {
    let description = nix_string(if description.is_empty() {
        name
    } else {
        description
    });
    format!(
        r#"{{
  description = {description};

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    {{ self, nixpkgs }}:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${{system}});
    in
    {{
      # `nix flake check` builds every check. Replace this one with your tests.
      checks = forAllSystems (pkgs: {{
        example = pkgs.runCommand "example-check" {{ }} ''
          touch $out
        '';
      }});
    }};
}}
"#
    )
}

/// `text` as a Nix string literal.
fn nix_string(text: &str) -> String {
    let mut literal = String::with_capacity(text.len() + 2);
    literal.push('"');
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' | '\\' => {
                literal.push('\\');
                literal.push(c);
            }
            '$' if chars.peek() == Some(&'{') => literal.push_str("\\$"),
            '\n' => literal.push_str("\\n"),
            '\r' => literal.push_str("\\r"),
            '\t' => literal.push_str("\\t"),
            _ => literal.push(c),
        }
    }
    literal.push('"');
    literal
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::project::Limits;
    use crate::tests::{TestStore, insert_user};

    #[tokio::test]
    async fn first_commit_publishes_the_trunk_with_the_starter_files() {
        let store = TestStore::new().await;
        let state = store.state(Limits::default()).await;
        let path = ProjectPath::parse("alice/paws").unwrap();
        let alice = insert_user(&state, "alice", false).await;
        let project = state
            .registry
            .create(
                &path,
                pb::CreateProjectRequest {
                    object_format: Some(git_format()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let row = projects::from_info(&project.info(), project.config.created_at_millis).unwrap();
        projects::insert(&state, row).await.unwrap();
        let files = vec![
            ("README.md", readme("paws", "Dogs")),
            ("flake.nix", flake("paws", "Dogs")),
        ];
        first_commit(&state, &path, &alice, files).await.unwrap();

        let snapshot = state.registry.snapshot(&path).await.unwrap();
        let trunk = snapshot.resolve("main").await.unwrap();
        let commit = snapshot.commit(&trunk).await.unwrap();
        assert_eq!(commit.description, "Initial commit\n");
        let signers = crate::server::compare::signers(&state, &snapshot, &[&commit])
            .await
            .unwrap();
        assert_eq!(signers, [Some("Shelter for alice".to_owned())]);
        // It is alice's work, so it counts as long as she does.
        state.auth.ban(&alice.id).await.unwrap();
        let banned = crate::server::compare::signers(&state, &snapshot, &[&commit]).await;
        assert_eq!(banned.unwrap(), [None]);
        state.auth.unban(&alice.id).await.unwrap();
        let unbanned = crate::server::compare::signers(&state, &snapshot, &[&commit]).await;
        assert_eq!(unbanned.unwrap(), signers);
        let readme = crate::server::reads::raw(&state, &path, "main", "README.md")
            .await
            .unwrap();
        assert_eq!(&readme.bytes[..], b"# paws\n\nDogs\n");
        crate::server::reads::raw(&state, &path, "main", "flake.nix")
            .await
            .unwrap();
    }

    #[test]
    fn nix_strings_escape_interpolation_and_quotes() {
        assert_eq!(
            nix_string(r#"a "b" ${c} $d \e"#),
            r#""a \"b\" \${c} $d \\e""#
        );
    }
}
