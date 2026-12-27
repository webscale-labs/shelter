//! Creating a project from the web UI (`/new`).
//!
//! The project is created as the protocol's `POST …/projects/{owner}/{name}` creates it, with the
//! Git (SHA-1) object format of a new jj repository, and the signed-in user owns its live row, so
//! they maintain it. With `trunk`, the server then writes one commit on the root commit (with the
//! starter files the form asked for, or none) and publishes the project's default bookmark at it,
//! so the project starts with a trunk to clone and push onto. Both steps go on when the request ends
//! early, and a failure of the second takes the project back.

use bytes::Bytes;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPathBuf;
use shelter_proto::ObjectKind;
use shelter_proto::http::error_code;
use shelter_proto::http::is_valid_project_segment;
use shelter_proto::pb;
use shelter_proto::pb::ref_update_result::Outcome;
use treat::extract::Extract;
use treat::form::{ActionResult, ValidatedForm};
use treat::schema::issue;

use crate::AppState;
use crate::server::auth::SignedIn;
use crate::server::entities::user;
use crate::server::error::{ApiError, ApiResult};
use crate::server::project::SERVER_CLIENT;
use crate::server::projects;
use crate::server::proposals::indexer;
use crate::server::proposals::merge::uninterrupted;
use crate::server::push::{self, Authority, PushContext};
use crate::server::server_commit::{self, NewCommit, Written};
use crate::server::storage::{ProjectPath, now_millis};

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

/// The issue of a project name that [`is_valid_project_segment`] refuses.
pub(crate) fn bad_project_name() -> treat::schema::Issue {
    issue(
        "bad_name",
        "Use up to 100 letters, digits, '.', '_' or '-', not starting with '.' or ending in '.git'",
    )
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
        issues.push(bad_project_name().at(treat::field!(NewProjectForm.name)));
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
    let files = form.trunk.then(|| {
        let mut files = Vec::new();
        if form.readme {
            files.push(("README.md", readme(name, description)));
        }
        if form.flake {
            files.push(("flake.nix", flake(name, description)));
            files.push(("flake.lock", FLAKE_LOCK.to_owned()));
        }
        files
    });
    let created = {
        let (state, path, viewer) = (state.clone(), path.clone(), viewer.clone());
        uninterrupted(async move { create(&state, &path, request, &viewer, files).await })
    };
    match created.await {
        Ok(()) => {}
        Err(err) if err.code == error_code::PROJECT_EXISTS => {
            return Err(
                issue(error_code::PROJECT_EXISTS, format!("{path} already exists"))
                    .at(treat::field!(NewProjectForm.name))
                    .into(),
            );
        }
        Err(err) => return Err(err.into()),
    }
    tracing::info!(project = %path, user = %viewer.id, "created project");
    let href = treat::href!(
        "/[owner]/[project]",
        owner = path.owner(),
        project = path.name()
    )?;
    Err(treat::redirect_local(href).into())
}

/// Creates the project at `path` for `owner`, with a first commit of `files` if there are any to
/// write, or neither.
async fn create(
    state: &AppState,
    path: &ProjectPath,
    request: pb::CreateProjectRequest,
    owner: &user::Model,
    files: Option<Vec<(&'static str, String)>>,
) -> ApiResult<()> {
    let project = projects::create(state, path, request, &owner.id).await?;
    let Some(files) = files else {
        return Ok(());
    };
    let result = first_commit(state, path, owner, files).await;
    // A push that came first keeps the project.
    if result.is_err() && project.current_op().seq == 0 {
        let now = now_millis();
        let undone = match project
            .storage
            .schedule_deletion(project.id, now, None)
            .await
        {
            Ok(_) => projects::delete_due(state, project.id, now).await.map(drop),
            Err(err) => Err(err),
        };
        if let Err(err) = undone {
            tracing::warn!(project = %path, "an empty project was left behind: {err}");
        }
    }
    result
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

/// Writes one commit with `files` on the root commit of the project at `path`, which has no trunk
/// yet, authored by `author` and signed by the server, and publishes the project's default
/// bookmark at it. If the bookmark exists by then, it stays where it is (`409 stale_state`). The
/// caller has checked that the server can sign ([`ServerSigner::ensure_current`]).
///
/// [`ServerSigner::ensure_current`]: crate::server::server_signing::ServerSigner::ensure_current
pub(crate) async fn first_commit(
    state: &AppState,
    path: &ProjectPath,
    author: &user::Model,
    files: Vec<(&'static str, String)>,
) -> ApiResult<()> {
    let snapshot = state.registry.snapshot(path).await?;
    let project = snapshot.project().clone();
    let files = files.into_iter().map(|(name, contents)| {
        let path = RepoPathBuf::from_internal_string(name).map_err(ApiError::internal)?;
        Ok((path, Bytes::from(contents)))
    });
    let commit = NewCommit {
        parent: snapshot.repo().store().root_commit_id().clone(),
        files: files.collect::<ApiResult<_>>()?,
        description: "Initial commit\n".to_owned(),
        change_id: None,
    };
    let Written { id, packs } = server_commit::write(state, &snapshot, author, commit).await?;
    let bookmark = project.config.default_bookmark.clone();
    let response = push::publish(
        &project,
        push::Publish {
            packs,
            pack: Bytes::new(),
            updates: vec![(
                pb::RefKind::Bookmark,
                pb::RefUpdate {
                    name: bookmark.clone(),
                    expected: None,
                    new_target: Some(pb::RefTarget::normal(Bytes::copy_from_slice(id.as_bytes()))),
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
                format!("{bookmark} was pushed to {path} in the meantime")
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
    // The next index run finds what this one misses.
    if let Err(err) = indexer::index_project(state, &project, None).await {
        tracing::warn!(project = %path, "the first commit was not indexed: {err}");
    }
    Ok(())
}

pub(crate) fn readme(name: &str, description: &str) -> String {
    if description.is_empty() {
        format!("# {name}\n")
    } else {
        format!("# {name}\n\n{description}\n")
    }
}

/// The lock of [`flake`]: a revision of its nixpkgs. Sandbox CI evaluates offline and fetches only
/// locked inputs. To move it, run `nix flake update` beside a `flake.nix` with the same input.
const FLAKE_LOCK: &str = include_str!("starter/flake.lock");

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
        let request = pb::CreateProjectRequest {
            object_format: Some(git_format()),
            ..Default::default()
        };
        projects::create(&state, &path, request, &alice.id)
            .await
            .unwrap();
        let files = vec![
            ("README.md", readme("paws", "Dogs")),
            ("flake.nix", flake("paws", "Dogs")),
            ("flake.lock", FLAKE_LOCK.to_owned()),
        ];
        first_commit(&state, &path, &alice, files).await.unwrap();
        // Its checks are queued, and what depends on it knows its pins.
        let row = projects::find_by_path(&state.db, path.as_str())
            .await
            .unwrap()
            .unwrap();
        assert_eq!((row.op_seq, row.proposals_op_seq), (1, 1));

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
        // The lock has each input as the flake names it, or an offline evaluation would fetch it.
        let info = crate::server::reads::flake(&state, &path, None)
            .await
            .unwrap()
            .unwrap();
        assert!(info.problems.is_empty(), "{:?}", info.problems);
        let inputs: Vec<_> = info
            .nix
            .unwrap()
            .inputs
            .into_iter()
            .map(|input| input.name)
            .collect();
        assert_eq!(inputs, ["nixpkgs"]);
        let nixpkgs = info
            .lock
            .unwrap()
            .nodes
            .into_iter()
            .find(|node| node.key == "nixpkgs");
        let original = nixpkgs.unwrap().original.unwrap();
        let url = format!(
            "\"github:{}/{}/{}\"",
            original.owner.unwrap(),
            original.repo.unwrap(),
            original.ref_name.unwrap()
        );
        assert!(flake("paws", "Dogs").contains(&url), "{url}");
    }

    #[tokio::test]
    async fn a_failed_first_commit_takes_the_project_back() {
        let store = TestStore::new().await;
        let state = store.state(Limits::default()).await;
        let path = ProjectPath::parse("alice/paws").unwrap();
        let alice = insert_user(&state, "alice", false).await;
        let request = pb::CreateProjectRequest {
            object_format: Some(git_format()),
            ..Default::default()
        };
        let create = async |name| {
            let files = vec![(name, "text".to_owned())];
            create(&state, &path, request.clone(), &alice, Some(files)).await
        };
        assert!(create("no//path").await.is_err());
        assert!(
            state
                .registry
                .storage()
                .project(&path)
                .await
                .unwrap()
                .is_none()
        );
        let row = projects::find_by_path(&state.db, path.as_str()).await;
        assert!(row.unwrap().is_none());
        create("README.md").await.unwrap();
    }

    #[test]
    fn nix_strings_escape_interpolation_and_quotes() {
        assert_eq!(
            nix_string(r#"a "b" ${c} $d \e"#),
            r#""a \"b\" \${c} $d \\e""#
        );
    }
}
