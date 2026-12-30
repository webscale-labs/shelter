//! Writes the right hashes of sources into the `.nix` files that have wrong ones.
//!
//! Only CI says which hash is wrong and which one is right: a fetch VM, which never runs code of the project,
//! downloaded the source ([`WrongHash`]). A request only confirms what the page showed. A hash is changed only
//! if the `.nix` files of the commit have it exactly once, as a string of its own, in a file that names the
//! source. One commit has all changes. [`file_edit::save`] puts it on the commit that CI ran for, with its
//! checks: the caller has to be allowed to push there, and the files must be as they were.

use std::collections::BTreeMap;
use std::ops::Range;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use jj_lib::backend::{CommitId, TreeValue};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPathBuf;
use sea_orm::FromQueryResult;
use treat::extract::Extract;
use tree_sitter::{Node, Parser};

use super::access::push_context;
use super::file_edit::{self, FileEdit, SaveTo};
use super::rows;
use super::service;
use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::ci_graph::{BuildGraph, WrongHash};
use crate::server::ci_shelter_pins::may_see_ci_output;
use crate::server::entities::user;
use crate::server::error::{ApiError, ApiResult};
use crate::server::nix_store;
use crate::server::parse_worker::Worker;
use crate::server::projects;
use crate::server::push;
use crate::server::query::statement;
use crate::server::repo::backend::ShelterBackend;
use crate::server::repo::files;
use crate::server::repo::jj_repo::backend_err;
use crate::server::repo::job;
use crate::server::repo::snapshot::Snapshot;
use crate::server::storage::ProjectPath;

/// Longest time to look through the files of one commit.
const SCAN_TIME: Duration = Duration::from_secs(5);
/// Most `.nix` files of a commit, and most bytes in one and in all. With more, nobody knows whether a hash is
/// there once.
const MAX_FILES: usize = 4096;
const MAX_FILE_BYTES: u64 = 1 << 20;
const MAX_BYTES: u64 = 32 << 20;

/// A wrong hash, and what [`fix_wrong_hashes`] would change.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HashFix {
    pub hash: WrongHash,
    pub change: Option<HashChange>,
    /// Why there is no `change`.
    pub note: Option<String>,
}

/// One line of a file.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HashChange {
    pub file: String,
    pub line: i64,
    /// The string in the file, without its quotes.
    pub old: String,
    pub new: String,
}

#[treat::schema]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HashFixes {
    pub fixes: Vec<HashFix>,
    /// Where the caller may save the changes: `proposal #4`, or a bookmark.
    pub target: Option<String>,
    /// Why there is no `target`, for a caller who may push there.
    pub note: Option<String>,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FixedHashes {
    pub commit_id: String,
}

#[derive(FromQueryResult)]
struct JobRow {
    kind: String,
    commit_id: String,
    bookmark: Option<String>,
    proposal_number: Option<i32>,
}

#[derive(FromQueryResult)]
struct GraphRow {
    build_graph: String,
}

/// A commit whose builds named wrong hashes, for a viewer who may see them.
struct Failed {
    snapshot: Snapshot,
    commit: CommitId,
    wrong: Vec<WrongHash>,
    /// The place that the commit came from, if the viewer may push there and it is the newest one there.
    target: Option<SaveTo>,
    /// Why there is no `target`, if the viewer may push there.
    note: Option<String>,
}

struct Change<'a> {
    shown: HashChange,
    found: Found<'a>,
}

type Files = Vec<(String, String)>;

fn place(to: &SaveTo) -> String {
    match to {
        SaveTo::Proposal { number, .. } => format!("proposal #{number}"),
        SaveTo::Bookmark(name) | SaveTo::NewProposal(name) => name.clone(),
    }
}

impl Failed {
    /// `None` if there is nothing to tell this viewer.
    async fn load(
        state: &AppState,
        viewer: &user::Model,
        path: &ProjectPath,
        job: i64,
    ) -> ApiResult<Option<Self>> {
        let target = service::target(state, path).await?;
        let project = access::readable(&state.db, &viewer.id, path.as_str()).await?;
        let row = JobRow::find_by_statement(statement(
            "SELECT kind, commit_id, bookmark, proposal_number FROM sandbox_jobs
             WHERE id = ? AND project_id = ? AND kind IN ('trunk', 'deploy', 'proposal')",
            [job.into(), project.id.as_str().into()],
        ))
        .one(&state.db)
        .await?;
        let Some(row) = row else { return Ok(None) };
        // The newest run for each system, as a hash that is wrong for one may be right for another.
        let graphs = GraphRow::find_by_statement(statement(
            "SELECT build_graph FROM sandbox_jobs WHERE id IN (
                 SELECT MAX(id) FROM sandbox_jobs
                 WHERE project_id = ? AND commit_id = ? AND build_graph IS NOT NULL
                   AND kind IN ('trunk', 'deploy', 'proposal')
                 GROUP BY target_system)
             ORDER BY id",
            [project.id.as_str().into(), row.commit_id.as_str().into()],
        ))
        .all(&state.db)
        .await?;
        let mut wrong: Vec<WrongHash> = Vec::new();
        for GraphRow { build_graph } in graphs {
            for hash in BuildGraph::parse(&build_graph)?.wrong_hashes {
                let same = |one: &WrongHash| one.wanted == hash.wanted && one.found == hash.found;
                if !wrong.iter().any(same) {
                    wrong.push(hash);
                }
            }
        }
        if wrong.is_empty()
            || !may_see_ci_output(state, Some(&viewer.id), &project, &row.commit_id).await?
        {
            return Ok(None);
        }
        let (snapshot, view) = service::snapshot_view(state, &target.project).await?;
        let commit = CommitId::try_from_hex(&row.commit_id)
            .ok_or_else(|| ApiError::internal("a job has a bad commit ID"))?;
        let rules = projects::merge_rules(&state.db, &project).await?;
        let context = push_context(&state.db, &project.id, viewer).await?;
        let may_move = async |bookmark: &str| {
            let refusal = push::move_refusal(&target.project, &context, bookmark).await?;
            ApiResult::Ok(refusal.is_none())
        };
        let mut newest = None;
        if !rules.web_commits() {
            // The server's signature doesn't do here.
        } else if row.kind != "proposal" {
            if let Some(bookmark) = row.bookmark
                && may_move(&bookmark).await?
                && let Ok(head) = service::bookmark_head(&view, &bookmark)
            {
                newest = Some((SaveTo::Bookmark(bookmark), head));
            }
        } else if let Some(number) = row.proposal_number
            && let Some(row) = rows::by_number(&state.db, &project.id, number).await?
            && row.is_active()
            && service::can_edit(state, &project.id, &row, viewer).await?
        {
            let proposal = row.proposal;
            let kind = rows::source_kind(&proposal);
            let is_bookmark = kind == shelter_proto::pb::RefKind::Bookmark;
            if (!is_bookmark || may_move(&proposal.source_ref).await?)
                && let Some(head) = rows::ref_commit(&view, kind, &proposal.source_ref)
            {
                let to = proposal.to_bookmark;
                newest = Some((SaveTo::Proposal { number, to }, head));
            }
        }
        // On another commit, the change would not be what CI asked for: not in this group of a stack, or not
        // for the sources of today.
        let (target, note) = match newest {
            Some((to, head)) if head == commit => (Some(to), None),
            Some((to, _)) => {
                let place = place(&to);
                let note = format!(
                    "This run is not of the newest commit of {place}, so it can't be fixed here."
                );
                (None, Some(note))
            }
            None => (None, None),
        };
        Ok(Some(Self {
            snapshot,
            commit,
            wrong,
            target,
            note,
        }))
    }

    /// The change for each wrong hash in `files`, which are those of [`Self::nix_files`], or why there is none.
    async fn changes<'a>(
        &'a self,
        viewer: &user::Model,
        files: Option<&'a Files>,
    ) -> ApiResult<Vec<(&'a WrongHash, Result<Change<'a>, String>)>> {
        let mut worker = Worker::new(self.snapshot.project().id, Some(&viewer.id));
        let mut changes = Vec::with_capacity(self.wrong.len());
        for wrong in &self.wrong {
            let same = self.wrong.iter().filter(|one| one.wanted == wrong.wanted);
            let found = match files {
                None => Err("The .nix files are too large to look for this hash.".to_owned()),
                Some(_) if same.count() > 1 => Err("Several sources have this hash.".to_owned()),
                Some(files) => find(files, wrong),
            };
            let change = match found {
                Err(note) => Err(note),
                Ok(found) => {
                    let (text, at) = (found.text, found.at);
                    match worker.nix_hash(text, at, &wrong.url).await? {
                        Ok(old) => Ok(found.change(old)),
                        Err(note) => Err(format!("In {}, {note}.", found.file)),
                    }
                }
            };
            changes.push((wrong, change));
        }
        Ok(changes)
    }

    /// The path and text of each `.nix` file of the commit that has one of the wrong hashes. `None` if not all
    /// files can be read.
    async fn nix_files(&self) -> ApiResult<Option<Files>> {
        let forms: Vec<[String; 3]> = (self.wrong.iter())
            .filter_map(|wrong| forms(&wrong.wanted))
            .collect();
        let (store, id) = (self.snapshot.repo().store().clone(), self.commit.clone());
        job::run(self.snapshot.project(), Some(SCAN_TIME), move || {
            let commit = store.get_commit(&id).map_err(backend_err)?;
            let backend = ShelterBackend::of(&store);
            let (mut found, mut count, mut bytes) = (Vec::new(), 0, 0);
            for (path, value) in commit.tree().entries() {
                job::check()?;
                let path = path.as_internal_file_string();
                let value = value.map_err(backend_err)?;
                let Some(Some(TreeValue::File { id, .. })) = value.as_resolved() else {
                    continue;
                };
                if !path.ends_with(".nix") {
                    continue;
                }
                let size = pollster::block_on(backend.file_size(id)).map_err(backend_err)?;
                (count, bytes) = (count + 1, bytes + size);
                if count > MAX_FILES || size > MAX_FILE_BYTES || bytes > MAX_BYTES {
                    return Ok(None);
                }
                let read = pollster::block_on(backend.read_file_bytes(id)).map_err(backend_err)?;
                let Some(text) = files::text(&read) else {
                    continue;
                };
                if forms.iter().flatten().any(|form| text.contains(form)) {
                    found.push((path.to_owned(), text.to_owned()));
                }
            }
            Ok(Some(found))
        })
        .await
    }
}

/// The digits of the hash `sri`, which is `sha256-` and base64, in each way that Nix writes a SHA-256 hash:
/// base64 without its padding, base16, and Nix's base32. What is before them stays as it is in a file.
fn forms(sri: &str) -> Option<[String; 3]> {
    let base64 = sri.strip_prefix("sha256-")?;
    let digest = BASE64.decode(base64).ok().filter(|hash| hash.len() == 32)?;
    Some([
        base64.trim_end_matches('=').to_owned(),
        hex::encode(&digest),
        nix_store::nix32(&digest),
    ])
}

/// The one place of a wrong hash.
struct Found<'a> {
    file: &'a str,
    text: &'a str,
    /// Where its digits start.
    at: usize,
    /// As many digits of the right hash.
    new: String,
}

impl<'a> Found<'a> {
    /// The change of the string `old`, which has the hash.
    fn change(self, old: String) -> Change<'a> {
        let line = self.text[..self.at].matches('\n').count() + 1;
        let shown = HashChange {
            file: self.file.to_owned(),
            line: line as i64,
            new: old.replace(&self.text[self.range()], &self.new),
            old,
        };
        Change { shown, found: self }
    }

    /// Where the wrong digits are.
    fn range(&self) -> Range<usize> {
        self.at..self.at + self.new.len()
    }
}

fn find<'a>(files: &'a [(String, String)], wrong: &WrongHash) -> Result<Found<'a>, String> {
    let (Some(old), Some(new)) = (forms(&wrong.wanted), forms(&wrong.found)) else {
        return Err("CI gave no SHA-256 hash.".to_owned());
    };
    let mut places = files.iter().flat_map(|(file, text)| {
        let pairs = old.iter().zip(&new);
        pairs.flat_map(move |(old, new)| {
            let whole = move |at: &usize| {
                let digit = |byte: Option<&u8>| {
                    byte.is_some_and(|byte| byte.is_ascii_alphanumeric() || b"+/".contains(byte))
                };
                let bytes = text.as_bytes();
                !digit(at.checked_sub(1).and_then(|at| bytes.get(at)))
                    && !digit(bytes.get(at + old.len()))
            };
            let places = text.match_indices(old.as_str()).map(|(at, _)| at);
            places.filter(whole).map(move |at| Found {
                file,
                text,
                at,
                new: new.clone(),
            })
        })
    });
    match (places.next(), places.next()) {
        (Some(found), None) => Ok(found),
        (Some(_), Some(_)) => Err("The .nix files have this hash more than once.".to_owned()),
        (None, _) => Err("No .nix file has this hash as text.".to_owned()),
    }
}

/// The contents of the string of the Nix file `text` that has the digits of a hash at `at`, or why that is not
/// the hash of the source at `url`: the string has more than the hash, or the file doesn't name the source.
pub(crate) fn nix_hash(text: &str, at: usize, url: &str) -> Result<String, String> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_nix::LANGUAGE.into())
        .expect("the grammar has the version of the parser");
    let tree = parser.parse(text, None).ok_or("nothing can be read")?;
    let old = hash_string(tree.root_node(), text, at).ok_or("the hash is no string of its own")?;
    if !names_source(tree.root_node(), text, url) {
        return Err("no string names the source of this hash".to_owned());
    }
    Ok(old)
}

fn hash_string(root: Node<'_>, text: &str, at: usize) -> Option<String> {
    let fragment = root.named_descendant_for_byte_range(at, at + 1)?;
    let string = fragment.parent()?;
    let alone = fragment.kind() == "string_fragment"
        && string.kind() == "string_expression"
        && string.named_child_count() == 1
        && !string.has_error();
    let contents = &text[fragment.byte_range()];
    let kind = &text[fragment.start_byte()..at];
    let digits = &contents[kind.len()..];
    let digits = digits.strip_suffix('=').unwrap_or(digits);
    let is_hash = matches!(kind, "" | "sha256-" | "sha256:")
        && (digits.bytes()).all(|b| b.is_ascii_alphanumeric() || b"+/".contains(&b));
    (alone && is_hash).then(|| contents.to_owned())
}

/// Whether the strings of a file have the `url` of a source, or the whole names of its repository or its crate.
/// CI compares the sources of all outputs. An input could still name the hash of a source that no output uses.
/// So what is in `inputs` of a flake doesn't count: that names the repository of each input.
fn names_source(root: Node<'_>, text: &str, url: &str) -> bool {
    let segments: Vec<&str> = url.split('/').skip(2).collect();
    let names = match segments[..] {
        ["github.com" | "codeload.github.com", owner, repo, ..] => vec![owner, repo],
        ["crates.io", "api", "v1", "crates", name, ..]
        | ["static.crates.io", "crates", name, ..] => vec![name],
        _ => vec![url],
    };
    let mut strings = Vec::new();
    let mut nodes = vec![root];
    while let Some(node) = nodes.pop() {
        let is_input = node.kind() == "binding"
            && node.child_by_field_name("attrpath").is_some_and(|path| {
                let first = text[path.byte_range()].split('.').next();
                first.is_some_and(|name| name.trim().trim_matches('"') == "inputs")
            });
        if matches!(node.kind(), "string_fragment" | "uri_expression") {
            strings.push(&text[node.byte_range()]);
        } else if !is_input {
            nodes.extend(node.named_children(&mut node.walk()));
        }
    }
    let has = |name: &str| strings.iter().any(|string| has_name(string, name));
    has(url) || names.into_iter().all(has)
}

/// Whether `text` has `name`, and not only as a part of a longer one.
fn has_name(text: &str, name: &str) -> bool {
    let in_name = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
    text.match_indices(name).any(|(at, _)| {
        !text[..at].ends_with(in_name) && !text[at + name.len()..].starts_with(in_name)
    })
}

/// The wrong hashes that the builds of the CI job `job_id` and of the other jobs for its commit met, each with
/// the change that would fix it. Empty for a viewer who may not see their output.
#[treat::rpc(browser)]
pub async fn wrong_hashes(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    job_id: i64,
) -> ApiResult<HashFixes> {
    fixes(state, viewer.user(), &path, job_id).await
}

/// [`wrong_hashes`] for `viewer`.
pub(crate) async fn fixes(
    state: &AppState,
    viewer: &user::Model,
    path: &str,
    job: i64,
) -> ApiResult<HashFixes> {
    let path = access::project_path(state, &viewer.id, path).await?;
    let Some(failed) = Failed::load(state, viewer, &path, job).await? else {
        return Ok(HashFixes::default());
    };
    let files = failed.nix_files().await?;
    let changes = failed.changes(viewer, files.as_ref()).await?;
    let fixes = changes.into_iter().map(|(wrong, change)| {
        let (change, note) = match change {
            Ok(change) => (Some(change.shown), None),
            Err(note) => (None, Some(note)),
        };
        HashFix {
            hash: wrong.clone(),
            change,
            note,
        }
    });
    Ok(HashFixes {
        fixes: fixes.collect(),
        target: failed.target.as_ref().map(place),
        note: failed.note.clone(),
    })
}

/// Makes all `changes` that [`wrong_hashes`] showed for the CI job `job_id`, as one commit on the proposal or the
/// bookmark that the job was for.
#[treat::rpc(browser)]
pub async fn fix_wrong_hashes(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    job_id: i64,
    changes: Vec<HashChange>,
) -> ApiResult<FixedHashes> {
    fix(state, viewer.user(), &path, job_id, &changes).await
}

/// [`fix_wrong_hashes`] for `viewer`.
pub(crate) async fn fix(
    state: &AppState,
    viewer: &user::Model,
    path: &str,
    job: i64,
    changes: &[HashChange],
) -> ApiResult<FixedHashes> {
    let path = access::project_path(state, &viewer.id, path).await?;
    let gone = || {
        ApiError::conflict(
            "stale_state",
            "These changes can't be made any more; reload the page",
        )
    };
    let failed = Failed::load(state, viewer, &path, job)
        .await?
        .ok_or_else(gone)?;
    let Some(to) = failed.target.clone() else {
        return Err(match &failed.note {
            Some(note) => ApiError::conflict("stale_state", note.clone()),
            None => ApiError::forbidden("You can't push to where the commit of this job came from"),
        });
    };
    let files = failed.nix_files().await?;
    let made: Vec<_> = (failed.changes(viewer, files.as_ref()).await?.into_iter())
        .filter_map(|(wrong, made)| Some((wrong, made.ok()?)))
        .collect();
    if made.is_empty() || !made.iter().map(|(_, made)| &made.shown).eq(changes) {
        return Err(gone());
    }
    let mut message = match &made[..] {
        [(wrong, _)] => format!("Fix the hash of {}", wrong.name),
        _ => format!("Fix the hashes of {} sources", made.len()),
    };
    let mut edited: BTreeMap<&str, String> = BTreeMap::new();
    for (wrong, Change { found, .. }) in &made {
        // The right digits are as many as the wrong ones, so no other place moves.
        let text = edited
            .entry(found.file)
            .or_insert_with(|| found.text.to_owned());
        text.replace_range(found.range(), &found.new);
        let WrongHash {
            url, wanted, found, ..
        } = wrong;
        message.push_str(&format!(
            "\n\nCI downloaded {url}\nand found {found}\ninstead of {wanted}"
        ));
    }
    let mut files = Vec::with_capacity(edited.len());
    for (file, contents) in edited {
        let file = RepoPathBuf::from_internal_string(file).map_err(ApiError::internal)?;
        files.push((file, contents));
    }
    let (file, contents) = files.remove(0);
    let edit = FileEdit {
        file,
        base: failed.commit.clone(),
        contents,
        more: files,
        message,
        key: format!("wrong-hashes:{job}"),
        updater: false,
        // It is no word for the rest of somebody else's proposal.
        by_hand: false,
    };
    let saved = file_edit::save(state, &viewer.id, &path, edit, to).await?;
    Ok(FixedHashes {
        commit_id: saved.commit_id.hex(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const WANTED: &str = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    const FOUND: &str = "sha256-Vy1rq5AaRuLzOxct8nz4T6wlgyUR7zLU309k9mBC768=";

    fn wrong() -> WrongHash {
        WrongHash {
            name: "source".into(),
            url: "https://github.com/a/b/archive/v1.tar.gz".into(),
            wanted: WANTED.into(),
            found: FOUND.into(),
        }
    }

    /// The file after the change, if there is one.
    fn fixed(files: &[&str]) -> Result<String, String> {
        let files: Vec<_> = (files.iter().enumerate())
            .map(|(index, text)| (format!("{index}.nix"), (*text).to_owned()))
            .collect();
        let Found { text, at, new, .. } = find(&files, &wrong())?;
        nix_hash(text, at, &wrong().url)?;
        Ok(format!("{}{new}{}", &text[..at], &text[at + new.len()..]))
    }

    #[test]
    fn the_hash_keeps_the_way_it_is_written() {
        let [base64, hex, nix32] = forms(FOUND).unwrap();
        for (old, new) in [
            (WANTED.to_owned(), FOUND.to_owned()),
            ("0".repeat(64), hex.clone()),
            ("0".repeat(52), nix32),
            (
                format!("sha256:{}", "0".repeat(64)),
                format!("sha256:{hex}"),
            ),
            (
                format!("sha256:{}=", "A".repeat(43)),
                format!("sha256:{base64}="),
            ),
        ] {
            let file =
                |hash: &str| format!("{{ a = fetch {{ é = \"a/b\"; hash = \"{hash}\"; }}; }}\n");
            assert_eq!(fixed(&["{ }", &file(&old)]), Ok(file(&new)));
        }
    }

    #[test]
    fn a_hash_that_is_not_there_once_as_a_string_stays() {
        let once = format!("{{ hash = \"{WANTED}\"; }}");
        for files in [
            vec![once.as_str(), once.as_str()],
            vec![&format!("{once} // {{ sha256 = \"{}\"; }}", "0".repeat(64))],
            vec![&format!("# {WANTED}\n{once}")],
        ] {
            assert!(fixed(&files).unwrap_err().contains("more than once"));
        }
        for file in [
            format!("# {WANTED}\n{{ }}"),
            format!("{{ hash = ''{WANTED}''; }}"),
            format!("{{ hash = \"{WANTED}${{x}}\"; }}"),
            format!("{{ hash = \"see {WANTED}\"; }}"),
            format!("{{ hash = \"{WANTED} or so\"; }}"),
        ] {
            assert_eq!(
                fixed(&[&format!("{file} # a/b")]),
                Err("the hash is no string of its own".into()),
                "{file}"
            );
        }
        let longer = format!("{{ hash = \"sha512-{}==\"; }}", "A".repeat(86));
        for file in ["{ hash = lib.fakeHash; }", &longer] {
            assert!(fixed(&[file]).unwrap_err().contains("No .nix file"));
        }
    }

    #[test]
    fn a_hash_belongs_to_a_file_that_names_its_source() {
        let names = |text: &str, url: &str| {
            let file = format!("{{ hash = \"{WANTED}\"; a = {text}; }}");
            nix_hash(&file, file.find(WANTED).unwrap() + 7, url).is_ok()
        };
        let tool = "https://github.com/acme/tool/archive/v1.tar.gz";
        for text in [
            "{ owner = \"acme\"; repo = \"tool\"; }",
            "\"https://github.com/acme/tool/archive/${v}.tar.gz\"",
            "''${base}/acme/tool''",
        ] {
            assert!(names(text, tool), "{text}");
        }
        for text in [
            "{ owner = \"evil\"; repo = \"tool\"; }",
            "{ owner = \"acme-2\"; repo = \"tool\"; }",
            // Only a comment, or the code itself.
            "{ /* acme */ repo = \"tool\"; }",
            "acme { repo = \"tool\"; }",
            // The repository of an input, which could name the hash of a source of the project.
            "{ inputs.x.url = \"github:acme/tool\"; }",
            "{ inputs = { x = { type = \"github\"; owner = \"acme\"; repo = \"tool\"; }; }; }",
            "{ \"inputs\".x.url = \"https://github.com/acme/tool/archive/v1.tar.gz\"; }",
        ] {
            assert!(!names(text, tool), "{text}");
        }
        // Part of `fetchFromGitHub`.
        let part = "https://github.com/etchFromGitHub/tool/archive/v1.tar.gz";
        assert!(!names(
            "fetchFromGitHub { owner = \"acme\"; repo = \"tool\"; }",
            part
        ));
        for url in [
            "https://static.crates.io/crates/cfg-if/1.0.0/download",
            "https://crates.io/api/v1/crates/cfg-if/1.0.0/download",
        ] {
            assert!(names("{ pname = \"cfg-if\"; }", url));
            assert!(!names("{ pname = \"cfg-if-2\"; }", url));
        }
        let other = "https://static.rust-lang.org/dist/rustc.tar.xz";
        assert!(names(&format!("\"{other}\""), other));
        assert!(!names("\"https://static.rust-lang.org/dist/x\"", other));
    }
}
