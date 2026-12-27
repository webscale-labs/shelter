//! Commits the server signs ([`crate::server::server_signing`]): which rewritten commits a merge
//! signs, what the project's setting does with them, and replacing the key.

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use prost::Message as _;
use sea_orm::ActiveValue::Set;
use sea_orm::{
    ActiveModelTrait as _, ColumnTrait as _, ConnectionTrait as _, EntityTrait as _,
    ExprTrait as _, IntoActiveModel as _, PaginatorTrait as _, QueryFilter as _,
};
use serde_json::{Value, json};
use shelter_proto::ObjectKind;
use shelter_proto::pb;
use ssh_key::PrivateKey;
use treat::axum::http::StatusCode;

use super::fixture::ProjectFixture;
use super::objects::{COMMIT_TIME, Objects, change, commit_body, object_id};
use super::signing::{key, public_line, sign};
use super::{
    Reply, TestStore, TestUser, code, error_code, project_uri, push_request, send_as, update,
};
use crate::AppState;
use crate::server::entities::{server_signature, server_signing_key, signing_key, user};
use crate::server::project::Limits;
use crate::server::proposals::merge::hooks;
use crate::server::proposals::rows;
use crate::server::server_signing::{self, ServerSigner, Signed};
use crate::server::signing::{CommitSignature, KeyRing};
use crate::server::storage::ProjectPath;
use crate::server::typeid::ProjectId;
use crate::server::{compare, db, key_file, signing_keys};

/// A project of alice that merges without approvals, where alice and bob have signing keys.
struct Fixture {
    f: ProjectFixture,
    alice_key: PrivateKey,
    bob_key: PrivateKey,
}

impl Fixture {
    async fn new(path: &'static str) -> Self {
        let f = ProjectFixture::new(path).await;
        f.configure(|row| row.trunk_merge_approvals_required = Set(0))
            .await;
        let (alice_key, bob_key) = (key(1, ""), key(2, ""));
        for (user, key) in [(&f.alice, &alice_key), (&f.bob, &bob_key)] {
            signing_keys::add(&f.state.db, user, "", &public_line(key))
                .await
                .unwrap();
        }
        Self {
            f,
            alice_key,
            bob_key,
        }
    }

    async fn rules(&self, changes_signed: bool, server_signed: bool) {
        self.f
            .configure(|row| {
                row.trunk_merge_changes_signed = Set(changes_signed);
                row.trunk_merge_server_signed = Set(server_signed);
            })
            .await;
    }

    /// Pushes trunk and `feature`, whose change `10 + n` is signed by `signers[n]`, and proposes
    /// it as `#1` with cuts after the changes `cuts`. Trunk moved on since `feature` started, so
    /// a merge rewrites every change. Gives the head of `feature`.
    async fn propose(&self, signers: &[Option<&PrivateKey>], cuts: &[u8]) -> Bytes {
        let mut objects = Objects::new();
        let t1 = objects.commit_files(1, &[], "trunk", &[("a.txt", "a\n")]);
        let t2 = objects.commit_files(
            2,
            &[&t1],
            "more trunk",
            &[("a.txt", "a\n"), ("t.txt", "t\n")],
        );
        let mut files = vec![("a.txt".to_owned(), "a\n".to_owned())];
        let mut head = t1;
        for (n, signer) in (10u8..).zip(signers) {
            files.push((format!("f{n}.txt"), format!("{n}\n")));
            let tree: Vec<(&str, &[u8])> = files
                .iter()
                .map(|(name, content)| (name.as_str(), content.as_bytes()))
                .collect();
            let tree = objects.tree(&tree);
            let headers = format!("change-id {}\n", change(n));
            let body = commit_body(
                &tree,
                &[&head],
                COMMIT_TIME,
                &headers,
                &format!("change {n}\n"),
            );
            let body = match signer {
                Some(key) => sign(&body, key, "git"),
                None => body,
            };
            head = objects.raw(ObjectKind::Commit, &body);
        }
        self.f
            .push(
                objects,
                vec![
                    update("main", None, Some(&t2)),
                    update("feature", None, Some(&head)),
                ],
            )
            .await;
        let cuts: Vec<String> = cuts.iter().map(|seed| change(*seed)).collect();
        let body = json!({ "title": "Feature", "source": { "bookmark": "feature" }, "cuts": cuts });
        let (status, detail) = self
            .f
            .rest(&self.f.alice, "POST", "proposals", &[], Some(body))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{detail}");
        head
    }

    /// The proposal as dave, a server admin, sees it.
    async fn detail(&self) -> Value {
        let (status, detail) = self
            .f
            .rest(&self.f.dave, "GET", "proposals/1", &[], None)
            .await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        detail
    }

    /// Merges the next group of the proposal as dave.
    async fn merge(&self, strategy: &str) -> (StatusCode, Value) {
        self.merge_as(&self.f.dave, json!({ "strategy": strategy }), false)
            .await
    }

    /// Merges the next group as `caller` with `options`, or previews that.
    async fn merge_as(
        &self,
        caller: &TestUser,
        mut options: Value,
        dry_run: bool,
    ) -> (StatusCode, Value) {
        options["head_commit_id"] = self.detail().await["proposal"]["head_commit_id"].clone();
        let query: &[(&str, &str)] = if dry_run { &[("dry_run", "true")] } else { &[] };
        self.f
            .rest(caller, "POST", "proposals/1/merge", query, Some(options))
            .await
    }

    /// Pushes trunk from the commit `old` to `new` as alice, who owns the project.
    async fn push_trunk(&self, objects: Bytes, old: &str, new: &str) -> Reply {
        let [old, new] = [old, new].map(|id| Bytes::from(hex::decode(id).unwrap()));
        let request = push_request(objects, vec![update("main", Some(&old), Some(&new))]);
        send_as(
            &self.f.app,
            "POST",
            &format!("{}/push", project_uri(self.f.path)),
            Some(&self.f.alice.bearer()),
            request.encode_to_vec(),
        )
        .await
    }

    /// Merges a change of alice, which rebases the change 11 of bob that stays. Gives trunk and
    /// the rebased commit.
    async fn partial_merge(&self) -> (String, String) {
        self.propose(&[Some(&self.alice_key), Some(&self.bob_key)], &[10])
            .await;
        self.rules(true, true).await;
        let (status, result) = self.merge("rebase").await;
        assert_eq!(status, StatusCode::OK, "{result}");
        let id = |value: &Value| value.as_str().unwrap().to_owned();
        (
            id(&result["new_target"]),
            id(&result["remaining"][0]["new_commit_id"]),
        )
    }

    async fn payload(&self, commit_id: &str) -> Bytes {
        payload(&self.f.state, self.f.path, commit_id).await
    }

    async fn signature(&self, commit_id: &str) -> CommitSignature {
        signature(&self.f.state, self.f.path, commit_id).await
    }

    /// Whether the server signed the commit and that counts.
    async fn counts(&self, commit_id: &str) -> bool {
        matches!(self.signature(commit_id).await, CommitSignature::Server(_))
    }

    async fn ban(&self, user: &user::Model) {
        self.f.state.auth.ban(&user.id).await.unwrap();
    }

    async fn unban(&self, user: &user::Model) {
        self.f.state.auth.unban(&user.id).await.unwrap();
    }

    async fn remove_keys(&self, user: &user::Model) {
        signing_key::Entity::delete_many()
            .filter(signing_key::Column::UserId.eq(user.id.clone()))
            .exec(&self.f.state.db)
            .await
            .unwrap();
    }

    async fn add_key(&self, user: &user::Model, key: &PrivateKey) {
        signing_keys::add(&self.f.state.db, user, "", &public_line(key))
            .await
            .unwrap();
    }

    /// Records a commit that the server wrote for `user`, as for a web edit.
    async fn record_for(&self, project: &ProjectId, user: &user::Model, commit_id: &str) {
        let signed = Signed {
            commit_id: commit_id.to_owned(),
            originals: Vec::new(),
        };
        server_signing::record(&self.f.state.db, project, &user.id, &[signed])
            .await
            .unwrap();
    }
}

pub(super) async fn payload(state: &AppState, path: &str, commit_id: &str) -> Bytes {
    let path = ProjectPath::parse(path).unwrap();
    let project = state.registry.get(&path).await.unwrap();
    project.refresh().await.unwrap();
    project
        .read_payload(None, ObjectKind::Commit, &hex::decode(commit_id).unwrap())
        .await
        .unwrap()
}

/// The settled signature of a commit of the project at `path`.
pub(super) async fn signature(state: &AppState, path: &str, commit_id: &str) -> CommitSignature {
    let keys = KeyRing::load(&state.db).await.unwrap();
    let mut signature = keys.verify_payload(&payload(state, path, commit_id).await);
    let project = project_id(state, path).await;
    server_signing::settle(
        &state.db,
        &keys,
        &project,
        [(commit_id.to_owned(), &mut signature)],
    )
    .await
    .unwrap();
    signature
}

async fn project_id(state: &AppState, path: &str) -> ProjectId {
    let path = ProjectPath::parse(path).unwrap();
    rows::project_id(&*state.registry.get(&path).await.unwrap())
}

/// The key of the test server ([`TestStore::state`]), which signs like it.
fn server_key() -> PrivateKey {
    key(8, "")
}

/// Checks the commit `payload` with the real `git verify-commit`, trusting `allowed_signers`.
pub(super) fn git_verifies(payload: &[u8], commit_id: &str, allowed_signers: &str) -> bool {
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let mut command = Command::new("git");
        command
            .args(args)
            .current_dir(dir.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        command
    };
    assert!(git(&["init", "-q"]).status().unwrap().success());
    std::fs::write(dir.path().join("allowed"), allowed_signers).unwrap();
    std::fs::write(dir.path().join("commit"), payload).unwrap();
    let written = git(&["hash-object", "-t", "commit", "-w", "commit"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8(written.stdout).unwrap().trim(), commit_id);
    git(&[
        "-c",
        "gpg.ssh.allowedSignersFile=allowed",
        "verify-commit",
        commit_id,
    ])
    .stderr(Stdio::null())
    .status()
    .unwrap()
    .success()
}

#[tokio::test]
async fn a_rebase_signs_changes_that_were_signed() {
    let t = Fixture::new("alice/rebase").await;
    t.propose(&[Some(&t.alice_key)], &[]).await;
    t.rules(true, true).await;
    let (status, result) = t.merge("rebase").await;
    assert_eq!(status, StatusCode::OK, "{result}");

    let landed = result["new_target"].as_str().unwrap();
    assert_eq!(result["merged_groups"][0]["fast_forward"], false);
    assert!(t.counts(landed).await);
    let commit = &result["proposal"]["commits"][0];
    assert_eq!(commit["commit_id"], landed);
    assert_eq!(commit["verified_signer"], Value::Null);
    assert_eq!(
        commit["server_signature"],
        json!({ "user": "dave", "original_signers": ["alice"] })
    );

    // Git accepts it with the published key, and without it doesn't.
    let payload = t.payload(landed).await;
    let allowed = server_signing::allowed_signers(&t.f.state.db)
        .await
        .unwrap();
    assert!(git_verifies(&payload, landed, &allowed));
    let stranger = format!("shelter {}\n", public_line(&t.bob_key));
    assert!(!git_verifies(&payload, landed, &stranger));
}

#[tokio::test]
async fn a_merge_does_not_sign_unsigned_work() {
    let t = Fixture::new("alice/mixed").await;
    t.propose(&[Some(&t.alice_key), None, Some(&t.bob_key)], &[])
        .await;
    let (status, result) = t.merge("rebase").await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let commits = result["proposal"]["commits"].as_array().unwrap();
    assert_eq!(commits.len(), 3);
    assert_eq!(
        commits[0]["server_signature"]["original_signers"],
        json!(["alice"])
    );
    assert_eq!(commits[1]["signed"], false);
    assert_eq!(commits[1]["server_signature"], Value::Null);
    assert_eq!(
        commits[2]["server_signature"]["original_signers"],
        json!(["bob"])
    );
}

#[tokio::test]
async fn a_squash_needs_every_change_signed() {
    let t = Fixture::new("alice/squash").await;
    t.propose(&[Some(&t.bob_key), Some(&t.alice_key)], &[])
        .await;
    t.rules(true, true).await;
    let (status, result) = t.merge("squash").await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert!(t.counts(result["new_target"].as_str().unwrap()).await);
    assert_eq!(
        result["proposal"]["commits"][0]["server_signature"]["original_signers"],
        json!(["alice", "bob"])
    );

    let t = Fixture::new("alice/squash-mixed").await;
    t.propose(&[Some(&t.alice_key), None], &[]).await;
    let (status, result) = t.merge("squash").await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(
        t.signature(result["new_target"].as_str().unwrap()).await,
        CommitSignature::Unsigned
    );
}

/// A squash that rewrites its change wherever it sits.
fn reworded() -> Value {
    json!({ "strategy": "squash", "message": "Reworded\n" })
}

#[tokio::test]
async fn a_partial_merge_leaves_the_rest_mergeable() {
    let t = Fixture::new("alice/partial").await;
    t.propose(&[Some(&t.alice_key), Some(&t.bob_key)], &[10])
        .await;
    t.rules(true, true).await;
    let (status, result) = t.merge("rebase").await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let rest = result["remaining"][0]["new_commit_id"].as_str().unwrap();
    assert!(t.counts(rest).await);

    // Squashing with a new message rewrites the commit that the server had signed.
    let (status, result) = t.merge_as(&t.f.dave, reworded(), false).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let landed = result["new_target"].as_str().unwrap();
    assert_ne!(landed, rest);
    assert!(t.counts(landed).await);
    let commits = result["proposal"]["commits"].as_array().unwrap();
    assert_eq!(commits[1]["commit_id"], landed);
    assert_eq!(
        commits[1]["server_signature"]["original_signers"],
        json!(["bob"])
    );
}

#[tokio::test]
async fn user_keys_only_refuses_the_servers_signature() {
    let t = Fixture::new("alice/users").await;
    t.propose(&[Some(&t.alice_key), Some(&t.alice_key)], &[10])
        .await;
    t.rules(true, false).await;
    let gates = t.detail().await["groups"][0]["gates"].clone();
    assert_eq!(gates["signatures"]["needs_rebase"], true);
    assert_eq!(gates["mergeable"], false);
    for strategy in ["rebase", "squash"] {
        let (status, body) = t.merge(strategy).await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::CONFLICT, "not_mergeable"),
            "{body}"
        );
        assert!(body["message"].as_str().unwrap().contains("needs a rebase"));
    }

    // Rewritten while the project accepted it, the rest no longer counts as signed.
    t.rules(true, true).await;
    let (status, result) = t.merge("rebase").await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let rest = result["remaining"][0]["new_commit_id"].as_str().unwrap();
    let trunk = result["new_target"].as_str().unwrap();
    t.rules(true, false).await;
    let (status, body) = t.merge("rebase").await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "not_mergeable"),
        "{body}"
    );
    assert_eq!(
        body["details"]["groups"][0]["signatures"]["unverified_change_ids"],
        json!([change(11)])
    );

    // The views say who signed, but not that it is accepted.
    let commit = &t.detail().await["commits"][0];
    assert_eq!(commit["verified"], false, "{commit}");
    assert_eq!(commit["server_signature"]["user"], "dave");
    let signer = async || {
        compare::changes(&t.f.state, &t.f.project_path(), trunk, rest)
            .await
            .unwrap()
            .to_signer
    };
    assert_eq!(signer().await, None);

    // A push to trunk follows the same setting.
    let refused = t.push_trunk(Bytes::new(), trunk, rest).await;
    assert_eq!(
        (refused.status, error_code(&refused.headers)),
        (StatusCode::CONFLICT, "unsigned_commits")
    );
    t.rules(true, true).await;
    assert_eq!(t.detail().await["commits"][0]["verified"], true);
    assert_eq!(signer().await.as_deref(), Some("Shelter for dave"));
    let accepted = t.push_trunk(Bytes::new(), trunk, rest).await;
    assert_eq!(accepted.status, StatusCode::OK, "{:?}", accepted.body);
    assert!(pb::PushResponse::decode(accepted.body).unwrap().accepted);
}

#[tokio::test]
async fn a_banned_users_signature_is_not_renewed() {
    let t = Fixture::new("alice/banned").await;
    t.propose(&[Some(&t.bob_key)], &[]).await;
    t.f.state.auth.ban(&t.f.bob.id).await.unwrap();
    let (status, result) = t.merge("rebase").await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(
        t.signature(result["new_target"].as_str().unwrap()).await,
        CommitSignature::Unsigned
    );
}

/// Why the signature of a user stops counting.
#[derive(Clone, Copy, Debug)]
enum Withdrawn {
    Ban,
    Key,
}

#[tokio::test]
async fn a_signature_follows_the_one_it_replaced() {
    for how in [Withdrawn::Ban, Withdrawn::Key] {
        let t = Fixture::new("alice/withdrawn").await;
        let (trunk, rest) = t.partial_merge().await;
        assert_eq!(t.detail().await["commits"][0]["verified"], true);
        match how {
            Withdrawn::Ban => t.ban(&t.f.bob).await,
            Withdrawn::Key => t.remove_keys(&t.f.bob).await,
        }

        let refused = async || {
            let commit = &t.detail().await["commits"][0];
            assert_eq!(commit["commit_id"], rest, "{how:?}");
            assert_eq!(
                (&commit["signed"], &commit["verified"]),
                (&json!(true), &json!(false))
            );
            assert_eq!(commit["server_signature"], Value::Null, "{how:?}");
            for options in [json!({ "strategy": "rebase" }), reworded()] {
                for dry_run in [true, false] {
                    let (status, body) = t.merge_as(&t.f.dave, options.clone(), dry_run).await;
                    assert_eq!(
                        (status, code(&body)),
                        (StatusCode::CONFLICT, "not_mergeable"),
                        "{how:?} {body}"
                    );
                    assert_eq!(
                        body["details"]["groups"][0]["signatures"]["unverified_change_ids"],
                        json!([change(11)])
                    );
                }
            }
            let push = t.push_trunk(Bytes::new(), &trunk, &rest).await;
            assert_eq!(
                (push.status, error_code(&push.headers)),
                (StatusCode::CONFLICT, "unsigned_commits"),
                "{how:?}"
            );
        };
        refused().await;

        // It counts again once bob does. His key in someone else's hands is not his signature.
        match how {
            Withdrawn::Ban => {
                t.unban(&t.f.bob).await;
                let (status, result) = t.merge_as(&t.f.dave, reworded(), false).await;
                assert_eq!(status, StatusCode::OK, "{result}");
                let landed = &result["proposal"]["commits"][1];
                assert_eq!(
                    landed["server_signature"]["original_signers"],
                    json!(["bob"])
                );
            }
            Withdrawn::Key => {
                t.add_key(&t.f.carol, &t.bob_key).await;
                refused().await;
                t.remove_keys(&t.f.carol).await;
                t.add_key(&t.f.bob, &t.bob_key).await;
                assert_eq!(t.detail().await["commits"][0]["verified"], true);
                let push = t.push_trunk(Bytes::new(), &trunk, &rest).await;
                assert_eq!(push.status, StatusCode::OK, "{:?}", push.body);
            }
        }
    }
}

#[tokio::test]
async fn commits_on_trunk_stay_when_their_signer_goes() {
    let t = Fixture::new("alice/landed").await;
    t.propose(&[Some(&t.bob_key), Some(&t.alice_key)], &[10])
        .await;
    t.rules(true, true).await;
    let (status, result) = t.merge("rebase").await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let landed = result["new_target"].as_str().unwrap();
    t.ban(&t.f.bob).await;
    assert!(!t.counts(landed).await);
    let (status, result) = t.merge("rebase").await;
    assert_eq!(status, StatusCode::OK, "{result}");
}

/// Two merges by different users rewrite the change of a third.
#[tokio::test]
async fn re_signing_carries_the_original_signer_along() {
    let t = Fixture::new("alice/chain").await;
    t.propose(
        &[Some(&t.alice_key), Some(&t.alice_key), Some(&t.bob_key)],
        &[10, 11],
    )
    .await;
    t.rules(true, true).await;
    let (status, result) = t.merge("rebase").await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let trunk = result["new_target"].as_str().unwrap();

    // Trunk moves on, so the next merge rewrites the rest again.
    let mut objects = Objects::new();
    let tree = objects.tree(&[
        ("a.txt", b"a\n"),
        ("f10.txt", b"10\n"),
        ("t.txt", b"t\n"),
        ("z.txt", b"z\n"),
    ]);
    let parent = Bytes::from(hex::decode(trunk).unwrap());
    let headers = format!("change-id {}\n", change(3));
    let body = commit_body(&tree, &[&parent], COMMIT_TIME, &headers, "trunk moves on\n");
    let moved = objects.raw(ObjectKind::Commit, &sign(&body, &t.alice_key, "git"));
    let push = t
        .push_trunk(objects.finish(), trunk, &hex::encode(&moved))
        .await;
    assert_eq!(push.status, StatusCode::OK, "{:?}", push.body);
    let (status, result) = t.merge_as(&t.f.alice, json!({}), false).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let last = result["remaining"][0]["new_commit_id"].as_str().unwrap();

    // Bob goes by another name now, and someone else by his.
    let mut bob = t.f.bob.user.clone().into_active_model();
    bob.username = Set("robert".to_owned());
    bob.update(&t.f.state.db).await.unwrap();
    let mut other = super::insert_user(&t.f.state, "other", false)
        .await
        .into_active_model();
    other.username = Set("bob".to_owned());
    other.update(&t.f.state.db).await.unwrap();
    let commits = t.detail().await["commits"].clone();
    assert_eq!(commits[0]["commit_id"], last, "{commits}");
    assert_eq!(
        commits[0]["server_signature"],
        json!({ "user": "alice", "original_signers": ["robert"] })
    );

    // Only bob matters, not those who merged.
    t.ban(&t.f.dave).await;
    t.ban(&t.f.alice).await;
    assert!(t.counts(last).await);
    t.ban(&t.f.bob).await;
    assert!(!t.counts(last).await);
    t.unban(&t.f.bob).await;
    assert!(t.counts(last).await);
}

#[tokio::test]
async fn what_the_server_wrote_follows_who_it_was_for() {
    let t = Fixture::new("alice/web").await;
    let head = t
        .propose(&[Some(&t.alice_key), Some(&server_key())], &[])
        .await;
    let head = hex::encode(&head);
    t.rules(true, true).await;
    let project = project_id(&t.f.state, t.f.path).await;
    t.record_for(&project, &t.f.carol, &head).await;
    let commit = &t.detail().await["commits"][1];
    assert_eq!(commit["verified"], true, "{commit}");
    assert_eq!(
        commit["server_signature"],
        json!({ "user": "carol", "original_signers": [] })
    );

    t.ban(&t.f.carol).await;
    let (status, body) = t.merge("squash").await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "not_mergeable"),
        "{body}"
    );
    t.unban(&t.f.carol).await;
    let (status, result) = t.merge("squash").await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(
        result["proposal"]["commits"][0]["server_signature"],
        json!({ "user": "dave", "original_signers": ["Shelter for carol", "alice"] })
    );

    // A squash counts while all of its originals do, whoever merged it.
    let landed = result["new_target"].as_str().unwrap();
    t.ban(&t.f.dave).await;
    assert!(t.counts(landed).await);
    t.remove_keys(&t.f.alice).await;
    assert!(!t.counts(landed).await);
    t.add_key(&t.f.alice, &t.alice_key).await;
    assert!(t.counts(landed).await);
    t.ban(&t.f.carol).await;
    assert!(!t.counts(landed).await);
    t.unban(&t.f.carol).await;
    assert!(t.counts(landed).await);
    user::Entity::delete_by_id(t.f.carol.id.clone())
        .exec(&t.f.state.db)
        .await
        .unwrap();
    assert!(!t.counts(landed).await);
}

#[tokio::test]
async fn a_signature_counts_only_with_records_that_hold() {
    let t = Fixture::new("alice/records").await;
    let (trunk, rest) = t.partial_merge().await;
    let state = &t.f.state;
    let own = project_id(state, t.f.path).await;
    super::create_project(&t.f.app, "carol/other").await;
    let other = project_id(state, "carol/other").await;
    let names = async || t.detail().await["commits"][0]["server_signature"].clone();
    let own_names = json!({ "user": "dave", "original_signers": ["bob"] });

    // Every record must hold, and only the project's own names anyone.
    t.record_for(&other, &t.f.carol, &rest).await;
    assert_eq!(names().await, own_names);
    t.ban(&t.f.carol).await;
    assert_eq!(names().await, Value::Null);
    t.unban(&t.f.carol).await;
    assert_eq!(names().await, own_names);

    let of = |project: &ProjectId| {
        server_signature::Column::ProjectId
            .eq(project.clone())
            .and(server_signature::Column::CommitId.eq(rest.clone()))
    };
    // The first version recorded usernames, which prove nothing.
    let mut old = server_signature::Entity::find()
        .filter(of(&own))
        .one(&state.db)
        .await
        .unwrap()
        .unwrap()
        .into_active_model();
    old.original_signers = Set(json!(["bob"]));
    old.update(&state.db).await.unwrap();
    assert!(!t.counts(&rest).await);

    let forget = async |project: &ProjectId| {
        server_signature::Entity::delete_many()
            .filter(of(project))
            .exec(&state.db)
            .await
            .unwrap();
    };
    forget(&own).await;
    assert_eq!(
        names().await,
        json!({ "user": null, "original_signers": [] })
    );

    // Without any record, nobody knows whose work it is.
    forget(&other).await;
    let commit = t.detail().await["commits"][0].clone();
    assert_eq!(
        (&commit["signed"], &commit["verified"]),
        (&json!(true), &json!(false))
    );
    assert_eq!(commit["server_signature"], Value::Null);
    let (status, body) = t.merge("rebase").await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "not_mergeable"),
        "{body}"
    );
    let push = t.push_trunk(Bytes::new(), &trunk, &rest).await;
    assert_eq!(
        (push.status, error_code(&push.headers)),
        (StatusCode::CONFLICT, "unsigned_commits")
    );
}

const ELSEWHERE: &str = "carol/elsewhere";

/// Proposes `rest`, which [`Fixture::partial_merge`] left on `trunk`, in a new project at
/// [`ELSEWHERE`] with the same rules, whose trunk has moved on. Gives a merge of it by dave.
async fn propose_elsewhere(t: &Fixture, trunk: &str, rest: &str) {
    let (app, state) = (&t.f.app, &t.f.state);
    super::create_project(app, ELSEWHERE).await;
    super::set_owner(state, ELSEWHERE, &t.f.carol).await;
    let mut row = super::project_row(state, ELSEWHERE).await;
    row.trunk_merge_approvals_required = Set(0);
    row.update(&state.db).await.unwrap();

    let mut objects = Objects::new();
    let t1 = objects.commit_files(1, &[], "trunk", &[("a.txt", "a\n")]);
    objects.commit_files(
        2,
        &[&t1],
        "more trunk",
        &[("a.txt", "a\n"), ("t.txt", "t\n")],
    );
    let landed = [
        ("a.txt", &b"a\n"[..]),
        ("f10.txt", b"10\n"),
        ("t.txt", b"t\n"),
    ];
    objects.tree(&landed);
    objects.tree(&[&landed[..], &[("f11.txt", b"11\n")]].concat());
    let [landed, rest] = [trunk, rest].map(async |id| t.payload(id).await);
    let landed = objects.raw(ObjectKind::Commit, &landed.await);
    let rest = objects.raw(ObjectKind::Commit, &rest.await);
    let files = [
        ("a.txt", "a\n"),
        ("f10.txt", "10\n"),
        ("t.txt", "t\n"),
        ("z.txt", "z\n"),
    ];
    let moved = objects.commit_files(3, &[&landed], "trunk moves on", &files);
    let request = push_request(
        objects.finish(),
        vec![
            update("main", None, Some(&moved)),
            update("feature", None, Some(&rest)),
        ],
    );
    let uri = format!("{}/push", project_uri(ELSEWHERE));
    let push = send_as(
        app,
        "POST",
        &uri,
        Some(&t.f.carol.bearer()),
        request.encode_to_vec(),
    )
    .await;
    assert_eq!(push.status, StatusCode::OK, "{:?}", push.body);
    let rules = super::TrunkRules {
        admin_push: true,
        signed: true,
        no_conflicts: true,
    };
    super::set_trunk_rules(state, ELSEWHERE, rules).await;
    let body = json!({ "title": "Elsewhere", "source": { "bookmark": "feature" }, "cuts": [] });
    let (status, detail) = elsewhere(t, "POST", "proposals", body).await;
    assert_eq!(status, StatusCode::CREATED, "{detail}");
}

async fn elsewhere(t: &Fixture, method: &str, resource: &str, body: Value) -> (StatusCode, Value) {
    let (app, dave) = (&t.f.app, &t.f.dave);
    let body = (method != "GET").then_some(body);
    let reply = super::rest(app, dave, method, ELSEWHERE, resource, &[], body).await;
    (reply.status, reply.json())
}

#[tokio::test]
async fn a_signature_follows_its_signer_to_other_projects() {
    let t = Fixture::new("alice/source").await;
    let (trunk, rest) = t.partial_merge().await;
    propose_elsewhere(&t, &trunk, &rest).await;
    let merge = async || {
        let body = json!({ "head_commit_id": rest });
        elsewhere(&t, "POST", "proposals/1/merge", body).await
    };
    let nobody = |user: Value| json!({ "user": user, "original_signers": [] });

    // It counts, but the other project's names stay there, also after a merge signs it again.
    let (_, detail) = elsewhere(&t, "GET", "proposals/1", Value::Null).await;
    let commit = &detail["commits"][0];
    assert_eq!(commit["commit_id"], rest, "{detail}");
    assert_eq!(commit["verified"], true, "{commit}");
    assert_eq!(commit["server_signature"], nobody(Value::Null));
    t.ban(&t.f.bob).await;
    let (status, body) = merge().await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "not_mergeable"),
        "{body}"
    );
    t.unban(&t.f.bob).await;
    let (status, result) = merge().await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let landed = result["new_target"].as_str().unwrap();
    assert_ne!(landed, rest);
    let commit = &result["proposal"]["commits"][0];
    assert_eq!(commit["server_signature"], nobody(json!("dave")));

    t.ban(&t.f.bob).await;
    assert_eq!(
        signature(&t.f.state, ELSEWHERE, landed).await,
        CommitSignature::Unverified
    );
}

#[tokio::test]
async fn deleting_a_project_deletes_its_records() {
    let t = Fixture::new("alice/deleted").await;
    let (trunk, rest) = t.partial_merge().await;
    propose_elsewhere(&t, &trunk, &rest).await;
    t.f.delete().await;
    let (_, detail) = elsewhere(&t, "GET", "proposals/1", Value::Null).await;
    assert_eq!(detail["commits"][0]["verified"], false, "{detail}");
    assert_eq!(detail["proposal"]["next_group_mergeable"], false);
}

/// The server starts on a database of the first version, whose records had no index by commit and
/// named signers by username, and on one from before the project setting.
#[tokio::test]
async fn an_old_database_gets_the_index_and_the_default() {
    let t = Fixture::new("alice/old").await;
    let (_, rest) = t.partial_merge().await;
    let db = &t.f.state.db;
    db.execute_unprepared(
        "DROP INDEX \"idx-server_signatures-commit_id\";
         UPDATE server_signatures SET original_signers = '[\"bob\"]';
         ALTER TABLE projects DROP COLUMN trunk_merge_server_signed;",
    )
    .await
    .unwrap();
    db::sync_schema(db).await.unwrap();
    // Creating it again fails when it exists.
    let index = "CREATE INDEX \"idx-server_signatures-commit_id\" ON server_signatures (commit_id)";
    assert!(db.execute_unprepared(index).await.is_err());
    assert_eq!(t.signature(&rest).await, CommitSignature::Unverified);
    let row = super::project_row(&t.f.state, t.f.path).await;
    assert!(row.trunk_merge_server_signed.unwrap());
}

#[tokio::test]
async fn new_projects_accept_the_servers_signature() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    super::create_project(&super::router(state.clone()), "alice/new").await;
    let row = super::project_row(&state, "alice/new").await;
    assert!(row.trunk_merge_server_signed.unwrap());
}

#[tokio::test]
async fn a_preview_signs_and_records_nothing() {
    let t = Fixture::new("alice/preview").await;
    t.propose(&[Some(&t.alice_key)], &[]).await;
    t.rules(true, true).await;
    let started = chrono::Utc::now().timestamp();
    let (status, plan) = t.merge_as(&t.f.dave, json!({}), true).await;
    let ended = chrono::Utc::now().timestamp();
    assert_eq!(status, StatusCode::OK, "{plan}");
    assert_eq!(
        server_signature::Entity::find()
            .count(&t.f.state.db)
            .await
            .unwrap(),
        0
    );

    // The merge writes the same commit at its own time, signed. Without that signature, and at
    // the preview's time, it is the commit of the preview.
    let (status, result) = t.merge("rebase").await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let landed = t.payload(result["new_target"].as_str().unwrap()).await;
    let (unsigned, _) = shelter_proto::git::commit_signature(&landed)
        .unwrap()
        .unwrap();
    let unsigned = String::from_utf8(unsigned.to_vec()).unwrap();
    let committer = unsigned
        .lines()
        .find(|line| line.starts_with("committer "))
        .unwrap();
    let [zone, _, name] = committer
        .rsplitn(3, ' ')
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();
    let planned = plan["new_target"].as_str().unwrap();
    assert!((started..=ended).any(|time| {
        let payload = unsigned.replace(committer, &format!("{name} {time} {zone}"));
        hex::encode(object_id(ObjectKind::Commit, payload.as_bytes())) == planned
    }));
}

/// A crash after the operation publishes must not leave a signed commit without its record.
#[tokio::test]
async fn records_exist_before_the_merge_publishes() {
    let t = Fixture::new("alice/order").await;
    t.propose(&[Some(&t.alice_key)], &[]).await;
    let recorded = Arc::new(AtomicU64::new(0));
    let (db, seen) = (t.f.state.db.clone(), recorded.clone());
    hooks::BEFORE_PUBLISH.lock().insert(
        t.f.path.to_owned(),
        Box::new(move || {
            let (db, seen) = (db.clone(), seen.clone());
            Box::pin(async move {
                let count = server_signature::Entity::find().count(&db).await.unwrap();
                seen.store(count, Ordering::SeqCst);
            })
        }),
    );
    let (status, result) = t.merge("rebase").await;
    hooks::BEFORE_PUBLISH.lock().remove(t.f.path);
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(recorded.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn the_public_keys_have_an_endpoint() {
    let t = Fixture::new("alice/endpoint").await;
    let uri = "/api/v1/server-signing-keys";
    let anonymous = send_as(&t.f.app, "GET", uri, None, Bytes::new()).await;
    assert!(anonymous.status.is_redirection(), "{}", anonymous.status);
    let reply = send_as(
        &t.f.app,
        "GET",
        uri,
        Some(&t.f.carol.bearer()),
        Bytes::new(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let line = format!(
        "shelter namespaces=\"git\" {}\n",
        public_line(&server_key()).trim()
    );
    assert_eq!(reply.body, line);
}

#[tokio::test]
async fn replaced_keys_verify_until_they_are_revoked() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let dir = tempfile::tempdir().unwrap();
    let old = ServerSigner::open(dir.path(), &state.db).await.unwrap();
    let old_key = key_file::load_or_create(&dir.path().join("commit-signing.key"))
        .unwrap()
        .key;
    let signature = old.sign(b"data").unwrap();
    let verify = async || {
        KeyRing::load(&state.db)
            .await
            .unwrap()
            .verify(b"data", signature.as_bytes())
    };
    assert_eq!(verify().await, CommitSignature::ServerKey);

    // The current key can't be revoked by itself.
    assert!(
        server_signing::revoke_key(&state.db, &old.fingerprint())
            .await
            .is_err()
    );
    let rotated = server_signing::rotate(dir.path(), &state.db, false)
        .await
        .unwrap();
    assert_eq!(rotated.replaced, [old.fingerprint()]);
    let new = rotated.signer;
    assert_ne!(new.fingerprint(), old.fingerprint());
    assert_eq!(verify().await, CommitSignature::ServerKey);
    let reopened = ServerSigner::open(dir.path(), &state.db).await.unwrap();
    assert_eq!(reopened.fingerprint(), new.fingerprint());

    server_signing::revoke_key(&state.db, &old.fingerprint())
        .await
        .unwrap();
    assert_eq!(verify().await, CommitSignature::Unverified);
    let allowed = server_signing::allowed_signers(&state.db).await.unwrap();
    assert!(!allowed.contains(&public_line_of(&old_key)));

    // A restored copy of the retired key file is refused.
    write_key(dir.path(), &old_key);
    assert!(ServerSigner::open(dir.path(), &state.db).await.is_err());
}

fn public_line_of(seed: &[u8; 32]) -> String {
    let keypair = ssh_key::private::Ed25519Keypair::from_seed(seed);
    public_line(&PrivateKey::from(keypair))
}

fn write_key(dir: &Path, seed: &[u8; 32]) {
    std::fs::write(dir.join("commit-signing.key"), hex::encode(seed)).unwrap();
}

/// The fingerprints of the keys that are not retired.
async fn current_keys(state: &AppState) -> Vec<String> {
    server_signing_key::Entity::find()
        .filter(server_signing_key::Column::RetiredAt.is_null())
        .all(&state.db)
        .await
        .unwrap()
        .into_iter()
        .map(|key| key.fingerprint)
        .collect()
}

#[tokio::test]
async fn a_lost_key_can_be_revoked_by_itself() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let dir = tempfile::tempdir().unwrap();
    let lost = ServerSigner::open(dir.path(), &state.db)
        .await
        .unwrap()
        .fingerprint();
    std::fs::remove_file(dir.path().join("commit-signing.key")).unwrap();
    let new = ServerSigner::open(dir.path(), &state.db)
        .await
        .unwrap()
        .fingerprint();
    assert_eq!(current_keys(&state).await, [new.clone()]);
    server_signing::revoke_key(&state.db, &lost).await.unwrap();
    assert_eq!(current_keys(&state).await, [new]);
}

#[tokio::test]
async fn an_interrupted_rotate_does_not_leave_the_old_key_current() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let dir = tempfile::tempdir().unwrap();
    // The file is replaced, but not the rows, and nothing of them.
    let interrupt = async || {
        state
            .db
            .execute_unprepared(
                "CREATE TRIGGER fail BEFORE UPDATE ON server_signing_keys
                 BEGIN SELECT RAISE(ABORT, 'interrupted'); END",
            )
            .await
            .unwrap();
        assert!(
            server_signing::rotate(dir.path(), &state.db, true)
                .await
                .is_err()
        );
        state
            .db
            .execute_unprepared("DROP TRIGGER fail")
            .await
            .unwrap();
    };
    let trusted = async |fingerprint: &str| {
        let key = server_signing_key::Entity::find_by_id(fingerprint.to_owned())
            .one(&state.db)
            .await
            .unwrap();
        key.unwrap().revoked_at.is_none()
    };

    // Running it again finishes the revocation.
    let first = ServerSigner::open(dir.path(), &state.db)
        .await
        .unwrap()
        .fingerprint();
    interrupt().await;
    assert_eq!(current_keys(&state).await, [first.clone()]);
    let rotated = server_signing::rotate(dir.path(), &state.db, true)
        .await
        .unwrap();
    assert_eq!(rotated.replaced, [first.clone()]);
    assert!(!trusted(&first).await);

    // A server started in between retires the old key, which is then revoked by itself.
    let second = rotated.signer.fingerprint();
    interrupt().await;
    let third = ServerSigner::open(dir.path(), &state.db)
        .await
        .unwrap()
        .fingerprint();
    assert_eq!(current_keys(&state).await, [third.clone()]);
    assert!(trusted(&second).await);
    server_signing::revoke_key(&state.db, &second)
        .await
        .unwrap();
    assert!(!trusted(&second).await);
    assert!(trusted(&third).await);
}

#[tokio::test]
async fn revoking_needs_a_key_to_revoke() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    server_signing_key::Entity::delete_many()
        .exec(&state.db)
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    assert!(
        server_signing::rotate(dir.path(), &state.db, true)
            .await
            .is_err()
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    let rotated = server_signing::rotate(dir.path(), &state.db, false)
        .await
        .unwrap();
    assert!(rotated.replaced.is_empty());
}

#[tokio::test]
async fn a_rotate_never_takes_a_key_that_lay_around() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let dir = tempfile::tempdir().unwrap();
    let leftover = dir.path().join("commit-signing.key.new");
    std::fs::write(&leftover, hex::encode([5; 32])).unwrap();
    let rotated = server_signing::rotate(dir.path(), &state.db, false)
        .await
        .unwrap();
    assert_ne!(
        rotated.signer.fingerprint(),
        ServerSigner::from_seed([5; 32]).fingerprint()
    );
    assert!(!leftover.exists());
}

#[tokio::test]
async fn the_server_refuses_the_key_of_a_user() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let alice = super::insert_user(&state, "alice", false).await;
    signing_keys::add(&state.db, &alice, "", &public_line_of(&[5; 32]))
        .await
        .unwrap();
    let before = current_keys(&state).await;
    let dir = tempfile::tempdir().unwrap();
    write_key(dir.path(), &[5; 32]);
    assert!(ServerSigner::open(dir.path(), &state.db).await.is_err());
    assert_eq!(current_keys(&state).await, before);
    server_signing::rotate(dir.path(), &state.db, false)
        .await
        .unwrap();
    ServerSigner::open(dir.path(), &state.db).await.unwrap();
}

#[tokio::test]
async fn a_server_that_runs_with_a_replaced_key_does_not_merge() {
    for revoke in [false, true] {
        let t = Fixture::new("alice/replaced").await;
        t.propose(&[Some(&t.alice_key)], &[]).await;
        let dir = tempfile::tempdir().unwrap();
        server_signing::rotate(dir.path(), &t.f.state.db, revoke)
            .await
            .unwrap();
        for dry_run in [true, false] {
            let (status, body) = t.merge_as(&t.f.dave, json!({}), dry_run).await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        }
        let recorded = server_signature::Entity::find()
            .count(&t.f.state.db)
            .await
            .unwrap();
        assert_eq!(recorded, 0);
    }
}

#[tokio::test]
async fn nobody_registers_the_servers_key() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let alice = super::insert_user(&state, "alice", false).await;
    let error = signing_keys::add(&state.db, &alice, "", &public_line_of(&[8; 32]))
        .await
        .unwrap_err();
    assert_eq!(error.code, "key_exists");
}
