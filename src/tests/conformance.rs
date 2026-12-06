//! Replays the language-neutral server fixtures in `conformance/push.json`
//! against an in-memory server. See `conformance/README.md` for the schema.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;

use bytes::Bytes;
use http_body_util::BodyExt as _;
use prost::Message;
use serde_json::Value;
use serde_json::json;
use shelter_proto::pb;
use shelter_proto::pb::ref_update_result::Outcome;
use tower::ServiceExt as _;
use treat::axum::Router;
use treat::axum::body::Body;
use treat::axum::http::Request;

use super::TestStore;
use crate::server::project::Limits;

/// Every case runs against a fresh project at this path.
pub const PROJECT_PATH: &str = "alice/demo";

pub fn load(file: &str) -> Vec<Value> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("conformance")
        .join(file);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("{path:?}: {err}"));
    let cases: Vec<Value> =
        serde_json::from_str(&text).unwrap_or_else(|err| panic!("{path:?}: {err}"));
    let mut names = HashSet::new();
    for case in &cases {
        let name = case["name"].as_str().expect("case without a name");
        assert!(
            names.insert(name.to_owned()),
            "{file}: duplicate case name {name:?}"
        );
        assert!(
            case["description"].as_str().is_some_and(|d| !d.is_empty()),
            "{file}: case {name:?} has no description"
        );
    }
    cases
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    body: Vec<u8>,
) -> (u16, Bytes, Option<String>) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::from(body))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let code_header = response
        .headers()
        .get("shelter-error-code")
        .map(|value| value.to_str().unwrap().to_owned());
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, body, code_header)
}

fn hex_bytes(value: &Value) -> Result<Bytes, String> {
    let text = value
        .as_str()
        .ok_or_else(|| format!("expected a hex string, got {value}"))?;
    hex::decode(text)
        .map(Bytes::from)
        .map_err(|err| format!("{text:?}: {err}"))
}

/// `null`/absent = unset; an array of hex terms = a set `RefTarget`.
fn ref_target(value: Option<&Value>) -> Result<Option<pb::RefTarget>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(terms)) => Ok(Some(pb::RefTarget {
            terms: terms.iter().map(hex_bytes).collect::<Result<_, _>>()?,
        })),
        Some(other) => Err(format!("bad ref target {other}")),
    }
}

fn target_json(target: &Option<pb::RefTarget>) -> Value {
    match target {
        None => Value::Null,
        Some(target) => json!(target.terms.iter().map(hex::encode).collect::<Vec<_>>()),
    }
}

fn outcome_name(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Updated => "UPDATED",
        Outcome::Unchanged => "UNCHANGED",
        Outcome::Stale => "STALE",
        Outcome::Invalid => "INVALID",
        Outcome::NotAttempted => "NOT_ATTEMPTED",
    }
}

/// Pack IDs: `@label` refers to the `pack_id` of an earlier upload step
/// saved under `label`; anything else is sent literally.
fn pack_ids(value: Option<&Value>, saved: &HashMap<String, String>) -> Result<Vec<String>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    value
        .as_array()
        .ok_or("packs must be an array")?
        .iter()
        .map(|id| {
            let id = id.as_str().ok_or("pack ids must be strings")?;
            match id.strip_prefix('@') {
                Some(label) => saved
                    .get(label)
                    .cloned()
                    .ok_or_else(|| format!("unknown pack label {label:?}")),
                None => Ok(id.to_owned()),
            }
        })
        .collect()
}

fn ref_updates(value: Option<&Value>) -> Result<Vec<pb::RefUpdate>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    value
        .as_array()
        .ok_or("updates must be an array")?
        .iter()
        .map(|update| {
            Ok(pb::RefUpdate {
                name: update["name"]
                    .as_str()
                    .ok_or("update without a name")?
                    .to_owned(),
                expected: ref_target(update.get("expected"))?,
                new_target: ref_target(update.get("new_target"))?,
                force: update["force"].as_bool().unwrap_or(false),
            })
        })
        .collect()
}

/// Compares the subset of `actual` named by the keys of `expected`.
fn check_fields(what: &str, actual: &Value, expected: &Value) -> Result<(), String> {
    for (key, value) in expected.as_object().ok_or("expect must be an object")? {
        if &actual[key] != value {
            return Err(format!(
                "{what}: {key}: expected {value}, got {}",
                actual[key]
            ));
        }
    }
    Ok(())
}

/// Splits a response into the JSON the fixtures compare: on success the
/// decoded message (via `success`), otherwise `{status, error}`.
fn response_json(
    status: u16,
    body: Bytes,
    code_header: Option<String>,
    success: impl FnOnce(Bytes) -> Result<Value, String>,
) -> Result<Value, String> {
    if status == 200 {
        let mut value = success(body)?;
        value["status"] = json!(200);
        return Ok(value);
    }
    let error = pb::Error::decode(body)
        .map_err(|err| format!("status {status}: undecodable error body: {err}"))?;
    if code_header.as_deref() != Some(error.code.as_str()) {
        return Err(format!(
            "error code header {code_header:?} differs from body code {:?}",
            error.code
        ));
    }
    Ok(json!({ "status": status, "error": error.code, "error_message": error.message }))
}

async fn run_step(
    app: &Router,
    step: &Value,
    saved: &mut HashMap<String, String>,
) -> Result<(), String> {
    let project = format!("/api/shelter/v1/projects/{PROJECT_PATH}");
    let expect = &step["expect"];
    match step["op"].as_str().ok_or("step without op")? {
        "upload" => {
            let pack = hex_bytes(&step["pack"])?;
            let bases = pack_ids(step.get("bases"), saved)?;
            let query: Vec<String> = bases.iter().map(|base| format!("base={base}")).collect();
            let uri = if query.is_empty() {
                format!("{project}/packs")
            } else {
                format!("{project}/packs?{}", query.join("&"))
            };
            let (status, body, code) = call(app, "POST", &uri, pack.to_vec()).await;
            let actual = response_json(status, body, code, |body| {
                let response = pb::PackUploadResponse::decode(body).map_err(|e| e.to_string())?;
                if let Some(label) = step["save_as"].as_str() {
                    saved.insert(label.to_owned(), response.pack_id.clone());
                }
                Ok(json!({
                    "pack_id_empty": response.pack_id.is_empty(),
                    "objects_received": response.objects_received,
                    "objects_stored": response.objects_stored,
                    "commits_stored": response.commits_stored,
                }))
            })?;
            check_fields("upload", &actual, expect)
        }
        "push" => {
            let request = &step["request"];
            let pack = match request.get("pack") {
                Some(pack) => hex_bytes(pack)?,
                None => Bytes::new(),
            };
            let push = pb::PushRequest {
                packs: pack_ids(request.get("packs"), saved)?,
                bookmarks: ref_updates(request.get("bookmarks"))?,
                tags: ref_updates(request.get("tags"))?,
                proposals: ref_updates(request.get("proposals"))?,
                description: request["description"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                client: "conformance".into(),
                pack,
                ..Default::default()
            };
            let (status, body, code) = call(
                app,
                "POST",
                &format!("{project}/push"),
                push.encode_to_vec(),
            )
            .await;
            let actual = response_json(status, body, code, |body| {
                let response = pb::PushResponse::decode(body).map_err(|e| e.to_string())?;
                let results: Vec<Value> = response
                    .results
                    .iter()
                    .map(|result| {
                        json!({
                            "name": result.name,
                            "kind": result.kind().as_str_name(),
                            "outcome": outcome_name(result.outcome()),
                            "actual": target_json(&result.actual),
                            "message": result.message,
                        })
                    })
                    .collect();
                Ok(json!({
                    "accepted": response.accepted,
                    "op_seq": response.op_seq,
                    "message": response.message,
                    "results": results,
                }))
            })?;
            check_fields("push", &actual, expect)
        }
        "view" => {
            let (status, body, _) = call(app, "GET", &format!("{project}/view"), vec![]).await;
            if status != 200 {
                return Err(format!("view: status {status}"));
            }
            let view = pb::View::decode(body).map_err(|e| e.to_string())?;
            let refs = |refs: &[pb::Ref]| -> BTreeMap<String, Value> {
                refs.iter()
                    .map(|r| (r.name.clone(), target_json(&r.target)))
                    .collect()
            };
            let actual = json!({
                "op_seq": view.op_seq,
                "bookmarks": refs(&view.bookmarks),
                "tags": refs(&view.tags),
                "proposals": refs(&view.proposals),
            });
            check_fields("view", &actual, expect)
        }
        "has" => {
            let commit_ids = step["commit_ids"]
                .as_array()
                .ok_or("has without commit_ids")?
                .iter()
                .map(hex_bytes)
                .collect::<Result<_, _>>()?;
            let request = pb::HasRequest { commit_ids };
            let (status, body, _) = call(
                app,
                "POST",
                &format!("{project}/has"),
                request.encode_to_vec(),
            )
            .await;
            if status != 200 {
                return Err(format!("has: status {status}"));
            }
            let response = pb::HasResponse::decode(body).map_err(|e| e.to_string())?;
            check_fields(
                "has",
                &json!({ "bitmap": hex::encode(&response.bitmap) }),
                expect,
            )
        }
        other => Err(format!("unknown op {other:?}")),
    }
}

/// Runs one case on a fresh server; returns the first failing step.
pub async fn run_case(case: &Value) -> Result<(), String> {
    let store = TestStore::new().await;
    let state = store.state(Limits::default()).await;
    let app = super::router(state.clone());
    let create = pb::CreateProjectRequest {
        object_format: Some(pb::ObjectFormat {
            name: "git".into(),
            object_id_length: 20,
            change_id_length: 16,
            root_commit_id: Bytes::from(vec![0; 20]),
            root_change_id: Bytes::from(vec![0; 16]),
            empty_tree_id: Bytes::from(
                hex::decode("4b825dc642cb6eb9a060e54bf8d69288fbee4904").unwrap(),
            ),
        }),
        ..Default::default()
    };
    let (status, body, _) = call(
        &app,
        "POST",
        &format!("/api/shelter/v1/projects/{PROJECT_PATH}"),
        create.encode_to_vec(),
    )
    .await;
    if status != 201 {
        return Err(format!("creating the project failed: {status} {body:?}"));
    }
    // The fixtures test the protocol, not the reference server's Trunk rules: some push
    // conflicted commits to the default bookmark.
    let rules = super::TrunkRules {
        admin_push: true,
        signed: false,
        no_conflicts: false,
    };
    super::set_trunk_rules(&state, PROJECT_PATH, rules).await;
    let mut saved = HashMap::new();
    let steps = case["setup"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|step| ("setup", step))
        .chain(
            case["steps"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|step| ("steps", step)),
        );
    for (index, (section, step)) in steps.enumerate() {
        run_step(&app, step, &mut saved)
            .await
            .map_err(|err| format!("{section} step {index} ({}): {err}", step["op"]))?;
    }
    Ok(())
}

#[tokio::test]
async fn push() {
    let cases = load("push.json");
    assert!(!cases.is_empty());
    let mut failures = Vec::new();
    for case in &cases {
        if let Err(err) = run_case(case).await {
            failures.push(format!("{}: {err}", case["name"].as_str().unwrap()));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} cases in push.json failed:\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n")
    );
}
