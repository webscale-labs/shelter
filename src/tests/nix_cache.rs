//! The project Nix binary cache ([`crate::server::nix_cache`]) through the REST API.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use ed25519_dalek::{Signature, VerifyingKey};
use sea_orm::ConnectionTrait as _;
use treat::axum::http::StatusCode;

use super::fixture::ProjectFixture as Fixture;
use crate::server::nix_cache::{self, Entry, Export};
use crate::server::project::Limits;
use crate::server::project_data::ProjectFiles;
use crate::server::proposals::rows;
use crate::server::storage::{Blobs, BuildArtifact, Storage};

const PATH: &str = "alice/tool";
const HASH: &str = "754mnxiiif3q5jm5qvczm0a0d50bp9zf";

/// A REST GET by alice of the project's cache path; gives the status and the body.
async fn get(f: &Fixture, resource: &str) -> (StatusCode, Vec<u8>) {
    let reply = f.rest_reply(&f.alice, "GET", resource, &[], None).await;
    (reply.status, reply.body.to_vec())
}

async fn text(f: &Fixture, resource: &str) -> String {
    let (status, body) = get(f, resource).await;
    assert_eq!(status, StatusCode::OK, "{resource}");
    String::from_utf8(body).unwrap()
}

fn export(name: &str, nar: &[u8]) -> Export {
    Export {
        nar_hash: nix_cache::nar_hash(nar),
        store_path: format!("/nix/store/{HASH}-{name}"),
        nar_size: nar.len() as u64,
        references: vec![format!("/nix/store/{}-dep", "0".repeat(32))],
        deriver: Some(format!("/nix/store/{HASH}-{name}.drv")),
    }
}

async fn publish(f: &Fixture, export: &Export, nar: &[u8]) {
    let project = f.project().await;
    let entry = Entry::new(export.clone(), nar.to_vec()).unwrap();
    nix_cache::publish(&project.storage, project.id, &entry)
        .await
        .unwrap();
}

/// Whether Nix accepts `narinfo` for `export` when it trusts `public_key`: as it does, by the
/// signature with that key's name.
fn accepts(public_key: &str, narinfo: &str, export: &Export) -> bool {
    let (name, key) = public_key.trim().split_once(':').unwrap();
    let key: [u8; 32] = BASE64.decode(key).unwrap().try_into().unwrap();
    let key = VerifyingKey::from_bytes(&key).unwrap();
    narinfo
        .lines()
        .filter_map(|line| line.strip_prefix("Sig: ")?.split_once(':'))
        .filter(|(signer, _)| *signer == name)
        .any(|(_, signature)| {
            let signature: [u8; 64] = BASE64.decode(signature).unwrap().try_into().unwrap();
            let signature = Signature::from_bytes(&signature);
            key.verify_strict(export.fingerprint().as_bytes(), &signature)
                .is_ok()
        })
}

#[tokio::test]
async fn serves_cache_info_narinfo_and_nar_for_a_published_entry() {
    let f = Fixture::new(PATH).await;
    let info = text(&f, "nix-cache").await;
    assert!(info.contains("StoreDir: /nix/store"));
    assert!(info.contains("WantMassQuery: 1"));

    let nar = b"a NAR body for the cache";
    let export = export("demo", nar);
    publish(&f, &export, nar).await;
    let narinfo = text(&f, &format!("nix-cache/{HASH}.narinfo")).await;
    let hash = &export.nar_hash;
    assert!(narinfo.contains(&format!("StorePath: {}", export.store_path)));
    assert!(narinfo.contains(&format!("URL: nar/{hash}.nar")));
    let key = text(&f, "nix-cache/public-key").await;
    assert!(accepts(&key, &narinfo, &export), "{key}\n{narinfo}");

    let (status, body) = get(&f, &format!("nix-cache/nar/{hash}.nar")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, nar);

    // An unknown hash is a 404, not an empty body.
    let (status, _) = get(&f, &format!("nix-cache/{}.narinfo", "0".repeat(32))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// Whoever may publish to one project must not vouch for paths to the users of another.
#[tokio::test]
async fn a_path_is_signed_only_by_the_key_of_the_project_that_published_it() {
    let f = Fixture::new(PATH).await;
    super::create_project(&f.app, "alice/other").await;
    let other = async |resource: &str| {
        let uri = format!("/api/v1/projects/alice/other/{resource}");
        let bearer = f.alice.bearer();
        let reply = super::send_as(&f.app, "GET", &uri, Some(&bearer), Vec::new()).await;
        (
            reply.status,
            String::from_utf8(reply.body.to_vec()).unwrap(),
        )
    };
    let nar = b"a forged openssl";
    let export = export("openssl", nar);
    publish(&f, &export, nar).await;
    let narinfo = text(&f, &format!("nix-cache/{HASH}.narinfo")).await;
    let own = text(&f, "nix-cache/public-key").await;
    let (_, others) = other("nix-cache/public-key").await;
    assert!(accepts(&own, &narinfo, &export));
    assert!(!accepts(&others, &narinfo, &export));
    // Nix looks up a key by its name, and ignores a second one of the same name.
    assert_ne!(own.split(':').next(), others.split(':').next());
    let (status, _) = other(&format!("nix-cache/{HASH}.narinfo")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_key_is_made_once_and_stays_until_its_project_is_deleted() {
    let mut f = Fixture::new(PATH).await;
    // Servers on the same data directory, which have not read the key yet.
    let id = rows::project_id(&*f.project().await);
    let mut asked = tokio::task::JoinSet::new();
    for _ in 0..32 {
        let cache = nix_cache::Cache::new(&f.state.data_dir);
        let id = id.clone();
        asked.spawn(async move { cache.key(&id).await.unwrap().public_key() });
    }
    let keys = asked.join_all().await;
    let key = text(&f, "nix-cache/public-key").await;
    assert!(keys.iter().all(|other| *other == key.trim()), "{keys:?}");
    let dir = ProjectFiles::CacheKey.dir(&f.state.data_dir, &id);
    let files: Vec<_> = std::fs::read_dir(&dir).unwrap().collect();
    assert_eq!(files.len(), 1, "{files:?}");

    // Users keep the key when the project moves, and after a restart.
    f.relocate("alice/moved").await;
    f.path = "alice/moved";
    let restarted = f.store.state(Limits::default()).await;
    f.app = super::router(restarted);
    assert_eq!(text(&f, "nix-cache/public-key").await, key);

    f.delete().await;
    assert!(!dir.exists());
    // Another project at the path has another key.
    super::create_project(&f.app, "alice/moved").await;
    assert_ne!(text(&f, "nix-cache/public-key").await, key);
}

/// What an older server left: one key for all projects, narinfos that it signed, a build whose NAR
/// a cleanup removed, and one recorded with a hash that the cache never had.
#[tokio::test]
async fn an_older_cache_is_served_with_the_projects_own_key() {
    let f = Fixture::new(PATH).await;
    let data = f.state.data_dir.clone();
    std::fs::write(data.join("nix-cache.key"), "00".repeat(32)).unwrap();
    let nar = b"built long ago";
    let export = export("old", nar);
    publish(&f, &export, nar).await;
    let project = f.project().await;
    let build = BuildArtifact {
        kind: "packages".into(),
        attr: "old".into(),
        system: "x86_64-linux".into(),
        store_path: export.store_path.clone(),
        nar_hash: export.nar_hash.clone(),
        nar_sha256: String::new(),
        nar_size: 1,
    };
    project
        .storage
        .record_builds(project.id, "01", &[build], 1)
        .await
        .unwrap();
    f.state
        .db
        .execute_unprepared(&format!(
            "DROP TABLE shelter_nar_derivers;
             UPDATE shelter_nars SET narinfo = narinfo || 'Sig: shelter-cache:' || '{}' || char(10);
             UPDATE shelter_builds SET nar_hash = 'never-stored';
             INSERT INTO shelter_builds SELECT project_id, commit_id, kind, 'gone', system,
                 '/nix/store/{}-gone', nar_hash, nar_sha256, nar_size, created_at
             FROM shelter_builds;",
            BASE64.encode([1; 64]),
            "1".repeat(32)
        ))
        .await
        .unwrap();

    let blobs = Blobs::Directory(data.join("assets"));
    let storage = Storage::open(&data.join("shelter.db"), blobs, false)
        .await
        .unwrap();
    let narinfo = text(&f, &format!("nix-cache/{HASH}.narinfo")).await;
    let key = text(&f, "nix-cache/public-key").await;
    assert!(accepts(&key, &narinfo, &export), "{narinfo}");
    assert!(!narinfo.contains("shelter-cache:"), "{narinfo}");
    let builds = storage.read_builds(project.id, "01").await.unwrap();
    let [build] = &builds[..] else {
        panic!("{} builds", builds.len());
    };
    assert_eq!(build.nar_hash, export.nar_hash);
    assert_eq!(build.nar_size, nar.len() as i64);
    assert!(
        storage
            .read_nar(project.id, &build.nar_hash, None)
            .await
            .unwrap()
            .is_some()
    );
    let row = f.state.db.query_one_raw(crate::server::query::statement(
        "SELECT path_hash, derivation FROM shelter_nar_derivers",
        [],
    ));
    let row = row.await.unwrap().unwrap();
    let deriver: (String, String) = (
        row.try_get_by_index(0).unwrap(),
        row.try_get_by_index(1).unwrap(),
    );
    assert_eq!(deriver, (HASH.to_owned(), export.deriver.unwrap()));
}
