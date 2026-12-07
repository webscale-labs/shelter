//! Normalizes the derivation graph the offline CI VM reports into the fetch-only plan the
//! network VM consumes.
//!
//! The offline guest emits `{roots, present, derivations}`: root `.drv` paths, the output paths
//! already in its store, and the JSON of `nix derivation show -r`. This module keeps the output
//! closure of the roots, maps each derivation input to the exact output paths it requires, and
//! records a download source only for fixed-output SHA-256 results with an allowlisted URL. The
//! result never carries a builder, arguments, environment, input sources, or a derivation path
//! outside `roots`; the network VM receives only output paths, their dependencies, and pinned
//! source URLs.
//!
//! The plan is
//! `{"roots":[output paths],"nodes":{output path:{"deps":[output paths],"present":bool,
//! "source":{"url":...,"hash":"sha256:<hex>","unpack":bool}}}}`.
//! `source` is absent when the output is not a SHA-256 fixed-output fetch, already present, or
//! fetched from a URL outside [`FETCH_HOSTS`]. An empty plan means no root needs a download.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};

use anyhow::{Context as _, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Hosts (with their exact port) the network VM may fetch from. Only HTTPS on port 443 is
/// accepted, and a URL must otherwise be a plain path without credentials, query, or fragment.
pub(super) const FETCH_HOSTS: &[&str] = &[
    "cache.nixos.org:443",
    "static.rust-lang.org:443",
    "crates.io:443",
    "static.crates.io:443",
    "github.com:443",
    "codeload.github.com:443",
    "objects.githubusercontent.com:443",
    "release-assets.githubusercontent.com:443",
];

const MAX_BYTES: usize = 16 << 20;
const MAX_PLAN_BYTES: usize = 8 << 20;
const MAX_DERIVATIONS: usize = 32_768;
const MAX_NODES: usize = 16_384;
const MAX_EDGES: usize = 65_536;
const MAX_ROOTS: usize = 4_096;
const MAX_PRESENT: usize = 65_536;
const MAX_OUTPUTS: usize = 64;
const MAX_PATH: usize = 512;
const MAX_URL: usize = 4_096;
const MAX_ENV_JSON: usize = 1 << 20;
const STORE_HASH_LEN: usize = 32;
const STORE_NAME_MAX: usize = 211;

fn nix_base32(byte: u8) -> bool {
    matches!(
        byte,
        b'0'..=b'9' | b'a'..=b'd' | b'f'..=b'n' | b'p'..=b'r' | b's' | b'v'..=b'z'
    )
}

fn store_name(byte: u8) -> bool {
    matches!(
        byte,
        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'.' | b'_' | b'?' | b'=' | b'-'
    )
}

fn store_path(path: &str, drv: bool) -> bool {
    if path.len() > MAX_PATH {
        return false;
    }
    let Some(rest) = path.strip_prefix("/nix/store/") else {
        return false;
    };
    let rest = if drv {
        match rest.strip_suffix(".drv") {
            Some(rest) => rest,
            None => return false,
        }
    } else {
        rest
    };
    let Some((hash, name)) = rest.split_once('-') else {
        return false;
    };
    hash.len() == STORE_HASH_LEN
        && hash.bytes().all(nix_base32)
        && !name.is_empty()
        && name.len() <= STORE_NAME_MAX
        && name.bytes().all(store_name)
}

fn derivation_path(path: &str) -> bool {
    store_path(path, true)
}

fn output_path(path: &str) -> bool {
    store_path(path, false)
}

fn output_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_OUTPUTS && name.bytes().all(store_name)
}

fn sha256_hex(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn allowed_host(host: &str) -> bool {
    FETCH_HOSTS
        .iter()
        .any(|entry| entry.strip_suffix(":443") == Some(host))
}

/// Canonicalizes an allowlisted HTTPS URL, dropping an explicit `:443`. Returns `None` for
/// other schemes, ports, credentials, queries, fragments, non-ASCII text, dot segments, and
/// hosts outside [`FETCH_HOSTS`].
fn fetch_url(raw: &str) -> Option<String> {
    if raw.len() > MAX_URL || !raw.is_ascii() {
        return None;
    }
    if raw
        .bytes()
        .any(|byte| byte.is_ascii_control() || byte == b' ')
    {
        return None;
    }
    let rest = raw.strip_prefix("https://")?;
    if rest.contains(['?', '#', '\\', '%']) {
        return None;
    }
    let (authority, path) = rest.split_once('/')?;
    if authority.is_empty() || authority.len() > 253 || path.is_empty() || path.starts_with('/') {
        return None;
    }
    let mut parts = authority.split(':');
    let host = parts.next()?;
    let port = parts.next();
    if parts.next().is_some() {
        return None;
    }
    if port.is_some_and(|port| port != "443") {
        return None;
    }
    if host.is_empty()
        || host.starts_with('.')
        || host.ends_with('.')
        || host.contains("..")
        || host
            .bytes()
            .any(|byte| !matches!(byte, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-'))
    {
        return None;
    }
    let host = host.to_ascii_lowercase();
    if !allowed_host(&host) {
        return None;
    }
    if path.contains("//")
        || path.bytes().all(|byte| byte == b'/')
        || path.bytes().any(|byte| {
            !matches!(
                byte,
                b'A'..=b'Z'
                    | b'a'..=b'z'
                    | b'0'..=b'9'
                    | b'.'
                    | b'_'
                    | b'~'
                    | b'!'
                    | b'$'
                    | b'&'
                    | b'\''
                    | b'('
                    | b')'
                    | b'*'
                    | b'+'
                    | b','
                    | b';'
                    | b'='
                    | b':'
                    | b'@'
                    | b'/'
                    | b'-'
            )
        })
        || path
            .split('/')
            .any(|segment| segment == "." || segment == "..")
    {
        return None;
    }
    Some(format!("https://{host}/{path}"))
}

#[derive(Deserialize)]
struct Guest {
    roots: Vec<String>,
    #[serde(default)]
    present: Vec<String>,
    derivations: BTreeMap<String, Derivation>,
}

#[derive(Deserialize)]
struct Derivation {
    #[serde(default)]
    name: String,
    #[serde(default)]
    outputs: BTreeMap<String, Output>,
    #[serde(default, rename = "inputDrvs")]
    input_drvs: BTreeMap<String, InputDrv>,
    #[serde(default)]
    env: Option<Value>,
}

#[derive(Deserialize)]
struct Output {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    hash: Option<String>,
    #[serde(default, rename = "hashAlgo")]
    hash_algo: Option<String>,
}

#[derive(Deserialize)]
struct InputDrv {
    #[serde(default)]
    outputs: Vec<String>,
    #[serde(default, rename = "dynamicOutputs")]
    dynamic_outputs: BTreeMap<String, Value>,
}

#[derive(Serialize)]
struct Plan {
    roots: Vec<String>,
    nodes: BTreeMap<String, Node>,
}

#[derive(Serialize)]
struct Node {
    deps: Vec<String>,
    present: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<Source>,
}

#[derive(Serialize)]
struct Source {
    url: String,
    hash: String,
    unpack: bool,
}

struct GuestPresent {
    paths: HashSet<String>,
}

impl GuestPresent {
    fn parse(paths: &[String]) -> anyhow::Result<Self> {
        ensure!(
            paths.len() <= MAX_PRESENT,
            "the guest listed more than {MAX_PRESENT} present paths"
        );
        let mut set = HashSet::with_capacity(paths.len());
        for path in paths {
            ensure!(output_path(path), "the guest listed an invalid store path");
            set.insert(path.clone());
        }
        Ok(Self { paths: set })
    }

    fn contains(&self, path: &str) -> bool {
        self.paths.contains(path)
    }
}

/// Converts the offline guest's raw graph into the normalized fetch plan. An empty result means
/// every requested root output already exists in the offline store, so no network VM is needed.
pub(super) fn plan(bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    ensure!(
        !bytes.is_empty(),
        "the offline guest returned no build graph"
    );
    ensure!(
        bytes.len() <= MAX_BYTES,
        "the offline build graph exceeds {MAX_BYTES} bytes"
    );
    let guest: Guest = serde_json::from_slice(bytes).context("parse the offline build graph")?;
    ensure!(
        guest.derivations.len() <= MAX_DERIVATIONS,
        "the offline build graph has more than {MAX_DERIVATIONS} derivations"
    );
    ensure!(
        guest.roots.len() <= MAX_ROOTS,
        "the offline build graph has more than {MAX_ROOTS} roots"
    );
    let present = GuestPresent::parse(&guest.present)?;

    let mut root_drvs = BTreeSet::new();
    for root in &guest.roots {
        ensure!(
            derivation_path(root),
            "a root is not a store derivation path"
        );
        ensure!(
            guest.derivations.contains_key(root),
            "a root derivation is missing from the graph"
        );
        root_drvs.insert(root.as_str());
    }
    if root_drvs.is_empty() {
        return Ok(Vec::new());
    }

    let mut queue: VecDeque<&str> = root_drvs.iter().copied().collect();
    let mut visited: BTreeSet<&str> = BTreeSet::new();
    let mut output_owner: BTreeMap<String, &str> = BTreeMap::new();
    let mut selected: BTreeSet<String> = BTreeSet::new();
    let mut deps_by_drv: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    let mut edges = 0usize;
    while let Some(drv_path) = queue.pop_front() {
        if !visited.insert(drv_path) {
            continue;
        }
        ensure!(
            visited.len() <= MAX_NODES,
            "the selected build closure has more than {MAX_NODES} derivations"
        );
        let drv = &guest.derivations[drv_path];
        ensure!(
            !drv.outputs.is_empty() && drv.outputs.len() <= MAX_OUTPUTS,
            "a selected derivation has an invalid number of outputs"
        );

        let mut deps = BTreeSet::new();
        for (input_path, input) in &drv.input_drvs {
            ensure!(
                input.dynamic_outputs.is_empty(),
                "the selected build closure uses dynamic outputs"
            );
            ensure!(
                derivation_path(input_path),
                "a selected derivation depends on an invalid derivation path"
            );
            ensure!(
                !input.outputs.is_empty() && input.outputs.len() <= MAX_OUTPUTS,
                "a selected derivation depends on an unknown output selection"
            );
            let provider = guest.derivations.get(input_path).with_context(|| {
                format!("a selected derivation depends on {input_path}, which is missing")
            })?;
            edges = edges
                .checked_add(1 + input.outputs.len())
                .context("selected build closure edge overflow")?;
            ensure!(
                edges <= MAX_EDGES,
                "the selected build closure has more than {MAX_EDGES} edges"
            );
            for name in &input.outputs {
                ensure!(output_name(name), "a dependency names an invalid output");
                let output = provider
                    .outputs
                    .get(name)
                    .with_context(|| format!("a dependency names an unknown output {name:?}"))?;
                let path = output
                    .path
                    .as_deref()
                    .context("a required dependency output has no store path")?;
                ensure!(
                    output_path(path),
                    "a dependency output is not a valid store path"
                );
                if let Some(owner) = output_owner.insert(path.to_owned(), input_path) {
                    ensure!(
                        owner == input_path,
                        "two derivations claim the same output path"
                    );
                }
                selected.insert(path.to_owned());
                deps.insert(path.to_owned());
            }
            queue.push_back(input_path);
        }
        deps_by_drv.insert(drv_path, deps);
    }

    let mut root_outputs = BTreeSet::new();
    for drv_path in &root_drvs {
        let drv = &guest.derivations[*drv_path];
        for output in drv.outputs.values() {
            let path = output
                .path
                .as_deref()
                .context("a root output has no store path")?;
            ensure!(output_path(path), "a root output is not a valid store path");
            selected.insert(path.to_owned());
            output_owner.entry(path.to_owned()).or_insert(drv_path);
            root_outputs.insert(path.to_owned());
        }
    }

    ensure!(
        selected.len() <= MAX_NODES,
        "the selected build closure has more than {MAX_NODES} outputs"
    );
    if root_outputs.iter().all(|path| present.contains(path)) {
        return Ok(Vec::new());
    }

    let mut nodes = BTreeMap::new();
    for path in selected {
        let owner = output_owner
            .get(&path)
            .context("a selected output has no producing derivation")?;
        let drv = &guest.derivations[*owner];
        let is_present = present.contains(&path);
        let source = if is_present {
            None
        } else {
            fixed_output_source(drv)
        };
        let deps = deps_by_drv
            .get(*owner)
            .context("a selected derivation was not traversed")?
            .iter()
            .cloned()
            .collect();
        nodes.insert(
            path,
            Node {
                deps,
                present: is_present,
                source,
            },
        );
    }

    let plan = Plan {
        roots: root_outputs.into_iter().collect(),
        nodes,
    };
    let bytes = serde_json::to_vec(&plan).context("serialize the normalized build plan")?;
    ensure!(
        bytes.len() <= MAX_PLAN_BYTES,
        "the normalized build plan exceeds {MAX_PLAN_BYTES} bytes"
    );
    Ok(bytes)
}

/// Returns the pinned fetch of a fixed-output derivation, if its only output is a SHA-256 result
/// whose store name matches the derivation and whose URL is allowlisted. Everything else is
/// omitted, so the offline VM builds it or fails; the network VM never runs a builder.
fn fixed_output_source(drv: &Derivation) -> Option<Source> {
    if drv.outputs.len() != 1 {
        return None;
    }
    let output = drv.outputs.get("out")?;
    let path = output.path.as_deref()?;
    let hash = output.hash.as_deref()?;
    if !sha256_hex(hash) {
        return None;
    }
    let unpack = output.hash_algo.as_deref()? == "r:sha256";
    let data = env_data(drv.env.as_ref()?)?;
    let name = if drv.name.is_empty() {
        data.get("name")?.as_str()?
    } else {
        drv.name.as_str()
    };
    let (_, store_name) = path.strip_prefix("/nix/store/")?.split_once('-')?;
    if store_name != name {
        return None;
    }
    Some(Source {
        url: first_source_url(&data)?,
        hash: format!("sha256:{hash}"),
        unpack,
    })
}

/// Returns the structured attribute set of a derivation: the nested JSON of `__json` when Nix
/// passes structured attributes, else the plain environment object. The environment is data:
/// only the URL fields are read, and nothing is copied into the plan.
fn env_data(env: &Value) -> Option<Value> {
    let object = env.as_object()?;
    if let Some(json) = object.get("__json").and_then(Value::as_str) {
        if json.len() > MAX_ENV_JSON {
            return None;
        }
        return serde_json::from_str(json).ok();
    }
    Some(env.clone())
}

fn first_source_url(data: &Value) -> Option<String> {
    let object = data.as_object()?;
    let mut candidates: Vec<&str> = Vec::new();
    if let Some(url) = object.get("url").and_then(Value::as_str) {
        candidates.push(url);
    }
    match object.get("urls") {
        Some(Value::String(urls)) => candidates.extend(urls.split_ascii_whitespace()),
        Some(Value::Array(urls)) => {
            if urls.len() > MAX_OUTPUTS {
                return None;
            }
            for url in urls {
                candidates.push(url.as_str()?);
            }
        }
        Some(_) => return None,
        None => {}
    }
    if candidates.len() > MAX_OUTPUTS {
        return None;
    }
    candidates
        .into_iter()
        .find_map(|url| fetch_url(url).filter(|url| source_url(url)))
}

/// Restricts a fixed-output source URL to the canonical path of its host. The hosts that only
/// appear as redirect targets of allowlisted fetches (cache.nixos.org and GitHub's asset hosts)
/// are never taken from the workload's URL fields.
fn source_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let Some((authority, path)) = rest.split_once('/') else {
        return false;
    };
    let host = authority.strip_suffix(":443").unwrap_or(authority);
    let segments: Vec<&str> = path.split('/').collect();
    match host {
        "static.rust-lang.org" => {
            segments.len() >= 3 && segments[0] == "dist" && !segments[1].is_empty()
        }
        "crates.io" => {
            segments.len() == 6
                && segments[0] == "api"
                && segments[1] == "v1"
                && segments[2] == "crates"
                && !segments[3].is_empty()
                && segments[5] == "download"
        }
        "static.crates.io" => {
            (segments.len() == 3
                && segments[0] == "crates"
                && !segments[1].is_empty()
                && segments[2].ends_with(".crate"))
                || (segments.len() == 4
                    && segments[0] == "crates"
                    && !segments[1].is_empty()
                    && segments[3] == "download")
        }
        "github.com" => {
            segments.len() >= 5
                && !segments[0].is_empty()
                && !segments[1].is_empty()
                && (segments[2] == "archive"
                    || (segments[2] == "releases" && segments[3] == "download"))
        }
        "codeload.github.com" => {
            segments.len() >= 5
                && !segments[0].is_empty()
                && !segments[1].is_empty()
                && matches!(segments[2], "tar.gz" | "zip" | "tar.bz2" | "tar.xz")
                && !segments[3].is_empty()
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn drv(name: &str, output: &str, inputs: Value, env: Value) -> Value {
        json!({
            "name": name,
            "outputs": { "out": { "path": output } },
            "inputDrvs": inputs,
            "inputSrcs": [],
            "builder": "/nix/store/builder-bash/bin/bash",
            "args": ["-e", "/nix/store/builder.sh"],
            "system": "x86_64-linux",
            "env": env,
        })
    }

    fn guest(roots: &[&str], present: &[&str], derivations: Value) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "roots": roots,
            "present": present,
            "derivations": derivations,
        }))
        .unwrap()
    }

    fn source_derivation(url: &str, hash: &str, algo: &str) -> Value {
        json!({
            "name": "source",
            "outputs": {
                "out": {
                    "path": "/nix/store/1ywfd8lqfpvrvij8dyc4nrznrgqvhl7h-source",
                    "hash": hash,
                    "hashAlgo": algo,
                }
            },
            "inputDrvs": {},
            "inputSrcs": [],
            "builder": "builtin:fetchurl",
            "args": [],
            "system": "builtin",
            "env": {
                "url": url,
                "urls": url,
                "outputHash": hash,
                "outputHashAlgo": "sha256",
                "outputHashMode": if algo == "r:sha256" { "recursive" } else { "flat" },
                "unpack": "",
                "name": "source",
            },
        })
    }

    const SOURCE_PATH: &str = "/nix/store/1ywfd8lqfpvrvij8dyc4nrznrgqvhl7h-source";
    const HASH: &str = "6571b1a63a90abeaa5c440cce2d58e175847199b32decfcad1cd9b231324cb5d";

    #[test]
    fn maps_real_derivation_json_to_exact_output_dependencies() {
        let fetch = source_derivation(
            "https://github.com/apache/thrift/archive/refs/tags/v0.25.0.tar.gz",
            HASH,
            "r:sha256",
        );
        let hello = drv(
            "hello-2.12.3",
            "/nix/store/dcg4mi1h810kl0q5skk995b8nb2idg1g-hello-2.12.3",
            json!({
                "/nix/store/1ywfd8lqfpvrvij8dyc4nrznrgqvhl7h-source.drv": {
                    "outputs": ["out"],
                    "dynamicOutputs": {},
                }
            }),
            json!({ "name": "hello-2.12.3", "out": "/nix/store/dcg4mi1h810kl0q5skk995b8nb2idg1g-hello-2.12.3" }),
        );
        let bytes = guest(
            &["/nix/store/rn7g165i9hzzznzrlh53gli2nfzmf97n-hello-2.12.3.drv"],
            &[],
            json!({
                "/nix/store/rn7g165i9hzzznzrlh53gli2nfzmf97n-hello-2.12.3.drv": hello,
                "/nix/store/1ywfd8lqfpvrvij8dyc4nrznrgqvhl7h-source.drv": fetch,
            }),
        );
        let plan: Value = serde_json::from_slice(&plan(&bytes).unwrap()).unwrap();
        assert_eq!(
            plan["roots"],
            json!(["/nix/store/dcg4mi1h810kl0q5skk995b8nb2idg1g-hello-2.12.3"])
        );
        let hello_node = &plan["nodes"]["/nix/store/dcg4mi1h810kl0q5skk995b8nb2idg1g-hello-2.12.3"];
        assert_eq!(hello_node["deps"], json!([SOURCE_PATH]));
        assert_eq!(hello_node["present"], json!(false));
        assert!(hello_node.get("source").is_none());
        let source = &plan["nodes"][SOURCE_PATH];
        assert_eq!(source["present"], json!(false));
        assert_eq!(source["deps"], json!([]));
        assert_eq!(source["source"]["unpack"], json!(true));
        assert_eq!(source["source"]["hash"], json!(format!("sha256:{HASH}")));
        assert_eq!(
            source["source"]["url"],
            json!("https://github.com/apache/thrift/archive/refs/tags/v0.25.0.tar.gz")
        );
    }

    #[test]
    fn selects_only_the_required_named_output() {
        let lib = json!({
            "name": "lib",
            "outputs": {
                "out": { "path": "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-lib" },
                "dev": { "path": "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-lib-dev" },
            },
            "inputDrvs": {},
            "env": {},
        });
        let app = drv(
            "app",
            "/nix/store/cccccccccccccccccccccccccccccccc-app",
            json!({
                "/nix/store/dddddddddddddddddddddddddddddddd-lib.drv": {
                    "outputs": ["dev"],
                    "dynamicOutputs": {},
                }
            }),
            json!({}),
        );
        let bytes = guest(
            &["/nix/store/qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq-app.drv"],
            &[],
            json!({
                "/nix/store/qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq-app.drv": app,
                "/nix/store/dddddddddddddddddddddddddddddddd-lib.drv": lib,
            }),
        );
        let plan: Value = serde_json::from_slice(&plan(&bytes).unwrap()).unwrap();
        let nodes = plan["nodes"].as_object().unwrap();
        assert!(nodes.contains_key("/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-lib-dev"));
        assert!(!nodes.contains_key("/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-lib"));
        assert_eq!(
            nodes["/nix/store/cccccccccccccccccccccccccccccccc-app"]["deps"],
            json!(["/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-lib-dev"])
        );
    }

    #[test]
    fn rejects_or_omits_noncanonical_source_urls() {
        assert!(fetch_url("http://github.com/a/b/archive/x.tar.gz").is_none());
        assert!(fetch_url("https://user@github.com/a/b/archive/x.tar.gz").is_none());
        assert!(fetch_url("https://github.com:8443/a/b/archive/x.tar.gz").is_none());
        assert!(fetch_url("https://github.com/a/b/archive/x.tar.gz?token=1").is_none());
        assert!(fetch_url("https://github.com/a/b/archive/x.tar.gz#frag").is_none());
        assert!(fetch_url("https://github.com.evil.example/a/b/archive/x.tar.gz").is_none());
        assert!(fetch_url("https://127.0.0.1/a.tar.gz").is_none());
        assert!(fetch_url("https://github.com/../../etc/passwd").is_none());
        assert_eq!(
            fetch_url("https://github.com:443/a/b/archive/x.tar.gz").as_deref(),
            Some("https://github.com/a/b/archive/x.tar.gz")
        );
        assert!(!source_url("https://cache.nixos.org/nix/store/x"));
        assert!(!source_url("https://github.com/a/b/raw/x"));
        assert!(source_url(
            "https://static.crates.io/crates/notify-types/2.1.0/download"
        ));
        assert!(source_url(
            "https://static.rust-lang.org/dist/2026-01-01/rustc.tar.xz"
        ));

        let fetch = source_derivation(
            "https://github.com.evil.example/a/b/archive/x.tar.gz",
            HASH,
            "sha256",
        );
        let bytes = guest(
            &["/nix/store/1ywfd8lqfpvrvij8dyc4nrznrgqvhl7h-source.drv"],
            &[],
            json!({
                "/nix/store/1ywfd8lqfpvrvij8dyc4nrznrgqvhl7h-source.drv": fetch,
            }),
        );
        let plan: Value = serde_json::from_slice(&plan(&bytes).unwrap()).unwrap();
        assert!(plan["nodes"][SOURCE_PATH].get("source").is_none());
    }

    #[test]
    fn normalizes_deterministically_and_never_serializes_builder_or_env() {
        let fetch = source_derivation(
            "https://static.crates.io/crates/notify-types/2.1.0/download",
            HASH,
            "sha256",
        );
        let app = drv(
            "app",
            "/nix/store/cccccccccccccccccccccccccccccccc-app",
            json!({
                "/nix/store/1ywfd8lqfpvrvij8dyc4nrznrgqvhl7h-source.drv": {
                    "outputs": ["out"],
                    "dynamicOutputs": {},
                }
            }),
            json!({ "secret": "do-not-copy" }),
        );
        let first = guest(
            &["/nix/store/qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq-app.drv"],
            &[],
            json!({
                "/nix/store/qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq-app.drv": app,
                "/nix/store/1ywfd8lqfpvrvij8dyc4nrznrgqvhl7h-source.drv": fetch,
            }),
        );
        let app2 = drv(
            "app",
            "/nix/store/cccccccccccccccccccccccccccccccc-app",
            json!({
                "/nix/store/1ywfd8lqfpvrvij8dyc4nrznrgqvhl7h-source.drv": {
                    "dynamicOutputs": {},
                    "outputs": ["out"],
                }
            }),
            json!({ "secret": "do-not-copy" }),
        );
        let second = guest(
            &["/nix/store/qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq-app.drv"],
            &[],
            json!({
                "/nix/store/1ywfd8lqfpvrvij8dyc4nrznrgqvhl7h-source.drv": fetch,
                "/nix/store/qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq-app.drv": app2,
            }),
        );
        let first = plan(&first).unwrap();
        let second = plan(&second).unwrap();
        assert_eq!(first, second);
        let text = String::from_utf8(first).unwrap();
        for forbidden in [
            "builtin:fetchurl",
            "builder",
            "args",
            "env",
            "do-not-copy",
            "inputSrcs",
        ] {
            assert!(!text.contains(forbidden), "plan leaked {forbidden}");
        }
        let plan: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(plan["nodes"][SOURCE_PATH]["source"]["unpack"], json!(false));
    }

    #[test]
    fn empty_plan_only_when_every_root_output_is_present() {
        let app = drv(
            "app",
            "/nix/store/cccccccccccccccccccccccccccccccc-app",
            json!({}),
            json!({}),
        );
        let root = "/nix/store/qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq-app.drv";
        let all_present = guest(
            &[root],
            &["/nix/store/cccccccccccccccccccccccccccccccc-app"],
            json!({ root: app.clone() }),
        );
        assert!(plan(&all_present).unwrap().is_empty());
        let none_present = guest(&[root], &[], json!({ root: app }));
        assert!(!plan(&none_present).unwrap().is_empty());
        let no_roots = guest(&[], &[], json!({}));
        assert!(plan(&no_roots).unwrap().is_empty());
    }

    #[test]
    fn fails_closed_on_dynamic_unknown_or_missing_graph_parts() {
        let root = "/nix/store/qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq-app.drv";
        let app = drv(
            "app",
            "/nix/store/cccccccccccccccccccccccccccccccc-app",
            json!({
                "/nix/store/dddddddddddddddddddddddddddddddd-lib.drv": {
                    "outputs": ["dev"],
                    "dynamicOutputs": { "out": "/nix/store/x" },
                }
            }),
            json!({}),
        );
        let dynamic = guest(&[root], &[], json!({ root: app }));
        assert!(plan(&dynamic).is_err());

        let app = drv(
            "app",
            "/nix/store/cccccccccccccccccccccccccccccccc-app",
            json!({
                "/nix/store/dddddddddddddddddddddddddddddddd-lib.drv": {
                    "outputs": ["missing"],
                    "dynamicOutputs": {},
                }
            }),
            json!({}),
        );
        let unknown = guest(&[root], &[], json!({ root: app }));
        assert!(plan(&unknown).is_err());

        let missing = guest(&[root], &[], json!({}));
        assert!(plan(&missing).is_err());
    }

    #[test]
    fn accepts_shared_dependencies_and_cycles_without_repeating_nodes() {
        let shared = json!({
            "name": "shared",
            "outputs": { "out": { "path": "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-shared" } },
            "inputDrvs": {},
            "env": {},
        });
        let a = drv(
            "a",
            "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-a",
            json!({
                "/nix/store/ffffffffffffffffffffffffffffffff-shared.drv": {
                    "outputs": ["out"], "dynamicOutputs": {},
                },
                "/nix/store/gggggggggggggggggggggggggggggggg-b.drv": {
                    "outputs": ["out"], "dynamicOutputs": {},
                }
            }),
            json!({}),
        );
        let b = drv(
            "b",
            "/nix/store/cccccccccccccccccccccccccccccccc-b",
            json!({
                "/nix/store/ffffffffffffffffffffffffffffffff-shared.drv": {
                    "outputs": ["out"], "dynamicOutputs": {},
                },
                "/nix/store/hhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhh-a.drv": {
                    "outputs": ["out"], "dynamicOutputs": {},
                }
            }),
            json!({}),
        );
        let bytes = guest(
            &["/nix/store/hhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhh-a.drv"],
            &[],
            json!({
                "/nix/store/hhhhhhhhhhhhhhhhhhhhhhhhhhhhhhhh-a.drv": a,
                "/nix/store/gggggggggggggggggggggggggggggggg-b.drv": b,
                "/nix/store/ffffffffffffffffffffffffffffffff-shared.drv": shared,
            }),
        );
        let plan: Value = serde_json::from_slice(&plan(&bytes).unwrap()).unwrap();
        assert_eq!(plan["nodes"].as_object().unwrap().len(), 3);
    }
}
