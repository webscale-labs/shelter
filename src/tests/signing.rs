//! SSH signing keys and commit signature verification ([`crate::server::signing`],
//! [`crate::server::signing_keys`]): signatures made the way Git and jj make them, the REST
//! key API, and the merge gate's need for verified signatures.

use ed25519_dalek::Signer as _;
use jj_lib::backend::{ChangeId, CommitId, SecureSig};
use serde_json::{Value, json};
use sha2::Digest as _;
use shelter_proto::http::SIGNING_KEY_NAMESPACE;
use ssh_key::private::{Ed25519Keypair, KeypairData};
use ssh_key::public::{KeyData, SkEd25519};
use ssh_key::{Algorithm, HashAlg, LineEnding, PrivateKey, PublicKey, Signature, SshSig};
use treat::RequestContext;
use treat::axum::body::Body;
use treat::axum::http::{StatusCode, header};
use treat::axum::response::Response;
use treat::extract::FromTreatRequest as _;

use super::objects::{COMMIT_TIME, change, commit_body, git_format};
use super::{TestStore, TestUser, body_bytes, insert_user, user_with_token};
use crate::AppState;
use crate::server::auth::ApiCaller;
use crate::server::enums::ProjectRole;
use crate::server::project::Limits;
use crate::server::projects::MergeRules;
use crate::server::proposals::stack::{self, DependencyGate, GroupStatus, Stack, StackCommit};
use crate::server::signing::{self, CommitSignature, KeyRing};
use crate::server::signing_keys;
use crate::server::typeid::ProjectId;

pub(super) fn key(seed: u8, comment: &str) -> PrivateKey {
    let keypair = Ed25519Keypair::from_seed(&[seed; 32]);
    PrivateKey::new(KeypairData::from(keypair), comment).unwrap()
}

pub(super) fn public_line(key: &PrivateKey) -> String {
    key.public_key().to_openssh().unwrap()
}

fn unsigned_commit(message: &str) -> Vec<u8> {
    let tree = git_format().empty_tree_id;
    let headers = format!("change-id {}\n", change(0));
    commit_body(&tree, &[], COMMIT_TIME, &headers, &format!("{message}\n"))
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
pub(super) fn sign(unsigned: &[u8], key: &PrivateKey, namespace: &str) -> Vec<u8> {
    let armor = key
        .sign(namespace, HashAlg::Sha512, unsigned)
        .unwrap()
        .to_pem(LineEnding::LF)
        .unwrap();
    with_gpgsig(unsigned, &armor)
}

async fn json_body(response: Response) -> Value {
    serde_json::from_slice(&body_bytes(response).await).unwrap()
}

/// The request of `caller` that adds a key with the JSON `body`.
async fn rest_add(state: &AppState, caller: &TestUser, body: Value) -> Response {
    let mut request = treat::axum::http::Request::new(());
    let headers = request.headers_mut();
    headers.insert(header::AUTHORIZATION, caller.bearer().parse().unwrap());
    request.extensions_mut().insert(state.auth.clone());
    let context = RequestContext::for_test(request);
    let caller = ApiCaller::from_treat_request(&context, state)
        .await
        .unwrap();
    signing_keys::rest_add(state, &caller, Body::from(body.to_string())).await
}

async fn challenge(state: &AppState, caller: &TestUser) -> String {
    let answer = json_body(signing_keys::rest_challenge(state, &caller.user)).await;
    answer["challenge"].as_str().unwrap().to_owned()
}

/// The body that adds `key` titled `title`, with a proof that `caller` holds it.
async fn proof(state: &AppState, caller: &TestUser, key: &PrivateKey, title: &str) -> Value {
    let challenge = challenge(state, caller).await;
    let signature = key
        .sign(SIGNING_KEY_NAMESPACE, HashAlg::Sha512, challenge.as_bytes())
        .unwrap()
        .to_pem(LineEnding::LF)
        .unwrap();
    json!({ "title": title, "challenge": challenge, "signature": signature })
}

#[tokio::test]
async fn signatures_verify_only_with_registered_keys_of_active_users() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let alice = insert_user(&state, "alice", false).await;
    let registered = key(1, "alice@laptop");
    let stranger = key(2, "");
    let added = signing_keys::add(&state.db, &alice, "", &public_line(&registered))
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
        CommitSignature::Verified(signer) => {
            assert_eq!(signer.key_id.as_str(), added.id);
            assert_eq!(signer.user_id, alice.id);
            assert_eq!(signer.username, "alice");
        }
        other => panic!("expected a verified signature, got {other:?}"),
    }
    // The split that jj's `SecureSig` holds verifies the same way.
    let (data, sig) = shelter_proto::git::commit_signature(&signed)
        .unwrap()
        .unwrap();
    assert_eq!(data, unsigned);
    assert_eq!(keys.verify(&data, &sig).signer(), Some("alice"));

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

    // A ban takes the user's keys out of the ring.
    state.auth.ban(&alice.id).await.unwrap();
    let keys = KeyRing::load(&state.db).await.unwrap();
    assert_eq!(keys.verify_payload(&signed), CommitSignature::Unverified);
}

#[tokio::test]
async fn rest_adds_lists_and_deletes_signing_keys() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let alice = user_with_token(&state, "alice", false).await;
    let bob = user_with_token(&state, "bob", false).await;
    let laptop = key(1, "alice@laptop");

    let body = proof(&state, &alice, &laptop, "Laptop").await;
    let response = rest_add(&state, &alice, body).await;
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
        let body = proof(&state, caller, &laptop, "").await;
        let response = rest_add(&state, caller, body).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(json_body(response).await["code"], "key_exists");
    }
    let body = proof(&state, &alice, &key(4, ""), &"x".repeat(101)).await;
    let response = rest_add(&state, &alice, body).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json_body(response).await["code"], "bad_title");

    // Without a title, it is the algorithm.
    let body = proof(&state, &bob, &key(5, "bob@desk"), " ").await;
    let response = rest_add(&state, &bob, body).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(json_body(response).await["title"], "ssh-ed25519");

    let listed = json_body(signing_keys::rest_list(&state, &alice.user).await).await;
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["id"], id.as_str());
    let listed = json_body(signing_keys::rest_list(&state, &bob.user).await).await;
    assert_eq!(listed.as_array().unwrap().len(), 1);

    // Only the owner deletes a key.
    for (caller, id, status) in [
        (&bob, id.as_str(), StatusCode::NOT_FOUND),
        (&alice, &id, StatusCode::NO_CONTENT),
        (&alice, &id, StatusCode::NOT_FOUND),
        (&alice, "nonsense", StatusCode::NOT_FOUND),
    ] {
        let response = signing_keys::rest_delete(&state, &caller.user, id).await;
        assert_eq!(response.status(), status);
    }
    let listed = json_body(signing_keys::rest_list(&state, &alice.user).await).await;
    assert_eq!(listed, json!([]));

    // A deleted key can be registered again, by anyone who holds it.
    let body = proof(&state, &bob, &laptop, "").await;
    let response = rest_add(&state, &bob, body).await;
    assert_eq!(response.status(), StatusCode::CREATED);
}

/// Nobody registers a key they can't sign with, and a proof serves only who got its challenge.
#[tokio::test]
async fn a_key_needs_a_proof_of_its_owner() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let alice = user_with_token(&state, "alice", false).await;
    let mallory = user_with_token(&state, "mallory", false).await;
    let laptop = key(1, "");
    let good = proof(&state, &alice, &laptop, "").await;
    let armor = |namespace: &str, text: &str| {
        let signature = laptop.sign(namespace, HashAlg::Sha512, text.as_bytes());
        signature.unwrap().to_pem(LineEnding::LF).unwrap()
    };
    let with = |field: &str, value: String| {
        let mut body = good.clone();
        body[field] = value.into();
        body
    };
    let text = good["challenge"].as_str().unwrap().to_owned();
    // The key of the signature replaced by another one's.
    let mut forged = SshSig::from_pem(good["signature"].as_str().unwrap()).unwrap();
    forged = SshSig::new(
        key(2, "").public_key().key_data().clone(),
        forged.namespace(),
        forged.hash_alg(),
        forged.signature().clone(),
    )
    .unwrap();
    let forged = forged.to_pem(LineEnding::LF).unwrap();
    let mut later = text.clone();
    later.replace_range(text.len() - 70..text.len() - 69, "9");
    for (caller, body) in [
        // Alice's proof doesn't bind her key to another account.
        (&mallory, good.clone()),
        (&alice, with("signature", public_line(&laptop))),
        (&alice, with("signature", String::new())),
        (&alice, with("signature", armor("git", &text))),
        (
            &alice,
            with("signature", armor(SIGNING_KEY_NAMESPACE, "other")),
        ),
        (&alice, with("signature", forged)),
        (&alice, with("challenge", String::new())),
        // Another end, which the server didn't write.
        (
            &alice,
            json!({
                "signature": armor(SIGNING_KEY_NAMESPACE, &later),
                "challenge": later,
            }),
        ),
    ] {
        let response = rest_add(&state, caller, body.clone()).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(json_body(response).await["code"], "bad_proof", "{body}");
    }
    assert!(text.starts_with("http://localhost:7070 alice "), "{text}");
    let response = rest_add(&state, &alice, good).await;
    assert_eq!(response.status(), StatusCode::CREATED);
}

/// The command that the settings page shows, with each kind of key that `ssh-keygen` makes.
#[tokio::test]
async fn ssh_keygen_proves_keys_of_each_algorithm() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let alice = user_with_token(&state, "alice", false).await;
    let dir = tempfile::tempdir().unwrap();
    for (kind, bits, algorithm) in [
        ("ed25519", "256", "ssh-ed25519"),
        ("ecdsa", "256", "ecdsa-sha2-nistp256"),
        ("ecdsa", "384", "ecdsa-sha2-nistp384"),
        ("rsa", "2048", "ssh-rsa"),
    ] {
        let path = dir.path().join(format!("{kind}{bits}"));
        let made = std::process::Command::new("ssh-keygen")
            .args(["-q", "-t", kind, "-b", bits, "-N", "", "-f"])
            .arg(&path)
            .status();
        assert!(made.unwrap().success());
        let challenge = challenge(&state, &alice).await;
        let signed = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!(
                "printf %s '{challenge}' | ssh-keygen -Y sign -n {SIGNING_KEY_NAMESPACE} -f {}",
                path.display()
            ))
            .output()
            .unwrap();
        let signature = String::from_utf8(signed.stdout).unwrap();
        let body = json!({ "challenge": challenge, "signature": signature });
        let response = rest_add(&state, &alice, body).await;
        let status = response.status();
        let added = json_body(response).await;
        assert_eq!(status, StatusCode::CREATED, "{algorithm}: {added}");
        assert_eq!(added["key_type"], algorithm);
        let line = std::fs::read_to_string(path.with_extension("pub")).unwrap();
        let public = PublicKey::from_openssh(&line).unwrap();
        let fingerprint = public.fingerprint(HashAlg::Sha256).to_string();
        assert_eq!(added["fingerprint"], fingerprint);
    }
}

/// A hardware key signs a hash of the application, its flags, its counter, and the data.
#[tokio::test]
async fn a_hardware_key_proves_itself() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let alice = user_with_token(&state, "alice", false).await;
    let device = Ed25519Keypair::from_seed(&[77; 32]);
    let public = KeyData::SkEd25519(SkEd25519::new(device.public, "ssh:"));
    let challenge = challenge(&state, &alice).await;
    let data = SshSig::signed_data(SIGNING_KEY_NAMESPACE, HashAlg::Sha512, challenge.as_bytes());
    let mut suffix = vec![1];
    suffix.extend(5_u32.to_be_bytes());
    let mut signed = sha2::Sha256::digest("ssh:").to_vec();
    signed.extend(&suffix);
    signed.extend(sha2::Sha256::digest(data.unwrap()));
    let key = ed25519_dalek::SigningKey::from_bytes(&[77; 32]);
    let mut bytes = key.sign(&signed).to_bytes().to_vec();
    bytes.extend(suffix);
    let signature = Signature::new(Algorithm::SkEd25519, bytes).unwrap();
    let signature = SshSig::new(public, SIGNING_KEY_NAMESPACE, HashAlg::Sha512, signature);
    let signature = signature.unwrap().to_pem(LineEnding::LF).unwrap();
    let body = json!({ "challenge": challenge, "signature": signature });
    let response = rest_add(&state, &alice, body).await;
    let status = response.status();
    let added = json_body(response).await;
    assert_eq!(status, StatusCode::CREATED, "{added}");
    assert_eq!(added["key_type"], "sk-ssh-ed25519@openssh.com");
}

#[tokio::test]
async fn signature_gate_needs_verified_signatures() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let alice = insert_user(&state, "alice", false).await;
    let registered = key(1, "");
    signing_keys::add(&state.db, &alice, "", &public_line(&registered))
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
            signature: CommitSignature::Unverified,
        }
    };
    let mut stack = Stack::new(
        CommitId::new(vec![0; 20]),
        CommitId::new(vec![2; 20]),
        vec![commit(1, &registered), commit(2, &key(9, ""))],
    );
    stack
        .verify_signatures(&state.db, &keys, &ProjectId::new())
        .await
        .unwrap();
    assert_eq!(stack.commits()[0].signature.signer(), Some("alice"));
    assert_eq!(stack.commits()[1].signature, CommitSignature::Unverified);

    let groups = stack.partition(&[ChangeId::new(vec![1; 16])]).groups;
    assert_eq!(groups.len(), 2);
    let status = GroupStatus {
        draft: false,
        approvals: 1,
        total_approvals: 1,
    };
    let settings = MergeRules {
        role: ProjectRole::Maintainer,
        approvals_required: 1,
        checks_pass: false,
        no_conflicts: true,
        changes_signed: true,
        server_signed: true,
        admin_push: true,
    };
    let reports = stack::gates(
        &stack,
        &groups,
        &[status, status],
        &settings,
        Some(ProjectRole::Admin),
        &[],
        &DependencyGate::default(),
        &stack::ComplexityGate::default(),
    );
    assert!(reports[0].signatures.satisfied && reports[0].mergeable);
    assert!(reports[0].signatures.unverified_change_ids.is_empty());
    assert!(!reports[1].signatures.satisfied && !reports[1].mergeable);
    assert_eq!(
        reports[1].signatures.unverified_change_ids,
        [ChangeId::new(vec![2; 16]).reverse_hex()]
    );
}

/// What a request remembers of a signature is only whether it is valid: who made it follows the
/// keys as they are now.
#[tokio::test]
async fn remembered_signatures_follow_the_registered_keys() {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let alice = insert_user(&state, "alice", false).await;
    let bob = insert_user(&state, "bob", false).await;
    let laptop = key(61, "");
    let split = |payload: &[u8]| {
        let (data, sig) = shelter_proto::git::commit_signature(payload)
            .unwrap()
            .unwrap();
        SecureSig { data, sig }
    };
    // More than one batch.
    let mut commits: Vec<_> = (0..150)
        .map(|n| {
            let unsigned = unsigned_commit(&format!("remembered {n}"));
            split(&sign(&unsigned, &laptop, "git"))
        })
        .collect();
    commits[70].data = commits[71].data.clone();
    let signers = async || {
        let keys = KeyRing::load(&state.db).await.unwrap();
        let sigs = commits.iter().map(Some).chain([None]);
        let mut found = signing::verify_commits(&keys, sigs).await.unwrap();
        assert_eq!(found.pop(), Some(CommitSignature::Unsigned));
        let forged = found.remove(70);
        assert_eq!(forged, CommitSignature::Unverified);
        let names = |signature: &CommitSignature| signature.signer().map(str::to_owned);
        let first = names(&found[0]);
        assert!(found.iter().all(|signature| names(signature) == first));
        first
    };

    assert_eq!(signers().await, None);
    let added = signing_keys::add(&state.db, &alice, "", &public_line(&laptop))
        .await
        .unwrap();
    assert_eq!(signers().await.as_deref(), Some("alice"));
    assert_eq!(signers().await.as_deref(), Some("alice"));
    let removed = signing_keys::rest_delete(&state, &alice, &added.id).await;
    assert_eq!(removed.status(), StatusCode::NO_CONTENT);
    assert_eq!(signers().await, None);
    signing_keys::add(&state.db, &bob, "", &public_line(&laptop))
        .await
        .unwrap();
    assert_eq!(signers().await.as_deref(), Some("bob"));
}
