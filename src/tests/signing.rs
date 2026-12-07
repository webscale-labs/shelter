//! SSH signing keys and commit signature verification ([`crate::server::signing`],
//! [`crate::server::signing_keys`]): signatures made the way Git and jj make them, the REST
//! key API, and the merge gate's need for verified signatures.

use chrono::Utc;
use jj_lib::backend::{ChangeId, CommitId, SecureSig};
use sea_orm::{ActiveModelTrait, ActiveValue::Set, ConnectionTrait as _};
use serde_json::{Value, json};
use ssh_key::private::{Ed25519Keypair, KeypairData};
use ssh_key::{HashAlg, LineEnding, PrivateKey};
use treat::axum::body::Body;
use treat::axum::http::StatusCode;
use treat::axum::response::Response;

use super::TestStore;
use crate::AppState;
use crate::server::entities::user;
use crate::server::enums::ProjectRole;
use crate::server::project::Limits;
use crate::server::proposals::stack::{self, GroupStatus, MergeSettings, Stack, StackCommit};
use crate::server::signing::{CommitSignature, KeyRing};
use crate::server::signing_keys;
use crate::server::typeid::UserId;

/// The Ed25519 key with the seed `[seed; 32]`, commented `comment`.
fn key(seed: u8, comment: &str) -> PrivateKey {
    let keypair = Ed25519Keypair::from_seed(&[seed; 32]);
    PrivateKey::new(KeypairData::from(keypair), comment).unwrap()
}

/// The OpenSSH public key line of `key`, with its comment.
fn public_line(key: &PrivateKey) -> String {
    key.public_key().to_openssh().unwrap()
}

/// A commit object without a signature.
fn unsigned_commit(message: &str) -> Vec<u8> {
    format!(
        "tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\n\
         author Alice <alice@example.com> 1700000000 +0100\n\
         committer Alice <alice@example.com> 1700000000 +0100\n\
         change-id zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz\n\
         \n\
         {message}\n"
    )
    .into_bytes()
}

/// `unsigned` with the armored signature `armor` as its `gpgsig` header, placed after the
/// other headers with continuation lines, as Git writes it.
fn with_gpgsig(unsigned: &[u8], armor: &str) -> Vec<u8> {
    let blank = unsigned
        .windows(2)
        .position(|pair| pair == b"\n\n")
        .unwrap()
        + 1;
    let header = format!(
        "gpgsig {}\n",
        armor.trim_end().lines().collect::<Vec<_>>().join("\n ")
    );
    let mut signed = unsigned[..blank].to_vec();
    signed.extend_from_slice(header.as_bytes());
    signed.extend_from_slice(&unsigned[blank..]);
    signed
}

/// `unsigned` signed with `key` in the sshsig namespace `namespace`, as `git -c gpg.format=ssh`
/// and jj's `ssh` backend sign: over the commit without the `gpgsig` header.
fn sign(unsigned: &[u8], key: &PrivateKey, namespace: &str) -> Vec<u8> {
    let armor = key
        .sign(namespace, HashAlg::Sha512, unsigned)
        .unwrap()
        .to_pem(LineEnding::LF)
        .unwrap();
    with_gpgsig(unsigned, &armor)
}

async fn insert_user(state: &AppState, name: &str) -> user::Model {
    user::ActiveModel {
        id: Set(UserId::new()),
        display_name: Set(name.to_owned()),
        username: Set(name.to_owned()),
        email: Set(format!("{name}@example.test")),
        bio: Set(String::new()),
        avatar_url: Set(None),
        is_admin: Set(false),
        created_at: Set(Utc::now()),
        ..Default::default()
    }
    .insert(&state.db)
    .await
    .unwrap()
}

async fn json_body(response: Response) -> Value {
    let bytes = http_body_util::BodyExt::collect(response.into_body())
        .await
        .unwrap()
        .to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

async fn rest_add(state: &AppState, caller: &user::Model, body: Value) -> Response {
    signing_keys::rest_add(state, caller, Body::from(body.to_string())).await
}

#[tokio::test]
async fn signatures_verify_only_with_registered_keys_of_active_users() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let alice = insert_user(&state, "alice").await;
    let registered = key(1, "alice@laptop");
    let stranger = key(2, "");
    let added = signing_keys::add(&state, &alice, "", &public_line(&registered))
        .await
        .unwrap();
    assert_eq!(added.title, "alice@laptop");
    assert_eq!(added.key_type, "ssh-ed25519");
    assert_eq!(
        added.fingerprint,
        registered.fingerprint(HashAlg::Sha256).to_string()
    );
    let keys = KeyRing::load(&state.db).await.unwrap();

    let unsigned = unsigned_commit("feat: signed");
    let signed = sign(&unsigned, &registered, "git");
    match keys.verify_payload(&signed) {
        CommitSignature::Verified {
            key_id,
            user_id,
            username,
        } => {
            assert_eq!(key_id.as_str(), added.id);
            assert_eq!(user_id, alice.id);
            assert_eq!(username, "alice");
        }
        other => panic!("expected a verified signature, got {other:?}"),
    }
    // The split that jj's `SecureSig` holds verifies the same way.
    let (data, sig) = shelter_proto::git::commit_signature(&signed)
        .unwrap()
        .unwrap();
    assert_eq!(data, unsigned);
    assert!(keys.verify(&data, &sig).is_verified());

    assert_eq!(keys.verify_payload(&unsigned), CommitSignature::Unsigned);
    assert_eq!(
        keys.verify_payload(&sign(&unsigned, &stranger, "git")),
        CommitSignature::Unverified
    );
    assert_eq!(
        keys.verify_payload(&sign(&unsigned, &registered, "file")),
        CommitSignature::Unverified
    );
    let tampered = String::from_utf8(signed.clone())
        .unwrap()
        .replace("feat: signed", "feat: forged")
        .into_bytes();
    assert_eq!(keys.verify_payload(&tampered), CommitSignature::Unverified);
    let pgp = with_gpgsig(
        &unsigned,
        "-----BEGIN PGP SIGNATURE-----\n\niQEzBAABCAAdFiEE\n=abcd\n-----END PGP SIGNATURE-----\n",
    );
    assert_eq!(keys.verify_payload(&pgp), CommitSignature::Unverified);
    let garbage = with_gpgsig(
        &unsigned,
        "-----BEGIN SSH SIGNATURE-----\nbm90IGEgc2lnbmF0dXJl\n-----END SSH SIGNATURE-----\n",
    );
    assert_eq!(keys.verify_payload(&garbage), CommitSignature::Unverified);

    // A ban (treat-auth's account mark) takes the user's keys out of the ring.
    store_ban(&state, &alice).await;
    let keys = KeyRing::load(&state.db).await.unwrap();
    assert_eq!(keys.verify_payload(&signed), CommitSignature::Unverified);
}

/// Marks `user` banned in treat-auth's account table.
async fn store_ban(state: &AppState, user: &user::Model) {
    state
        .db
        .execute_unprepared(&format!(
            "INSERT INTO treat_auth_accounts (user_id, email, session_version, email_verified, banned)
             VALUES ('{}', NULL, x'00', TRUE, TRUE)",
            user.id
        ))
        .await
        .unwrap();
}

#[tokio::test]
async fn rest_adds_lists_and_deletes_signing_keys() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let alice = insert_user(&state, "alice").await;
    let bob = insert_user(&state, "bob").await;
    let laptop = key(1, "alice@laptop");

    let response = rest_add(
        &state,
        &alice,
        json!({ "title": "Laptop", "public_key": public_line(&laptop) }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let created = json_body(response).await;
    assert_eq!(created["title"], "Laptop");
    assert_eq!(created["key_type"], "ssh-ed25519");
    assert_eq!(
        created["fingerprint"],
        laptop.fingerprint(HashAlg::Sha256).to_string()
    );
    assert!(created["created_at"].as_str().is_some());
    let id = created["id"].as_str().unwrap().to_owned();
    assert!(id.starts_with("signing_key_"));

    // A key belongs to one user, whoever registers it again.
    for caller in [&alice, &bob] {
        let response = rest_add(
            &state,
            caller,
            json!({ "title": "", "public_key": public_line(&laptop) }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(json_body(response).await["code"], "key_exists");
    }
    for bad in [
        "not a key",
        "ssh-ed25519 AAAA",
        format!("{}\n{}", public_line(&laptop), public_line(&key(3, ""))).as_str(),
    ] {
        let response = rest_add(&state, &alice, json!({ "public_key": bad })).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{bad:?}");
        assert_eq!(json_body(response).await["code"], "bad_key");
    }
    let response = rest_add(
        &state,
        &alice,
        json!({ "title": "x".repeat(101), "public_key": public_line(&key(4, "")) }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json_body(response).await["code"], "bad_title");

    // Without a comment or a title, the title is the algorithm.
    let response = rest_add(
        &state,
        &bob,
        json!({ "public_key": public_line(&key(5, "")) }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(json_body(response).await["title"], "ssh-ed25519");

    let listed = json_body(signing_keys::rest_list(&state, &alice).await).await;
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["id"], id.as_str());
    let listed = json_body(signing_keys::rest_list(&state, &bob).await).await;
    assert_eq!(listed.as_array().unwrap().len(), 1);

    // Only the owner deletes a key.
    let response = signing_keys::rest_delete(&state, &bob, &id).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(json_body(response).await["code"], "not_found");
    let response = signing_keys::rest_delete(&state, &alice, &id).await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let response = signing_keys::rest_delete(&state, &alice, &id).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let response = signing_keys::rest_delete(&state, &alice, "nonsense").await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let listed = json_body(signing_keys::rest_list(&state, &alice).await).await;
    assert_eq!(listed, json!([]));

    // A deleted key can be registered again, by anyone.
    let response = rest_add(&state, &bob, json!({ "public_key": public_line(&laptop) })).await;
    assert_eq!(response.status(), StatusCode::CREATED);
}

#[tokio::test]
async fn signature_gate_needs_verified_signatures() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let alice = insert_user(&state, "alice").await;
    let registered = key(1, "");
    signing_keys::add(&state, &alice, "", &public_line(&registered))
        .await
        .unwrap();
    let keys = KeyRing::load(&state.db).await.unwrap();

    // Commit 1 is signed by alice's key, commit 2 by a key nobody registered.
    let commit = |n: u8, signer: &PrivateKey| {
        let unsigned = unsigned_commit(&format!("change {n}"));
        let signed = sign(&unsigned, signer, "git");
        let (data, sig) = shelter_proto::git::commit_signature(&signed)
            .unwrap()
            .unwrap();
        StackCommit {
            commit_id: CommitId::new(vec![n; 20]),
            change_id: ChangeId::new(vec![n; 16]),
            parents: vec![CommitId::new(vec![n - 1; 20])],
            conflicted: false,
            signed: true,
            secure_sig: Some(SecureSig { data, sig }),
            verified_signer: None,
        }
    };
    let mut stack = Stack::new(
        CommitId::new(vec![0; 20]),
        CommitId::new(vec![2; 20]),
        vec![commit(1, &registered), commit(2, &key(9, ""))],
    );
    stack.verify_signatures(&keys);
    assert_eq!(stack.commits()[0].verified_signer.as_deref(), Some("alice"));
    assert_eq!(stack.commits()[1].verified_signer, None);

    let groups = stack.partition(&[ChangeId::new(vec![1; 16])]).groups;
    assert_eq!(groups.len(), 2);
    let status = GroupStatus {
        draft: false,
        approvals: 1,
        total_approvals: 1,
    };
    let settings = MergeSettings {
        role: ProjectRole::Maintainer,
        approvals_required: 1,
        checks_pass: false,
        no_conflicts: true,
        changes_signed: true,
    };
    let reports = stack::gates(
        &stack,
        &groups,
        &[status, status],
        &settings,
        Some(ProjectRole::Admin),
        &[None, None],
    );
    assert!(reports[0].signatures.satisfied && reports[0].mergeable);
    assert!(reports[0].signatures.unverified_change_ids.is_empty());
    assert!(!reports[1].signatures.satisfied && !reports[1].mergeable);
    assert_eq!(
        reports[1].signatures.unverified_change_ids,
        [ChangeId::new(vec![2; 16]).reverse_hex()]
    );
}
