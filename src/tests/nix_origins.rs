//! Where an option comes from, evaluated in real VMs. These need what the tests of playpen-nix need, and
//! skip themselves without it. nixpkgs itself is only in the tests of playpen-nix: here a small module
//! system has what [`nix_origins`](crate::server::nix_origins) asks of it.

use jj_lib::backend::CommitId;
use serde_json::{Value, json};
use treat::axum::http::StatusCode;

use super::Answer as _;
use super::ci_debug::vm::{local, runner};
use super::fixture::ProjectFixture;
use super::objects::Objects;
use super::visibility::set_visibility;
use super::{TestUser, create_project, project_row, project_uri, send_as, set_owner, update};
use crate::server::ci_shelter_pins;
use crate::server::enums::ProjectVisibility;
use crate::server::lock_update::shelter_commit::ShelterCommit;
use crate::server::proposals::rows;
use crate::server::storage::ProjectPath;

/// The parts of nixpkgs' `lib` that make a configuration: the lowest priority wins, and lists are joined.
const LIB: &str = r#"let
  inherit (builtins) all attrNames concatLists concatMap filter head isAttrs isList isPath mapAttrs tail;
  mkOverride = priority: content: { _type = "override"; inherit priority content; };
  wrap = type: name: condition: content: { _type = type; ${name} = condition; inherit content; };
  lib = {
    inherit mkOverride;
    mkForce = mkOverride 50;
    mkDefault = mkOverride 1000;
    mkIf = wrap "if" "condition";
    mkMerge = contents: { _type = "merge"; inherit contents; };
    # As in nixpkgs, where `collectModules` has no place of its own.
    modules = { evalModules = null; } // mapAttrs (_: f: f) {
      collectModules = modulesPath: modules: args: map (load args) modules;
    };
    genAttrs = names: f: builtins.listToAttrs (map (name: { inherit name; value = f name; }) names);
  };
  load = args: m:
    let isFile = isPath m || builtins.isString m; v = if isFile then import m else m; in
    { _file = if isFile then toString m else v._file or "<unknown-file>";
      config = let c = if builtins.isFunction v then v args else v; in removeAttrs c [ "_file" ]; };
  peel = p: v:
    let type = if isAttrs v then v._type or null else null; in
    if type == "override" then [ { priority = if p == null then v.priority else p; value = v.content; } ]
    else if type == "merge" then concatMap (peel p) v.contents
    else if type == "if" then (if v.condition then peel p v.content else [ ])
    else [ { priority = if p == null then 100 else p; value = v; } ];
  at = path: v:
    if path == [ ] then peel null v
    else if isAttrs v && v ? ${head path} then at (tail path) v.${head path}
    else [ ];
in
{ modules, options, declared }:
let
  collected = lib.modules.collectModules "" modules { inherit lib config; };
  evaluated = path: tree:
    if tree ? default || tree ? type then
      let
        found = concatMap (m: at path m.config) collected
          ++ (if tree ? default then [ { priority = 1500; value = tree.default; } ] else [ ]);
        highest = builtins.foldl' (a: d: if d.priority < a then d.priority else a) 9999 found;
        won = map (d: d.value) (filter (d: d.priority == highest) found);
      in
      tree // {
        _type = "option";
        declarations = [ declared ];
        highestPrio = highest;
        value = if isList (head won) then concatLists won else head won;
      }
    else mapAttrs (name: evaluated (path ++ [ name ])) tree;
  all' = evaluated [ ] options;
  config = mapAttrs (_: values) all';
  values = tree: if tree._type or null == "option" then tree.value else mapAttrs (_: values) tree;
  type = { getSubModules = modules; functor.payload = { }; };
in
{
  inherit config lib;
  options = all' // {
    _module.args = { _type = "option"; value = { moduleType = type; extendModules = throw "unused"; }; };
  };
}
"#;

const SHARED: &str = r#"{ lib, ... }: {
  services.web.enable = lib.mkDefault true;
  services.web.ports = [ 443 ];
}
"#;

const FLAKE: &str = r#"{
  inputs.shared = { url = "git+https://shelter.test/alice/shared.git"; flake = false; };
  outputs = { self, shared }: {
    homeConfigurations."nea@web" = self.nixosConfigurations.web;
    nixosConfigurations.web = import "${shared}/lib.nix" {
      declared = "${shared}/lib.nix";
      options.services.web = {
        enable = { type.description = "boolean"; default = false; };
        ports = { type.description = "list"; default = [ ]; };
        greeting = { type.description = "string"; default = "hi"; };
        never = { type.description = "string"; };
        long = { type.description = builtins.concatStringsSep " " (builtins.genList toString 9999); default = 1; };
      };
      modules = [
        "${shared}/web.nix"
        ./host.nix
        ./hostile.nix
        { _file = "/nix/store/00000000000000000000000000000000-elsewhere/x.nix"; }
      ];
    };
  };
}
"#;

const HOST: &str = r#"{ lib, config, ... }: {
  services.web = { enable = lib.mkForce false; } // lib.genAttrs [ "ports" ] (_: [ 80 ]);
}
"#;

/// Everything that a value can do to whoever looks at it.
const HOSTILE: &str = r#"{ lib, ... }:
let
  cycle = { inherit cycle; };
  deep = n: { inherit n; next = deep (n + 1); };
in
{
  services.web.greeting = lib.mkMerge [
    (lib.mkOverride 90 (throw "thrown"))
    (lib.mkOverride 91 (abort "aborted"))
    (lib.mkOverride 92 (x: x))
    (lib.mkOverride 93 { type = "derivation"; name = "tool"; drvPath = abort "drv"; outPath = abort "out"; })
    (lib.mkOverride 94 [ cycle (deep 0) (throw "inside") ])
    (lib.mkOverride 95 { __toString = self: "called"; type = throw "type"; plain = 1; })
    (lib.mkOverride 96 (builtins.genList (n: "entry ${toString n}") 100000))
    (lib.mkOverride 97 (builtins.readFile /etc/passwd))
    (lib.mkOverride 98 {}.missing)
    (lib.mkIf false (abort "off"))
    (lib.mkOverride "high" "text")
    (lib.mkOverride 99 "fine")
  ];
  services.web.never = lib.mkMerge [
    (lib.mkDefault (let x = x; in x))
    "fine"
  ];
}
"#;

/// alice/web, with a runner, and its input alice/shared.
async fn web() -> Option<(ProjectFixture, String, String)> {
    let (f, _runner) = local("alice/web", runner).await?;
    let state = &f.state;
    create_project(&f.app, "alice/shared").await;
    set_owner(state, "alice/shared", &f.alice).await;
    let mut objects = Objects::new();
    let shared = objects.commit_files(1, &[], "shared", &[("lib.nix", LIB), ("web.nix", SHARED)]);
    let push = super::push_request(objects.finish(), vec![update("main", None, Some(&shared))]);
    let uri = format!("{}/push", project_uri("alice/shared"));
    let body = prost::Message::encode_to_vec(&push);
    send_as(&f.app, "POST", &uri, Some(&f.alice.bearer()), body)
        .await
        .expect(StatusCode::OK);

    let path = ProjectPath::parse("alice/shared").unwrap();
    let snapshot = state.registry.snapshot(&path).await.unwrap();
    let locked = ShelterCommit::at(&snapshot, CommitId::new(shared.to_vec())).await;
    let url = format!("{}/alice/shared.git", state.auth_runtime.origin);
    let lock = json!({
        "version": 7, "root": "root",
        "nodes": {
            "root": { "inputs": { "shared": "shared" } },
            "shared": {
                "flake": false,
                "locked": {
                    "type": "git", "url": url, "rev": hex::encode(&shared),
                    "narHash": locked.unwrap().meta.nar_hash, "lastModified": 1, "revCount": 1,
                },
                "original": { "type": "git", "url": url },
            },
        },
    });
    let flake = FLAKE.replace("https://shelter.test", &state.auth_runtime.origin);
    let files = [
        ("flake.nix", flake.as_str()),
        ("flake.lock", &lock.to_string()),
        ("host.nix", HOST),
        ("hostile.nix", HOSTILE),
    ];
    let commit = f.push_files(&files).await;
    let (web, target) = (
        rows::project_id(&*f.project().await),
        project_row(state, "alice/shared").await.id.unwrap(),
    );
    ci_shelter_pins::grant_input_access(state, &target, &web, &f.alice.user.id)
        .await
        .unwrap();
    Some((f, hex::encode(commit), hex::encode(shared)))
}

async fn origins(f: &ProjectFixture, caller: &TestUser, option: &str) -> (StatusCode, Value) {
    let attr = format!("nixosConfigurations.web.config.{option}");
    f.post(caller, "flake/origins", json!({ "attrPath": attr }))
        .await
}

/// The project, input, path, line, priority and `won` of each definition.
fn places(answer: &Value) -> Vec<Value> {
    let place = |definition: &Value| {
        let file = &definition["file"];
        json!([
            file["project"],
            file["commit"],
            file["input"],
            file["path"],
            definition["line"],
            definition["priority"],
            definition["won"],
            definition["value"]["json"],
        ])
    };
    let definitions = answer["definitions"].as_array();
    definitions.expect("an answer").iter().map(place).collect()
}

#[tokio::test]
async fn an_option_links_to_the_files_that_its_viewer_may_read() {
    let Some((f, commit, shared)) = web().await else {
        return;
    };
    let answer = origins(&f, &f.alice, "services.web.enable")
        .await
        .expect(StatusCode::OK);
    let expected = [
        json!(["alice/web", commit, null, "host.nix", 2, 50, true, "false"]),
        json!([
            "alice/shared",
            shared,
            "shared",
            "web.nix",
            2,
            1000,
            false,
            "true"
        ]),
        json!([
            "alice/shared",
            shared,
            "shared",
            "lib.nix",
            null,
            1500,
            false,
            "false"
        ]),
    ];
    assert_eq!(places(&answer), expected, "{answer:#}");
    assert_eq!(answer["value"]["json"], "false");
    assert_eq!(
        (&answer["option"], &answer["optionType"]),
        (&json!("services.web.enable"), &json!("boolean"))
    );
    assert_eq!(
        (&answer["cached"], &answer["omitted"]),
        (&json!(false), &json!(0))
    );

    // Two definitions of the same priority are both part of the value.
    let ports = origins(&f, &f.alice, "services.web.ports")
        .await
        .expect(StatusCode::OK);
    assert_eq!(ports["value"]["json"], "[443,80]");
    let won = ports["definitions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|found| found["won"] == true);
    assert_eq!(won.count(), 2, "{ports:#}");

    // `lib` built the attribute set, but the file of the project has it.
    let own = places(&ports)
        .into_iter()
        .find(|place| place[3] == "host.nix");
    assert_eq!(own.unwrap()[4], 2, "{ports:#}");
    let below = origins(&f, &f.alice, "services.web.ports.first").await;
    let below = below.expect(StatusCode::OK);
    assert_eq!(below["option"], "services.web.ports");
    assert!(
        places(&below).iter().all(|place| place[6] == false),
        "{below:#}"
    );
    let long = origins(&f, &f.alice, "services.web.long")
        .await
        .expect(StatusCode::OK);
    assert!(long["optionType"].as_str().unwrap().len() <= 200);
    let home = json!({ "attrPath": "homeConfigurations.\"nea@web\".config.services.web.enable" });
    let home = f
        .post(&f.alice, "flake/origins", home)
        .await
        .expect(StatusCode::OK);
    assert_eq!(home["value"]["json"], "false");

    // Everybody reads both projects, so bob gets the same, from the cache.
    let (status, bobs) = origins(&f, &f.bob, "services.web.enable").await;
    assert_eq!((status, places(&bobs)), (StatusCode::OK, expected.to_vec()));
    assert_eq!(bobs["cached"], true);

    // Who can't read the input sees nothing of the evaluation, cached or not. The server's admin does.
    set_visibility(&f.state, "alice/shared", ProjectVisibility::Private).await;
    for option in ["services.web.enable", "services.web.greeting"] {
        let (status, refused) = origins(&f, &f.bob, option).await;
        assert_eq!(
            (status, &refused["code"]),
            (StatusCode::FORBIDDEN, &json!("ci_output_hidden")),
            "{refused}"
        );
        assert!(!refused.to_string().contains("shared"), "{refused}");
    }
    for reader in [&f.alice, &f.dave] {
        let (_, answer) = origins(&f, reader, "services.web.enable").await;
        assert_eq!(places(&answer), expected);
    }
    // An outsider doesn't learn that there is a project, and a visitor can't start a VM.
    set_visibility(&f.state, "alice/web", ProjectVisibility::Private).await;
    let (status, _) = origins(&f, &f.bob, "services.web.enable").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    set_visibility(&f.state, "alice/shared", ProjectVisibility::Public).await;
    set_visibility(&f.state, "alice/web", ProjectVisibility::Public).await;
    let uri = "/api/v1/projects/alice/web/flake/origins";
    let body = json!({ "attrPath": "nixosConfigurations.web.config.services.web.enable" });
    let reply = send_as(&f.app, "POST", uri, None, body.to_string()).await;
    assert!(!reply.status.is_success(), "{}", reply.status);

    let (status, none) = origins(&f, &f.alice, "services.web.nothing").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{none}");
    assert!(none.to_string().contains("no such option"), "{none}");
}

#[tokio::test]
async fn a_hostile_definition_hides_no_other() {
    let Some((f, commit, _)) = web().await else {
        return;
    };
    let answer = origins(&f, &f.alice, "services.web.greeting")
        .await
        .expect(StatusCode::OK);
    let definitions = answer["definitions"].as_array().unwrap();
    let find = |priority: i64| {
        let found = definitions
            .iter()
            .find(|found| found["priority"] == priority);
        found.unwrap_or_else(|| panic!("no {priority}: {answer:#}"))
    };
    let json_of = |priority: i64| {
        find(priority)["value"]["json"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };
    let error_of = |priority: i64| {
        find(priority)["value"]["error"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };
    // Eleven of its own without the one that is off, and the default.
    assert_eq!(definitions.len(), 12, "{answer:#}");
    assert_eq!(error_of(90), "it throws an error");
    assert!(error_of(91).contains("aborted"), "{}", error_of(91));
    assert_eq!(json_of(92), "\"<lambda>\"");
    assert_eq!(json_of(93), r#"{"_type":"derivation","name":"tool"}"#);
    assert!(json_of(94).contains("_truncated") && json_of(94).contains("<eval-error>"));
    assert!(
        json_of(95).contains("\"plain\": 1") || json_of(95).contains("\"plain\":1"),
        "{}",
        json_of(95)
    );
    assert!(json_of(96).contains("more>"));
    assert!(!json_of(97).contains("root:"), "{}", json_of(97));
    assert!(error_of(98).contains("missing"), "{}", error_of(98));
    assert_eq!(json_of(99), "\"fine\"");
    // Nothing wins where one has no priority, and the file is there all the same.
    for found in definitions
        .iter()
        .filter(|found| found["isDefault"] == false)
    {
        assert_eq!(found["won"], false, "{found}");
        assert_eq!(
            (&found["file"]["path"], &found["file"]["commit"]),
            (&json!("hostile.nix"), &json!(commit))
        );
    }
    assert!(
        answer["value"]["json"].is_null() && answer["value"]["error"].is_string(),
        "{answer:#}"
    );

    let circular = origins(&f, &f.alice, "services.web.never")
        .await
        .expect(StatusCode::OK);
    assert_eq!(circular["value"]["json"], "\"fine\"");
    let [won, stuck] = circular["definitions"].as_array().unwrap().as_slice() else {
        panic!("{circular:#}")
    };
    assert_eq!(
        (&won["won"], &won["value"]["json"]),
        (&json!(true), &json!("\"fine\""))
    );
    let error = stuck["value"]["error"].as_str().unwrap();
    assert!(
        error.starts_with("infinite recursion encountered"),
        "{error}"
    );
    // The runner has its slot again.
    origins(&f, &f.alice, "services.web.ports")
        .await
        .expect(StatusCode::OK);
}

/// The page shows the text of this answer, as it is no 5xx.
#[tokio::test]
async fn a_server_without_a_sandbox_says_so() {
    let f = ProjectFixture::new("alice/web").await;
    f.push_files(&[("flake.nix", "{ outputs = _: { }; }")])
        .await;
    let (status, answer) = origins(&f, &f.alice, "a").await;
    assert_eq!(
        (status, &answer["code"]),
        (StatusCode::CONFLICT, &json!("eval_unavailable"))
    );
}
