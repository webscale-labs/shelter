//! The Wiki tab ([`crate::server::wiki`]): setting a wiki up, what each version of a URL shows, which
//! page an address and a link find, and when open pages refresh.

use std::collections::BTreeMap;
use std::ops::Deref;

use bytes::Bytes;
use sea_orm::{
    ActiveModelTrait as _, ActiveValue::Set, ActiveValue::Unchanged, ConnectionTrait as _,
};
use serde_json::{Value, json};
use shelter_proto::{ObjectKind, pb};
use treat::axum::http::StatusCode;
use treat::extract::{Extract, FromTreatRequest as _};
use treat::form::{ActionError, ValidatedForm};

use super::auth::signed_in_leah;
use super::fixture::ProjectFixture;
use super::objects::{COMMIT_TIME, Objects, change};
use super::subprojects::create_wiki;
use super::{
    TestStore, TestUser, create_project, force, project_row, push_pack, rest, set_owner, update,
    user_with_token,
};
use crate::server::auth::SignedIn;
use crate::server::compare::signers;
use crate::server::entities::{project_collaborator, user};
use crate::server::enums::{ProjectRole, ProjectVisibility};
use crate::server::error::ApiError;
use crate::server::project::Limits;
use crate::server::projects::{self, find_by_path, read_project_header};
use crate::server::proposals::rows::project_id;
use crate::server::repo::files::EntryKind;
use crate::server::repo::pages::MAX_PAGES;
use crate::server::server_signing::ServerSigner;
use crate::server::settings::{self, ProjectDeletionForm};
use crate::server::settings_wiki::{self, SaveWikiSettings};
use crate::server::storage::{ProjectPath, next_op};
use crate::server::typeid::ProjectCollaboratorId;
use crate::server::wiki::{
    self, LinkKind, PageState, SetUpWikiForm, ShownKind, ShownVersion, ShownWiki, VersionProblem,
    Wiki, WikiView,
};

pub(super) const PARENT: &str = "nea/shelter";
pub(super) const WIKI: &str = "nea/shelter+wiki";

/// `nea/shelter`, which alice owns, with one commit. bob has no role, and dave is a server admin.
pub(super) struct Fixture {
    f: ProjectFixture,
    pub maintainer: TestUser,
    pub contributor: TestUser,
}

impl Deref for Fixture {
    type Target = ProjectFixture;

    fn deref(&self) -> &ProjectFixture {
        &self.f
    }
}

impl Fixture {
    pub async fn with_limits(limits: Limits) -> Self {
        let f = ProjectFixture::with_limits(PARENT, limits).await;
        let maintainer = user_with_token(&f.state, "maintainer", false).await;
        let contributor = user_with_token(&f.state, "contributor", false).await;
        f.collaborate(&maintainer, ProjectRole::Maintainer, false)
            .await;
        f.collaborate(&contributor, ProjectRole::Contributor, false)
            .await;
        let mut objects = Objects::new();
        let code = objects.commit_files(100, &[], "code", &[("main.rs", "fn main() {}\n")]);
        f.push(objects, vec![update("main", None, Some(&code))])
            .await;
        Self {
            f,
            maintainer,
            contributor,
        }
    }

    pub(super) async fn new() -> Self {
        Self::with_limits(Limits::default()).await
    }

    /// The project with a wiki that has `objects` and `bookmarks`.
    pub(super) async fn with_wiki(objects: Objects, bookmarks: Vec<pb::RefUpdate>) -> Self {
        let f = Self::new().await;
        create_wiki(&f.state, PARENT).await;
        push_pack(&f.app, WIKI, objects.finish(), bookmarks).await;
        f
    }

    /// The project with a wiki whose trunk has `files`; gives the commit.
    pub async fn with_files(files: &[(&str, &str)]) -> (Self, Bytes) {
        let mut objects = Objects::new();
        let commit = commit_nested(&mut objects, 1, &[], files);
        let f = Self::with_wiki(objects, vec![update("main", None, Some(&commit))]).await;
        (f, commit)
    }

    async fn set_up(&self, caller: &user::Model) -> Result<(), &'static str> {
        let path = ProjectPath::parse(PARENT).unwrap();
        let done = wiki::set_up(&self.state, caller, &path).await;
        done.map_err(|err| err.code)
    }

    async fn view_as(
        &self,
        viewer: &user::Model,
        version: &str,
        page: &str,
    ) -> Result<WikiView, ApiError> {
        wiki::view(&self.state, viewer, PARENT, version, page).await
    }

    /// What bob, who has no role, sees of the wiki.
    pub(super) async fn show(&self, version: &str, page: &str) -> ShownWiki {
        self.view_as(&self.bob, version, page)
            .await
            .unwrap()
            .wiki
            .unwrap()
    }

    async fn version(&self, version: &str) -> ShownVersion {
        self.show(version, "").await.version
    }

    /// The file of the page that `address` finds on trunk, or what else it finds.
    async fn finds(&self, address: &str) -> Result<String, PageState> {
        let page = self.show("trunk", address).await.page.unwrap();
        match page.state {
            PageState::Page => Ok(page.file.unwrap()),
            state => Err(state),
        }
    }

    /// The number of operations of the wiki, and its trunk.
    pub(super) async fn wiki_state(&self) -> Option<(u64, Option<Bytes>)> {
        find_by_path(&self.state.db, WIKI).await.unwrap()?;
        let path = ProjectPath::parse(WIKI).unwrap();
        let project = self.state.registry.get(&path).await.unwrap();
        project.refresh().await.unwrap();
        let view = super::view(&self.app, WIKI).await;
        let trunk = view
            .bookmarks
            .iter()
            .find(|bookmark| bookmark.name == "main");
        let trunk = trunk.and_then(|bookmark| bookmark.target.as_ref()?.as_normal().cloned());
        Some((project.current_op().seq, trunk))
    }

    pub async fn publish(&self, tag: &str, wiki: Value) {
        let body = json!({ "tag": tag, "title": tag, "wiki": wiki, "publish": true });
        let (status, release) = self
            .rest(&self.alice, "POST", "releases", &[], Some(body))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{release}");
    }

    pub(super) async fn sql(&self, statement: &str) {
        self.state.db.execute_unprepared(statement).await.unwrap();
    }
}

/// A tree of files by their paths, with directories. A content `-> target` is a symlink.
pub(super) fn nested(objects: &mut Objects, files: &[(&str, &str)]) -> Bytes {
    let mut folders: BTreeMap<&str, Vec<(&str, &str)>> = BTreeMap::new();
    let mut entries: Vec<(&str, &str, Bytes)> = Vec::new();
    for &(path, content) in files {
        if let Some((folder, rest)) = path.split_once('/') {
            folders.entry(folder).or_default().push((rest, content));
        } else if let Some(target) = content.strip_prefix("-> ") {
            entries.push((
                "120000",
                path,
                objects.raw(ObjectKind::Symlink, target.as_bytes()),
            ));
        } else {
            entries.push((
                "100644",
                path,
                objects.raw(ObjectKind::File, content.as_bytes()),
            ));
        }
    }
    for (folder, files) in folders {
        entries.push(("40000", folder, nested(objects, &files)));
    }
    let entries: Vec<_> = entries
        .iter()
        .map(|(mode, name, id)| (*mode, *name, &id[..]))
        .collect();
    objects.tree_entries(&entries)
}

pub(super) fn commit_nested(
    objects: &mut Objects,
    seed: u8,
    parents: &[&Bytes],
    files: &[(&str, &str)],
) -> Bytes {
    let tree = nested(objects, files);
    objects.commit(seed, parents, &tree, "pages")
}

/// Asserts that `version` shows `commit`, and gives its kind, name, bookmark, and release.
#[track_caller]
fn shows(
    version: &ShownVersion,
    commit: &Bytes,
) -> (ShownKind, String, Option<String>, Option<String>) {
    assert_eq!(version.problem, None, "{version:?}");
    let found = version.commit.as_ref().unwrap();
    assert_eq!(found.commit_id, hex::encode(commit), "{version:?}");
    (
        version.kind,
        version.name.clone(),
        version.bookmark.clone(),
        version.release.as_ref().map(|release| release.tag.clone()),
    )
}

#[track_caller]
fn fails(version: &ShownVersion, problem: VersionProblem) {
    assert_eq!(
        (version.problem, &version.commit),
        (Some(problem), &None),
        "{version:?}"
    );
}

#[tokio::test]
async fn a_maintainer_sets_up_a_wiki_with_its_first_page() {
    let f = Fixture::new().await;
    let header = async |viewer: &user::Model| {
        read_project_header(&f.state.db, viewer, PARENT)
            .await
            .unwrap()
            .unwrap()
    };
    assert!(!header(&f.bob).await.has_wiki);
    for (viewer, can_maintain) in [(&f.maintainer, true), (&f.contributor, false)] {
        let view = f.view_as(viewer, "", "").await.unwrap();
        assert_eq!(
            (view.can_maintain, view.wiki.is_none()),
            (can_maintain, true)
        );
    }
    for refused in [&f.contributor, &f.bob] {
        assert_eq!(f.set_up(refused).await, Err("forbidden"));
    }
    assert_eq!(f.wiki_state().await, None);

    f.set_up(&f.maintainer).await.unwrap();
    assert!(header(&f.bob).await.has_wiki);
    let shown = f.show("", "").await;
    assert_eq!(
        (shown.path.as_str(), shown.version.kind),
        (WIKI, ShownKind::Trunk)
    );
    let page = shown.page.unwrap();
    assert_eq!(page.file.as_deref(), Some("README.md"));
    let text = page.content.unwrap().text.unwrap();
    assert!(text.starts_with("# shelter wiki\n"), "{text}");
    let commit = page.last_change.unwrap();
    assert_eq!(commit.author.name, "maintainer");
    // Shelter signed it for the maintainer, as the first commit of a new project.
    let path = ProjectPath::parse(WIKI).unwrap();
    let snapshot = f.state.registry.snapshot(&path).await.unwrap();
    let trunk = snapshot.resolve("main").await.unwrap();
    let info = snapshot.commit(&trunk).await.unwrap();
    assert_eq!(
        signers(&f.state, &snapshot, &[&info]).await.unwrap(),
        [Some("Shelter for maintainer".to_owned())]
    );

    // Again, by either maintainer, it changes nothing.
    let before = f.wiki_state().await;
    f.set_up(&f.maintainer).await.unwrap();
    f.set_up(&f.alice).await.unwrap();
    assert_eq!(f.wiki_state().await, before);
    // The wiki itself has none.
    let refused = wiki::set_up(&f.state, &f.alice, &path).await.unwrap_err();
    assert_eq!(refused.code, "bad_project_path");
}

/// Each statement makes one write of the set-up fail. The same action then does what is missing.
#[tokio::test]
async fn a_failed_set_up_is_finished_by_the_next_one() {
    for (step, trigger, exists) in [
        ("the row", "INSERT ON projects", false),
        ("the signature", "INSERT ON server_signatures", true),
        ("the pack", "INSERT ON shelter_packs", true),
        // The first operation of a project comes with its creation.
        (
            "the bookmark",
            "INSERT ON shelter_operations WHEN NEW.seq > 0",
            true,
        ),
    ] {
        let f = Fixture::new().await;
        f.sql(&format!(
            "CREATE TRIGGER broken BEFORE {trigger} BEGIN SELECT RAISE(ABORT, 'broken'); END"
        ))
        .await;
        for _ in 0..2 {
            assert_eq!(f.set_up(&f.alice).await, Err("internal"), "{step}");
            assert_eq!(f.wiki_state().await.is_some(), exists, "{step}");
        }
        let view = f.view_as(&f.alice, "", "").await.unwrap();
        assert_eq!(view.wiki.is_some(), exists, "{step}");
        if let Some(shown) = view.wiki {
            fails(&shown.version, VersionProblem::NoPages);
            assert_eq!((shown.page, shown.pages), (None, Vec::new()));
        }
        f.sql("DROP TRIGGER broken").await;
        f.set_up(&f.alice).await.unwrap();
        assert_eq!(f.finds("").await.as_deref(), Ok("README.md"), "{step}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_set_ups_at_once_give_one_wiki_with_one_page() {
    for _ in 0..5 {
        let f = Fixture::new().await;
        let done = tokio::join!(
            f.set_up(&f.alice),
            f.set_up(&f.alice),
            f.set_up(&f.maintainer),
            f.set_up(&f.dave),
        );
        assert_eq!(done, (Ok(()), Ok(()), Ok(()), Ok(())));
        let (_, trunk) = f.wiki_state().await.unwrap();
        let shown = f.show("", "").await;
        shows(&shown.version, &trunk.unwrap());
        assert_eq!(shown.version.commit.unwrap().parents, ["0".repeat(40)]);
        assert_eq!(shown.pages.len(), 1);
    }
}

#[tokio::test]
async fn a_set_up_keeps_what_was_pushed() {
    let f = Fixture::new().await;
    create_wiki(&f.state, PARENT).await;
    let mut objects = Objects::new();
    let draft = commit_nested(&mut objects, 1, &[], &[("draft.md", "draft\n")]);
    push_pack(
        &f.app,
        WIKI,
        objects.finish(),
        vec![update("draft", None, Some(&draft))],
    )
    .await;
    fails(&f.version("").await, VersionProblem::NoPages);
    f.set_up(&f.maintainer).await.unwrap();
    assert_eq!(f.finds("").await.as_deref(), Ok("README.md"));
    let view = super::view(&f.app, WIKI).await;
    assert_eq!(view.bookmarks.len(), 2);

    // A trunk without a home page stays as it is.
    let (f, commit) = Fixture::with_files(&[("guide.md", "guide\n")]).await;
    f.set_up(&f.maintainer).await.unwrap();
    assert_eq!(f.wiki_state().await.unwrap().1, Some(commit));
}

#[tokio::test]
async fn a_set_up_is_refused_with_a_replaced_signing_key() {
    let f = Fixture::new().await;
    ServerSigner::from_seed([5; 32])
        .make_current(&f.state.db, false)
        .await
        .unwrap();
    assert_eq!(f.set_up(&f.alice).await, Err("internal"));
    // Before anything was written.
    assert_eq!(f.wiki_state().await, None);
}

#[tokio::test]
async fn a_project_that_wants_the_signatures_of_users_gets_a_wiki_without_pages() {
    let f = Fixture::new().await;
    f.configure(|row| {
        row.trunk_merge_changes_signed = Set(true);
        row.trunk_merge_server_signed = Set(false);
    })
    .await;
    f.set_up(&f.alice).await.unwrap();
    let view = f.view_as(&f.alice, "", "").await.unwrap();
    assert!(!view.web_commits);
    fails(&view.wiki.unwrap().version, VersionProblem::NoPages);

    f.configure(|row| row.trunk_merge_server_signed = Set(true))
        .await;
    f.set_up(&f.alice).await.unwrap();
    let view = f.view_as(&f.alice, "", "").await.unwrap();
    assert!(view.web_commits);
    assert_eq!(view.wiki.unwrap().pages.len(), 1);
}

#[tokio::test]
async fn a_private_project_tells_an_outsider_nothing_of_its_wiki() {
    let f = Fixture::new().await;
    f.configure(|row| row.visibility = Set(ProjectVisibility::Private))
        .await;
    let missing = async || {
        let view = f.view_as(&f.bob, "", "").await.unwrap_err();
        let set_up = f.set_up(&f.bob).await.unwrap_err();
        let own = wiki::project_of(&f.state, &f.bob, WIKI).await.unwrap_err();
        let absent = wiki::project_of(&f.state, &f.bob, "nea/absent+wiki")
            .await
            .unwrap_err();
        assert_eq!(own.message.replace(PARENT, "nea/absent"), absent.message);
        assert_eq!([view.code, set_up, own.code], ["project_not_found"; 3]);
        view.message
    };
    let without = missing().await;
    f.set_up(&f.maintainer).await.unwrap();
    assert_eq!(missing().await, without);
    f.view_as(&f.contributor, "", "").await.unwrap();
}

/// Two commits of the wiki in its trunk, and one beside them: `first`, `second`, and `side`.
struct History {
    f: Fixture,
    first: Bytes,
    second: Bytes,
    side: Bytes,
}

impl History {
    async fn new() -> Self {
        let mut objects = Objects::new();
        let home = ("README.md", "# Home\n");
        let first = commit_nested(&mut objects, 1, &[], &[home, ("old.md", "old\n")]);
        let second = commit_nested(&mut objects, 2, &[&first], &[home, ("new.md", "new\n")]);
        let side = commit_nested(&mut objects, 3, &[&first], &[home, ("side.md", "side\n")]);
        let bookmarks = vec![
            update("main", None, Some(&second)),
            update("old", None, Some(&first)),
            update("side", None, Some(&side)),
        ];
        let f = Fixture::with_wiki(objects, bookmarks).await;
        Self {
            f,
            first,
            second,
            side,
        }
    }
}

pub(super) fn pin(name: &str) -> Value {
    json!({ "kind": "bookmark", "name": name })
}

#[tokio::test]
async fn latest_follows_the_newest_release_and_says_when_it_cannot() {
    let History {
        f, first, second, ..
    } = History::new().await;
    // Without a release.
    for version in ["", "latest"] {
        let latest = f.version(version).await;
        let expected = (ShownKind::Trunk, "latest".into(), Some("main".into()), None);
        assert_eq!(shows(&latest, &second), expected);
        assert_eq!(latest.release_without, None);
    }
    // What the newest one pins, which need not be the bookmark with its name.
    f.publish("v1", pin("old")).await;
    let latest = f.version("latest").await;
    let expected = (
        ShownKind::Release,
        "v1".into(),
        Some("old".into()),
        Some("v1".into()),
    );
    assert_eq!(shows(&latest, &first), expected);
    // Trunk instead of a newest release without a version, and not the version of an older one.
    f.publish("v2", json!({ "kind": "none" })).await;
    let latest = f.version("latest").await;
    let expected = (ShownKind::Trunk, "latest".into(), Some("main".into()), None);
    assert_eq!(shows(&latest, &second), expected);
    assert_eq!(latest.release_without.as_deref(), Some("v2"));
    // By its tag, the release never turns into trunk.
    let v2 = f.version("v2").await;
    fails(&v2, VersionProblem::NoVersion);
    assert_eq!((v2.kind, v2.name.as_str()), (ShownKind::Release, "v2"));
    let releases = f.show("latest", "").await.releases;
    let listed: Vec<_> = releases
        .iter()
        .map(|r| (r.tag.as_str(), r.has_version))
        .collect();
    assert_eq!(listed, [("v2", false), ("v1", true)]);
}

#[tokio::test]
async fn trunk_and_latest_are_never_releases() {
    let History {
        f,
        first,
        second,
        side,
    } = History::new().await;
    f.publish("trunk", pin("old")).await;
    f.publish("latest", pin("side")).await;
    f.publish("v1", pin("old")).await;
    assert_eq!(
        shows(&f.version("trunk").await, &second).0,
        ShownKind::Trunk
    );
    assert_eq!(shows(&f.version("latest").await, &first).1, "v1");
    for (version, commit) in [
        ("tag:trunk", &first),
        ("tag:latest", &side),
        ("tag:v1", &first),
    ] {
        let shown = f.version(version).await;
        assert_eq!(shows(&shown, commit).1, &version[4..], "{version}");
        assert_eq!(shown.requested, version);
    }
    fails(&f.version("tag:v2").await, VersionProblem::Unknown);
}

#[tokio::test]
async fn a_release_shows_its_pin_and_a_tag_comes_before_an_id() {
    let History {
        f,
        first,
        second,
        side,
    } = History::new().await;
    // A tag with a `/`, and one that is the start of the change ID of `side`.
    let prefix = &change(3)[..4];
    f.publish("docs/v1", json!({ "kind": "tag" })).await;
    f.publish("fixed", json!({ "kind": "change", "name": change(1) }))
        .await;
    f.publish(prefix, pin("side")).await;

    let release = |tag: &str, bookmark: Option<&str>| {
        let bookmark = bookmark.map(str::to_owned);
        (
            ShownKind::Release,
            tag.to_owned(),
            bookmark,
            Some(tag.to_owned()),
        )
    };
    let own = f.version("docs/v1").await;
    assert_eq!(shows(&own, &second), release("docs/v1", Some("docs/v1")));
    assert!(!own.unreviewed);
    // A fixed change has no bookmark, so nobody can edit it.
    assert_eq!(
        shows(&f.version("fixed").await, &first),
        release("fixed", None)
    );
    let beside = f.version(prefix).await;
    assert_eq!(shows(&beside, &side), release(prefix, Some("side")));
    assert!(beside.unreviewed);

    // The bookmark moves, and the release with it; the fixed change stays.
    let moved = vec![force("docs/v1", &side)];
    push_pack(&f.app, WIKI, Bytes::new(), moved).await;
    assert_eq!(shows(&f.version("docs/v1").await, &side).1, "docs/v1");

    // A draft is no version.
    let body = json!({ "tag": "v9", "title": "v9" });
    f.rest(&f.alice, "POST", "releases", &[], Some(body)).await;
    fails(&f.version("v9").await, VersionProblem::Unknown);
}

#[tokio::test]
async fn an_id_shows_its_commit_and_nothing_else_is_a_version() {
    let History { f, first, side, .. } = History::new().await;
    let id = change(1);
    let commit = hex::encode(&side);
    for version in [
        id.clone(),
        id[..6].to_owned(),
        id.to_uppercase(),
        format!(" {id} "),
    ] {
        let shown = f.version(&version).await;
        assert_eq!(
            shows(&shown, &first),
            (ShownKind::Commit, id.clone(), None, None),
            "{version}"
        );
        assert!(!shown.unreviewed);
    }
    for version in [&commit[..], &commit[..12]] {
        let shown = f.version(version).await;
        assert_eq!(shows(&shown, &side).1, change(3), "{version}");
        assert!(shown.unreviewed);
    }
    // Bookmarks, revsets, and the root commit aren't.
    let root = "z".repeat(32);
    let long = "k".repeat(5000);
    for version in [
        "side",
        "main",
        "trunk()",
        "all()",
        "v3",
        "zz\"|x",
        root.as_str(),
        &long,
        "tag:",
    ] {
        let shown = f.version(version).await;
        fails(&shown, VersionProblem::Unknown);
        assert_eq!(shown.requested, version);
    }

    // Two commits of one change.
    let mut objects = Objects::new();
    let again = commit_nested(&mut objects, 1, &[], &[("README.md", "again\n")]);
    push_pack(
        &f.app,
        WIKI,
        objects.finish(),
        vec![update("again", None, Some(&again))],
    )
    .await;
    fails(&f.version(&id).await, VersionProblem::Ambiguous);
    shows(&f.version(&hex::encode(&again)).await, &again);
}

#[tokio::test]
async fn a_version_that_cannot_be_read_is_not_replaced() {
    let History {
        f,
        first,
        second,
        side,
    } = History::new().await;
    f.publish("v1", pin("old")).await;
    f.publish("v2", json!({ "kind": "change", "name": change(3) }))
        .await;

    // What an operator who unpins and prunes a commit leaves behind.
    let gone = "ab".repeat(20);
    f.sql(&format!(
        "UPDATE release_subproject_pins SET commit_id = '{gone}' WHERE commit_id IS NOT NULL"
    ))
    .await;
    for version in ["v2", "latest"] {
        let shown = f.version(version).await;
        fails(&shown, VersionProblem::Unreadable);
        assert_eq!((shown.name.as_str(), shown.bookmark), ("v2", None));
    }
    // A bookmark that is gone, or points to several commits. No push leaves that behind a pin.
    f.sql("UPDATE release_subproject_pins SET bookmark = 'gone' WHERE bookmark = 'old'")
        .await;
    let shown = f.version("v1").await;
    fails(&shown, VersionProblem::Unreadable);
    assert_eq!(shown.bookmark.as_deref(), Some("gone"));

    let conflict = pb::RefTarget {
        terms: vec![second, first, side],
    };
    let path = ProjectPath::parse(WIKI).unwrap();
    let project = f.state.registry.get(&path).await.unwrap();
    let latest = project
        .storage
        .latest_op(project.id)
        .await
        .unwrap()
        .unwrap();
    let mut op = next_op(&latest, "conflict".into(), "test".into());
    let view = op.view.get_or_insert_default();
    for bookmark in &mut view.bookmarks {
        bookmark.target = Some(conflict.clone());
    }
    assert!(project.storage.publish_op(project.id, &op).await.unwrap());
    f.sql("UPDATE release_subproject_pins SET bookmark = 'old' WHERE bookmark = 'gone'")
        .await;
    fails(&f.version("v1").await, VersionProblem::Conflicted);
    fails(&f.version("trunk").await, VersionProblem::Conflicted);
}

#[tokio::test]
async fn an_address_finds_one_page_and_each_page_has_one() {
    let (f, _) = Fixture::with_files(&[
        ("README.md", "home\n"),
        ("LICENSE", "file\n"),
        ("LICENSE.md", "page\n"),
        ("Install.md", "upper\n"),
        ("install.md", "lower\n"),
        ("both.md", "file\n"),
        ("both/README.md", "folder\n"),
        ("both/inner.md", "inner\n"),
        ("guide/readme.md", "lower case\n"),
        ("guide/first steps.md", "spaces\n"),
        ("guide/100%.md", "percent\n"),
        ("guide/ünïcode.md", "unicode\n"),
        ("plain/deep/er/page.md", "deep\n"),
        ("twice/README.md", "index\n"),
        ("twice/readme.md", "other\n"),
        ("images/logo.png", "png\n"),
        ("link.md", "-> README.md"),
        ("linked", "-> guide"),
        (".md", "no name\n"),
        ("notes.markdown", "other ending\n"),
    ])
    .await;
    for (address, file) in [
        ("", "README.md"),
        ("README", "README.md"),
        ("README.md", "README.md"),
        ("LICENSE.md", "LICENSE.md"),
        ("Install", "Install.md"),
        ("install", "install.md"),
        ("both", "both.md"),
        ("both.md", "both.md"),
        ("both/README", "both/README.md"),
        ("both/inner", "both/inner.md"),
        ("guide", "guide/readme.md"),
        ("/guide//", "guide/readme.md"),
        ("guide/first steps", "guide/first steps.md"),
        ("guide/100%", "guide/100%.md"),
        ("guide/ünïcode", "guide/ünïcode.md"),
        ("plain/deep/er/page", "plain/deep/er/page.md"),
        ("twice", "twice/README.md"),
        ("twice/readme", "twice/readme.md"),
    ] {
        assert_eq!(f.finds(address).await.as_deref(), Ok(file), "{address:?}");
    }
    for (address, state) in [
        ("LICENSE", PageState::File),
        ("images/logo.png", PageState::File),
        ("notes.markdown", PageState::File),
        // Symlinks aren't followed.
        ("link.md", PageState::File),
        ("linked", PageState::File),
        ("link", PageState::Missing),
        ("linked/readme", PageState::Missing),
        ("plain", PageState::Folder),
        ("plain/deep", PageState::Folder),
        ("images", PageState::Folder),
        ("INSTALL", PageState::Missing),
        ("Guide", PageState::Missing),
        ("guide/first%20steps", PageState::Missing),
        ("both.md/inner", PageState::Missing),
    ] {
        assert_eq!(f.finds(address).await, Err(state), "{address:?}");
    }

    // The tree has every page once, at an address that finds it.
    let pages = f.show("trunk", "").await.pages;
    let listed: Vec<_> = pages
        .iter()
        .map(|page| (page.path.as_str(), page.file.as_str()))
        .collect();
    assert_eq!(
        listed,
        [
            ("Install", "Install.md"),
            ("LICENSE.md", "LICENSE.md"),
            ("", "README.md"),
            ("both", "both.md"),
            ("both/README", "both/README.md"),
            ("both/inner", "both/inner.md"),
            ("guide/100%", "guide/100%.md"),
            ("guide/first steps", "guide/first steps.md"),
            ("guide", "guide/readme.md"),
            ("guide/ünïcode", "guide/ünïcode.md"),
            ("install", "install.md"),
            ("plain/deep/er/page", "plain/deep/er/page.md"),
            ("twice", "twice/README.md"),
            ("twice/readme", "twice/readme.md"),
        ]
    );
    for (address, file) in listed {
        let page = f.show("trunk", address).await.page.unwrap();
        assert_eq!(
            (page.path.as_str(), page.file.as_deref()),
            (address, Some(file))
        );
    }
}

#[tokio::test]
async fn a_page_beyond_the_listed_ones_still_opens() {
    let names: Vec<_> = (0..=MAX_PAGES)
        .map(|page| format!("page-{page:04}.md"))
        .collect();
    let files: Vec<_> = names.iter().map(|name| (name.as_str(), "same\n")).collect();
    let (f, _) = Fixture::with_files(&files).await;
    let last = &files[MAX_PAGES].0;
    let shown = f.show("trunk", last.strip_suffix(".md").unwrap()).await;
    assert!(shown.pages_truncated);
    assert_eq!(shown.pages.len(), MAX_PAGES);
    assert!(shown.pages.iter().all(|page| page.file != *last));
    assert_eq!(shown.page.unwrap().file.as_deref(), Some(*last));
}

#[tokio::test]
async fn links_follow_the_rule_of_addresses_and_stay_in_the_repository() {
    let (f, commit) = Fixture::with_files(&[
        ("README.md", "home\n"),
        ("guide/README.md", "guide\n"),
        ("guide/first steps.md", "steps\n"),
        ("guide/a%2Fb.md", "odd name\n"),
        ("folder/page.md", "page\n"),
        ("images/logo.png", "png\n"),
        ("images/link", "-> ../../outside"),
    ])
    .await;
    let project = wiki::project_of(&f.state, &f.bob, PARENT).await.unwrap();
    let opened = Wiki::open(&f.state, &project).await.unwrap().unwrap();
    let commit = opened
        .snapshot
        .resolve(&hex::encode(&commit))
        .await
        .unwrap();
    use LinkKind::{File, Missing, Page};
    for (target, kind, path) in [
        ("first%20steps.md", Page, Some("guide/first steps")),
        ("first steps", Page, Some("guide/first steps")),
        (
            "./first%20steps.md?raw#top",
            Page,
            Some("guide/first steps"),
        ),
        ("README.md", Page, Some("guide")),
        (".", Page, Some("guide")),
        ("..", Page, Some("")),
        ("../README.md", Page, Some("")),
        ("/", Page, Some("")),
        ("/guide/", Page, Some("guide")),
        ("%2e%2e/guide", Page, Some("guide")),
        ("a%252Fb.md", Page, Some("guide/a%2Fb")),
        ("../folder", Page, Some("folder")),
        ("../images", File, Some("images")),
        ("../images/logo.png", File, Some("images/logo.png")),
        // The link itself, not what it points to.
        ("../images/link", File, Some("images/link")),
        ("../images/link/x.md", Missing, Some("images/link/x")),
        ("nothing.md", Missing, Some("guide/nothing")),
        ("First%20Steps.md", Missing, Some("guide/First Steps")),
        // Nothing in the repository.
        ("../../README.md", Missing, None),
        ("/../README.md", Missing, None),
        ("%2e%2e/%2E%2e/README.md", Missing, None),
        ("..%2Fguide", Missing, None),
        ("a%2Fb.md", Missing, None),
        ("bad%zz.md", Missing, None),
        ("bad%2", Missing, None),
        ("%ff.md", Missing, None),
        ("nul%00.md", Missing, None),
    ] {
        let targets = [target.to_owned()];
        let links = opened.links(&f.state, &commit, "guide/README.md", &targets);
        let link = links.await.unwrap().remove(0);
        assert_eq!((link.kind, link.path.as_deref()), (kind, path), "{target}");
    }
    // In one call, each target keeps its place, also after one outside.
    let targets = ["../../x", "README.md", "../images/logo.png"].map(str::to_owned);
    let links = opened
        .links(&f.state, &commit, "guide/README.md", &targets)
        .await
        .unwrap();
    let kinds: Vec<_> = links.iter().map(|link| link.kind).collect();
    assert_eq!(kinds, [Missing, Page, File]);
}

/// The list of all pages is read once for a call, not for each link to a folder.
#[tokio::test]
async fn many_links_to_folders_read_the_pages_once() {
    let names: Vec<_> = (0..2000).map(|page| format!("page-{page:04}.md")).collect();
    let mut files: Vec<_> = names.iter().map(|name| (name.as_str(), "page\n")).collect();
    files.push(("images/logo.png", "png\n"));
    let (f, commit) = Fixture::with_files(&files).await;
    let project = wiki::project_of(&f.state, &f.bob, PARENT).await.unwrap();
    let wiki = Wiki::open(&f.state, &project).await.unwrap().unwrap();
    let commit = wiki.snapshot.resolve(&hex::encode(&commit)).await.unwrap();
    let targets: Vec<_> = (0..1000).map(|n| format!("images?{n}")).collect();
    // Each call reads the list, so it is the measure for how often one with many links does.
    let start = std::time::Instant::now();
    for target in &targets[..100] {
        let target = std::slice::from_ref(target);
        wiki.links(&f.state, &commit, "README.md", target)
            .await
            .unwrap();
    }
    let hundred_lists = start.elapsed();
    let start = std::time::Instant::now();
    let links = wiki
        .links(&f.state, &commit, "README.md", &targets)
        .await
        .unwrap();
    let time = start.elapsed();
    assert_eq!(links.len(), targets.len());
    assert!(links.iter().all(|link| link.kind == LinkKind::File));
    assert!(time < hundred_lists, "{time:?}, {hundred_lists:?}");
}

#[tokio::test]
async fn a_missing_page_says_which_versions_have_it() {
    let History { f, first, .. } = History::new().await;
    f.publish("v1", pin("old")).await;
    f.publish("v2", json!({ "kind": "none" })).await;
    f.publish("v3", pin("side")).await;
    f.publish("v4", json!({ "kind": "change", "name": change(1) }))
        .await;
    let elsewhere = async |version: &str, page: &str| {
        let page = f.show(version, page).await.page.unwrap();
        assert_eq!((page.state, page.file), (PageState::Missing, None));
        (page.elsewhere.trunk, page.elsewhere.releases)
    };
    assert_eq!(
        elsewhere("trunk", "old").await,
        (false, vec!["v4".into(), "v1".into()])
    );
    assert_eq!(elsewhere("v1", "new").await, (true, vec![]));
    assert_eq!(elsewhere("v1", "side").await, (false, vec!["v3".into()]));
    assert_eq!(
        elsewhere(&hex::encode(&first), "nowhere").await,
        (false, vec![])
    );
}

/// A wiki whose pages have up to 64 bytes. Its first commit, which has the change ID `[1; 16]`, has
/// `binary.md` and `large.md`. Its trunk has a conflict in `page.md`, and `fine.md` without one.
pub(super) async fn unreadable_pages() -> Fixture {
    let limits = Limits {
        max_file_text: 64,
        ..Limits::default()
    };
    let f = Fixture::with_limits(limits).await;
    f.configure(|row| row.trunk_merge_no_conflicts = Set(false))
        .await;
    create_wiki(&f.state, PARENT).await;
    let mut objects = Objects::new();
    let large = "x".repeat(65);
    let first = commit_nested(
        &mut objects,
        1,
        &[],
        &[("binary.md", "a\0b"), ("large.md", &large)],
    );
    let [base, left, right] = ["base\n", "left\n", "right\n"].map(|text| {
        let files = [("fine.md", "fine\n"), ("page.md", text)];
        nested(&mut objects, &files)
    });
    let tree = objects.tree_entries(&[
        ("40000", ".jjconflict-base-0", &base),
        ("40000", ".jjconflict-side-0", &left),
        ("40000", ".jjconflict-side-1", &right),
    ]);
    let trees = [&left, &base, &right].map(hex::encode).join(" ");
    let header = format!("jj:trees {trees}\n");
    let conflicted = objects.commit_with(2, &[&first], &tree, COMMIT_TIME, &header, "conflicted");
    let bookmarks = vec![update("main", None, Some(&conflicted))];
    push_pack(&f.app, WIKI, objects.finish(), bookmarks).await;
    f
}

#[tokio::test]
async fn a_page_says_when_it_is_no_text() {
    let f = unreadable_pages().await;
    let content = async |version: &str, page: &str| {
        f.show(version, page).await.page.unwrap().content.unwrap()
    };
    let old = change(1);
    let binary = content(&old, "binary").await;
    assert!(binary.binary && binary.text.is_none());
    let large = content(&old, "large").await;
    assert!(large.truncated && large.size == 65);
    let conflict = content("trunk", "page").await;
    assert_eq!(conflict.kind, EntryKind::Conflict);
    // Another page of the conflicted commit is fine, and the tree marks the one that isn't.
    assert_eq!(
        content("trunk", "fine").await.text.as_deref(),
        Some("fine\n")
    );
    let pages = f.show("trunk", "").await.pages;
    let marked: Vec<_> = pages
        .iter()
        .map(|page| (page.path.as_str(), page.conflicted))
        .collect();
    assert_eq!(marked, [("fine", false), ("page", true)]);
}

#[tokio::test]
async fn an_open_page_refreshes_when_its_version_moves() {
    let f = Fixture::new().await;
    let mut last = f.state.live.stamp(PARENT);
    let mut refreshed = |what: &str| {
        let now = f.state.live.stamp(PARENT);
        assert_ne!(std::mem::replace(&mut last, now), now, "{what}");
    };
    f.set_up(&f.alice).await.unwrap();
    refreshed("set up");
    let (_, trunk) = f.wiki_state().await.unwrap();
    let trunk = trunk.unwrap();
    let mut objects = Objects::new();
    let next = commit_nested(&mut objects, 2, &[&trunk], &[("README.md", "next\n")]);
    let bookmarks = vec![
        update("main", Some(&trunk), Some(&next)),
        update("old", None, Some(&trunk)),
    ];
    push_pack(&f.app, WIKI, objects.finish(), bookmarks).await;
    refreshed("pushed");
    f.publish("v1", pin("main")).await;
    refreshed("published");
    let body = json!({ "wiki": pin("old") });
    let (status, _) = f
        .rest(&f.alice, "PATCH", "releases/v1", &[], Some(body))
        .await;
    assert_eq!(status, StatusCode::OK);
    refreshed("another version of the release");
    let request = pb::UpdateProjectRequest {
        default_bookmark: Some("old".into()),
        ..Default::default()
    };
    let path = ProjectPath::parse(WIKI).unwrap();
    projects::update(&f.state, &path, Ok(None), request)
        .await
        .unwrap();
    refreshed("another trunk");
    shows(&f.version("trunk").await, &trunk);
}

/// The settings of the wiki are part of those of the project, for the same people.
#[tokio::test]
async fn the_settings_of_a_wiki_follow_the_roles_of_its_project() {
    let store = TestStore::new().await;
    let (state, leah, context) = signed_in_leah(&store).await;
    let app = super::router(state.clone());
    create_project(&app, PARENT).await;
    let wiki = create_wiki(&state, PARENT).await;
    let mut objects = Objects::new();
    let page = commit_nested(&mut objects, 1, &[], &[("README.md", "home\n")]);
    let bookmarks = ["main", "next"].map(|name| update(name, None, Some(&page)));
    push_pack(&app, WIKI, objects.finish(), bookmarks.to_vec()).await;
    let viewer = async || {
        Extract::for_test(
            SignedIn::from_treat_request(&context, &state)
                .await
                .unwrap(),
        )
    };
    let shown = async || {
        settings_wiki::wiki_settings(&state, viewer().await, PARENT.into())
            .await
            .unwrap()
    };
    let id = project_id(&wiki).into_string();
    let save = async |id: &str, description: &str, bookmark: &str| {
        // As it is now, also for a viewer whom the page would refuse.
        let row = projects::find_by_path(&state.db, WIKI)
            .await
            .unwrap()
            .unwrap();
        let form = SaveWikiSettings {
            path: PARENT.into(),
            project_id: id.into(),
            opened: settings::opened(&row, ()).unwrap(),
            description: description.into(),
            default_bookmark: bookmark.into(),
        };
        let form = ValidatedForm::validate(form, &state, &context)
            .await
            .unwrap();
        match settings_wiki::save_wiki_settings(&state, viewer().await, form).await {
            Ok(()) => Ok(()),
            Err(ActionError::Error(err)) => Err(err.status().as_u16()),
            Err(ActionError::Issues(issues)) => {
                assert_eq!(issues.as_slice()[0].code(), "unknown_bookmark");
                Err(422)
            }
        }
    };

    // leah is a server admin, then has no role, then maintains the project.
    save(&id, " The docs ", "next").await.unwrap();
    let settings = shown().await.unwrap();
    assert_eq!(
        (settings.path.as_str(), settings.project_id.as_str()),
        (WIKI, id.as_str())
    );
    assert_eq!(
        (
            settings.description.as_str(),
            settings.default_bookmark.as_str()
        ),
        ("The docs", "next")
    );
    assert_eq!(settings.bookmarks, ["main", "next"]);
    assert!(settings.can_edit_trunk);
    assert_eq!(save(&id, "", "absent").await, Err(422));
    assert_eq!(save("stale", "", "next").await, Err(409));
    let danger = settings::danger_settings(&state, viewer().await, PARENT.into()).await;
    assert_eq!(danger.unwrap().unwrap().wiki.as_deref(), Some(WIKI));

    user::ActiveModel {
        id: Unchanged(leah.id.clone()),
        is_admin: Set(false),
        ..Default::default()
    }
    .update(&state.db)
    .await
    .unwrap();
    assert!(shown().await.is_none());
    assert_eq!(save(&id, "Mine", "next").await, Err(403));

    let parent = find_by_path(&state.db, PARENT).await.unwrap().unwrap();
    project_collaborator::ActiveModel {
        id: Set(ProjectCollaboratorId::new()),
        project_id: Set(parent.id),
        user_id: Set(leah.id.clone()),
        role: Set(ProjectRole::Maintainer),
        pending_invite: Set(false),
        created_at: Set(chrono::Utc::now()),
    }
    .insert(&state.db)
    .await
    .unwrap();
    assert!(!shown().await.unwrap().can_edit_trunk);
    assert_eq!(save(&id, "Mine", "main").await, Err(403));
    save(&id, "Mine", "next").await.unwrap();
    assert_eq!(shown().await.unwrap().description, "Mine");

    // Scheduling its deletion leads back to its part of the page.
    let form = ProjectDeletionForm {
        path: WIKI.into(),
        project_id: id,
        confirmation: WIKI.into(),
        cancel: false,
    };
    let form = ValidatedForm::validate(form, &state, &context)
        .await
        .unwrap();
    let done = settings::change_project_deletion(&state, viewer().await, form).await;
    let Err(ActionError::Error(redirect)) = done else {
        panic!("{done:?}");
    };
    assert_eq!(redirect.location(), Some("/nea/shelter/settings#wiki"));
    assert!(shown().await.unwrap().delete_at.is_some());
}

#[tokio::test]
async fn the_form_sets_up_a_wiki_and_opens_it() {
    let store = TestStore::new().await;
    let (state, leah, context) = signed_in_leah(&store).await;
    let app = super::router(state.clone());
    create_project(&app, PARENT).await;
    set_owner(&state, PARENT, &leah).await;
    let form = SetUpWikiForm {
        path: PARENT.into(),
    };
    let form = ValidatedForm::validate(form, &state, &context)
        .await
        .unwrap();
    let viewer = SignedIn::from_treat_request(&context, &state)
        .await
        .unwrap();
    let done = wiki::set_up_wiki(&state, Extract::for_test(viewer), form).await;
    let Err(ActionError::Error(redirect)) = done else {
        panic!("{done:?}");
    };
    assert_eq!(redirect.location(), Some("/nea/shelter/wiki"));
    // REST reads the pages as files of the wiki's repository.
    let reader = user_with_token(&state, "reader", false).await;
    let mut row = project_row(&state, PARENT).await;
    row.visibility = Set(ProjectVisibility::Members);
    row.update(&state.db).await.unwrap();
    let reply = rest(&app, &reader, "GET", WIKI, "raw/main/README.md", &[], None).await;
    assert_eq!(reply.status, StatusCode::OK);
}

/// The router of the web app gives the server the version and page that `wikiHref` was given.
#[test]
fn the_links_of_the_web_client_keep_version_and_page() {
    let links = super::subprojects::run_project_route(
        r#"
        const path = "nea/shelter";
        print([
          route.wikiHref(path),
          route.wikiHref("nea/shelter+wiki", "latest", "a/b"),
          route.wikiHref(path, "trunk"),
          route.wikiHref(path, "docs/v1", "first steps/100%"),
          route.wikiHref(path, route.releaseWikiVersion("latest")),
          route.wikiHref(path, route.releaseWikiVersion("trunk"), "x"),
          route.wikiHref(path, route.releaseWikiVersion("v1")),
          route.wikiHref(path, "trunk", "x", "größe-1"),
          route.wikiHref(path, "latest", "", "top"),
          route.wikiEditHref(path),
          route.wikiEditHref(path, "docs/v1", "a/b"),
        ]);
        "#,
    );
    assert_eq!(
        links,
        json!([
            "/nea/shelter/wiki",
            "/nea/shelter/wiki/latest/a/b",
            "/nea/shelter/wiki/trunk",
            "/nea/shelter/wiki/docs%2Fv1/first%20steps/100%25",
            "/nea/shelter/wiki/tag%3Alatest",
            "/nea/shelter/wiki/tag%3Atrunk/x",
            "/nea/shelter/wiki/v1",
            "/nea/shelter/wiki/trunk/x#doc-gr%C3%B6%C3%9Fe-1",
            "/nea/shelter/wiki#doc-top",
            "/nea/shelter/wiki?edit",
            "/nea/shelter/wiki/docs%2Fv1/a/b?edit",
        ])
    );
}
