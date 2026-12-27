//! The wiki version of a release ([`crate::server::release_pins`]): what publishing pins, also
//! after a failure or in a race, how a pin protects its bookmark, and who may change it.

use std::ops::Deref;
use std::sync::Arc;

use bytes::Bytes;
use prost::Message as _;
use sea_orm::{ActiveValue::Set, ConnectionTrait as _, EntityTrait as _};
use serde_json::{Value, json};
use shelter_proto::{ObjectKind, pb};
use treat::axum::http::StatusCode;
use treat::extract::{Extract, FromTreatRequest as _};
use treat::form::{ActionError, ActionResult, ValidatedForm};

use super::auth::signed_in_leah;
use super::fixture::ProjectFixture;
use super::objects::{COMMIT_TIME, Objects, change, commit_body};
use super::signing::{key, public_line, sign};
use super::subprojects::create_wiki;
use super::{
    TestStore, TestUser, code, create_project, error_code, force, project_row, project_uri,
    push_pack, push_request, rest, router, send_as, set_owner, update, user_with_token, view,
};
use crate::server::auth::SignedIn;
use crate::server::db;
use crate::server::entities::{project, release, release_subproject_pin};
use crate::server::enums::ProjectRole;
use crate::server::error::ApiError;
use crate::server::project::{Limits, Project};
use crate::server::projects::{self, find_by_path};
use crate::server::proposals::access::push_context;
use crate::server::proposals::{merge, rows};
use crate::server::release_pins::{WikiVersion, WikiVersionKind};
use crate::server::releases::{
    self, ReleaseForm, ReleaseWikiForm,
    hooks::{self, Step},
};
use crate::server::storage::{ProjectPath, next_op};
use crate::server::{prune, push, signing_keys};

const PARENT: &str = "nea/shelter";
const WIKI: &str = "nea/shelter+wiki";

/// A project that alice owns, with one commit, and its wiki. bob has no role, and `dave` is a
/// server admin.
struct Fixture {
    f: ProjectFixture,
    /// The path of the wiki.
    wiki: String,
    maintainer: TestUser,
    contributor: TestUser,
    pages: Pages,
    /// The uploaded pack of [`Fixture::pages`], which each push names.
    pack: String,
}

/// Commits of the wiki, which is empty until a test pushes one.
struct Pages {
    first: Bytes,
    /// On `first`.
    second: Bytes,
    /// On `first`, beside `second`.
    side: Bytes,
    /// On `first`, with a conflict.
    conflicted: Bytes,
}

impl Deref for Fixture {
    type Target = ProjectFixture;

    fn deref(&self) -> &ProjectFixture {
        &self.f
    }
}

type Refused = (StatusCode, String, String);

impl Fixture {
    /// The project without a wiki. The hooks of publishing and merging are per path, so a test
    /// that uses them needs a path of its own.
    async fn without_wiki(path: &'static str) -> Self {
        let f = ProjectFixture::new(path).await;
        let maintainer = user_with_token(&f.state, "maintainer", false).await;
        let contributor = user_with_token(&f.state, "contributor", false).await;
        f.collaborate(&maintainer, ProjectRole::Maintainer, false)
            .await;
        f.collaborate(&contributor, ProjectRole::Contributor, false)
            .await;
        f.configure(|row| {
            row.trunk_merge_role = Set(ProjectRole::Maintainer);
            row.trunk_merge_approvals_required = Set(0);
        })
        .await;
        let mut objects = Objects::new();
        let code = objects.commit_files(100, &[], "code", &[("main.rs", "fn main() {}\n")]);
        f.push(objects, vec![update("main", None, Some(&code))])
            .await;

        let (pages, _) = pages();
        Self {
            f,
            wiki: format!("{path}+wiki"),
            maintainer,
            contributor,
            pages,
            pack: String::new(),
        }
    }

    /// The project with an empty wiki.
    async fn empty() -> Self {
        let mut f = Self::without_wiki(PARENT).await;
        f.create_wiki().await;
        f
    }

    /// The project with a wiki whose trunk is at the first page.
    async fn new() -> Self {
        Self::at_path(PARENT).await
    }

    /// [`Fixture::new`] at `path`.
    async fn at_path(path: &'static str) -> Self {
        let mut f = Self::without_wiki(path).await;
        f.create_wiki().await;
        let first = f.pages.first.clone();
        f.pushes(&f.alice, vec![update("main", None, Some(&first))])
            .await;
        f
    }

    async fn create_wiki(&mut self) {
        create_wiki(&self.state, self.path).await;
        let (_, objects) = pages();
        let uri = format!("{}/packs", project_uri(&self.wiki));
        let (status, body) = super::call(&self.app, "POST", &uri, objects.finish()).await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        self.pack = pb::PackUploadResponse::decode(body).unwrap().pack_id;
    }

    async fn wiki_project(&self) -> Arc<Project> {
        let path = ProjectPath::parse(&self.wiki).unwrap();
        let project = self.state.registry.get(&path).await.unwrap();
        project.refresh().await.unwrap();
        project
    }

    /// The commit of the wiki's bookmark `name`, if there are both.
    async fn at(&self, name: &str) -> Option<Bytes> {
        find_by_path(&self.state.db, &self.wiki).await.unwrap()?;
        rows::view_target(
            &view(&self.app, &self.wiki).await,
            pb::RefKind::Bookmark,
            name,
        )
        .and_then(pb::RefTarget::as_normal)
        .cloned()
    }

    fn push_request(&self, bookmarks: Vec<pb::RefUpdate>) -> pb::PushRequest {
        pb::PushRequest {
            packs: vec![self.pack.clone()],
            bookmarks,
            client: "test".into(),
            ..Default::default()
        }
    }

    /// Pushes bookmarks of the wiki: the status, code, and message of a refusal.
    async fn try_push(
        &self,
        caller: &TestUser,
        bookmarks: Vec<pb::RefUpdate>,
    ) -> Result<(), Refused> {
        let reply = send_as(
            &self.app,
            "POST",
            &format!("{}/push", project_uri(&self.wiki)),
            Some(&caller.bearer()),
            self.push_request(bookmarks).encode_to_vec(),
        )
        .await;
        if reply.status != StatusCode::OK {
            let error = pb::Error::decode(reply.body).unwrap();
            assert_eq!(error.code, error_code(&reply.headers));
            return Err((reply.status, error.code, error.message));
        }
        let response = pb::PushResponse::decode(reply.body).unwrap();
        assert!(response.accepted, "{response:?}");
        Ok(())
    }

    #[track_caller]
    fn pushes(&self, caller: &TestUser, bookmarks: Vec<pb::RefUpdate>) -> impl Future<Output = ()> {
        async move {
            let name = &caller.username;
            let pushed = self.try_push(caller, bookmarks).await;
            assert!(pushed.is_ok(), "{name}: {pushed:?}");
        }
    }

    /// Asserts that the push fails with `code`; gives the message.
    async fn refuses(&self, caller: &TestUser, bookmark: pb::RefUpdate, code: &str) -> String {
        let name = bookmark.name.clone();
        let before = self.at(&name).await;
        let refused = self.try_push(caller, vec![bookmark]).await;
        let (_, found, message) = refused.expect_err("the push was accepted");
        assert_eq!(found, code, "{}: {message}", caller.username);
        assert_eq!(self.at(&name).await, before);
        message
    }

    async fn releases(
        &self,
        caller: &TestUser,
        method: &str,
        resource: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let body = (method != "GET").then_some(body);
        let reply = rest(&self.app, caller, method, self.path, resource, &[], body).await;
        (reply.status, reply.json())
    }

    /// Publishes `tag` as the maintainer, with the wiki version `wiki` unless it is null.
    async fn try_publish(&self, tag: &str, wiki: Value) -> (StatusCode, Value) {
        let mut body = json!({ "tag": tag, "title": tag, "publish": true });
        if !wiki.is_null() {
            body["wiki"] = wiki;
        }
        self.releases(&self.maintainer, "POST", "releases", body)
            .await
    }

    async fn publish(&self, tag: &str, wiki: Value) -> Value {
        let (status, release) = self.try_publish(tag, wiki).await;
        assert_eq!(status, StatusCode::CREATED, "{release}");
        assert_eq!(release["state"], "published");
        release
    }

    /// Asserts that publishing `tag` fails with `code` and leaves nothing behind.
    async fn refuses_release(&self, tag: &str, wiki: Value, code: &str) {
        let (status, body) = self.try_publish(tag, wiki.clone()).await;
        assert!(status.is_client_error(), "{wiki}: {body}");
        assert_eq!(super::code(&body), code, "{wiki}: {body}");
        assert_eq!(self.target(pb::RefKind::Tag, tag).await, None, "{wiki}");
        assert_eq!(self.at(tag).await, None, "{wiki}");
        let (status, _) = self.release(&self.maintainer, tag).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{wiki}");
    }

    async fn release(&self, caller: &TestUser, tag: &str) -> (StatusCode, Value) {
        self.releases(caller, "GET", &format!("releases/{tag}"), Value::Null)
            .await
    }

    /// Sets the wiki version of the published release `tag`.
    async fn try_set(&self, caller: &TestUser, tag: &str, wiki: Value) -> (StatusCode, Value) {
        let body = json!({ "wiki": wiki });
        self.releases(caller, "PATCH", &format!("releases/{tag}"), body)
            .await
    }

    async fn set(&self, tag: &str, wiki: Value) -> Value {
        let (status, release) = self.try_set(&self.maintainer, tag, wiki).await;
        assert_eq!(status, StatusCode::OK, "{release}");
        release
    }

    async fn pins(&self) -> Vec<release_subproject_pin::Model> {
        release_subproject_pin::Entity::find()
            .all(&self.state.db)
            .await
            .unwrap()
    }

    /// Opens a proposal in the wiki from its bookmark `from` to `to`; gives its number.
    async fn propose(&self, caller: &TestUser, from: &str, to: &str) -> i64 {
        let body = json!({ "title": "Docs", "source": { "bookmark": from }, "to_bookmark": to });
        let reply = rest(
            &self.app,
            caller,
            "POST",
            &self.wiki,
            "proposals",
            &[],
            Some(body),
        )
        .await;
        let detail = reply.json();
        assert_eq!(reply.status, StatusCode::CREATED, "{detail}");
        detail["proposal"]["number"].as_i64().unwrap()
    }

    /// Merges proposal `#number` of the wiki with the options `body`.
    async fn merge(&self, caller: &TestUser, number: i64, mut body: Value) -> (StatusCode, Value) {
        let resource = format!("proposals/{number}");
        let detail = rest(&self.app, caller, "GET", &self.wiki, &resource, &[], None)
            .await
            .json();
        body["head_commit_id"] = detail["proposal"]["head_commit_id"].clone();
        let resource = format!("{resource}/merge");
        let reply = rest(
            &self.app,
            caller,
            "POST",
            &self.wiki,
            &resource,
            &[],
            Some(body),
        )
        .await;
        (reply.status, reply.json())
    }

    async fn proposal_state(&self, number: i64) -> String {
        let resource = format!("proposals/{number}");
        let reply = rest(
            &self.app,
            &self.alice,
            "GET",
            &self.wiki,
            &resource,
            &[],
            None,
        )
        .await;
        reply.json()["proposal"]["state"]
            .as_str()
            .unwrap()
            .to_owned()
    }
}

fn pages() -> (Pages, Objects) {
    let mut objects = Objects::new();
    let first = objects.commit_files(1, &[], "first", &[("README.md", "# Wiki\n")]);
    let more = [("README.md", "# Wiki\n"), ("more.md", "more\n")];
    let second = objects.commit_files(2, &[&first], "second", &more);
    let beside = [("README.md", "# Wiki\n"), ("side.md", "side\n")];
    let side = objects.commit_files(3, &[&first], "side", &beside);
    let sides = ["base\n", "left\n", "right\n"].map(|text| {
        let blob = objects.raw(ObjectKind::File, text.as_bytes());
        objects.tree_entries(&[("100644", "README.md", &blob)])
    });
    let [base, left, right] = &sides;
    let tree = objects.tree_entries(&[
        ("40000", ".jjconflict-base-0", base),
        ("40000", ".jjconflict-side-0", left),
        ("40000", ".jjconflict-side-1", right),
    ]);
    let trees = [left, base, right].map(hex::encode).join(" ");
    let header = format!("jj:trees {trees}\n");
    let conflicted = objects.commit_with(4, &[&first], &tree, COMMIT_TIME, &header, "conflicted");
    let pages = Pages {
        first,
        second,
        side,
        conflicted,
    };
    (pages, objects)
}

fn bookmark(name: &str) -> Value {
    json!({ "kind": "bookmark", "name": name })
}

fn fixed(name: &str) -> Value {
    json!({ "kind": "change", "name": name })
}

fn own() -> Value {
    json!({ "kind": "tag" })
}

fn none() -> Value {
    json!({ "kind": "none" })
}

/// Asserts that `release` shows the wiki version `wiki` at `commit`.
#[track_caller]
fn assert_shows(release: &Value, wiki: Value, commit: &Bytes) {
    assert_eq!(release["wiki"], wiki, "{release}");
    assert_eq!(
        release["wikiCommit"]["commitId"],
        hex::encode(commit),
        "{release}"
    );
}

#[track_caller]
fn assert_shows_none(release: &Value) {
    assert_eq!(
        (&release["wiki"], &release["wikiCommit"]),
        (&Value::Null, &Value::Null)
    );
}

#[tokio::test]
async fn publishing_pins_a_bookmark_that_starts_at_the_wikis_trunk() {
    let f = Fixture::new().await;
    let Pages { first, second, .. } = &f.pages;
    let release = f.publish("v1", Value::Null).await;
    assert_shows(&release, bookmark("v1"), first);
    assert_eq!(f.at("v1").await.as_ref(), Some(first));

    // The next release starts where trunk is by then, and the first one stays.
    f.pushes(&f.alice, vec![update("main", Some(first), Some(second))])
        .await;
    assert_shows(&f.publish("v2", Value::Null).await, bookmark("v2"), second);

    // Publishing again changes nothing.
    let pins = f.pins().await;
    let (status, body) = f.try_publish("v1", bookmark("main")).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "release_exists")
    );
    assert_eq!(f.pins().await, pins);
    assert_eq!(f.at("v1").await.as_ref(), Some(first));

    // Every reader sees the versions, in the list too.
    let (_, list) = f.releases(&f.bob, "GET", "releases", Value::Null).await;
    assert_shows(&list["releases"][0], bookmark("v2"), second);
    assert_shows(&list["releases"][1], bookmark("v1"), first);

    // A correction of the docs shows in the release at once.
    f.pushes(
        &f.alice,
        vec![update("v1", Some(first), Some(&f.pages.side))],
    )
    .await;
    assert_shows(
        &f.release(&f.bob, "v1").await.1,
        bookmark("v1"),
        &f.pages.side,
    );
}

#[tokio::test]
async fn an_existing_bookmark_is_pinned_where_it_is() {
    let f = Fixture::new().await;
    f.pushes(&f.bob, vec![update("v1", None, Some(&f.pages.side))])
        .await;
    assert_shows(
        &f.publish("v1", Value::Null).await,
        bookmark("v1"),
        &f.pages.side,
    );
    assert_eq!(f.at("v1").await.as_ref(), Some(&f.pages.side));
    assert_eq!(f.at("main").await.as_ref(), Some(&f.pages.first));
}

#[tokio::test]
async fn a_draft_keeps_its_choice_until_it_is_published() {
    let f = Fixture::new().await;
    let first = &f.pages.first;
    let draft = json!({ "tag": "v1", "title": "One", "wiki": bookmark("docs") });
    let (status, draft) = f.releases(&f.maintainer, "POST", "releases", draft).await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    assert_eq!(draft["wiki"], bookmark("docs"));
    assert_eq!(draft["wikiCommit"], Value::Null);
    assert!(f.pins().await.is_empty());

    // An edit of another field keeps it. It is checked only when it is published.
    let patch = |body| f.releases(&f.maintainer, "PATCH", "releases/v1", body);
    let (_, draft) = patch(json!({ "title": "First" })).await;
    assert_eq!(draft["wiki"], bookmark("docs"));
    let (status, body) = patch(json!({ "publish": true })).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::NOT_FOUND, "wiki_version_not_found")
    );
    f.pushes(&f.bob, vec![update("docs", None, Some(first))])
        .await;
    let (status, release) = patch(json!({ "publish": true })).await;
    assert_eq!(status, StatusCode::OK, "{release}");
    assert_shows(&release, bookmark("docs"), first);
    assert_eq!(f.at("v1").await, None);
}

#[tokio::test]
async fn publishing_succeeds_after_a_failure_at_any_step() {
    let f = Fixture::at_path("nea/stopped").await;
    let first = &f.pages.first;
    let stop = |at: Step| {
        let hook: hooks::After = Box::new(move |step| {
            Box::pin(async move {
                if step == at {
                    return Err(ApiError::internal("stopped"));
                }
                Ok(())
            })
        });
        hooks::AFTER.lock().insert(f.path.to_owned(), hook);
    };
    let mut published = 0;
    for at in [Step::Archive, Step::Tag, Step::Wiki, Step::Row] {
        for (kind, wiki) in [("own", own()), ("fixed", fixed("main"))] {
            for draft in [false, true] {
                let case = format!("{at:?}-{kind}-{draft}").to_lowercase();
                let (method, resource) = if draft {
                    let body = json!({ "tag": case, "title": case, "wiki": wiki });
                    let (status, _) = f.releases(&f.maintainer, "POST", "releases", body).await;
                    assert_eq!(status, StatusCode::CREATED);
                    ("PATCH", format!("releases/{case}"))
                } else {
                    ("POST", "releases".to_owned())
                };
                let body = json!({ "tag": case, "title": case, "wiki": wiki, "publish": true });
                let publish = || f.releases(&f.maintainer, method, &resource, body.clone());

                stop(at);
                let (status, _) = publish().await;
                hooks::AFTER.lock().remove(f.path);
                assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{case}");
                // Neither the release nor its pin exists without the other.
                let rows = release::Entity::find().all(&f.state.db).await.unwrap();
                let left = rows.iter().find(|row| row.tag == case);
                assert_eq!(
                    left.map(|row| row.published_at),
                    draft.then_some(None),
                    "{case}"
                );
                assert_eq!(f.pins().await.len(), published, "{case}");

                let (status, release) = publish().await;
                assert!(status.is_success(), "{case}: {release}");
                published += 1;
                assert_eq!(f.pins().await.len(), published, "{case}");
                let expected = match kind {
                    "own" => bookmark(&case),
                    _ => fixed(&change(1)),
                };
                assert_shows(&release, expected, first);
                assert!(f.target(pb::RefKind::Tag, &case).await.is_some(), "{case}");
            }
        }
    }

    // What the first try created stays where it is, also when trunk has moved on.
    stop(Step::Wiki);
    let (status, _) = f.try_publish("v1", own()).await;
    hooks::AFTER.lock().remove(f.path);
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    f.pushes(
        &f.alice,
        vec![update("main", Some(first), Some(&f.pages.second))],
    )
    .await;
    assert_shows(&f.publish("v1", own()).await, bookmark("v1"), first);
}

#[tokio::test]
async fn a_bookmark_that_changes_during_publishing_is_never_pinned_unseen() {
    let f = Fixture::at_path("nea/raced").await;
    let (first, side) = (&f.pages.first, &f.pages.side);
    for (tag, moved) in [("v1", None), ("v2", Some(side.clone()))] {
        // bob may still push the bookmark between its creation and the pin.
        let project = f.wiki_project().await;
        let pushes = update(tag, Some(first), moved.as_ref());
        let request = f.push_request(vec![pushes]);
        let context = push_context(&f.state.db, &rows::project_id(&project), &f.bob).await;
        let mut raced = Some((project, request, context.unwrap()));
        let hook: hooks::After = Box::new(move |step| {
            let raced = (step == Step::Wiki).then(|| raced.take()).flatten();
            Box::pin(async move {
                if let Some((project, request, context)) = raced {
                    let pushed = push::push(&project, request, &context).await?;
                    assert!(pushed.accepted, "{pushed:?}");
                }
                Ok(())
            })
        });
        hooks::AFTER.lock().insert(f.path.to_owned(), hook);
        let (status, body) = f.try_publish(tag, Value::Null).await;
        hooks::AFTER.lock().remove(f.path);
        assert_eq!(
            (status, code(&body)),
            (StatusCode::CONFLICT, "stale_state"),
            "{tag}: {body}"
        );
        assert_eq!(f.release(&f.alice, tag).await.0, StatusCode::NOT_FOUND);
        assert_eq!(f.at(tag).await, moved);

        // The second try creates or adopts it, and then it is protected.
        let expected = moved.as_ref().unwrap_or(first);
        assert_shows(&f.publish(tag, Value::Null).await, bookmark(tag), expected);
        f.refuses(&f.bob, update(tag, Some(expected), None), "bookmark_pinned")
            .await;
        let to = force(tag, &f.pages.second);
        f.refuses(&f.bob, to, "trunk_push_forbidden").await;
    }
}

/// The other side of the race: a push that looked for pins before a release set or dropped one
/// must look again.
#[tokio::test]
async fn a_push_checks_the_pins_there_are_when_it_is_published() {
    let f = Fixture::new().await;
    let (first, side) = (&f.pages.first, &f.pages.side);
    f.pushes(&f.bob, vec![update("v1", None, Some(first))])
        .await;
    let wiki = f.wiki_project().await;
    let project_id = rows::project_id(&wiki);
    let context = push_context(&f.state.db, &project_id, &f.bob)
        .await
        .unwrap();
    let storage = &wiki.storage;
    let unpinned = storage.pinned_bookmarks(wiki.id).await.unwrap();
    assert!(unpinned.is_empty());

    f.publish("v1", Value::Null).await;
    // Facts from before the release don't get a push past its pin.
    let request = f.push_request(vec![update("v1", Some(first), Some(side))]);
    let refused = push::push(&wiki, request, &context).await.unwrap_err();
    assert_eq!(refused.code, "trunk_push_forbidden");

    // Nor does an operation that was checked before, by another process, say.
    let publish = async |pinned| {
        let latest = storage.latest_op(wiki.id).await.unwrap().unwrap();
        let op = next_op(&latest, "raced".into(), "test".into());
        let published = storage
            .publish_op_under(wiki.id, &op, Some(pinned), None)
            .await
            .unwrap();
        let seq = storage.latest_seq(wiki.id).await.unwrap().unwrap();
        assert_eq!(seq, if published { op.seq } else { latest.seq });
        published
    };
    let pinned = storage.pinned_bookmarks(wiki.id).await.unwrap();
    assert_eq!(pinned["v1"], ["v1"]);
    assert!(!publish(&unpinned).await);
    assert!(publish(&pinned).await);
    f.set("v1", none()).await;
    assert!(!publish(&pinned).await);
    assert!(publish(&unpinned).await);
}

#[tokio::test]
async fn a_tag_that_cannot_be_a_bookmark_needs_a_choice() {
    let f = Fixture::new().await;
    let first = &f.pages.first;
    f.pushes(&f.bob, vec![update("v1", None, Some(first))])
        .await;
    // `pr-N` names proposals, and `v1` can't be a bookmark and a directory of bookmarks.
    for tag in ["pr-7", "pr-7/a", "v1/a"] {
        f.refuses_release(tag, Value::Null, "wiki_version_required")
            .await;
        f.refuses_release(tag, bookmark(tag), "wiki_version_required")
            .await;
    }
    assert_shows(
        &f.publish("pr-7", bookmark("main")).await,
        bookmark("main"),
        first,
    );
    assert_shows(
        &f.publish("pr-8", fixed("main")).await,
        fixed(&change(1)),
        first,
    );
    assert_shows_none(&f.publish("pr-9", none()).await);

    for (wiki, code) in [
        (bookmark("absent"), "wiki_version_not_found"),
        (fixed("absent"), "wiki_version_not_found"),
        (fixed("root()"), "bad_wiki_version"),
        (fixed("main |"), "bad_wiki_version"),
        (fixed("all()"), "bad_wiki_version"),
        (json!({ "kind": "bookmark" }), "bad_wiki_version"),
        (json!({ "kind": "change", "name": " " }), "bad_wiki_version"),
        (
            json!({ "kind": "none", "name": "main" }),
            "bad_wiki_version",
        ),
        (json!({ "kind": "page" }), "bad_json"),
    ] {
        f.refuses_release("v3", wiki, code).await;
    }
}

#[tokio::test]
async fn a_project_without_docs_publishes_without_a_version() {
    let mut f = Fixture::without_wiki(PARENT).await;
    assert_shows_none(&f.publish("v1", Value::Null).await);
    f.refuses_release("v2", bookmark("main"), "wiki_not_found")
        .await;
    let (status, body) = f.try_set(&f.maintainer, "v1", own()).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::NOT_FOUND, "wiki_not_found")
    );
    assert_shows_none(&f.set("v1", none()).await);

    // An empty wiki has nothing to show either, but it can't give what a maintainer asks for.
    f.create_wiki().await;
    assert_shows_none(&f.publish("v2", Value::Null).await);
    assert_shows_none(&f.publish("pr-3", Value::Null).await);
    f.refuses_release("v4", bookmark("main"), "wiki_version_not_found")
        .await;
    f.refuses_release("v4", bookmark("v4"), "wiki_version_required")
        .await;
    let (status, body) = f.try_set(&f.maintainer, "v1", own()).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "wiki_version_required")
    );
    assert!(view(&f.app, WIKI).await.bookmarks.is_empty());

    // A release never leaves docs out silently: here they are not on trunk.
    f.pushes(&f.bob, vec![update("docs", None, Some(&f.pages.side))])
        .await;
    f.refuses_release("v4", Value::Null, "wiki_version_required")
        .await;
    assert_shows(
        &f.publish("v4", bookmark("docs")).await,
        bookmark("docs"),
        &f.pages.side,
    );
}

#[tokio::test]
async fn a_release_never_starts_with_conflicted_docs() {
    let f = Fixture::empty().await;
    f.configure(|row| row.trunk_merge_no_conflicts = Set(false))
        .await;
    let Pages {
        first,
        side,
        conflicted,
        ..
    } = &f.pages;
    let updates = [("main", conflicted), ("docs", first), ("v3", conflicted)];
    let updates = updates.map(|(name, commit)| update(name, None, Some(commit)));
    f.pushes(&f.alice, updates.to_vec()).await;
    f.refuses_release("v1", Value::Null, "wiki_conflicted")
        .await;
    f.refuses_release("v1", fixed(&change(4)), "wiki_conflicted")
        .await;
    // An existing bookmark isn't adopted then.
    let (status, body) = f.try_publish("v3", Value::Null).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "wiki_conflicted")
    );

    // A bookmark that itself has several targets.
    let wiki = f.wiki_project().await;
    let latest = wiki.current_op();
    let mut op = next_op(&latest, "conflicted main".into(), "test".into());
    let bookmarks = &mut op.view.as_mut().unwrap().bookmarks;
    let main = bookmarks
        .iter_mut()
        .find(|found| found.name == "main")
        .unwrap();
    main.target = Some(pb::RefTarget {
        terms: vec![first.clone(), Bytes::new(), side.clone()],
    });
    assert!(wiki.storage.publish_op(wiki.id, &op).await.unwrap());
    f.refuses_release("v1", Value::Null, "wiki_conflicted")
        .await;
    f.refuses_release("v1", bookmark("main"), "wiki_conflicted")
        .await;
    assert_shows(
        &f.publish("v1", bookmark("docs")).await,
        bookmark("docs"),
        first,
    );
}

#[tokio::test]
async fn a_pinned_bookmark_follows_the_rules_of_trunk() {
    let f = Fixture::new().await;
    let Pages {
        first,
        second,
        side,
        conflicted,
    } = &f.pages;
    f.publish("v1", Value::Null).await;

    // Only a project admin pushes to it, and only when the project lets admins push to trunk.
    for user in [&f.bob, &f.contributor, &f.maintainer] {
        let to = update("v1", Some(first), Some(second));
        let message = f.refuses(user, to, "trunk_push_forbidden").await;
        assert!(
            message.contains("the bookmark v1, pinned by the release v1,"),
            "{message}"
        );
        // Any other bookmark takes everyone's push, and so does one that another tag has.
        let other = format!("docs-{}", user.username);
        f.pushes(user, vec![update(&other, None, Some(second))])
            .await;
        f.pushes(user, vec![force(&other, side)]).await;
        f.pushes(user, vec![update(&other, Some(side), None)]).await;
    }
    f.pushes(&f.alice, vec![update("v1", Some(first), Some(second))])
        .await;
    f.pushes(&f.dave, vec![force("v1", first)]).await;
    f.configure(|row| row.trunk_moved_by_admin_push = Set(false))
        .await;
    f.refuses(
        &f.alice,
        update("v1", Some(first), Some(second)),
        "trunk_push_forbidden",
    )
    .await;
    f.configure(|row| row.trunk_moved_by_admin_push = Set(true))
        .await;

    // Conflicts.
    let to = update("v1", Some(first), Some(conflicted));
    let message = f.refuses(&f.alice, to.clone(), "trunk_rule").await;
    assert!(message.contains(&hex::encode(conflicted)), "{message}");
    f.configure(|row| row.trunk_merge_no_conflicts = Set(false))
        .await;
    f.pushes(&f.alice, vec![to]).await;
    f.pushes(&f.alice, vec![force("v1", first)]).await;

    // Nobody deletes it, however the push puts it.
    for user in [&f.bob, &f.maintainer, &f.alice, &f.dave] {
        let delete = update("v1", Some(first), None);
        let message = f.refuses(user, delete.clone(), "bookmark_pinned").await;
        assert!(message.contains("the release v1"), "{message}");
        let forced = pb::RefUpdate {
            force: true,
            ..delete.clone()
        };
        f.refuses(user, forced, "bookmark_pinned").await;
        let renamed = vec![delete, update("v1.0", None, Some(first))];
        let (_, code, _) = f.try_push(user, renamed).await.unwrap_err();
        assert_eq!(
            (code.as_str(), f.at("v1.0").await),
            ("bookmark_pinned", None)
        );
    }
}

#[tokio::test]
async fn a_pinned_bookmark_takes_only_signed_commits_when_trunk_does() {
    let f = Fixture::empty().await;
    let alice_key = key(1, "");
    signing_keys::add(&f.state.db, &f.alice, "", &public_line(&alice_key))
        .await
        .unwrap();
    let mut objects = Objects::new();
    let mut signed = |seed: u8, parents: &[&Bytes], files: &[(&str, &[u8])]| {
        let tree = objects.tree(files);
        let headers = format!("change-id {}\n", change(seed));
        let body = commit_body(&tree, parents, COMMIT_TIME, &headers, "docs\n");
        objects.raw(ObjectKind::Commit, &sign(&body, &alice_key, "git"))
    };
    let t1 = signed(20, &[], &[("a.md", b"a\n")]);
    let t2 = signed(21, &[&t1], &[("a.md", b"a\n"), ("b.md", b"b\n")]);
    let page = signed(22, &[&t1], &[("a.md", b"a\n"), ("c.md", b"c\n")]);
    let unsigned = objects.commit_files(23, &[&t1], "unsigned", &[("a.md", "b\n")]);
    let updates = [
        ("main", &t1),
        ("page", &page),
        ("unsigned", &unsigned),
        ("next", &t2),
    ];
    let updates = updates.map(|(name, commit)| update(name, None, Some(commit)));
    push_pack(&f.app, WIKI, objects.finish(), updates.to_vec()).await;
    f.publish("v1", Value::Null).await;
    f.configure(|row| row.trunk_merge_changes_signed = Set(true))
        .await;

    let to = |old: &Bytes, new: &Bytes| update("v1", Some(old), Some(new));
    let message = f
        .refuses(&f.alice, to(&t1, &unsigned), "unsigned_commits")
        .await;
    assert!(message.contains(&hex::encode(&unsigned)), "{message}");
    f.pushes(&f.alice, vec![update("main", Some(&t1), Some(&t2))])
        .await;

    // The merge rebases a signed change, and the server signs the result.
    let number = f.propose(&f.bob, "page", "main").await;
    let (status, body) = f.merge(&f.maintainer, number, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let main = f.at("main").await.unwrap();
    assert_ne!(main, page);
    f.configure(|row| row.trunk_merge_server_signed = Set(false))
        .await;
    let message = f
        .refuses(&f.alice, to(&t1, &main), "unsigned_commits")
        .await;
    assert!(message.contains(&hex::encode(&main)) && !message.contains(&hex::encode(&t2)));
    f.configure(|row| row.trunk_merge_server_signed = Set(true))
        .await;
    f.pushes(&f.alice, vec![to(&t1, &main)]).await;

    // Without the rule, unsigned commits land.
    f.configure(|row| row.trunk_merge_changes_signed = Set(false))
        .await;
    f.pushes(&f.alice, vec![force("v1", &unsigned)]).await;
}

#[tokio::test]
async fn a_proposal_changes_a_pinned_bookmark_through_the_usual_gates() {
    let f = Fixture::new().await;
    f.publish("v1", Value::Null).await;
    f.configure(|row| row.trunk_merge_approvals_required = Set(1))
        .await;
    f.pushes(&f.bob, vec![update("fix", None, Some(&f.pages.side))])
        .await;
    let number = f.propose(&f.bob, "fix", "v1").await;

    let blocked = async |user: &TestUser| {
        let (status, body) = f.merge(user, number, json!({})).await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::CONFLICT, "not_mergeable"),
            "{body}"
        );
        body["details"]["groups"][0].clone()
    };
    assert_eq!(blocked(&f.bob).await["role"]["satisfied"], false);
    assert_eq!(
        blocked(&f.maintainer).await["approvals"]["satisfied"],
        false
    );
    let resource = format!("proposals/{number}/reviews");
    let proposal = format!("proposals/{number}");
    let detail = rest(&f.app, &f.maintainer, "GET", WIKI, &proposal, &[], None).await;
    let head = detail.json()["proposal"]["head_commit_id"].clone();
    let approve = Some(json!({ "state": "approved", "head_commit_id": head }));
    let reply = rest(&f.app, &f.maintainer, "POST", WIKI, &resource, &[], approve).await;
    assert_eq!(reply.status, StatusCode::CREATED);
    assert_eq!(blocked(&f.contributor).await["role"]["satisfied"], false);
    let (status, body) = f.merge(&f.maintainer, number, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_shows(
        &f.release(&f.bob, "v1").await.1,
        bookmark("v1"),
        &f.pages.side,
    );
    assert_eq!(f.at("main").await.as_ref(), Some(&f.pages.first));
}

/// The bookmark that a merge lands from can be a pinned one: old docs that go into trunk.
#[tokio::test]
async fn a_merge_neither_deletes_nor_moves_the_pinned_bookmark_it_lands() {
    let f = Fixture::new().await;
    let Pages {
        first,
        second,
        side,
        ..
    } = &f.pages;
    let mut objects = Objects::new();
    let files = [
        ("README.md", "# Wiki\n"),
        ("side.md", "side\n"),
        ("last.md", "last\n"),
    ];
    let more = objects.commit_files(40, &[side], "more", &files[..2]);
    let last = objects.commit_files(5, &[&more], "last", &files);
    let updates = [("v1", &last), ("v2", side)];
    let updates = updates.map(|(name, commit)| update(name, None, Some(commit)));
    push_pack(
        &f.app,
        WIKI,
        {
            // `last` builds on commits of the other pack.
            let request = f.push_request(vec![update("side", None, Some(side))]);
            assert!(super::push(&f.app, WIKI, request).await.accepted);
            objects.finish()
        },
        updates.to_vec(),
    )
    .await;
    for tag in ["v1", "v2"] {
        f.publish(tag, Value::Null).await;
    }
    f.pushes(&f.alice, vec![update("main", Some(first), Some(second))])
        .await;

    // `v2` lands with a rebase, which would move an ordinary source to the rebased commit.
    let v2 = f.propose(&f.bob, "v2", "main").await;
    let (status, body) = f
        .merge(&f.alice, v2, json!({ "delete_bookmark": true }))
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "bookmark_pinned"),
        "{body}"
    );
    assert_eq!(f.proposal_state(v2).await, "open");
    assert_eq!(f.at("main").await.as_ref(), Some(second));
    let (status, body) = f.merge(&f.alice, v2, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_ne!(f.at("main").await.as_ref(), Some(second));
    assert_eq!(f.at("v2").await.as_ref(), Some(side));
    assert_eq!(f.proposal_state(v2).await, "merged");

    // A part of `v1` can't land, because the rest would be rebased in place.
    let v1 = f.propose(&f.bob, "v1", "main").await;
    let cut = format!("proposals/{v1}/cuts/{}", change(40));
    let reply = rest(&f.app, &f.bob, "PUT", WIKI, &cut, &[], Some(json!({}))).await;
    assert_eq!(reply.status, StatusCode::OK, "{:?}", reply.body);
    let squash = json!({ "groups": 1, "strategy": "squash" });
    let (status, body) = f.merge(&f.alice, v1, squash).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "bookmark_pinned"),
        "{body}"
    );
    assert_eq!(f.at("v1").await.as_ref(), Some(&last));

    // A merge of a set lands all of it, and leaves the bookmark too.
    let resource = format!("proposals/{v1}/merge-set");
    let head = json!({ "path": WIKI, "number": v1, "head_commit_id": hex::encode(&last) });
    let body = Some(json!({ "proposals": [head] }));
    let reply = rest(&f.app, &f.alice, "POST", WIKI, &resource, &[], body).await;
    assert_eq!(reply.status, StatusCode::OK, "{:?}", reply.body);
    assert_eq!(reply.json()["failed"], Value::Null, "{}", reply.json());
    assert_eq!(f.proposal_state(v1).await, "merged");
    assert_eq!(f.at("v1").await.as_ref(), Some(&last));
}

#[tokio::test]
async fn a_bookmark_pinned_during_a_merge_is_neither_deleted_nor_moved() {
    let f = Fixture::at_path("nea/merged").await;
    let Pages {
        first,
        second,
        side,
        ..
    } = &f.pages;
    f.publish("v1", none()).await;
    f.pushes(&f.alice, vec![update("main", Some(first), Some(second))])
        .await;
    f.pushes(&f.bob, vec![update("docs", None, Some(side))])
        .await;
    let number = f.propose(&f.bob, "docs", "main").await;
    for delete in [true, false] {
        f.set("v1", none()).await;
        // The merge has checked the bookmark, and is about to publish.
        let (app, token) = (f.app.clone(), f.maintainer.bearer());
        let uri = format!("/api/v1/projects/{}/releases/v1", f.path);
        let hook: merge::hooks::BeforePublish = Box::new(move || {
            let (app, token, uri) = (app.clone(), token.clone(), uri.clone());
            Box::pin(async move {
                let body = json!({ "wiki": bookmark("docs") }).to_string();
                let reply = send_as(&app, "PATCH", &uri, Some(&token), body).await;
                assert_eq!(reply.status, StatusCode::OK, "{:?}", reply.body);
            })
        });
        merge::hooks::BEFORE_PUBLISH
            .lock()
            .insert(f.wiki.clone(), hook);
        let options = json!({ "delete_bookmark": delete });
        let (status, body) = f.merge(&f.alice, number, options).await;
        merge::hooks::BEFORE_PUBLISH.lock().remove(&f.wiki);
        assert_eq!(
            (status, code(&body)),
            (StatusCode::CONFLICT, "bookmark_pinned"),
            "{body}"
        );
        assert_eq!(f.at("docs").await.as_ref(), Some(side), "{delete}");
        assert_eq!(f.at("main").await.as_ref(), Some(second), "{delete}");
        assert_eq!(f.proposal_state(number).await, "open");
    }
    // The next try sees the pin.
    let (status, body) = f.merge(&f.alice, number, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(f.at("docs").await.as_ref(), Some(side));
}

#[tokio::test]
async fn a_bookmark_stays_protected_until_its_last_pin_goes() {
    let f = Fixture::new().await;
    let (first, side) = (&f.pages.first, &f.pages.side);
    f.pushes(&f.bob, vec![update("docs", None, Some(first))])
        .await;
    f.publish("v1", bookmark("docs")).await;
    f.publish("v2", bookmark("docs")).await;
    let to = update("docs", Some(first), Some(side));
    let message = f.refuses(&f.bob, to.clone(), "trunk_push_forbidden").await;
    assert!(message.contains("the releases v1, v2"), "{message}");

    // One release moves on, then the other one drops its version.
    assert_shows(
        &f.set("v1", bookmark("main")).await,
        bookmark("main"),
        first,
    );
    f.refuses(&f.bob, to.clone(), "trunk_push_forbidden").await;
    f.refuses(
        &f.alice,
        update("docs", Some(first), None),
        "bookmark_pinned",
    )
    .await;
    assert_shows_none(&f.set("v2", none()).await);
    f.pushes(&f.bob, vec![to]).await;
    f.pushes(&f.bob, vec![update("docs", Some(side), None)])
        .await;

    // The wiki's trunk can be deleted by an admin, unless a release pins it.
    let delete = update("main", Some(first), None);
    f.refuses(&f.alice, delete.clone(), "bookmark_pinned").await;
    f.set("v1", none()).await;
    f.pushes(&f.alice, vec![delete]).await;
}

#[tokio::test]
async fn a_maintainer_sets_the_version_of_a_release_older_than_the_wiki() {
    let mut f = Fixture::without_wiki(PARENT).await;
    let old = f.publish("v0.1", Value::Null).await;
    f.create_wiki().await;
    let (first, side) = (f.pages.first.clone(), f.pages.side.clone());
    f.pushes(&f.alice, vec![update("main", None, Some(&first))])
        .await;
    assert_shows_none(&f.release(&f.bob, "v0.1").await.1);

    for user in [&f.bob, &f.contributor] {
        let (status, body) = f.try_set(user, "v0.1", own()).await;
        assert_eq!((status, code(&body)), (StatusCode::FORBIDDEN, "forbidden"));
    }
    assert!(f.pins().await.is_empty() && f.at("v0.1").await.is_none());

    let release = f.set("v0.1", own()).await;
    assert_shows(&release, bookmark("v0.1"), &first);
    f.refuses(&f.bob, force("v0.1", &side), "trunk_push_forbidden")
        .await;
    // Nothing else of it changed.
    let without = |release: &Value| {
        let mut release = release.clone();
        for field in ["wiki", "wikiCommit", "updatedAt"] {
            release.as_object_mut().unwrap().remove(field);
        }
        release
    };
    assert_eq!(without(&release), without(&old));

    for user in [&f.bob, &f.contributor] {
        let (status, _) = f.try_set(user, "v0.1", none()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    // The version is all that changes in a published release.
    for body in [
        json!({}),
        json!({ "publish": true }),
        json!({ "title": "Renamed", "wiki": none() }),
        json!({ "wiki": none(), "publish": true }),
    ] {
        let (status, refused) = f
            .releases(&f.maintainer, "PATCH", "releases/v0.1", body.clone())
            .await;
        assert_eq!(
            (status, code(&refused)),
            (StatusCode::CONFLICT, "release_published"),
            "{body}"
        );
    }
    // A refused version leaves the one there is.
    let (status, body) = f.try_set(&f.maintainer, "v0.1", bookmark("absent")).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::NOT_FOUND, "wiki_version_not_found")
    );
    assert_shows(&f.release(&f.bob, "v0.1").await.1, bookmark("v0.1"), &first);
}

#[tokio::test]
async fn a_fixed_change_keeps_its_commit_through_rewrites_and_prune() {
    let f = Fixture::new().await;
    let Pages {
        first,
        second,
        side,
        ..
    } = &f.pages;
    let updates = [("page", side), ("other", second)];
    let updates = updates.map(|(name, commit)| update(name, None, Some(commit)));
    f.pushes(&f.bob, updates.to_vec()).await;
    // A prefix of the change ID is enough.
    let release = f.publish("v1", fixed(&change(3)[..8])).await;
    assert_shows(&release, fixed(&change(3)), side);
    assert_eq!(f.at("v1").await, None);

    // The change gets another commit, and no bookmark has the old one any more. It isn't
    // protected, since readers don't follow it.
    let mut objects = Objects::new();
    let files = [("README.md", "# Wiki\n"), ("side.md", "rewritten\n")];
    let rewritten = objects.commit_files(3, &[first], "side", &files);
    let updates = vec![
        force("page", &rewritten),
        update("other", Some(second), None),
    ];
    push_pack(&f.app, WIKI, objects.finish(), updates).await;
    assert_shows(&f.release(&f.bob, "v1").await.1, fixed(&change(3)), side);

    let path = ProjectPath::parse(WIKI).unwrap();
    let report = prune::prune(f.store.storage.clone(), &path, false)
        .await
        .unwrap();
    assert!(report.op_seq.is_some());
    let wiki = f.wiki_project().await;
    let known = |id: &Bytes| wiki.has_object(ObjectKind::Commit, id);
    assert!(known(side) && known(&rewritten) && !known(second));
    assert_shows(&f.release(&f.bob, "v1").await.1, fixed(&change(3)), side);

    // Setting the version again keeps the commit, however a revision names the change.
    for name in [&change(3), &change(3)[..8], "page"] {
        assert_shows(&f.set("v1", fixed(name)).await, fixed(&change(3)), side);
    }
    // Only the ID of another commit of the change moves the release there, and back.
    let (new, old) = (hex::encode(&rewritten), hex::encode(side));
    for (name, commit) in [
        (new.clone(), &rewritten),
        (format!("commit_id({old})"), side),
        (new[..12].to_owned(), &rewritten),
        (change(3), &rewritten),
    ] {
        assert_shows(&f.set("v1", fixed(&name)).await, fixed(&change(3)), commit);
    }
    // A change that has no commit any more is still the one that the release shows.
    f.pushes(&f.bob, vec![update("page", Some(&rewritten), None)])
        .await;
    assert_shows(
        &f.set("v1", fixed(&change(3))).await,
        fixed(&change(3)),
        &rewritten,
    );
    let (status, body) = f.try_set(&f.maintainer, "v1", fixed(&change(3)[..8])).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::NOT_FOUND, "wiki_version_not_found")
    );
    // Another change is another version.
    assert_shows(&f.set("v1", fixed("main")).await, fixed(&change(1)), first);
}

/// One maintainer saves a fixed version unchanged while another one updates it.
#[tokio::test]
async fn an_unchanged_save_never_undoes_an_update() {
    let f = Fixture::at_path("nea/updated").await;
    let Pages { first, side, .. } = &f.pages;
    f.pushes(&f.bob, vec![update("page", None, Some(side))])
        .await;
    f.publish("v1", fixed("page")).await;
    let mut objects = Objects::new();
    let rewritten = objects.commit_files(3, &[first], "side", &[("side.md", "rewritten\n")]);
    push_pack(
        &f.app,
        &f.wiki,
        objects.finish(),
        vec![force("page", &rewritten)],
    )
    .await;

    let (app, token) = (f.app.clone(), f.maintainer.bearer());
    let uri = format!("/api/v1/projects/{}/releases/v1", f.path);
    let mut updated = json!({ "wiki": fixed(&hex::encode(&rewritten)) }).to_string();
    let hook: hooks::After = Box::new(move |step| {
        assert_eq!(step, Step::Wiki);
        // The update runs the hook too.
        let body = std::mem::take(&mut updated);
        let (app, token, uri) = (app.clone(), token.clone(), uri.clone());
        Box::pin(async move {
            if !body.is_empty() {
                let reply = send_as(&app, "PATCH", &uri, Some(&token), body).await;
                assert_eq!(reply.status, StatusCode::OK, "{:?}", reply.body);
            }
            Ok(())
        })
    });
    hooks::AFTER.lock().insert(f.path.to_owned(), hook);
    let (status, body) = f.try_set(&f.maintainer, "v1", fixed(&change(3))).await;
    hooks::AFTER.lock().remove(f.path);
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "stale_state"),
        "{body}"
    );
    assert_shows(
        &f.release(&f.bob, "v1").await.1,
        fixed(&change(3)),
        &rewritten,
    );
}

/// Anyone can push a bookmark with the name of a tag, and the release takes it. The answers say
/// whether the wiki's trunk has its commit.
#[tokio::test]
async fn releases_say_when_their_docs_are_not_in_trunk() {
    let f = Fixture::new().await;
    let Pages {
        first,
        second,
        side,
        ..
    } = &f.pages;
    f.pushes(&f.alice, vec![update("main", Some(first), Some(second))])
        .await;
    let updates = [("v1", side), ("v2", first), ("v3", second)];
    let updates = updates.map(|(name, commit)| update(name, None, Some(commit)));
    f.pushes(&f.bob, updates.to_vec()).await;
    let outside = |release: &Value| release["wikiUnreviewed"].as_bool().unwrap();
    for (tag, wiki, expected) in [
        ("v1", Value::Null, true),
        ("v2", Value::Null, false),
        ("v3", Value::Null, false),
        ("v4", Value::Null, false),
        ("v5", fixed(&hex::encode(side)), true),
        ("v6", fixed(&hex::encode(first)), false),
        ("v7", none(), false),
    ] {
        assert_eq!(outside(&f.publish(tag, wiki).await), expected, "{tag}");
        assert_eq!(outside(&f.release(&f.bob, tag).await.1), expected, "{tag}");
    }
    let (_, list) = f.releases(&f.bob, "GET", "releases", Value::Null).await;
    let listed: Vec<bool> = list["releases"]
        .as_array()
        .unwrap()
        .iter()
        .map(outside)
        .collect();
    assert_eq!(listed, [false, false, true, false, false, false, true]);

    // A review that lands the change in trunk ends it, as far as the commit stays the same.
    f.pushes(&f.alice, vec![update("v2", Some(first), Some(side))])
        .await;
    assert!(outside(&f.release(&f.bob, "v2").await.1));
    f.pushes(&f.alice, vec![force("main", side)]).await;
    for (tag, expected) in [("v1", false), ("v2", false), ("v3", true)] {
        assert_eq!(outside(&f.release(&f.bob, tag).await.1), expected, "{tag}");
    }
}

/// A merge into the bookmark of a release needs what one into trunk needs. What was pushed there
/// directly stays unreviewed, also below a later merge.
#[tokio::test]
async fn docs_that_a_proposal_merged_are_reviewed() {
    let f = Fixture::new().await;
    let Pages { first, side, .. } = &f.pages;
    assert_eq!(f.publish("v1", Value::Null).await["wikiUnreviewed"], false);
    let mut objects = Objects::new();
    let direct = objects.commit_files(11, &[side], "direct", &[("a.md", "direct\n")]);
    let above = objects.commit_files(12, &[&direct], "above", &[("a.md", "above\n")]);
    let fixes = [("fix", side), ("direct", &direct), ("above", &above)];
    let fixes = fixes.map(|(name, commit)| update(name, None, Some(commit)));
    push_pack(&f.app, WIKI, objects.finish(), fixes.to_vec()).await;
    let unreviewed = async || f.release(&f.bob, "v1").await.1["wikiUnreviewed"].clone();
    let merge = async |from: &str| {
        let number = f.propose(&f.bob, from, "v1").await;
        let (status, merged) = f.merge(&f.alice, number, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{merged}");
    };

    merge("fix").await;
    assert_eq!(f.at("v1").await.as_ref(), Some(side));
    assert_eq!(f.at("main").await.as_ref(), Some(first));
    assert_eq!(unreviewed().await, false);

    f.pushes(&f.alice, vec![update("v1", Some(side), Some(&direct))])
        .await;
    assert_eq!(unreviewed().await, true);
    merge("above").await;
    assert_eq!(f.at("v1").await.as_ref(), Some(&above));
    assert_eq!(unreviewed().await, true);
}

/// Another server process on the same data loaded both projects before another bookmark became
/// their trunk, and before someone without a role pushed to the former ones.
#[tokio::test]
async fn a_release_through_a_stale_project_starts_at_todays_trunks() {
    let f = Fixture::new().await;
    let Pages { first, side, .. } = &f.pages;
    let code = f.target(pb::RefKind::Bookmark, "main").await.unwrap();
    f.push(Objects::new(), vec![update("stable", None, Some(&code))])
        .await;
    f.pushes(&f.alice, vec![update("docs", None, Some(first))])
        .await;
    let other = f.store.state(Limits::default()).await;
    let wiki = ProjectPath::parse(WIKI).unwrap();
    for path in [&f.project_path(), &wiki] {
        other.registry.snapshot(path).await.unwrap();
    }

    f.set_trunk("stable").await;
    let request = pb::UpdateProjectRequest {
        default_bookmark: Some("docs".into()),
        ..Default::default()
    };
    projects::update(&f.state, &wiki, Ok(None), request)
        .await
        .unwrap();
    let mut objects = Objects::new();
    let evil = objects.commit_files(101, &[&code], "evil", &[("main.rs", "evil\n")]);
    let moved = vec![update("main", Some(&code), Some(&evil))];
    let pushed = f
        .push_as(&f.bob, push_request(objects.finish(), moved))
        .await;
    assert!(pushed.accepted, "{pushed:?}");
    let moved = [
        update("main", Some(first), Some(side)),
        update("v2", None, Some(side)),
    ];
    f.pushes(&f.bob, moved.to_vec()).await;

    let app = router(other);
    for (tag, docs, outside) in [("v1", first, false), ("v2", side, true)] {
        let body = json!({ "tag": tag, "title": tag, "publish": true });
        let reply = rest(
            &app,
            &f.maintainer,
            "POST",
            PARENT,
            "releases",
            &[],
            Some(body),
        )
        .await;
        let release = reply.json();
        assert_eq!(reply.status, StatusCode::CREATED, "{release}");
        assert_eq!(release["commit"]["commitId"], hex::encode(&code), "{tag}");
        assert_shows(&release, bookmark(tag), docs);
        assert_eq!(release["wikiUnreviewed"], outside, "{tag}");
    }
}

/// What the dialog of a published release and the release form show.
#[tokio::test]
async fn a_preview_shows_a_rewritten_change_and_unreviewed_docs() {
    let f = Fixture::new().await;
    let Pages { first, side, .. } = &f.pages;
    let updates = [("page", side), ("v2", side), ("v3", first)];
    let updates = updates.map(|(name, commit)| update(name, None, Some(commit)));
    f.pushes(&f.bob, updates.to_vec()).await;
    f.publish("v1", fixed("page")).await;
    let (state, _, context) = signed_in_leah(&f.store).await;
    let viewer = async || {
        Extract::for_test(
            SignedIn::from_treat_request(&context, &state)
                .await
                .unwrap(),
        )
    };
    let version = |kind, name: &str| WikiVersion {
        kind,
        name: Some(name.to_owned()).filter(|name| !name.is_empty()),
    };
    let preview = async |tag: &str, kind, name: &str| {
        let (viewer, wiki) = (viewer().await, version(kind, name));
        let shown = releases::preview_release_wiki(&state, viewer, PARENT.into(), tag.into(), wiki);
        shown.await.unwrap().unwrap()
    };

    for (tag, outside) in [("v2", true), ("v3", false), ("v4", false)] {
        let shown = preview(tag, WikiVersionKind::Tag, "").await;
        assert_eq!(
            (shown.creates, shown.unreviewed),
            (tag == "v4", outside),
            "{tag}"
        );
    }

    let same = preview("v1", WikiVersionKind::Change, &change(3)).await;
    assert!(same.unreviewed && same.rewritten.is_none());
    let mut objects = Objects::new();
    let rewritten = objects.commit_files(3, &[first], "side", &[("side.md", "rewritten\n")]);
    push_pack(
        &f.app,
        WIKI,
        objects.finish(),
        vec![force("page", &rewritten)],
    )
    .await;
    let (old, new) = (hex::encode(side), hex::encode(&rewritten));
    let current = format!("commit_id({new})");
    // At first `v2` still has the old commit, so the change has two.
    for updates in [Vec::new(), vec![update("v2", Some(side), None)]] {
        f.pushes(&f.bob, updates).await;
        for (name, commit) in [(change(3), &old), (current.clone(), &new)] {
            let shown = preview("v1", WikiVersionKind::Change, &name).await;
            assert_eq!(&shown.commit.commit_id, commit, "{name}");
            let both = shown.rewritten.unwrap();
            assert_eq!(
                (&both.pinned.commit_id, &both.current.commit_id),
                (&old, &new)
            );
        }
    }
    // A new release has nothing to keep.
    let shown = preview("v4", WikiVersionKind::Change, &change(3)).await;
    assert!(shown.commit.commit_id == new && shown.rewritten.is_none());

    for (name, commit) in [(change(3), side), (current, &rewritten)] {
        let form = ReleaseWikiForm {
            path: PARENT.into(),
            tag: "v1".into(),
            wiki: version(WikiVersionKind::Change, &name),
        };
        let form = ValidatedForm::validate(form, &state, &context)
            .await
            .unwrap();
        releases::save_release_wiki(&state, viewer().await, form)
            .await
            .unwrap();
        assert_shows(&f.release(&f.bob, "v1").await.1, fixed(&change(3)), commit);
    }
}

#[tokio::test]
async fn a_wiki_has_no_releases_of_its_own() {
    let f = Fixture::new().await;
    let (state, _, context) = signed_in_leah(&f.store).await;
    let viewer = async || {
        Extract::for_test(
            SignedIn::from_treat_request(&context, &state)
                .await
                .unwrap(),
        )
    };
    // The parent has a draft of the same tag.
    let tag = "v0";
    let draft = json!({ "tag": tag, "title": "Zero" });
    let (status, _) = f
        .releases(&f.maintainer, "POST", "releases", draft.clone())
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let wiki = find_by_path(&f.state.db, WIKI).await.unwrap().unwrap().id;

    let write = json!({ "tag": "v1", "title": "One", "publish": true });
    for caller in [&f.dave, &f.alice, &f.bob] {
        for (method, resource, body) in [
            ("POST", "releases", write.clone()),
            ("POST", "releases", draft.clone()),
            ("PATCH", "releases/v0", json!({ "publish": true })),
            ("PATCH", "releases/v0", json!({ "wiki": own() })),
            ("DELETE", "releases/v0", json!({})),
        ] {
            let body = (method != "DELETE").then_some(body);
            let reply = rest(&f.app, caller, method, WIKI, resource, &[], body).await;
            let answer = reply.json();
            let refused = (StatusCode::BAD_REQUEST, "no_releases");
            assert_eq!(
                (reply.status, code(&answer)),
                refused,
                "{method} {resource}"
            );
            assert!(
                answer["message"]
                    .as_str()
                    .unwrap()
                    .contains("Write one in nea/shelter.")
            );
        }
    }
    #[track_caller]
    fn assert_refused(refused: ActionResult<()>) {
        let Err(ActionError::Error(error)) = refused else {
            panic!("not refused: {refused:?}");
        };
        assert!(
            error.to_string().contains("no releases of its own"),
            "{error}"
        );
    }
    let form = ReleaseForm {
        path: WIKI.into(),
        draft: None,
        tag: "v1".into(),
        revision: String::new(),
        title: "One".into(),
        notes: String::new(),
        packages: Vec::new(),
        wiki: WikiVersion::default(),
        publish: false,
    };
    let form = ValidatedForm::validate(form, &state, &context)
        .await
        .unwrap();
    assert_refused(releases::save_release(&state, viewer().await, form).await);
    let form = ReleaseWikiForm {
        path: WIKI.into(),
        tag: tag.into(),
        wiki: WikiVersion::default(),
    };
    let form = ValidatedForm::validate(form, &state, &context)
        .await
        .unwrap();
    assert_refused(releases::save_release_wiki(&state, viewer().await, form).await);
    let deleted = releases::delete_release_draft(&state, viewer().await, WIKI.into(), tag.into());
    assert_eq!(deleted.await.unwrap_err().code, "no_releases");

    let written = release::Entity::find().all(&f.state.db).await.unwrap();
    assert!(written.iter().all(|release| release.project_id != wiki));
    assert!(view(&f.app, WIKI).await.tags.is_empty());
    let list = rest(&f.app, &f.alice, "GET", WIKI, "releases", &[], None).await;
    let empty = json!({ "releases": [], "more": false, "total": 0, "latest": null, "drafts": [], "canMaintain": false });
    assert_eq!((list.status, list.json()), (StatusCode::OK, empty));
    let missing = rest(&f.app, &f.alice, "GET", WIKI, "releases/v1", &[], None).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert_eq!(code(&missing.json()), "release_not_found");
}

#[tokio::test]
async fn pins_go_with_the_wiki_and_with_the_project() {
    let mut f = Fixture::new().await;
    f.publish("v1", Value::Null).await;
    f.publish("v2", fixed("main")).await;
    let draft = json!({ "tag": "v3", "title": "Three", "wiki": bookmark("main") });
    f.releases(&f.maintainer, "POST", "releases", draft).await;
    let delete = async |f: &Fixture, path: &str| super::delete_project(&f.state, path).await;

    delete(&f, WIKI).await;
    assert!(f.pins().await.is_empty());
    for tag in ["v1", "v2"] {
        assert_shows_none(&f.release(&f.bob, tag).await.1);
    }
    // The draft asks for docs that are gone.
    let publish = json!({ "publish": true });
    let (status, body) = f
        .releases(&f.maintainer, "PATCH", "releases/v3", publish.clone())
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::NOT_FOUND, "wiki_not_found")
    );

    // A new wiki starts without pins, although it has the same bookmarks.
    f.create_wiki().await;
    let first = f.pages.first.clone();
    let updates = ["main", "v1"].map(|name| update(name, None, Some(&first)));
    f.pushes(&f.alice, updates.to_vec()).await;
    assert_shows_none(&f.release(&f.bob, "v1").await.1);
    f.pushes(&f.bob, vec![update("v1", Some(&first), None)])
        .await;
    assert_shows(&f.set("v1", own()).await, bookmark("v1"), &first);
    let (_, release) = f
        .releases(&f.maintainer, "PATCH", "releases/v3", publish)
        .await;
    assert_shows(&release, bookmark("main"), &first);

    // A move of the project keeps them.
    let request = pb::UpdateProjectRequest {
        path: Some("nea/moved".into()),
        ..Default::default()
    };
    let bearer = f.dave.bearer();
    let body = request.encode_to_vec();
    let reply = send_as(&f.app, "PATCH", &project_uri(PARENT), Some(&bearer), body).await;
    assert_eq!(reply.status, StatusCode::OK);
    let reply = rest(&f.app, &f.bob, "GET", "nea/moved", "releases/v1", &[], None).await;
    assert_shows(&reply.json(), bookmark("v1"), &first);

    delete(&f, "nea/moved").await;
    assert!(f.pins().await.is_empty());
    assert!(
        project::Entity::find()
            .all(&f.state.db)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn a_database_from_before_pins_gets_them() {
    let f = Fixture::new().await;
    f.publish("v1", Value::Null).await;
    let draft = json!({ "tag": "v2", "title": "Two" });
    f.releases(&f.maintainer, "POST", "releases", draft).await;
    let before = "DROP TABLE release_subproject_pins; ALTER TABLE releases DROP COLUMN wiki;";
    f.state.db.execute_unprepared(before).await.unwrap();

    db::sync_schema(&f.state.db).await.unwrap();
    assert_shows_none(&f.release(&f.bob, "v1").await.1);
    let (_, draft) = f.release(&f.maintainer, "v2").await;
    assert_eq!(draft["wiki"]["kind"], "tag");
    assert_shows(&f.set("v1", own()).await, bookmark("v1"), &f.pages.first);
    let publish = json!({ "publish": true });
    let (_, release) = f
        .releases(&f.maintainer, "PATCH", "releases/v2", publish)
        .await;
    assert_shows(&release, bookmark("v2"), &f.pages.first);
    // The table has the foreign keys that delete a pin with its wiki.
    let wiki = project_row(&f.state, WIKI).await.id.unwrap();
    project::Entity::delete_by_id(wiki)
        .exec(&f.state.db)
        .await
        .unwrap();
    assert!(f.pins().await.is_empty());
}

#[tokio::test]
async fn the_forms_put_a_refused_version_at_its_field() {
    let store = TestStore::new().await;
    let (state, leah, context) = signed_in_leah(&store).await;
    let app = super::router(state.clone());
    create_project(&app, PARENT).await;
    set_owner(&state, PARENT, &leah).await;
    let mut objects = Objects::new();
    let commit = objects.commit_files(1, &[], "first", &[("a.txt", "a\n")]);
    let pack = objects.finish();
    let main = || vec![update("main", None, Some(&commit))];
    push_pack(&app, PARENT, pack.clone(), main()).await;
    let viewer = async || {
        Extract::for_test(
            SignedIn::from_treat_request(&context, &state)
                .await
                .unwrap(),
        )
    };
    let bookmarks = async || {
        releases::release_wiki_bookmarks(
            &state,
            super::guard(&context, &state).await,
            PARENT.into(),
        )
        .await
    };
    assert_eq!(bookmarks().await.unwrap(), None);
    create_wiki(&state, PARENT).await;
    push_pack(&app, WIKI, pack, main()).await;
    assert_eq!(bookmarks().await.unwrap(), Some(vec!["main".to_owned()]));

    let version = |kind, name: Option<&str>| WikiVersion {
        kind,
        name: name.map(str::to_owned),
    };
    let preview = async |tag: &str, wiki| {
        let viewer = viewer().await;
        releases::preview_release_wiki(&state, viewer, PARENT.into(), tag.into(), wiki).await
    };
    let shown = preview("v1", WikiVersion::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (shown.bookmark.as_deref(), shown.creates),
        (Some("v1"), true)
    );
    assert_eq!(shown.commit.commit_id, hex::encode(&commit));
    let refused = preview("pr-1", WikiVersion::default()).await.err().unwrap();
    assert_eq!(refused.code, "wiki_version_required");
    // The form shows a chosen bookmark before it has a tag.
    let chosen = WikiVersion {
        kind: WikiVersionKind::Bookmark,
        name: Some("main".into()),
    };
    let shown = preview("", chosen).await.unwrap().unwrap();
    assert_eq!(
        (shown.bookmark.as_deref(), shown.creates),
        (Some("main"), false)
    );
    // A preview writes nothing.
    assert_eq!(view(&app, WIKI).await.bookmarks.len(), 1);

    let save = async |tag: &str, wiki| {
        let form = ReleaseForm {
            path: PARENT.into(),
            draft: None,
            tag: tag.into(),
            revision: String::new(),
            title: "One".into(),
            notes: String::new(),
            packages: Vec::new(),
            wiki,
            publish: true,
        };
        let form = ValidatedForm::validate(form, &state, &context)
            .await
            .unwrap();
        releases::save_release(&state, viewer().await, form).await
    };
    let set = async |wiki| {
        let form = ReleaseWikiForm {
            path: PARENT.into(),
            tag: "pr-1".into(),
            wiki,
        };
        let form = ValidatedForm::validate(form, &state, &context)
            .await
            .unwrap();
        releases::save_release_wiki(&state, viewer().await, form).await
    };
    #[track_caller]
    fn assert_issue(refused: ActionResult<()>, code: &str) {
        let Err(ActionError::Issues(issues)) = refused else {
            panic!("no issue: {refused:?}");
        };
        let [issue] = issues.as_slice() else {
            panic!("{issues:?}");
        };
        assert_eq!(issue.code(), code);
        assert_eq!(
            issue.path(),
            treat::field!(ReleaseForm.wiki.name).segments()
        );
    }
    assert_issue(
        save("pr-1", WikiVersion::default()).await,
        "wiki_version_required",
    );
    let unnamed = version(WikiVersionKind::Bookmark, None);
    assert_issue(save("pr-1", unnamed).await, "bad_wiki_version");
    let Err(ActionError::Error(redirect)) =
        save("pr-1", version(WikiVersionKind::None, None)).await
    else {
        panic!("the release was refused");
    };
    assert_eq!(redirect.location(), Some("/nea/shelter/releases/pr-1"));
    assert_issue(set(WikiVersion::default()).await, "wiki_version_required");
    set(version(WikiVersionKind::Bookmark, Some("main")))
        .await
        .unwrap();
    let pins = release_subproject_pin::Entity::find()
        .all(&state.db)
        .await
        .unwrap();
    assert_eq!(pins[0].bookmark.as_deref(), Some("main"));
}
