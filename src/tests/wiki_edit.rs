//! The editor of the Wiki tab ([`crate::server::wiki_edit`]), and saving an edit of one file
//! ([`crate::server::proposals::file_edit`]): who may save where, edits that meet, what a failure
//! or a dropped request leaves, and which paths a page can have.

use std::ops::Deref;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use bytes::Bytes;
use sea_orm::ActiveValue::Set;
use serde_json::{Value, json};
use shelter_proto::pb;
use treat::axum::http::StatusCode;

use super::auth::signed_in_leah;
use super::objects::{Objects, change};
use super::server_signing::{git_verifies, payload};
use super::subprojects::create_wiki;
use super::wiki::{Fixture, PARENT, WIKI, commit_nested, pin, unreadable_pages};
use super::{
    TestStore, TestUser, create_project, force, push_pack, push_request, rest, update,
    user_with_token,
};
use crate::server::entities::user;
use crate::server::enums::{ProjectRole, ProjectVisibility};
use crate::server::error::ApiError;
use crate::server::projects::find_by_path;
use crate::server::proposals::access::push_context;
use crate::server::proposals::file_edit::hooks;
use crate::server::proposals::indexer;
use crate::server::proposals::rows::{self, Row};
use crate::server::push::{self, PushContext};
use crate::server::reads;
use crate::server::server_signing;
use crate::server::storage::ProjectPath;
use crate::server::wiki::{self, PageState};
use crate::server::wiki_edit::{self, PageEdit, PageSource, SaveTo, SavedPage, WikiEditor};

const FILES: [(&str, &str); 2] = [("README.md", "# Home\n"), ("guide.md", "# Guide\n")];

/// A wiki whose trunk has [`FILES`], unless a test says otherwise.
struct Edits(Fixture);

impl Deref for Edits {
    type Target = Fixture;

    fn deref(&self) -> &Fixture {
        &self.0
    }
}

/// An edit of `file` as it is in `base`, for trunk, that no other edit shares its key with.
fn edit(base: &Bytes, file: &str, text: &str) -> PageEdit {
    static KEYS: AtomicU32 = AtomicU32::new(0);
    PageEdit {
        path: PARENT.into(),
        bookmark: "main".into(),
        file: file.into(),
        commit_id: hex::encode(base),
        text: text.into(),
        message: String::new(),
        key: format!("edit-{}", KEYS.fetch_add(1, Ordering::Relaxed)),
    }
}

fn hex_bytes(id: &str) -> Bytes {
    Bytes::from(hex::decode(id).unwrap())
}

impl Edits {
    async fn new() -> (Self, Bytes) {
        let (f, base) = Fixture::with_files(&FILES).await;
        (Self(f), base)
    }

    async fn try_save(
        &self,
        by: &user::Model,
        edit: PageEdit,
        to: SaveTo,
    ) -> Result<SavedPage, ApiError> {
        wiki_edit::save(&self.state, by, edit, to).await
    }

    async fn save(
        &self,
        by: &user::Model,
        edit: PageEdit,
        to: SaveTo,
    ) -> Result<SavedPage, &'static str> {
        self.try_save(by, edit, to).await.map_err(|err| err.code)
    }

    /// Proposes `edit` as `by`; gives the number of the proposal.
    async fn propose(&self, by: &user::Model, edit: PageEdit) -> i32 {
        self.save(by, edit, SaveTo::Propose)
            .await
            .unwrap()
            .proposal
            .unwrap()
    }

    async fn editor(&self, viewer: &user::Model, version: &str, page: &str) -> WikiEditor {
        wiki_edit::editor(&self.state, viewer, PARENT, version, page)
            .await
            .unwrap()
    }

    async fn source(&self, proposal: Option<i32>, file: &str) -> Result<PageSource, &'static str> {
        wiki_edit::page_source(&self.state, &self.bob, PARENT, "main", proposal, file)
            .await
            .map_err(|err| err.code)
    }

    async fn trunk(&self) -> Bytes {
        self.wiki_state().await.unwrap().1.unwrap()
    }

    /// The text of `file` in `commit`; `None` if it isn't there.
    async fn text(&self, commit: &Bytes, file: &str) -> Option<String> {
        let path = ProjectPath::parse(WIKI).unwrap();
        let rev = format!("commit_id({})", hex::encode(commit));
        let read = reads::browse(&self.state, &path, Some(&rev), file)
            .await
            .ok()?;
        read.file?.text
    }

    /// The commit `id` of the wiki, as REST has it.
    async fn commit(&self, id: &Bytes) -> reads::CommitSummary {
        let path = ProjectPath::parse(WIKI).unwrap();
        reads::commit(&self.state, &path, &hex::encode(id))
            .await
            .unwrap()
            .commit
    }

    /// Pushes a commit on `parent` with `files` to the bookmark `name`, which is at `parent`.
    async fn move_on(&self, name: &str, seed: u8, parent: &Bytes, files: &[(&str, &str)]) -> Bytes {
        let mut objects = Objects::new();
        let commit = commit_nested(&mut objects, seed, &[parent], files);
        let bookmarks = vec![update(name, Some(parent), Some(&commit))];
        push_pack(&self.app, WIKI, objects.finish(), bookmarks).await;
        commit
    }

    /// The draft and open proposals of the wiki.
    async fn open(&self) -> Vec<Row> {
        let wiki = find_by_path(&self.state.db, WIKI).await.unwrap().unwrap();
        rows::active(&self.state.db, &wiki.id).await.unwrap()
    }

    async fn wiki_rest(
        &self,
        by: &TestUser,
        method: &str,
        resource: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let reply = rest(&self.app, by, method, WIKI, resource, &[], body).await;
        (reply.status, reply.json())
    }

    async fn detail(&self, number: i32) -> Value {
        let resource = format!("proposals/{number}");
        let (status, detail) = self.wiki_rest(&self.alice, "GET", &resource, None).await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        detail
    }

    /// The head of proposal `#number`.
    async fn head(&self, number: i32) -> Bytes {
        let detail = self.detail(number).await;
        hex_bytes(detail["proposal"]["head_commit_id"].as_str().unwrap())
    }

    async fn merge(&self, number: i32) {
        let head = hex::encode(self.head(number).await);
        let body = json!({ "head_commit_id": head, "groups": 1 });
        let resource = format!("proposals/{number}/merge");
        let (status, body) = self
            .wiki_rest(&self.alice, "POST", &resource, Some(body))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
}

#[tokio::test]
async fn each_role_saves_only_where_a_push_would() {
    let (f, base) = Edits::new().await;
    let admin = user_with_token(&f.state, "admin", false).await;
    f.collaborate(&admin, ProjectRole::Admin, false).await;
    f.collaborate(&f.carol, ProjectRole::Admin, true).await;
    let own = f
        .propose(&f.bob, edit(&base, "README.md", "by bob\n"))
        .await;

    for (by, commits, adds) in [
        (&f.bob, false, true),
        // A pending invite gives nothing.
        (&f.carol, false, false),
        (&f.contributor, false, false),
        (&f.maintainer, false, true),
        (&admin, true, true),
        (&f.alice, true, true),
        (&f.dave, true, true),
    ] {
        let name = &by.username;
        let trunk = f.trunk().await;
        let editor = f.editor(by, "trunk", "guide").await;
        assert_eq!(editor.may_commit, commits, "{name}");
        let source = editor.source.unwrap();
        assert_eq!(
            (source.file.as_str(), source.commit_id),
            ("guide.md", hex::encode(&trunk))
        );

        let before = f.wiki_state().await;
        let text = format!("by {name}\n");
        let saved = f
            .save(by, edit(&trunk, "guide.md", &text), SaveTo::Commit)
            .await;
        if commits {
            let saved = saved.unwrap();
            assert_eq!(saved.proposal, None);
            assert_eq!(f.trunk().await, hex_bytes(&saved.commit_id), "{name}");
            assert_eq!(
                f.show("trunk", "guide")
                    .await
                    .page
                    .unwrap()
                    .content
                    .unwrap()
                    .text
                    .unwrap(),
                text
            );
        } else {
            assert_eq!(saved, Err("trunk_push_forbidden"), "{name}");
            assert_eq!(f.wiki_state().await, before, "{name}");
        }

        // Everyone proposes, and the editor offers them their own proposals only.
        let file = format!("{name}.md");
        let number = f.propose(by, edit(&trunk, &file, &text)).await;
        let detail = f.detail(number).await;
        assert_eq!(detail["proposal"]["author"], **name);
        assert_eq!(detail["proposal"]["title"], format!("Add {file}"));
        assert_eq!(detail["proposal"]["source_ref"], format!("pr-{number}"));
        assert_eq!(detail["commits"].as_array().unwrap().len(), 1);
        let offered: Vec<_> = f.editor(by, "trunk", "guide").await.proposals;
        let offered: Vec<_> = offered.iter().map(|proposal| proposal.number).collect();
        let expected = if by.id == f.bob.id {
            vec![number, own]
        } else {
            vec![number]
        };
        assert_eq!(offered, expected, "{name}");

        // Adding to bob's needs bob or a maintainer.
        let head = f.head(own).await;
        let file = format!("{name}-added.md");
        let added = f
            .save(by, edit(&base, &file, &text), SaveTo::Proposal(own))
            .await;
        if adds {
            let added = added.unwrap();
            assert_eq!(added.proposal, Some(own));
            let commit = hex_bytes(&added.commit_id);
            assert_eq!(f.head(own).await, commit, "{name}");
            assert_eq!(f.commit(&commit).await.parents, [hex::encode(&head)]);
        } else {
            assert_eq!(added, Err("not_allowed"), "{name}");
            assert_eq!(f.head(own).await, head, "{name}");
        }
    }

    // Without direct pushes, nobody commits.
    f.configure(|row| row.trunk_moved_by_admin_push = Set(false))
        .await;
    let trunk = f.trunk().await;
    for by in [&f.alice, &f.dave] {
        assert!(!f.editor(by, "trunk", "guide").await.may_commit);
        let saved = f
            .save(by, edit(&trunk, "guide.md", "x\n"), SaveTo::Commit)
            .await;
        assert_eq!(saved, Err("trunk_push_forbidden"));
    }
}

#[tokio::test]
async fn an_edit_is_one_change_of_its_user_signed_by_the_server() {
    let (f, base) = Edits::new().await;
    let stamp = f.state.live.stamp(PARENT);
    let edited = PageEdit {
        message: "  Explain it\r\n\r\nWith care.\n".into(),
        ..edit(&base, "guide.md", "# Guide\nMore")
    };
    let saved = f.save(&f.alice, edited, SaveTo::Commit).await.unwrap();
    // Open pages show it.
    assert_ne!(f.state.live.stamp(PARENT), stamp);

    let id = hex_bytes(&saved.commit_id);
    let commit = f.commit(&id).await;
    assert_eq!(commit.parents, [hex::encode(&base)]);
    assert_eq!(commit.description, "Explain it\n\nWith care.\n");
    assert_eq!(
        (commit.author.name.as_str(), commit.committer.name.as_str()),
        ("alice", "alice")
    );
    assert_eq!(commit.author.email, "alice@users.noreply.github.com");
    // The page keeps its final newline, and the others stay.
    assert_eq!(f.text(&id, "guide.md").await.unwrap(), "# Guide\nMore\n");
    assert_eq!(f.text(&id, "README.md").await.unwrap(), FILES[0].1);

    let signed = payload(&f.state, WIKI, &saved.commit_id).await;
    let allowed = server_signing::allowed_signers(&f.state.db).await.unwrap();
    assert!(git_verifies(&signed, &saved.commit_id, &allowed));

    // The message of a proposal is its title and its body.
    let edited = PageEdit {
        message: "Add a page\n\nIt says a lot.\n\nReally.".into(),
        ..edit(&base, "new.md", "new")
    };
    let number = f.propose(&f.bob, edited).await;
    let detail = f.detail(number).await;
    assert_eq!(detail["proposal"]["title"], "Add a page");
    assert_eq!(detail["body"], "It says a lot.\n\nReally.");
    assert_eq!(detail["latest_revision"]["actor"], "bob");

    // The same text makes no commit.
    let before = f.wiki_state().await;
    let trunk = f.trunk().await;
    for to in [SaveTo::Commit, SaveTo::Propose, SaveTo::Proposal(number)] {
        for text in ["# Guide\nMore\n", "# Guide\nMore", "# Guide\r\nMore"] {
            let same = f
                .save(&f.alice, edit(&trunk, "guide.md", text), to.clone())
                .await;
            assert_eq!(same, Err("no_changes"), "{to:?} {text:?}");
        }
    }
    let same = edit(&trunk, "new.md", "new\n");
    assert_eq!(
        f.save(&f.bob, same, SaveTo::Proposal(number)).await,
        Err("no_changes")
    );
    assert_eq!(f.wiki_state().await, before);

    for (message, code) in [
        ("a\0b".to_owned(), "bad_message"),
        ("a\tb".to_owned(), "bad_message"),
        ("t".repeat(201), "bad_message"),
        (format!("a\n{}", "b".repeat(20_000)), "bad_message"),
    ] {
        let refused = PageEdit {
            message,
            ..edit(&trunk, "guide.md", "x")
        };
        assert_eq!(f.save(&f.bob, refused, SaveTo::Propose).await, Err(code));
    }
}

#[tokio::test]
async fn edits_follow_the_signature_rules() {
    let (f, base) = Edits::new().await;
    f.configure(|row| {
        row.trunk_merge_changes_signed = Set(true);
        row.trunk_merge_approvals_required = Set(0);
    })
    .await;
    // Shelter's signature counts: the commit lands, and the proposal can merge.
    f.save(
        &f.alice,
        edit(&base, "guide.md", "signed\n"),
        SaveTo::Commit,
    )
    .await
    .unwrap();
    let number = f.propose(&f.bob, edit(&base, "new.md", "signed\n")).await;
    let detail = f.detail(number).await;
    assert_eq!(detail["commits"][0]["server_signature"]["user"], "bob");
    assert_eq!(detail["groups"][0]["gates"]["mergeable"], true, "{detail}");

    // Only the keys of users: nothing is written on the web, also when an editor was open.
    let trunk = f.trunk().await;
    assert!(f.editor(&f.alice, "trunk", "guide").await.web_commits);
    f.configure(|row| row.trunk_merge_server_signed = Set(false))
        .await;
    let editor = f.editor(&f.alice, "trunk", "guide").await;
    assert!(!editor.web_commits);
    // The page says which file to edit in a clone.
    assert_eq!(editor.source.unwrap().file, "guide.md");
    let before = f.wiki_state().await;
    for to in [SaveTo::Commit, SaveTo::Propose, SaveTo::Proposal(number)] {
        for by in [&f.alice, &f.bob] {
            let saved = f
                .save(by, edit(&trunk, "guide.md", "x\n"), to.clone())
                .await;
            assert_eq!(saved, Err("signature_required"));
        }
    }
    assert_eq!(f.wiki_state().await, before);
    assert_eq!(f.open().await.len(), 1);
}

#[tokio::test]
async fn a_version_is_edited_at_its_bookmark() {
    let (f, old) = Edits::new().await;
    let bookmarks = vec![update("old", None, Some(&old))];
    push_pack(&f.app, WIKI, Bytes::new(), bookmarks).await;
    let trunk = f
        .move_on("main", 2, &old, &[("README.md", "newer\n"), FILES[1]])
        .await;
    f.publish("v1", pin("old")).await;
    f.publish("fixed", json!({ "kind": "change", "name": change(1) }))
        .await;

    let editor = f.editor(&f.alice, "v1", "").await;
    assert_eq!(editor.version.bookmark.as_deref(), Some("old"));
    assert_eq!(editor.source.unwrap().text.as_deref(), Some(FILES[0].1));
    // Those who may not commit to trunk may not commit to what a release shows either.
    for (by, commits) in [
        (&f.contributor, false),
        (&f.maintainer, false),
        (&f.alice, true),
    ] {
        let editor = f.editor(by, "v1", "").await;
        assert_eq!(editor.may_commit, commits);
        let on_old = |text: &str| PageEdit {
            bookmark: "old".into(),
            ..edit(&old, "README.md", text)
        };
        let number = f.propose(by, on_old(&by.username)).await;
        assert_eq!(f.detail(number).await["proposal"]["to_bookmark"], "old");
        // It isn't one for trunk.
        assert_eq!(f.editor(by, "v1", "").await.proposals.len(), 1);
        assert!(f.editor(by, "trunk", "").await.proposals.is_empty());
        let saved = f.save(by, on_old("fixed\n"), SaveTo::Commit).await;
        assert_eq!(saved.is_ok(), commits, "{saved:?}");
        if let Err(code) = saved {
            assert_eq!(code, "trunk_push_forbidden");
        }
    }
    assert_eq!(
        f.show("v1", "")
            .await
            .page
            .unwrap()
            .content
            .unwrap()
            .text
            .unwrap(),
        "fixed\n"
    );
    assert_eq!(f.trunk().await, trunk);

    // Versions that never change, and those that can't be read, have nothing to edit.
    for version in ["fixed", &change(2), "nothing"] {
        let editor = f.editor(&f.alice, version, "").await;
        assert_eq!(
            (editor.source, editor.may_commit),
            (None, false),
            "{version}"
        );
        assert_eq!(editor.version.bookmark, None);
    }
    let gone = PageEdit {
        bookmark: "gone".into(),
        ..edit(&old, "README.md", "x")
    };
    for to in [SaveTo::Commit, SaveTo::Propose] {
        assert_eq!(
            f.save(&f.alice, gone.clone(), to).await,
            Err("bookmark_not_found")
        );
    }
}

#[tokio::test]
async fn an_edit_never_undoes_another_one() {
    let (f, base) = Edits::new().await;
    // Someone else changed another page: the edit goes on top.
    let second = f
        .move_on("main", 2, &base, &[("README.md", "theirs\n"), FILES[1]])
        .await;
    let saved = f
        .save(&f.alice, edit(&base, "guide.md", "mine\n"), SaveTo::Commit)
        .await
        .unwrap();
    let third = hex_bytes(&saved.commit_id);
    assert_eq!(f.commit(&third).await.parents, [hex::encode(&second)]);
    assert_eq!(f.text(&third, "README.md").await.unwrap(), "theirs\n");
    let number = f.propose(&f.bob, edit(&base, "new.md", "new\n")).await;
    assert_eq!(
        f.commit(&f.head(number).await).await.parents,
        [hex::encode(&third)]
    );

    // The same page: nothing is written, for a new page as for an old one.
    let before = f.wiki_state().await;
    for (file, by) in [("guide.md", &f.alice), ("README.md", &f.dave)] {
        let late = f
            .try_save(by, edit(&base, file, "late\n"), SaveTo::Commit)
            .await
            .unwrap_err();
        assert_eq!(
            (late.status, late.code),
            (StatusCode::CONFLICT, "stale_state")
        );
    }
    f.save(&f.alice, edit(&base, "same.md", "first\n"), SaveTo::Commit)
        .await
        .unwrap();
    let late = f
        .save(&f.alice, edit(&base, "same.md", "second\n"), SaveTo::Commit)
        .await;
    assert_eq!(late, Err("stale_state"));
    assert_eq!(f.wiki_state().await.unwrap().0, before.unwrap().0 + 1);
    // With the same text, there is nothing to save.
    let twice = f
        .save(&f.alice, edit(&base, "same.md", "first\n"), SaveTo::Commit)
        .await;
    assert_eq!(twice, Err("no_changes"));

    // Proposing it instead shows the conflict: the proposal has the edit of the old page.
    let number = f.propose(&f.alice, edit(&base, "guide.md", "late\n")).await;
    assert_eq!(
        f.commit(&f.head(number).await).await.parents,
        [hex::encode(&base)]
    );

    // Or with their version seen, the next save replaces it.
    let source = f.source(None, "guide.md").await.unwrap();
    assert_eq!(source.text.as_deref(), Some("mine\n"));
    assert_eq!(source.last_change.unwrap().commit_id, saved.commit_id);
    let seen = hex_bytes(&source.commit_id);
    f.save(&f.alice, edit(&seen, "guide.md", "both\n"), SaveTo::Commit)
        .await
        .unwrap();
    assert_eq!(
        f.text(&f.trunk().await, "guide.md").await.unwrap(),
        "both\n"
    );

    // Trunk was rewritten without the page's version: a proposal would bring the old commits back.
    let mut objects = Objects::new();
    let files = [("README.md", "theirs\n"), ("guide.md", "rewritten\n")];
    let rewritten = commit_nested(&mut objects, 9, &[&second], &files);
    push_pack(
        &f.app,
        WIKI,
        objects.finish(),
        vec![force("main", &rewritten)],
    )
    .await;
    for to in [SaveTo::Commit, SaveTo::Propose] {
        let late = f
            .save(&f.alice, edit(&third, "guide.md", "late\n"), to)
            .await;
        assert_eq!(late, Err("stale_state"));
    }
    // Another page of it is fine.
    let number = f
        .propose(&f.alice, edit(&third, "README.md", "more\n"))
        .await;
    assert_eq!(
        f.commit(&f.head(number).await).await.parents,
        [hex::encode(&rewritten)]
    );
}

#[tokio::test]
async fn a_push_in_the_middle_of_a_save_is_noticed() {
    let (f, base) = Edits::new().await;
    let wiki = find_by_path(&f.state.db, WIKI).await.unwrap().unwrap();
    let project = f
        .state
        .registry
        .get(&ProjectPath::parse(WIKI).unwrap())
        .await
        .unwrap();
    // Right before the edit is published, others push `files` in turn. Such a request waits for
    // the edit only after its push, to index it.
    let pushes = |files: Vec<(&'static str, &'static str)>| {
        let (project, mut files, mut seed) = (project.clone(), files.into_iter(), 100);
        let hook = move || {
            let (project, next) = (project.clone(), files.next());
            seed += 1;
            let push: futures::future::BoxFuture<'static, ()> = Box::pin(async move {
                let Some(file) = next else { return };
                let view = project.current_view();
                let head = rows::view_target(&view, pb::RefKind::Bookmark, "main").unwrap();
                let head = head.as_normal().unwrap().clone();
                let mut objects = Objects::new();
                let commit = commit_nested(&mut objects, seed, &[&head], &[file, FILES[1]]);
                let bookmarks = vec![update("main", Some(&head), Some(&commit))];
                let request = push_request(objects.finish(), bookmarks);
                let pushed = push::push(&project, request, &PushContext::default()).await;
                assert!(pushed.unwrap().accepted);
            });
            push
        };
        hooks::BEFORE_PUBLISH
            .lock()
            .insert(wiki.id.as_str().to_owned(), Box::new(hook));
    };

    pushes(vec![("README.md", "one\n"), ("README.md", "two\n")]);
    let edited = edit(&base, "guide.md", "mine\n");
    let saved = f.save(&f.alice, edited, SaveTo::Commit).await.unwrap();
    let id = hex_bytes(&saved.commit_id);
    assert_eq!(f.trunk().await, id);
    assert_eq!(f.text(&id, "README.md").await.unwrap(), "two\n");

    pushes(vec![("README.md", "three\n")]);
    let edited = edit(&id, "README.md", "mine\n");
    assert_eq!(
        f.save(&f.alice, edited, SaveTo::Commit).await,
        Err("stale_state")
    );
    let trunk = f.trunk().await;
    assert_eq!(f.text(&trunk, "README.md").await.unwrap(), "three\n");

    let endless = ["a\n", "b\n", "c\n", "d\n", "e\n"]
        .map(|text| ("README.md", text))
        .to_vec();
    pushes(endless);
    let edited = edit(&trunk, "new.md", "mine\n");
    assert_eq!(
        f.save(&f.alice, edited, SaveTo::Commit).await,
        Err("stale_state")
    );
    hooks::BEFORE_PUBLISH.lock().remove(wiki.id.as_str());
}

/// A proposal of bob with the changes 10 and 11, cut between them, from the bookmark `docs` or
/// from an anonymous source. The maintainer approved both groups.
async fn approved_groups(f: &Edits, base: &Bytes, anonymous: bool) -> i32 {
    let mut objects = Objects::new();
    let [first, second] = [("a.md", "a\n"), ("b.md", "b\n")];
    let a = commit_nested(&mut objects, 10, &[base], &[FILES[0], FILES[1], first]);
    let b = commit_nested(
        &mut objects,
        11,
        &[&a],
        &[FILES[0], FILES[1], first, second],
    );
    push_pack(
        &f.app,
        WIKI,
        objects.finish(),
        vec![update("docs", None, Some(&b))],
    )
    .await;
    let source = if anonymous {
        json!({ "anonymous": { "head_commit_id": hex::encode(&b) } })
    } else {
        json!({ "bookmark": "docs" })
    };
    let body = json!({ "title": "Docs", "source": source, "cuts": [change(10)] });
    let (status, detail) = f.wiki_rest(&f.bob, "POST", "proposals", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{detail}");
    let number = detail["proposal"]["number"].as_i64().unwrap();
    let body = json!({ "state": "approved", "head_commit_id": hex::encode(&b) });
    let resource = format!("proposals/{number}/reviews");
    let (status, review) = f
        .wiki_rest(&f.maintainer, "POST", &resource, Some(body))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{review}");
    i32::try_from(number).unwrap()
}

#[tokio::test]
async fn an_edit_joins_the_last_group_of_a_proposal_without_its_approval() {
    for anonymous in [true, false] {
        let (f, base) = Edits::new().await;
        let number = approved_groups(&f, &base, anonymous).await;
        let head = f.head(number).await;
        let approvals = async || {
            let detail = f.detail(number).await;
            let groups = detail["groups"].as_array().unwrap().clone();
            // A merged group has no gates.
            let groups = groups.iter().filter(|group| !group["gates"].is_null());
            let count = |group: &Value| {
                let approvals = group["gates"]["approvals"]["count"].as_i64().unwrap();
                (group["change_ids"].as_array().unwrap().len(), approvals)
            };
            groups.map(count).collect::<Vec<_>>()
        };
        assert_eq!(approvals().await, [(1, 1), (1, 1)]);

        let offered = f.editor(&f.bob, "trunk", "guide").await.proposals;
        assert_eq!((offered.len(), offered[0].number), (1, number));
        let edited = edit(&base, "guide.md", "more\n");
        let saved = f
            .save(&f.bob, edited, SaveTo::Proposal(number))
            .await
            .unwrap();
        let id = hex_bytes(&saved.commit_id);
        assert_eq!(f.head(number).await, id);
        assert_eq!(f.commit(&id).await.parents, [hex::encode(&head)]);
        assert_eq!(f.text(&id, "b.md").await.unwrap(), "b\n");
        assert_eq!(approvals().await, [(1, 1), (2, 0)]);
        let detail = f.detail(number).await;
        let revision = &detail["latest_revision"];
        assert_eq!(
            (&revision["version"], &revision["actor"]),
            (&json!(2), &json!("bob"))
        );
        let docs = super::view(&f.app, WIKI).await;
        let docs = rows::view_target(&docs, pb::RefKind::Bookmark, "docs").unwrap();
        assert_eq!(docs.as_normal() == Some(&id), !anonymous);

        // The proposal has the page already: with their version seen, the next edit goes on top.
        let again = f
            .save(
                &f.bob,
                edit(&base, "guide.md", "again\n"),
                SaveTo::Proposal(number),
            )
            .await;
        assert_eq!(again, Err("stale_state"));
        let source = f.source(Some(number), "guide.md").await.unwrap();
        assert_eq!(source.text.as_deref(), Some("more\n"));
        let seen = hex_bytes(&source.commit_id);
        let again = edit(&seen, "guide.md", "again\n");
        f.save(&f.bob, again, SaveTo::Proposal(number))
            .await
            .unwrap();

        // Its first group merges, which rewrites nothing here, and an edit still finds the rest.
        f.merge(number).await;
        let trunk = f.trunk().await;
        let edited = edit(&trunk, "README.md", "after\n");
        let saved = f
            .save(&f.bob, edited, SaveTo::Proposal(number))
            .await
            .unwrap();
        assert_eq!(f.head(number).await, hex_bytes(&saved.commit_id));
        assert_eq!(approvals().await.last(), Some(&(4, 0)));

        // Closed and merged proposals take nothing, and the editor doesn't offer them.
        let resource = format!("proposals/{number}");
        let close = Some(json!({ "state": "closed" }));
        let (status, body) = f.wiki_rest(&f.bob, "PATCH", &resource, close).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let closed = edit(&trunk, "guide.md", "x\n");
        assert_eq!(
            f.save(&f.bob, closed, SaveTo::Proposal(number)).await,
            Err("proposal_closed")
        );
        assert!(
            f.editor(&f.bob, "trunk", "guide")
                .await
                .proposals
                .is_empty()
        );
        assert_eq!(
            f.source(Some(number), "guide.md").await,
            Err("proposal_not_found")
        );
    }
}

#[tokio::test]
async fn a_merged_or_missing_proposal_takes_no_edit() {
    let (f, base) = Edits::new().await;
    f.configure(|row| row.trunk_merge_approvals_required = Set(0))
        .await;
    let number = f.propose(&f.bob, edit(&base, "new.md", "new\n")).await;
    f.merge(number).await;
    let trunk = f.trunk().await;
    assert_eq!(f.text(&trunk, "new.md").await.unwrap(), "new\n");
    for (number, code) in [
        (number, "proposal_merged"),
        (number + 1, "proposal_not_found"),
    ] {
        let late = edit(&base, "guide.md", "late\n");
        assert_eq!(
            f.save(&f.bob, late, SaveTo::Proposal(number)).await,
            Err(code)
        );
    }
    assert_eq!(f.trunk().await, trunk);

    // A proposal from a bookmark that a release shows needs the right to push it.
    let bookmarks = vec![update("v1", None, Some(&base))];
    push_pack(&f.app, WIKI, Bytes::new(), bookmarks).await;
    f.move_on("v1", 20, &base, &[FILES[0], FILES[1], ("v1.md", "v1\n")])
        .await;
    let body = json!({ "title": "v1", "source": { "bookmark": "v1" } });
    let (status, detail) = f.wiki_rest(&f.bob, "POST", "proposals", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{detail}");
    let number = i32::try_from(detail["proposal"]["number"].as_i64().unwrap()).unwrap();
    assert_eq!(f.editor(&f.bob, "trunk", "").await.proposals.len(), 1);
    f.publish("v1", pin("v1")).await;
    assert!(f.editor(&f.bob, "trunk", "").await.proposals.is_empty());
    let refused = f
        .save(
            &f.bob,
            edit(&base, "guide.md", "x\n"),
            SaveTo::Proposal(number),
        )
        .await;
    assert_eq!(refused, Err("trunk_push_forbidden"));
}

/// Where the edits of a retry test go: trunk, a new proposal, or an open proposal of alice.
const WAYS: [SaveTo; 3] = [SaveTo::Commit, SaveTo::Propose, SaveTo::Proposal(1)];

/// Asserts that the edit of `guide.md` is saved to `to` as `saved`, once, beside the proposal `#1`
/// that was there.
async fn is_saved_once(f: &Edits, to: &SaveTo, saved: &SavedPage, what: &str) {
    let id = hex_bytes(&saved.commit_id);
    let open = f.open().await;
    let numbers: Vec<_> = open.iter().map(|row| row.number).collect();
    assert!(numbers.contains(&1), "{what}");
    let at = match to {
        SaveTo::Commit => {
            assert_eq!((saved.proposal, numbers.len()), (None, 1), "{what}");
            f.trunk().await
        }
        SaveTo::Propose => {
            assert_eq!(numbers.len(), 2, "{what}: {numbers:?}");
            assert_eq!(saved.proposal, numbers.last().copied(), "{what}");
            f.head(numbers[1]).await
        }
        SaveTo::Proposal(number) => {
            assert_eq!(
                (saved.proposal, numbers.len()),
                (Some(*number), 1),
                "{what}"
            );
            f.head(*number).await
        }
    };
    assert_eq!(at, id, "{what}");
    assert_eq!(f.text(&id, "guide.md").await.unwrap(), "mine\n", "{what}");
    // It is on top of what was there, so there is no second one below it.
    let below = hex_bytes(&f.commit(&id).await.parents[0]);
    assert_eq!(
        f.text(&below, "guide.md").await.unwrap(),
        FILES[1].1,
        "{what}"
    );
    // Each open proposal has its commit.
    let view = super::view(&f.app, WIKI).await;
    assert_eq!(view.proposals.len(), numbers.len(), "{what}");
}

#[tokio::test]
async fn a_failure_at_any_step_leaves_nothing_that_a_retry_repeats() {
    for to in WAYS {
        for (step, trigger, fails) in [
            ("the signature", "INSERT ON server_signatures", true),
            ("the pack", "INSERT ON shelter_packs", true),
            ("the operation", "INSERT ON shelter_operations", true),
            // Only a new proposal has these. The number stays unused.
            ("the proposal", "INSERT ON proposals", to == SaveTo::Propose),
            (
                "the groups",
                "INSERT ON proposal_merge_groups",
                to == SaveTo::Propose,
            ),
            ("the cursor of the indexer", "UPDATE ON projects", true),
            // After the commit is published, nothing makes the save fail.
            ("the revision", "INSERT ON proposal_revisions", false),
        ] {
            let what = format!("{to:?}, {step}");
            let (f, base) = Edits::new().await;
            f.propose(&f.alice, edit(&base, "first.md", "first\n"))
                .await;
            let before = f.wiki_state().await;
            f.sql(&format!(
                "CREATE TRIGGER broken BEFORE {trigger} BEGIN SELECT RAISE(ABORT, 'broken'); END"
            ))
            .await;
            let edited = edit(&base, "guide.md", "mine\n");
            let first = f.save(&f.alice, edited.clone(), to.clone()).await;
            assert_eq!(first.is_err(), fails, "{what}: {first:?}");
            if fails {
                assert_eq!(first, Err("internal"), "{what}");
                assert_eq!(f.wiki_state().await, before, "{what}");
                assert_eq!(f.open().await.len(), 1, "{what}");
            }
            f.sql("DROP TRIGGER broken").await;
            let again = f.save(&f.alice, edited, to.clone()).await.unwrap();
            if let Ok(first) = first {
                assert_eq!(again, first, "{what}");
            }
            is_saved_once(&f, &to, &again, &what).await;
            if let Some(number) = again.proposal {
                // The retry also records what the failure left out.
                let head = f.detail(number).await["latest_revision"]["head_commit_id"].clone();
                assert_eq!(head, again.commit_id, "{what}");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dropped_request_saves_once_with_its_retry() {
    for to in WAYS {
        for micros in [1, 500, 2_000, 5_000, 10_000, 20_000, 40_000] {
            let what = format!("{to:?} after {micros} µs");
            let (f, base) = Edits::new().await;
            f.propose(&f.alice, edit(&base, "first.md", "first\n"))
                .await;
            let edited = edit(&base, "guide.md", "mine\n");
            let request = f.save(&f.alice, edited.clone(), to.clone());
            let _ = tokio::time::timeout(Duration::from_micros(micros), request).await;
            // Both at once, as two tabs that a browser restored would.
            let (one, two) = tokio::join!(
                f.save(&f.alice, edited.clone(), to.clone()),
                f.save(&f.alice, edited, to.clone()),
            );
            let saved = one.unwrap();
            assert_eq!(two.unwrap(), saved, "{what}");
            is_saved_once(&f, &to, &saved, &what).await;
        }
    }
}

#[tokio::test]
async fn a_retry_is_the_same_edit_by_the_same_user() {
    let (f, base) = Edits::new().await;
    let first = edit(&base, "guide.md", "mine\n");
    let number = f.propose(&f.bob, first.clone()).await;
    assert_eq!(f.propose(&f.bob, first.clone()).await, number);
    // With other text, it isn't opened again either, and nothing is lost: it can be added.
    let more = PageEdit {
        text: "mine, and more\n".into(),
        ..first.clone()
    };
    let refused = f
        .try_save(&f.bob, more.clone(), SaveTo::Propose)
        .await
        .unwrap_err();
    assert_eq!(refused.code, "stale_state");
    assert!(
        refused.message.contains(&format!("#{number}")),
        "{}",
        refused.message
    );
    let source = f.source(Some(number), "guide.md").await.unwrap();
    let added = PageEdit {
        commit_id: source.commit_id,
        ..more
    };
    let added = f
        .save(&f.bob, added, SaveTo::Proposal(number))
        .await
        .unwrap();
    assert_eq!(f.head(number).await, hex_bytes(&added.commit_id));
    assert_eq!(f.open().await.len(), 1);
    // The key of someone else means nothing.
    assert_ne!(f.propose(&f.alice, first.clone()).await, number);
    for key in [String::new(), "k".repeat(65)] {
        let bad = PageEdit {
            key,
            ..first.clone()
        };
        assert_eq!(
            f.save(&f.bob, bad, SaveTo::Propose).await,
            Err("bad_parameter")
        );
    }
}

#[tokio::test]
async fn a_page_can_only_go_to_a_path_that_the_wiki_can_have() {
    let (f, base) = Fixture::with_files(&[
        ("README.md", "home\n"),
        ("guide.md", "guide\n"),
        ("Docs/setup.md", "setup\n"),
        ("plain/notes.txt", "notes\n"),
        ("LICENSE", "file\n"),
        ("dir.md/inner.md", "inner\n"),
        ("link.md", "-> guide.md"),
        ("linked", "-> Docs"),
        ("a%2Fb.md", "odd name\n"),
    ])
    .await;
    let f = Edits(f);
    let long = format!("{}.md", "n".repeat(253));
    let deep = format!("{}.md", "n/".repeat(520));
    let before = f.wiki_state().await;
    for file in [
        // No page.
        "",
        "guide",
        "guide.txt",
        "guide.MD",
        ".md",
        "Docs/.md",
        // Outside the repository, or not the only name of a path.
        "../x.md",
        "..",
        "Docs/../x.md",
        "Docs/../../x.md",
        "./x.md",
        "Docs/./x.md",
        "/x.md",
        "/etc/x.md",
        "Docs//x.md",
        // A separator in another spelling.
        "..%2Fx.md",
        "%2e%2e%2fx.md",
        "Docs%2Fx.md",
        "..\\x.md",
        "Docs%5cx.md",
        // Names that a checkout can't have.
        ".git/x.md",
        ".GIT/x.md",
        "Docs/.jj/x.md",
        "x\n.md",
        "x\0.md",
        " x.md",
        "x /y.md",
        &long,
        &deep,
        // Through a file or a symlink.
        "LICENSE/x.md",
        "guide.md/x.md",
        "linked/setup.md",
        "linked/x.md",
        "link.md",
        "link.md/x.md",
        // Only another case.
        "Guide.md",
        "readme.md",
        "Docs/Setup.md",
        "docs/x.md",
        "docs/setup.md",
    ] {
        for to in [SaveTo::Commit, SaveTo::Propose] {
            let refused = f.save(&f.alice, edit(&base, file, "x\n"), to).await;
            assert_eq!(refused, Err("bad_path"), "{file:?}");
        }
        assert!(f.source(None, file).await.is_err(), "{file:?}");
    }
    let folder = f
        .save(&f.alice, edit(&base, "dir.md", "x\n"), SaveTo::Commit)
        .await;
    assert_eq!(folder, Err("is_directory"));
    assert_eq!(f.wiki_state().await, before);

    for (file, address) in [
        ("Docs/new.md", "Docs/new"),
        ("guide/below.md", "guide/below"),
        ("a/b/c/deep.md", "a/b/c/deep"),
        ("first steps.md", "first steps"),
        ("100%.md", "100%"),
        ("ünïcode.md", "ünïcode"),
        ("LICENSE.md", "LICENSE.md"),
        ("plain/README.md", "plain"),
        ("dir.md/README.md", "dir.md"),
        // It is there, so its name is fine.
        ("a%2Fb.md", "a%2Fb"),
    ] {
        let trunk = f.trunk().await;
        f.save(&f.alice, edit(&trunk, file, "saved\n"), SaveTo::Commit)
            .await
            .unwrap();
        let page = f.show("trunk", address).await.page.unwrap();
        assert_eq!(
            (page.file.as_deref(), page.path.as_str()),
            (Some(file), address)
        );
        assert_eq!(page.content.unwrap().text.as_deref(), Some("saved\n"));
    }
}

#[tokio::test]
async fn the_editor_opens_the_file_that_an_address_would_have() {
    let (f, base) = Fixture::with_files(&[
        ("guide/readme.md", "guide\n"),
        ("guide/dos.md", "a\r\nb\r\n"),
        ("guide/both.md", "a\r\nb\n"),
        ("plain/page.md", "page\n"),
        ("LICENSE", "file\n"),
    ])
    .await;
    let f = Edits(f);
    for (address, file, text) in [
        ("guide", "guide/readme.md", Some("guide\n")),
        ("/guide//", "guide/readme.md", Some("guide\n")),
        // An editor works with `\n`, unless the page has both.
        ("guide/dos", "guide/dos.md", Some("a\nb\n")),
        ("guide/both", "guide/both.md", Some("a\r\nb\n")),
        // New ones.
        ("", "README.md", None),
        ("plain", "plain/README.md", None),
        ("guide/new", "guide/new.md", None),
        ("guide/new.md", "guide/new.md", None),
        ("a/b", "a/b.md", None),
    ] {
        let editor = f.editor(&f.bob, "trunk", address).await;
        let source = editor.source.unwrap();
        assert_eq!(
            (source.file.as_str(), source.text.as_deref()),
            (file, text),
            "{address}"
        );
        assert_eq!(source.last_change.is_some(), text.is_some(), "{address}");
        assert_eq!(editor.refusal, None);
        if text.is_none() {
            let page = f.show("trunk", address).await.page.unwrap();
            assert!(matches!(page.state, PageState::Missing | PageState::Folder));
        }
    }
    for (address, why) in [
        ("LICENSE", "no page"),
        ("LICENSE/x", "a file"),
        ("Guide/new", "\"guide\" exists"),
        ("a\\b", "slash"),
    ] {
        let editor = f.editor(&f.bob, "trunk", address).await;
        assert_eq!(editor.source, None, "{address}");
        assert!(
            editor.refusal.as_ref().unwrap().contains(why),
            "{address}: {:?}",
            editor.refusal
        );
    }
    // Its line endings are those of the file, not of the editor.
    f.save(
        &f.alice,
        edit(&base, "guide/dos.md", "a\nc"),
        SaveTo::Commit,
    )
    .await
    .unwrap();
    assert_eq!(
        f.text(&f.trunk().await, "guide/dos.md").await.unwrap(),
        "a\r\nc\r\n"
    );
}

#[tokio::test]
async fn a_page_that_is_no_plain_text_is_not_edited() {
    let f = Edits(unreadable_pages().await);
    let trunk = f.trunk().await;
    let editor = f.editor(&f.alice, "trunk", "page").await;
    assert_eq!(editor.source, None);
    assert!(editor.refusal.unwrap().contains("conflict"));
    let saved = f
        .save(&f.alice, edit(&trunk, "page.md", "x\n"), SaveTo::Commit)
        .await;
    assert_eq!(saved, Err("file_conflicted"));
    assert_eq!(f.source(None, "page.md").await, Err("file_conflicted"));

    let old = hex_bytes(&f.commit(&trunk).await.parents[0]);
    for (file, code) in [
        ("binary.md", "file_not_text"),
        ("large.md", "file_too_large"),
    ] {
        let saved = f
            .save(&f.alice, edit(&old, file, "x\n"), SaveTo::Propose)
            .await;
        assert_eq!(saved, Err(code), "{file}");
    }
    for (text, code) in [
        ("x\0", "file_not_text"),
        (&"x".repeat(64), "file_too_large"),
    ] {
        let saved = f
            .save(&f.alice, edit(&trunk, "fine.md", text), SaveTo::Commit)
            .await;
        assert_eq!(saved, Err(code));
    }

    // Another page of a conflicted commit can be edited, and the conflict stays, if trunk takes
    // conflicts.
    f.configure(|row| row.trunk_merge_no_conflicts = Set(true))
        .await;
    let refused = f
        .save(&f.alice, edit(&trunk, "fine.md", "x\n"), SaveTo::Commit)
        .await;
    assert_eq!(refused, Err("trunk_rule"));
    f.configure(|row| row.trunk_merge_no_conflicts = Set(false))
        .await;
    f.save(&f.alice, edit(&trunk, "fine.md", "x\n"), SaveTo::Commit)
        .await
        .unwrap();
    let pages = f.show("trunk", "").await.pages;
    let marked: Vec<_> = pages
        .iter()
        .map(|page| (page.path.as_str(), page.conflicted))
        .collect();
    assert_eq!(marked, [("fine", false), ("page", true)]);
}

#[tokio::test]
async fn an_edit_needs_an_active_user_who_can_read_the_project() {
    let (f, base) = Edits::new().await;
    f.configure(|row| row.visibility = Set(ProjectVisibility::Private))
        .await;
    let missing = async |by: &user::Model| {
        let state = &f.state;
        let editor = wiki_edit::editor(state, by, PARENT, "trunk", "guide")
            .await
            .unwrap_err();
        let source = wiki_edit::page_source(state, by, PARENT, "main", None, "guide.md").await;
        let mut errors = vec![editor, source.unwrap_err()];
        for to in [SaveTo::Commit, SaveTo::Propose, SaveTo::Proposal(1)] {
            let edited = edit(&base, "guide.md", "x\n");
            errors.push(f.try_save(by, edited, to).await.unwrap_err());
        }
        errors.iter().all(|err| err.code == "project_not_found")
    };
    assert!(missing(&f.bob).await);
    f.propose(&f.contributor, edit(&base, "guide.md", "x\n"))
        .await;

    // A ban counts for an editor that was open, whoever the user was.
    let before = f.wiki_state().await;
    for by in [&f.contributor, &f.dave] {
        f.state.auth.ban(&by.id).await.unwrap();
        for to in WAYS {
            let saved = f.save(by, edit(&base, "new.md", "x\n"), to).await;
            assert_eq!(saved, Err("forbidden"));
        }
    }
    assert_eq!(f.wiki_state().await, before);
    assert_eq!(f.open().await.len(), 1);
}

#[tokio::test]
async fn the_link_check_of_a_preview_is_bounded() {
    let store = TestStore::new().await;
    let (state, _, context) = signed_in_leah(&store).await;
    let app = super::router(state.clone());
    create_project(&app, PARENT).await;
    create_wiki(&state, PARENT).await;
    let mut objects = Objects::new();
    let page = commit_nested(&mut objects, 1, &[], &FILES);
    push_pack(
        &app,
        WIKI,
        objects.finish(),
        vec![update("main", None, Some(&page))],
    )
    .await;
    let links = async |file: &str, targets: Vec<String>| {
        let viewer = super::guard(&context, &state).await;
        let found = wiki::wiki_links(
            &state,
            viewer,
            PARENT.into(),
            hex::encode(&page),
            file.into(),
            targets,
        );
        found.await.map(|links| links.len()).map_err(|err| err.code)
    };
    let most = vec!["guide.md".to_owned(); 1_000];
    assert_eq!(links("README.md", most.clone()).await, Ok(1_000));
    let more = [most, vec!["guide.md".into()]].concat();
    assert_eq!(links("README.md", more).await, Err("too_large"));
    assert_eq!(
        links("README.md", vec!["x".repeat(2_049)]).await,
        Err("too_large")
    );
    assert_eq!(
        links(&"x".repeat(2_049), Vec::new()).await,
        Err("too_large")
    );
}

#[tokio::test]
async fn a_page_has_an_address_that_a_url_can_have() {
    let files = [
        ("...md", "two dots\n"),
        ("..md", "one dot\n"),
        ("guide/...md", "deep\n"),
        FILES[0],
    ];
    let (f, base) = Fixture::with_files(&files).await;
    let f = Edits(f);
    let shown = f.show("trunk", "").await;
    let pages: Vec<_> = shown
        .pages
        .iter()
        .map(|page| (page.file.as_str(), page.path.as_str()))
        .collect();
    let expected = [
        ("...md", "...md"),
        ("..md", "..md"),
        ("README.md", ""),
        ("guide/...md", "guide/...md"),
    ];
    assert_eq!(pages, expected);
    for (file, path) in expected {
        let page = f.show("trunk", path).await.page.unwrap();
        assert_eq!(
            (page.file.as_deref(), page.path.as_str()),
            (Some(file), path)
        );
        // They are there, so they stay editable.
        assert_eq!(
            f.editor(&f.bob, "trunk", path).await.source.unwrap().file,
            file
        );
    }
    f.save(&f.alice, edit(&base, "...md", "edited\n"), SaveTo::Commit)
        .await
        .unwrap();

    // A link to one, and to one that isn't there.
    let project = wiki::project_of(&f.state, &f.bob, PARENT).await.unwrap();
    let opened = wiki::Wiki::require(&f.state, &project).await.unwrap();
    let commit = opened.snapshot.resolve("main").await.unwrap();
    for (target, path) in [
        ("...md", "...md"),
        ("guide/...md", "guide/...md"),
        ("new/...md", "new/...md"),
        ("new/%2E%2E.md", "new/...md"),
        ("new/..md", "new/..md"),
        ("new/.md", "new/.md"),
        ("new/x.md", "new/x"),
    ] {
        let links = opened
            .links(&f.state, &commit, "README.md", &[target.to_owned()])
            .await;
        assert_eq!(links.unwrap()[0].path.as_deref(), Some(path), "{target}");
    }

    // No URL leads to these, so there is no page to show or to write.
    let trunk = f.trunk().await;
    for page in ["..", ".", "guide/..", "guide/./x", "../../etc/passwd"] {
        let state = &f.state;
        let read = wiki::view(state, &f.bob, PARENT, "trunk", page)
            .await
            .unwrap_err();
        let editor = wiki_edit::editor(state, &f.bob, PARENT, "trunk", page)
            .await
            .unwrap_err();
        assert_eq!([read.code, editor.code], ["bad_page_address"; 2], "{page}");
    }
    for version in ["..", "."] {
        let read = wiki::view(&f.state, &f.bob, PARENT, version, "")
            .await
            .unwrap_err();
        assert_eq!(read.code, "bad_page_address");
    }
    for file in ["new/...md", "new/..md"] {
        let refused = f
            .save(&f.alice, edit(&trunk, file, "x\n"), SaveTo::Commit)
            .await;
        assert_eq!(refused, Err("bad_path"), "{file}");
        assert!(
            f.editor(&f.bob, "trunk", file).await.refusal.is_some(),
            "{file}"
        );
    }
}

#[tokio::test]
async fn a_new_name_works_in_a_checkout_on_each_system() {
    let (f, base) = Fixture::with_files(&[
        ("README.md", "home\n"),
        ("\u{e9}t\u{e9}.md", "composed\n"),
        ("stra\u{df}e.md", "sharp s\n"),
        // Pushed from Linux.
        ("aux/a:b.md", "odd names\n"),
    ])
    .await;
    let f = Edits(f);
    let before = f.wiki_state().await;
    for file in [
        // `.git` and `.jj`, as git and jj see through their other spellings.
        "git~1/x.md",
        "GIT~1/x.md",
        ".git./x.md",
        ".git /x.md",
        ".g\u{200c}it/x.md",
        ".git\u{200c}/x.md",
        ".git::$INDEX_ALLOCATION/x.md",
        ".j\u{200d}j/x.md",
        ".JJ./x.md",
        // Devices of Windows.
        "CON.md",
        "con.txt.md",
        "docs/nul.md",
        "Com1.md",
        "lpt9/x.md",
        "conin$.md",
        // Characters that Windows has no names with, and ends that it drops.
        "a:b.md",
        "what?.md",
        "a*b.md",
        "a<b>.md",
        "a|b.md",
        "say \"hi\".md",
        "docs./x.md",
        "docs /x.md",
        "a\u{7f}.md",
        // The same name to macOS, or to a file system without upper and lower case.
        "e\u{301}te\u{301}.md",
        "E\u{301}t\u{c9}.md",
        "STRASSE.md",
    ] {
        let refused = f
            .save(&f.alice, edit(&base, file, "x\n"), SaveTo::Commit)
            .await;
        assert_eq!(refused, Err("bad_path"), "{file:?}");
    }
    assert_eq!(f.wiki_state().await, before);
    for file in [
        // What is there can be edited, and its folder takes other pages.
        "aux/a:b.md",
        "aux/fine.md",
        "\u{e9}t\u{e9}.md",
        // Names that only look like the refused ones.
        "console.md",
        "com.md",
        "git~2.md",
        ".github/x.md",
        "a.b.md",
        "\u{645}\u{6cc}\u{200c}\u{634}\u{648}\u{62f}.md",
    ] {
        let trunk = f.trunk().await;
        let saved = f
            .save(&f.alice, edit(&trunk, file, "saved\n"), SaveTo::Commit)
            .await;
        assert!(saved.is_ok(), "{file:?}: {saved:?}");
    }
}

#[tokio::test]
async fn every_display_name_can_sign_an_edit_and_a_merge() {
    let (f, base) = Edits::new().await;
    f.configure(|row| row.trunk_merge_approvals_required = Set(0))
        .await;
    for (index, (name, signed)) in [
        ("Carol <3", "Carol 3"),
        ("<Carol>", "Carol"),
        ("a\nb\tc\0d", "abcd"),
        ("<>", "alice"),
        (" < > ", "alice"),
        ("\u{7f}", "alice"),
        ("Zo\u{eb}, Jr.", "Zo\u{eb}, Jr."),
    ]
    .into_iter()
    .enumerate()
    {
        let mut caller = f.alice.user.clone();
        caller.display_name = name.into();
        // The save reads the user again.
        let quoted = name.replace('\0', "' || char(0) || '");
        f.sql(&format!(
            "UPDATE users SET display_name = '{quoted}' WHERE username = 'alice'"
        ))
        .await;
        let file = format!("{index}.md");
        let saved = f
            .save(&caller, edit(&base, &file, "x\n"), SaveTo::Commit)
            .await;
        let commit = f.commit(&hex_bytes(&saved.unwrap().commit_id)).await;
        assert_eq!(
            (commit.author.name.as_str(), commit.committer.name.as_str()),
            (signed, signed)
        );

        // A merge that rewrites the commit has the name too.
        let number = f
            .propose(&f.bob, edit(&base, &format!("{index}-bob.md"), "x\n"))
            .await;
        f.move_on(
            "main",
            50 + index as u8,
            &f.trunk().await,
            &[("README.md", name)],
        )
        .await;
        f.merge(number).await;
        let merged = f.commit(&f.trunk().await).await;
        assert_eq!(
            (merged.author.name.as_str(), merged.committer.name.as_str()),
            ("bob", signed)
        );
    }

    let f = Fixture::new().await;
    let mut owner = f.alice.user.clone();
    owner.display_name = "Alice <3".into();
    let path = ProjectPath::parse(PARENT).unwrap();
    wiki::set_up(&f.state, &owner, &path).await.unwrap();
    let change = f.show("", "").await.page.unwrap().last_change.unwrap();
    assert_eq!(change.author.name, "Alice 3");
}

#[tokio::test]
async fn an_edit_joins_only_a_proposal_to_its_bookmark() {
    let (f, base) = Edits::new().await;
    push_pack(
        &f.app,
        WIKI,
        Bytes::new(),
        vec![update("v2", None, Some(&base))],
    )
    .await;
    let other = PageEdit {
        bookmark: "v2".into(),
        ..edit(&base, "new.md", "new\n")
    };
    let number = f.propose(&f.bob, other.clone()).await;
    let head = f.head(number).await;
    // The version moved to another bookmark while the editor was open.
    let edited = edit(&base, "guide.md", "for main\n");
    let refused = f
        .save(&f.bob, edited.clone(), SaveTo::Proposal(number))
        .await;
    assert_eq!(refused, Err("other_bookmark"));
    assert_eq!(f.head(number).await, head);
    let edited = PageEdit {
        bookmark: "v2".into(),
        ..edited
    };
    f.save(&f.bob, edited, SaveTo::Proposal(number))
        .await
        .unwrap();
}

/// Closes proposal `#number` as bob.
async fn close(f: &Edits, number: i32) {
    let close = Some(json!({ "state": "closed" }));
    let (status, body) = f
        .wiki_rest(&f.bob, "PATCH", &format!("proposals/{number}"), close)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn a_retry_after_its_proposal_ended_saves_nothing_again() {
    for end in ["rebase", "squash", "closed"] {
        for joins in [false, true] {
            let what = format!("{end}, joins: {joins}");
            let (f, base) = Edits::new().await;
            f.configure(|row| row.trunk_merge_approvals_required = Set(0))
                .await;
            let to = if joins {
                SaveTo::Proposal(f.propose(&f.bob, edit(&base, "first.md", "first\n")).await)
            } else {
                SaveTo::Propose
            };
            let edited = edit(&base, "guide.md", "mine\n");
            let saved = f.save(&f.bob, edited.clone(), to.clone()).await.unwrap();
            let number = saved.proposal.unwrap();
            // Trunk moves on, so that a rebase makes other commits.
            f.move_on("main", 30, &base, &[("README.md", "moved\n"), FILES[1]])
                .await;
            if end == "closed" {
                close(&f, number).await;
            } else {
                let head = hex::encode(f.head(number).await);
                let body = json!({ "head_commit_id": head, "groups": 1, "strategy": end });
                let resource = format!("proposals/{number}/merge");
                let (status, body) = f.wiki_rest(&f.alice, "POST", &resource, Some(body)).await;
                assert_eq!(status, StatusCode::OK, "{body}");
                // The page changes again, so the text of the edit isn't on trunk any more.
                let trunk = f.trunk().await;
                f.move_on(
                    "main",
                    31,
                    &trunk,
                    &[("README.md", "moved\n"), ("guide.md", "later\n")],
                )
                .await;
            }
            let before = f.wiki_state().await;
            assert_eq!(
                f.save(&f.bob, edited.clone(), to.clone()).await,
                Ok(saved),
                "{what}"
            );
            assert_eq!(f.wiki_state().await, before, "{what}");
            assert_eq!(f.open().await.len(), 0, "{what}");
            // Someone else's edit with the same key is another one.
            if !joins {
                assert_ne!(f.propose(&f.alice, edited.clone()).await, number, "{what}");
            }
            if end != "closed" {
                let more = PageEdit {
                    text: "mine, and more\n".into(),
                    ..edited
                };
                let refused = f.save(&f.bob, more, SaveTo::Propose).await;
                assert_eq!(refused.is_err(), !joins, "{what}: {refused:?}");
            }
        }
    }
}

#[tokio::test]
async fn the_key_of_an_edit_is_for_its_file_and_its_user() {
    let (f, base) = Edits::new().await;
    let first = edit(&base, "guide.md", "mine\n");
    let saved = f
        .save(&f.alice, first.clone(), SaveTo::Commit)
        .await
        .unwrap();
    // Another user with the same edit didn't save it, and is told so.
    assert_eq!(
        f.save(&f.dave, first.clone(), SaveTo::Commit).await,
        Err("no_changes")
    );
    assert_eq!(
        f.save(&f.alice, first.clone(), SaveTo::Commit).await,
        Ok(saved.clone())
    );

    let second = PageEdit {
        file: "other.md".into(),
        ..first
    };
    let other = f.save(&f.alice, second, SaveTo::Commit).await.unwrap();
    let change = async |saved: &SavedPage| f.commit(&hex_bytes(&saved.commit_id)).await.change_id;
    assert_ne!(change(&saved).await, change(&other).await);
}

#[tokio::test]
async fn an_edit_with_a_replaced_signing_key_is_refused() {
    let (f, base) = Edits::new().await;
    let number = f
        .propose(&f.alice, edit(&base, "first.md", "first\n"))
        .await;
    server_signing::ServerSigner::from_seed([5; 32])
        .make_current(&f.state.db, false)
        .await
        .unwrap();
    let before = f.wiki_state().await;
    for to in [SaveTo::Commit, SaveTo::Propose, SaveTo::Proposal(number)] {
        let refused = f.save(&f.alice, edit(&base, "guide.md", "x\n"), to).await;
        assert_eq!(refused, Err("internal"));
    }
    assert_eq!(f.wiki_state().await, before);
    assert_eq!(f.open().await.len(), 1);
}

#[tokio::test]
async fn who_loses_access_while_a_save_waits_saves_nothing() {
    for to in WAYS {
        let (f, base) = Edits::new().await;
        f.propose(&f.bob, edit(&base, "first.md", "first\n")).await;
        let before = f.wiki_state().await;
        let wiki = find_by_path(&f.state.db, WIKI).await.unwrap().unwrap();
        let guard = indexer::lock(&wiki.id).await;
        let save = f.save(&f.bob, edit(&base, "guide.md", "late\n"), to);
        tokio::pin!(save);
        // Bob may still read the project here, so the save gets to the lock.
        let waits = tokio::time::timeout(Duration::from_millis(300), &mut save).await;
        assert!(waits.is_err(), "{waits:?}");
        f.configure(|row| row.visibility = Set(ProjectVisibility::Private))
            .await;
        drop(guard);
        assert_eq!(save.await, Err("project_not_found"));
        assert_eq!(f.wiki_state().await, before);
        assert_eq!(f.open().await.len(), 1);
    }
}

#[tokio::test]
async fn a_bookmark_that_became_trunk_during_a_push_takes_only_what_trunk_takes() {
    let (f, base) = Edits::new().await;
    let mut objects = Objects::new();
    let docs = commit_nested(
        &mut objects,
        39,
        &[&base],
        &[FILES[0], FILES[1], ("docs.md", "docs\n")],
    );
    push_pack(
        &f.app,
        WIKI,
        objects.finish(),
        vec![update("docs", None, Some(&docs))],
    )
    .await;
    let wiki = find_by_path(&f.state.db, WIKI).await.unwrap().unwrap();
    let path = ProjectPath::parse(WIKI).unwrap();
    // Both have loaded the project before.
    let loaded = f.state.registry.get(&path).await.unwrap();
    let context = push_context(&f.state.db, &wiki.id, &f.bob).await.unwrap();
    let state = f.state.clone();
    let hook = move || {
        let state = state.clone();
        let moved: futures::future::BoxFuture<'static, ()> = Box::pin(async move {
            let path = ProjectPath::parse(WIKI).unwrap();
            let request = pb::UpdateProjectRequest {
                default_bookmark: Some("docs".into()),
                ..Default::default()
            };
            crate::server::projects::update(&state, &path, Ok(None), request)
                .await
                .unwrap();
        });
        moved
    };
    hooks::BEFORE_PUBLISH
        .lock()
        .insert(wiki.id.as_str().to_owned(), Box::new(hook));
    // Bob's proposal comes from `docs`, which he may push while it isn't trunk.
    let body = json!({ "title": "Docs", "source": { "bookmark": "docs" } });
    let (status, detail) = f.wiki_rest(&f.bob, "POST", "proposals", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{detail}");
    let number = i32::try_from(detail["proposal"]["number"].as_i64().unwrap()).unwrap();
    let head = f.head(number).await;
    let refused = f
        .save(
            &f.bob,
            edit(&base, "guide.md", "x\n"),
            SaveTo::Proposal(number),
        )
        .await;
    hooks::BEFORE_PUBLISH.lock().remove(wiki.id.as_str());
    assert_eq!(refused, Err("trunk_push_forbidden"));

    let mut objects = Objects::new();
    let commit = commit_nested(&mut objects, 40, &[&head], &[("README.md", "pushed\n")]);
    let request = push_request(
        objects.finish(),
        vec![update("docs", Some(&head), Some(&commit))],
    );
    let refused = push::push(&loaded, request, &context).await.unwrap_err();
    assert_eq!(refused.code, "trunk_push_forbidden");
    // The old trunk is a bookmark like any other now.
    let mut objects = Objects::new();
    let commit = commit_nested(&mut objects, 41, &[&base], &[("README.md", "pushed\n")]);
    let request = push_request(
        objects.finish(),
        vec![update("main", Some(&base), Some(&commit))],
    );
    assert!(
        push::push(&loaded, request, &context)
            .await
            .unwrap()
            .accepted
    );
}
