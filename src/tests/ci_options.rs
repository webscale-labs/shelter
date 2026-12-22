//! `shelter-server clear-build-cache` ([`crate::server::ci_options`]).

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use super::{TestStore, temp_project};
use crate::server::ci_options::{cache_project, clear_build_cache, state_dir};
use crate::server::storage::ProjectPath;

#[tokio::test]
async fn clears_the_build_cache_of_the_named_project_only() {
    let store = TestStore::new().await;
    let project = temp_project(&store.storage, "alice/demo").await;
    let data = tempfile::tempdir().unwrap();
    let path = ProjectPath::parse("alice/demo").unwrap();
    let clear = async |path: &ProjectPath| clear_build_cache(&store.storage, data.path(), path).await;

    // A server that never ran CI has no caches at all.
    assert!(!clear(&path).await.unwrap());

    let caches = state_dir(data.path()).join("build-cache");
    let own = caches.join(cache_project(project)).join("image");
    let other = caches.join("0".repeat(32)).join("image");
    for cache in [&own, &other] {
        std::fs::create_dir_all(cache.join("nar")).unwrap();
        std::fs::write(cache.join("nix-cache-info"), "StoreDir: /nix/store\n").unwrap();
    }
    assert!(clear(&path).await.unwrap());
    assert!(!own.exists());
    assert!(other.join("nix-cache-info").exists());

    let missing = ProjectPath::parse("alice/other").unwrap();
    let error = clear(&missing).await.unwrap_err().to_string();
    assert_eq!(error, "there is no project alice/other");
}
