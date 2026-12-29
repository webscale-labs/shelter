//! A project's binary cache as a real Nix client sees it. The client gets a store, a home and a
//! configuration of its own.

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use shelter_testing::assert_contains;
use treat::axum::http::StatusCode;

use super::fixture::ProjectFixture;
use super::git_http::spawn_server;
use super::visibility::set_visibility;
use crate::server::enums::ProjectVisibility;
use crate::server::nix_cache::{self, Bundle};
use crate::server::nix_store;

struct Client {
    dir: tempfile::TempDir,
    program: String,
}

impl Client {
    /// `None` without a Nix to test with: `SHELTER_TEST_NIX`, or `nix` in the `PATH`.
    async fn new() -> Option<Self> {
        let program = std::env::var("SHELTER_TEST_NIX").unwrap_or_else(|_| "nix".into());
        let client = Self {
            dir: shelter_testing::temp_dir(),
            program,
        };
        for dir in ["home", "conf"] {
            std::fs::create_dir(client.dir.path().join(dir)).unwrap();
        }
        match client.command(&["--version"]).output().await {
            Ok(output) if output.status.success() => Some(client),
            _ => None,
        }
    }

    fn command(&self, args: &[&str]) -> tokio::process::Command {
        let dir = self.dir.path();
        let mut command = tokio::process::Command::new(&self.program);
        command
            .args(args)
            .current_dir(dir)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", dir.join("home"))
            .env("NIX_CONF_DIR", dir.join("conf"))
            .env("NIX_USER_CONF_FILES", "")
            .env(
                "NIX_CONFIG",
                "experimental-features = nix-command\nrequire-sigs = true\nsubstituters =\nbuild-users-group =\n",
            );
        command
    }

    /// Whether the command succeeded, and what it wrote.
    async fn run(&self, args: &[&str]) -> (bool, String) {
        let output = self.command(args).output().await.unwrap();
        let text = [output.stdout, output.stderr].concat();
        (
            output.status.success(),
            String::from_utf8_lossy(&text).into_owned(),
        )
    }

    fn store(&self, name: &str) -> String {
        format!("local?root={}", self.dir.path().join(name).display())
    }

    /// Copies `path` from the cache at `url` to the store `name`, trusting `key` alone.
    async fn copy(&self, url: &str, path: &str, name: &str, key: &str) -> (bool, String) {
        let store = self.store(name);
        self.run(&[
            "copy",
            "--from",
            url,
            "--to",
            &store,
            "--option",
            "trusted-public-keys",
            key,
            path,
        ])
        .await
    }

    /// Adds a file with `content` to a store, and gives its path and NAR.
    async fn package(&self, content: &str) -> (String, Vec<u8>) {
        let file = self.dir.path().join("package");
        std::fs::write(&file, content).unwrap();
        let store = self.store("built");
        let file = file.to_str().unwrap();
        let (ok, path) = self
            .run(&["store", "add-path", "--store", &store, file])
            .await;
        assert!(ok, "{path}");
        let path = path.trim().to_owned();
        let output = self
            .command(&["store", "dump-path", "--store", &store, &path])
            .output()
            .await
            .unwrap();
        assert!(output.status.success());
        (path, output.stdout)
    }
}

/// The export of store paths, each with its NAR and references, as the CI guest writes it: paths with the
/// same contents share a NAR.
fn export(paths: &[(&str, &[u8], &[&str])]) -> std::fs::File {
    let mut nars = std::collections::BTreeMap::new();
    let entries: Vec<_> = paths
        .iter()
        .map(|(path, nar, references)| {
            let hash = nix_cache::nar_hash(nar);
            nars.insert(hash.clone(), *nar);
            serde_json::json!({
                "store_path": path, "nar_hash": hash, "nar_size": nar.len(),
                "references": references, "deriver": null,
            })
        })
        .collect();
    let manifest = serde_json::json!({ "entries": entries }).to_string();
    let mut tar = tar::Builder::new(tempfile::tempfile().unwrap());
    let mut add = |name: &str, body: &[u8]| {
        let mut header = tar::Header::new_gnu();
        header.set_size(body.len() as u64);
        header.set_mode(0o644);
        tar.append_data(&mut header, name, body).unwrap();
    };
    add("manifest.json", manifest.as_bytes());
    for (hash, nar) in nars {
        add(&format!("nar/{hash}.nar"), nar);
    }
    tar.into_inner().unwrap()
}

fn installed(client: &Client, store: &str, path: &str) -> std::path::PathBuf {
    let root: &Path = client.dir.path();
    root.join(store).join(path.trim_start_matches('/'))
}

#[tokio::test(flavor = "multi_thread")]
async fn nix_takes_a_package_only_with_the_key_of_its_project() {
    let Some(client) = Client::new().await else {
        eprintln!("skipped: no nix");
        return;
    };
    let f = ProjectFixture::new("alice/tool").await;
    super::create_project(&f.app, "alice/other").await;
    for path in ["alice/tool", "alice/other"] {
        set_visibility(&f.state, path, ProjectVisibility::Public).await;
    }
    let (url, server) = spawn_server(f.app.clone()).await;
    let cache = |project: &str| format!("{url}/api/v1/projects/{project}/nix-cache");
    let key = async |project: &str| {
        let answer = reqwest::get(format!("{}/public-key", cache(project))).await;
        let answer = answer.unwrap();
        assert_eq!(answer.status().as_u16(), StatusCode::OK.as_u16());
        answer.text().await.unwrap().trim().to_owned()
    };
    let (own, other) = (key("alice/tool").await, key("alice/other").await);

    let (dep, dep_nar) = client.package("a dependency").await;
    // Its hash part is not that of its content, so that only a signature can vouch for it.
    let app = format!("{}/{}-app", nix_store::STORE_DIR, "a".repeat(32));
    let (_, app_nar) = client.package("the app").await;
    // The same library from two derivations, as in the closure of nixpkgs' htop.
    let twin = format!("{}/{}-package", nix_store::STORE_DIR, "b".repeat(32));
    let project = f.project().await;
    let bundle = Bundle::open(export(&[
        (&dep, &dep_nar, &[]),
        (&twin, &dep_nar, &[]),
        (&app, &app_nar, &[&dep, &twin]),
    ]))
    .unwrap();
    for index in 0..bundle.count() {
        let entry = bundle.entry(index).unwrap();
        nix_cache::publish(&project.storage, project.id, &entry)
            .await
            .unwrap();
    }

    let cache = cache("alice/tool");
    let (ok, info) = client
        .run(&[
            "path-info",
            "--store",
            &cache,
            "--recursive",
            "--sigs",
            &app,
        ])
        .await;
    assert!(ok, "{info}");
    let name = own.split(':').next().unwrap();
    assert_contains(&info, name);
    assert!(info.contains(&dep) && info.contains(&twin), "{info}");

    // The key of all projects of an older server, whose name every config had.
    let old = format!("shelter-cache:{}", own.split(':').nth(1).unwrap());
    for (store, key) in [("other", &other), ("old", &old)] {
        let (ok, answer) = client.copy(&cache, &app, store, key).await;
        assert!(!ok && answer.contains("signature"), "{store}: {answer}");
        assert!(!installed(&client, store, &app).exists(), "{store}");
    }
    let (ok, answer) = client.copy(&cache, &app, "own", &own).await;
    assert!(ok, "{answer}");
    let content = std::fs::read_to_string(installed(&client, "own", &app)).unwrap();
    assert_eq!(content, "the app");
    for library in [&dep, &twin] {
        let content = std::fs::read_to_string(installed(&client, "own", library)).unwrap();
        assert_eq!(content, "a dependency");
    }
    // Nix itself checks the signature and the content of what it has now.
    let store = client.store("own");
    let verify = [
        "store",
        "verify",
        "--store",
        &store,
        "--sigs-needed",
        "1",
        "--option",
        "trusted-public-keys",
        &own,
        "--recursive",
        &app,
    ];
    let (ok, answer) = client.run(&verify).await;
    assert!(ok, "{answer}");
    server.abort();

    // The same from a directory that Nix may only read, as in the VM of an app.
    let dir = client.dir.path().join("cache");
    std::fs::create_dir(&dir).unwrap();
    bundle.write_cache(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    let (cache, store) = (format!("file://{}", dir.display()), client.store("app"));
    let copy = ["copy", "--no-check-sigs", "--from", &cache, "--to", &store];
    let (ok, answer) = client.run(&[&copy[..], &[&app]].concat()).await;
    assert!(ok, "{answer}");
    for (path, content) in [
        (&app, "the app"),
        (&dep, "a dependency"),
        (&twin, "a dependency"),
    ] {
        let installed = installed(&client, "app", path);
        assert_eq!(std::fs::read_to_string(installed).unwrap(), content);
    }
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
}
