//! `shelter-server clear-build-cache` ([`crate::server::ci_options`]).

#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use sea_orm::ConnectionTrait as _;

use super::{TestStore, temp_project};
use crate::server::ci;
use crate::server::ci_automation;
use crate::server::ci_options::{cache_project, clear_build_cache, state_dir};
use crate::server::project::Limits;
use crate::server::query::statement;
use crate::server::storage::ProjectPath;
use crate::server::typeid::ProjectId;

#[tokio::test]
async fn clears_the_build_cache_of_the_named_project_only() {
    let store = TestStore::new().await;
    let project = temp_project(&store.storage, "alice/demo").await;
    let db = store.state(Limits::default()).await.db;
    let data = shelter_testing::temp_dir();
    let path = ProjectPath::parse("alice/demo").unwrap();
    let clear =
        async |path: &ProjectPath| clear_build_cache(&store.storage, &db, data.path(), path).await;

    // A server that never ran CI has no caches at all.
    assert!(!clear(&path).await.unwrap().local);

    let caches = state_dir(data.path()).join("build-caches");
    let own = caches.join(cache_project(project)).join("image");
    let private = caches
        .join(format!("{}-{}", cache_project(project), "a".repeat(32)))
        .join("image");
    let other = caches.join("0".repeat(32)).join("image");
    for cache in [&own, &private, &other] {
        std::fs::create_dir_all(cache.join("nar")).unwrap();
        std::fs::write(cache.join("nix-cache-info"), "StoreDir: /nix/store\n").unwrap();
    }
    assert!(clear(&path).await.unwrap().local);
    assert!(!own.exists() && !private.exists());
    assert!(other.join("nix-cache-info").exists());

    let missing = ProjectPath::parse("alice/other").unwrap();
    let error = clear(&missing).await.unwrap_err().to_string();
    assert_eq!(error, "there is no project alice/other");
}

#[tokio::test]
async fn refuses_to_clear_while_a_trunk_job_may_still_save_builds() {
    let store = TestStore::new().await;
    let project = temp_project(&store.storage, "alice/demo").await;
    let db = store.state(Limits::default()).await.db;
    let id = ProjectId::from_uuid(project.uuid());
    let data = shelter_testing::temp_dir();
    let path = ProjectPath::parse("alice/demo").unwrap();
    let cache = state_dir(data.path())
        .join("build-caches")
        .join(cache_project(project));
    let clear = async || clear_build_cache(&store.storage, &db, data.path(), &path).await;
    let refusal = async || clear().await.unwrap_err().to_string();
    let set = async |status: &str, seq: &str| {
        db.execute_raw(statement(
            "UPDATE sandbox_jobs SET status = ? WHERE job_key = ?",
            [status.into(), seq.into()],
        ))
        .await
        .unwrap();
    };

    // The first job of a project has not made its cache yet.
    ci::queue_trunk(&db, &id, 1, None, "bad", true)
        .await
        .unwrap();
    assert!(refusal().await.contains("0 running and 1 queued"));

    std::fs::create_dir_all(&cache).unwrap();
    set("running", "1").await;
    ci::queue_trunk(&db, &id, 2, Some("bad"), "fix", true)
        .await
        .unwrap();
    assert!(refusal().await.contains("1 running and 1 queued"));

    // A server that starts after a crash runs the interrupted job again.
    ci_automation::recover(&db).await.unwrap();
    assert!(refusal().await.contains("0 running and 2 queued"));
    assert!(cache.exists());

    // Other jobs only read the cache, so they do not count.
    db.execute_raw(statement(
        "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id) VALUES (?, 'eval', 'e', 'c')",
        [id.to_string().into()],
    ))
    .await
    .unwrap();
    set("failed", "1").await;
    set("passed", "2").await;
    assert!(clear().await.unwrap().local);
    assert!(!cache.exists());
}
