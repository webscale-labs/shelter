//! Commits the server signs ([`crate::server::server_signing`]): which rewritten commits a merge
//! signs, what the project's setting does with them, and replacing the key.

use std::path::Path;
use std::process::{Command, Stdio};

use bytes::Bytes;
use prost::Message as _;
use sea_orm::ActiveValue::Set;
use serde_json::{Value, json};
use shelter_proto::ObjectKind;
use shelter_proto::pb;
use ssh_key::PrivateKey;
use treat::axum::http::StatusCode;

use super::fixture::ProjectFixture;
use super::objects::{COMMIT_TIME, Objects, change, commit_body};
use super::signing::{key, public_line, sign};
use super::{TestStore, code, error_code, project_uri, push_request, send_as, update};
use crate::server::key_file;
use crate::server::project::Limits;
use crate::server::proposals::rows;
use crate::server::server_signing::{self, ServerSigner};
use crate::server::signing::{CommitSignature, KeyRing};
use crate::server::signing_keys;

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
        let t2 = objects.commit_files(2, &[&t1], "more trunk", &[("a.txt", "a\n"), ("t.txt", "t\n")]);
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
            let body = commit_body(&tree, &[&head], COMMIT_TIME, &headers, &format!("change {n}\n"));
            let body = match signer {
                Some(key) => sign(&body, key, "git"),
                None => body,
            };
            head = objects.raw(ObjectKind::Commit, &body);
        }
        self.f
            .push(
                objects,
                vec![update("main", None, Some(&t2)), update("feature", None, Some(&head))],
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
        let head = self.detail().await["proposal"]["head_commit_id"].clone();
        let body = json!({ "head_commit_id": head, "strategy": strategy });
        self.f
            .rest(&self.f.dave, "POST", "proposals/1/merge", &[], Some(body))
            .await
    }

    async fn payload(&self, commit_id: &str) -> Bytes {
        let project = self.f.project().await;
        project.refresh().await.unwrap();
        project
            .read_payload(None, ObjectKind::Commit, &hex::decode(commit_id).unwrap())
            .await
            .unwrap()
    }

    async fn signature(&self, commit_id: &str) -> CommitSignature {
        let keys = KeyRing::load(&self.f.state.db).await.unwrap();
        keys.verify_payload(&self.payload(commit_id).await)
    }
}

/// Checks the commit `payload` with the real `git verify-commit`, trusting `allowed_signers`.
fn git_verifies(payload: &[u8], commit_id: &str, allowed_signers: &str) -> bool {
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
    git(&["-c", "gpg.ssh.allowedSignersFile=allowed", "verify-commit", commit_id])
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
    assert_eq!(t.signature(landed).await, CommitSignature::Server);
    let commit = &result["proposal"]["commits"][0];
    assert_eq!(commit["commit_id"], landed);
    assert_eq!(commit["verified_signer"], Value::Null);
    assert_eq!(
        commit["server_signature"],
        json!({ "user": "dave", "original_signers": ["alice"] })
    );

    // Git accepts it with the published key, and without it doesn't.
    let payload = t.payload(landed).await;
    let allowed = server_signing::allowed_signers(&t.f.state.db).await.unwrap();
    assert!(git_verifies(&payload, landed, &allowed));
    let stranger = format!("shelter {}\n", public_line(&t.bob_key));
    assert!(!git_verifies(&payload, landed, &stranger));
}

#[tokio::test]
async fn a_merge_does_not_sign_unsigned_work() {
    let t = Fixture::new("alice/mixed").await;
    t.propose(&[Some(&t.alice_key), None, Some(&t.bob_key)], &[]).await;
    let (status, result) = t.merge("rebase").await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let commits = result["proposal"]["commits"].as_array().unwrap();
    assert_eq!(commits.len(), 3);
    assert_eq!(commits[0]["server_signature"]["original_signers"], json!(["alice"]));
    assert_eq!(commits[1]["signed"], false);
    assert_eq!(commits[1]["server_signature"], Value::Null);
    assert_eq!(commits[2]["server_signature"]["original_signers"], json!(["bob"]));
}

#[tokio::test]
async fn a_squash_needs_every_change_signed() {
    let t = Fixture::new("alice/squash").await;
    t.propose(&[Some(&t.bob_key), Some(&t.alice_key)], &[]).await;
    t.rules(true, true).await;
    let (status, result) = t.merge("squash").await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(
        t.signature(result["new_target"].as_str().unwrap()).await,
        CommitSignature::Server
    );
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

#[tokio::test]
async fn a_partial_merge_leaves_the_rest_mergeable() {
    let t = Fixture::new("alice/partial").await;
    t.propose(&[Some(&t.alice_key), Some(&t.bob_key)], &[10]).await;
    t.rules(true, true).await;
    let (status, result) = t.merge("rebase").await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let rest = result["remaining"][0]["new_commit_id"].as_str().unwrap();
    assert_eq!(t.signature(rest).await, CommitSignature::Server);

    // Squashing with a new message rewrites the commit that the server had signed.
    let head = t.detail().await["proposal"]["head_commit_id"].clone();
    let body = json!({ "head_commit_id": head, "strategy": "squash", "message": "Reworded\n" });
    let (status, result) = t
        .f
        .rest(&t.f.dave, "POST", "proposals/1/merge", &[], Some(body))
        .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let landed = result["new_target"].as_str().unwrap();
    assert_ne!(landed, rest);
    assert_eq!(t.signature(landed).await, CommitSignature::Server);
    let commits = result["proposal"]["commits"].as_array().unwrap();
    assert_eq!(commits[1]["commit_id"], landed);
    assert_eq!(commits[1]["server_signature"]["original_signers"], json!(["bob"]));
}

#[tokio::test]
async fn user_keys_only_refuses_the_servers_signature() {
    let t = Fixture::new("alice/users").await;
    t.propose(&[Some(&t.alice_key), Some(&t.alice_key)], &[10]).await;
    t.rules(true, false).await;
    let (status, body) = t.merge("rebase").await;
    assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "signature_required"), "{body}");

    // Rewritten while the project accepted it, the rest no longer counts as signed.
    t.rules(true, true).await;
    let (status, result) = t.merge("rebase").await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let rest = result["remaining"][0]["new_commit_id"].as_str().unwrap();
    let trunk = result["new_target"].as_str().unwrap();
    t.rules(true, false).await;
    let (status, body) = t.merge("rebase").await;
    assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "not_mergeable"), "{body}");
    assert_eq!(
        body["details"]["groups"][0]["signatures"]["unverified_change_ids"],
        json!([change(11)])
    );

    // A push to trunk follows the same setting.
    let push = async || {
        let [old, new] = [trunk, rest].map(|id| Bytes::from(hex::decode(id).unwrap()));
        let request = push_request(Bytes::new(), vec![update("main", Some(&old), Some(&new))]);
        send_as(
            &t.f.app,
            "POST",
            &format!("{}/push", project_uri(t.f.path)),
            Some(&t.f.alice.bearer()),
            request.encode_to_vec(),
        )
        .await
    };
    let refused = push().await;
    assert_eq!(
        (refused.status, error_code(&refused.headers)),
        (StatusCode::CONFLICT, "unsigned_commits")
    );
    t.rules(true, true).await;
    let accepted = push().await;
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

#[tokio::test]
async fn a_preview_signs_and_records_nothing() {
    let t = Fixture::new("alice/preview").await;
    let head = t.propose(&[Some(&t.alice_key)], &[]).await;
    t.rules(true, true).await;
    let body = json!({ "head_commit_id": hex::encode(&head) });
    let (status, plan) = t
        .f
        .rest(
            &t.f.dave,
            "POST",
            "proposals/1/merge",
            &[("dry_run", "true")],
            Some(body),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{plan}");
    let planned = plan["new_target"].as_str().unwrap().to_owned();
    let project = rows::project_id(&*t.f.project().await);
    let recorded = server_signing::signatures(&t.f.state.db, &project, vec![planned])
        .await
        .unwrap();
    assert!(recorded.is_empty());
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
    assert_eq!(verify().await, CommitSignature::Server);

    // The current key can't be revoked by itself.
    assert!(server_signing::revoke_key(&state.db, &old.fingerprint()).await.is_err());
    let new = server_signing::rotate(dir.path(), &state.db, false).await.unwrap();
    assert_ne!(new.fingerprint(), old.fingerprint());
    assert_eq!(verify().await, CommitSignature::Server);
    let reopened = ServerSigner::open(dir.path(), &state.db).await.unwrap();
    assert_eq!(reopened.fingerprint(), new.fingerprint());

    server_signing::revoke_key(&state.db, &old.fingerprint()).await.unwrap();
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

#[tokio::test]
async fn a_server_that_runs_with_a_revoked_key_does_not_merge() {
    let t = Fixture::new("alice/revoked").await;
    t.propose(&[Some(&t.alice_key)], &[]).await;
    let dir = tempfile::tempdir().unwrap();
    server_signing::rotate(dir.path(), &t.f.state.db, true).await.unwrap();
    let (status, body) = t.merge("rebase").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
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
