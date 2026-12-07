//! The project Nix binary cache ([`crate::server::nix_cache`]) through the REST API.

use treat::axum::http::StatusCode;

use super::fixture::ProjectFixture as Fixture;
use crate::server::nix_cache::{self, Entry, Export};

const PATH: &str = "alice/tool";

/// A REST GET by alice of the project's cache path; gives the status and the body.
async fn get(f: &Fixture, resource: &str) -> (StatusCode, Vec<u8>) {
    let reply = f.rest_reply(&f.alice, "GET", resource, &[], None).await;
    (reply.status, reply.body.to_vec())
}

#[tokio::test]
async fn serves_cache_info_narinfo_and_nar_for_a_published_entry() {
    let f = Fixture::new(PATH).await;
    let (status, body) = get(&f, "nix-cache").await;
    assert_eq!(status, StatusCode::OK);
    let info = String::from_utf8(body).unwrap();
    assert!(info.contains("StoreDir: /nix/store"));
    assert!(info.contains("WantMassQuery: 1"));

    let nar = b"a NAR body for the cache".to_vec();
    let hash = nix_cache::nar_hash(&nar);
    let store_path = format!("/nix/store/754mnxiiif3q5jm5qvczm0a0d50bp9zf-demo-{hash}");
    let export = Export {
        nar_hash: hash.clone(),
        store_path: store_path.clone(),
        nar_size: nar.len() as u64,
        references: vec![],
        deriver: None,
    };
    let project = f.project().await;
    let path_hash = export.path_hash().to_owned();
    let entry = Entry::new(export, nar.clone()).unwrap();
    nix_cache::publish(&project.storage, &f.state.nix_cache, project.id, &entry)
        .await
        .unwrap();

    let (status, body) = get(&f, &format!("nix-cache/{path_hash}.narinfo")).await;
    assert_eq!(status, StatusCode::OK);
    let narinfo = String::from_utf8(body).unwrap();
    assert!(narinfo.contains(&format!("StorePath: {store_path}")));
    assert!(narinfo.contains(&format!("URL: nar/{hash}.nar")));
    assert!(narinfo.contains("Sig: shelter-cache:"));

    let (status, body) = get(&f, &format!("nix-cache/nar/{hash}.nar")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, nar);

    // An unknown hash is a 404, not an empty body.
    let (status, _) = get(&f, &format!("nix-cache/{}.narinfo", "0".repeat(32))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
