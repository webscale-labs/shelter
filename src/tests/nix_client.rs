//! A project's binary cache as a real Nix client sees it. The client gets a store, a home and a
//! configuration of its own.

use std::path::Path;

use treat::axum::http::StatusCode;

use super::fixture::ProjectFixture;
use super::git_http::spawn_server;
use super::visibility::set_visibility;
use crate::server::enums::ProjectVisibility;
use crate::server::nix_cache::{self, Entry, Export};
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
            dir: tempfile::tempdir().unwrap(),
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
    let project = f.project().await;
    for (path, nar, references) in [
        (&dep, dep_nar, Vec::new()),
        (&app, app_nar, vec![dep.clone()]),
    ] {
        let export = Export {
            nar_hash: nix_cache::nar_hash(&nar),
            store_path: path.clone(),
            nar_size: nar.len() as u64,
            references,
            deriver: None,
        };
        let entry = Entry::new(export, nar).unwrap();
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
    assert!(info.contains(name) && info.contains(&dep), "{info}");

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
    assert!(installed(&client, "own", &dep).exists());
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
        &app,
    ];
    let (ok, answer) = client.run(&verify).await;
    assert!(ok, "{answer}");
    server.abort();
}
