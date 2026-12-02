//! A static read of a flake (F1): the input graph of `flake.lock` and the literal parts of
//! `flake.nix`. Nothing is evaluated: an attribute of `flake.nix` whose value is computed
//! (interpolation, `let`, `with`, a function call, a reference) is reported as `dynamic`, with
//! its source text, and never guessed.
//!
//! [`parse_lock`] and [`parse_nix`] are pure; [`crate::server::reads::flake`] reads the files.

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::collections::VecDeque;

use rnix::ast;
use rnix::ast::AstToken as _;
use rowan::ast::AstNode as _;
use serde_json::Map;
use serde_json::Value;

/// The lock file versions Nix reads (`nix/src/libflake/lockfile.cc`). Version 5 may keep
/// `lastModified` and `narHash` in an `info` object beside `locked`; version 7 adds `parent` (the
/// input a relative path input is relative to) and allows `follows` cycles.
const LOCK_VERSIONS: std::ops::RangeInclusive<i64> = 5..=7;

/// `flake.lock`: the nodes reachable from the root, the root first, then breadth first.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlakeLock {
    pub version: i64,
    /// The key of the root node, the flake itself.
    pub root: String,
    pub nodes: Vec<LockNode>,
}

/// A node of the lock file: the root, or a locked input.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockNode {
    pub key: String,
    /// The node's inputs, by name.
    pub inputs: Vec<LockInput>,
    /// The input as `flake.nix` gave it (none for the root).
    pub original: Option<LockRef>,
    /// The input as it was locked (none for the root).
    pub locked: Option<LockRef>,
    /// `false` for an input declared with `flake = false`: its source is used as it is.
    pub flake: bool,
    /// For a relative path input (version 7): the input path it is relative to.
    pub parent: Option<Vec<String>>,
}

/// An input of a lock node: another node, or a `follows` path of input names from the root.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockInput {
    pub name: String,
    /// The node this input is.
    pub node: Option<String>,
    /// The path of input names from the root that this input follows (`[]` is the root).
    pub follows: Option<Vec<String>>,
    /// The node the input resolves to: `node`, or the end of the `follows` path when it exists.
    pub target: Option<String>,
}

/// The attributes of an `original` or `locked` flake reference.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockRef {
    /// The `type` attribute: `github`, `git`, `path`, `tarball`, `indirect`, …
    pub kind: Option<String>,
    pub owner: Option<String>,
    pub repo: Option<String>,
    pub url: Option<String>,
    pub rev: Option<String>,
    /// The `ref` attribute: a branch or tag.
    pub ref_name: Option<String>,
    pub nar_hash: Option<String>,
    /// Seconds since the Unix epoch.
    pub last_modified: Option<i64>,
    /// Every other attribute (`id`, `path`, `dir`, `revCount`, …) by name, with numbers and
    /// booleans in decimal and `true`/`false`, and other JSON values as JSON.
    pub attrs: Vec<LockAttr>,
}

/// An attribute of a flake reference.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockAttr {
    pub name: String,
    pub value: String,
}

/// Parses `flake.lock`. A file Nix would refuse outright (not JSON, an unsupported version, no
/// root) is an error; a dangling node or `follows` path is a problem beside the result.
pub fn parse_lock(text: &str) -> Result<(FlakeLock, Vec<String>), String> {
    let json: Value =
        serde_json::from_str(text).map_err(|err| format!("is not valid JSON: {err}"))?;
    let object = json.as_object().ok_or("is not a JSON object")?;
    let version = match object.get("version") {
        Some(Value::Number(number)) => number
            .as_i64()
            .ok_or_else(|| format!("has an invalid version {number}"))?,
        Some(other) => return Err(format!("has an invalid version {other}")),
        None => return Err("has no version".to_owned()),
    };
    if !LOCK_VERSIONS.contains(&version) {
        return Err(format!(
            "has version {version}, which is not supported (versions {} to {} are)",
            LOCK_VERSIONS.start(),
            LOCK_VERSIONS.end()
        ));
    }
    let root = object
        .get("root")
        .and_then(Value::as_str)
        .ok_or("has no root node")?;
    let nodes = object
        .get("nodes")
        .and_then(Value::as_object)
        .ok_or("has no nodes")?;
    if !nodes.contains_key(root) {
        return Err(format!("has no node for its root {root:?}"));
    }

    let mut problems = Vec::new();
    let mut result = Vec::new();
    let mut seen = HashSet::from([root]);
    let mut queue = VecDeque::from([root]);
    while let Some(key) = queue.pop_front() {
        let Some(node) = nodes.get(key).and_then(Value::as_object) else {
            problems.push(format!("references the missing node {key:?}"));
            continue;
        };
        let mut inputs = Vec::new();
        for (name, value) in node_inputs(node) {
            let mut input = LockInput {
                name: name.clone(),
                node: None,
                follows: None,
                target: None,
            };
            match value {
                Value::String(child) => {
                    input.node = Some(child.clone());
                    if nodes.contains_key(child.as_str()) {
                        input.target = Some(child.clone());
                    }
                    if seen.insert(child.as_str()) {
                        queue.push_back(child.as_str());
                    }
                }
                Value::Array(_) => match follows_path(value) {
                    Some(path) => {
                        match find(nodes, root, &path, &mut Vec::new()) {
                            Ok(Some(target)) => input.target = Some(target.to_owned()),
                            Ok(None) => problems.push(format!(
                                "input {name:?} of {key:?} follows {:?}, which does not exist",
                                path.join("/")
                            )),
                            Err(cycle) => problems.push(format!(
                                "input {name:?} of {key:?} follows a cycle: {cycle}"
                            )),
                        }
                        input.follows = Some(path);
                    }
                    None => problems.push(format!(
                        "input {name:?} of {key:?} follows a path that is not a list of names"
                    )),
                },
                other => problems.push(format!(
                    "input {name:?} of {key:?} is neither a node nor a follows path: {other}"
                )),
            }
            inputs.push(input);
        }
        let is_root = key == root;
        result.push(LockNode {
            key: key.to_owned(),
            inputs,
            original: (!is_root)
                .then(|| lock_ref(node.get("original"), None))
                .flatten(),
            locked: (!is_root)
                .then(|| lock_ref(node.get("locked"), node.get("info")))
                .flatten(),
            flake: node.get("flake").and_then(Value::as_bool).unwrap_or(true),
            parent: node.get("parent").and_then(follows_path),
        });
    }
    Ok((
        FlakeLock {
            version,
            root: root.to_owned(),
            nodes: result,
        },
        problems,
    ))
}

fn node_inputs(node: &Map<String, Value>) -> impl Iterator<Item = (&String, &Value)> {
    node.get("inputs")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
}

/// A list of input names.
fn follows_path(value: &Value) -> Option<Vec<String>> {
    value
        .as_array()?
        .iter()
        .map(|name| name.as_str().map(str::to_owned))
        .collect()
}

/// The node at the input path `path` from the root, following `follows` paths as Nix does
/// (`LockFile::findInput`): `None` when an input on the way is missing, an error naming the
/// cycle when the follows paths loop.
fn find<'a>(
    nodes: &'a Map<String, Value>,
    root: &'a str,
    path: &[String],
    visited: &mut Vec<Vec<String>>,
) -> Result<Option<&'a str>, String> {
    if let Some(at) = visited.iter().position(|seen| seen == path) {
        let cycle: Vec<String> = visited[at..]
            .iter()
            .chain([&path.to_vec()])
            .map(|path| path.join("/"))
            .collect();
        return Err(cycle.join(" -> "));
    }
    visited.push(path.to_vec());
    let mut at = root;
    for name in path {
        let Some(input) = nodes
            .get(at)
            .and_then(Value::as_object)
            .and_then(|node| node.get("inputs"))
            .and_then(|inputs| inputs.get(name))
        else {
            return Ok(None);
        };
        at = match input {
            Value::String(child) if nodes.contains_key(child.as_str()) => child.as_str(),
            Value::Array(_) => match follows_path(input) {
                Some(follows) => match find(nodes, root, &follows, visited)? {
                    Some(target) => target,
                    None => return Ok(None),
                },
                None => return Ok(None),
            },
            _ => return Ok(None),
        };
    }
    Ok(Some(at))
}

/// The flake reference `value`, with the attributes of `info` (version 5) merged in.
fn lock_ref(value: Option<&Value>, info: Option<&Value>) -> Option<LockRef> {
    let mut merged: BTreeMap<&str, &Value> = BTreeMap::new();
    for object in [value?, info.unwrap_or(&Value::Null)]
        .into_iter()
        .filter_map(Value::as_object)
    {
        merged.extend(object.iter().map(|(name, value)| (name.as_str(), value)));
    }
    let mut result = LockRef {
        kind: None,
        owner: None,
        repo: None,
        url: None,
        rev: None,
        ref_name: None,
        nar_hash: None,
        last_modified: None,
        attrs: Vec::new(),
    };
    for (name, value) in merged {
        let slot = match name {
            "type" => &mut result.kind,
            "owner" => &mut result.owner,
            "repo" => &mut result.repo,
            "url" => &mut result.url,
            "rev" => &mut result.rev,
            "ref" => &mut result.ref_name,
            "narHash" => &mut result.nar_hash,
            "lastModified" if value.as_i64().is_some() => {
                result.last_modified = value.as_i64();
                continue;
            }
            _ => {
                result.attrs.push(lock_attr(name, value));
                continue;
            }
        };
        match value.as_str() {
            Some(text) => *slot = Some(text.to_owned()),
            None => result.attrs.push(lock_attr(name, value)),
        }
    }
    Some(result)
}

fn lock_attr(name: &str, value: &Value) -> LockAttr {
    LockAttr {
        name: name.to_owned(),
        value: match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        },
    }
}

/// The literal parts of `flake.nix`.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlakeNix {
    /// What the file is when it is not an attribute set, like "a `let … in` expression": its
    /// attributes are computed, and none are read.
    pub not_attrset: Option<String>,
    pub description: Option<NixValue>,
    /// The inputs in the order the file first names them.
    pub inputs: Vec<NixInput>,
    /// `nixConfig`'s attributes, with dotted names.
    pub nix_config: Vec<NixAttr>,
    pub outputs: Option<NixOutputs>,
    /// Every other attribute, with dotted names (a computed `inputs` is one).
    pub attrs: Vec<NixAttr>,
}

/// A value of `flake.nix`: exactly one field is set. A literal string, boolean, integer, or list
/// of strings has its value; anything else (computed, or another kind of literal) has its source
/// text in `dynamic`.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NixValue {
    pub string: Option<String>,
    pub boolean: Option<bool>,
    pub integer: Option<i64>,
    pub strings: Option<Vec<String>>,
    pub dynamic: Option<String>,
}

/// An attribute of `flake.nix`, with a dotted name (`"a.b"`-quoted where a part needs it).
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NixAttr {
    pub name: String,
    pub value: NixValue,
}

/// An input of `flake.nix`.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NixInput {
    pub name: String,
    pub url: Option<NixValue>,
    pub follows: Option<NixValue>,
    pub flake: Option<NixValue>,
    /// `inputs.<name>.inputs.<input>.follows`: the input's own inputs it overrides.
    pub inputs: Vec<NixFollows>,
    /// The input's other attributes (`type`, `owner`, `repo`, `ref`, `dir`, …), dotted.
    pub attrs: Vec<NixAttr>,
    /// The input's whole value when it is not an attribute set.
    pub value: Option<NixValue>,
}

/// An input of an input that follows another input.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NixFollows {
    pub name: String,
    pub follows: NixValue,
}

/// The `outputs` function's arguments.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NixOutputs {
    /// The names of its `{ self, nixpkgs, … }` pattern.
    pub args: Vec<String>,
    /// The pattern ends with `...`.
    pub ellipsis: bool,
    /// The name the whole argument is bound to: `inputs: …` or `{ … }@inputs: …`.
    pub binding: Option<String>,
    /// The source text when `outputs` is not a function literal.
    pub dynamic: Option<String>,
}

/// What an attribute is bound to.
enum Bound {
    Expr(ast::Expr),
    /// `inherit`: a reference, with the source text of its entry.
    Inherit(String),
}

/// Parses `flake.nix`. Syntax errors, attributes defined twice, and computed attribute names
/// are problems beside the result.
pub fn parse_nix(text: &str) -> (FlakeNix, Vec<String>) {
    let parse = rnix::Root::parse(text);
    let mut problems: Vec<String> = parse
        .errors()
        .iter()
        .take(5)
        .map(|err| format!("has a syntax error: {err}"))
        .collect();
    let mut nix = FlakeNix {
        not_attrset: None,
        description: None,
        inputs: Vec::new(),
        nix_config: Vec::new(),
        outputs: None,
        attrs: Vec::new(),
    };
    let set = match parse.tree().expr().map(unparen) {
        Some(ast::Expr::AttrSet(set)) => set,
        other => {
            nix.not_attrset = Some(expression_kind(other.as_ref()).to_owned());
            return (nix, problems);
        }
    };
    let mut bindings = Vec::new();
    collect(&set, &[], &mut bindings, &mut problems);

    let mut defined: Vec<&[String]> = Vec::new();
    for (path, bound) in &bindings {
        let path = path.as_slice();
        if let Some(&earlier) = defined
            .iter()
            .find(|&&earlier| earlier.starts_with(path) || path.starts_with(earlier))
        {
            let shorter = if earlier.len() < path.len() {
                earlier
            } else {
                path
            };
            problems.push(format!("defines {} more than once", dotted(shorter)));
            continue;
        }
        defined.push(path);
        interpret(&mut nix, path, bound);
    }
    (nix, problems)
}

/// Records the binding of `path` in `nix`.
fn interpret(nix: &mut FlakeNix, path: &[String], bound: &Bound) {
    let attr = |path: &[String]| NixAttr {
        name: dotted(path),
        value: value(bound),
    };
    match path {
        [name] if name == "description" => nix.description = Some(value(bound)),
        [name] if name == "outputs" => nix.outputs = Some(outputs(bound)),
        [name, rest @ ..] if name == "nixConfig" && !rest.is_empty() => {
            nix.nix_config.push(attr(rest));
        }
        [inputs, name, rest @ ..] if inputs == "inputs" => {
            let input = match nix.inputs.iter().position(|input| &input.name == name) {
                Some(at) => &mut nix.inputs[at],
                None => {
                    nix.inputs.push(NixInput {
                        name: name.clone(),
                        url: None,
                        follows: None,
                        flake: None,
                        inputs: Vec::new(),
                        attrs: Vec::new(),
                        value: None,
                    });
                    nix.inputs.last_mut().expect("just pushed")
                }
            };
            match rest {
                [] => input.value = Some(value(bound)),
                [field] if field == "url" => input.url = Some(value(bound)),
                [field] if field == "follows" => input.follows = Some(value(bound)),
                [field] if field == "flake" => input.flake = Some(value(bound)),
                [inputs, name, field] if inputs == "inputs" && field == "follows" => {
                    input.inputs.push(NixFollows {
                        name: name.clone(),
                        follows: value(bound),
                    });
                }
                _ => input.attrs.push(attr(rest)),
            }
        }
        _ => nix.attrs.push(attr(path)),
    }
}

/// The bindings of `set` under `prefix`, descending into attribute set values (except `outputs`,
/// which is a function), in source order.
fn collect(
    set: &impl ast::HasEntry,
    prefix: &[String],
    out: &mut Vec<(Vec<String>, Bound)>,
    problems: &mut Vec<String>,
) {
    for entry in set.entries() {
        match entry {
            ast::Entry::AttrpathValue(binding) => {
                let mut path = prefix.to_vec();
                let Some(attrpath) = binding.attrpath() else {
                    continue;
                };
                let mut computed = false;
                for attr in attrpath.attrs() {
                    match attr_name(&attr) {
                        Some(name) => path.push(name),
                        None => {
                            problems.push(format!(
                                "has a computed attribute name {} in {}",
                                attr.syntax().text(),
                                attrpath.syntax().text()
                            ));
                            computed = true;
                            break;
                        }
                    }
                }
                let Some(value) = binding.value() else {
                    continue;
                };
                if computed {
                    continue;
                }
                // A `rec` set's values that refer to its other attributes are references, so
                // they read as `dynamic` like any other.
                match unparen(value) {
                    ast::Expr::AttrSet(inner) if path != ["outputs"] => {
                        collect(&inner, &path, out, problems);
                    }
                    value => out.push((path, Bound::Expr(value))),
                }
            }
            ast::Entry::Inherit(inherit) => {
                let source = inherit.syntax().text().to_string();
                for attr in inherit.attrs() {
                    match attr_name(&attr) {
                        Some(name) => {
                            let mut path = prefix.to_vec();
                            path.push(name);
                            out.push((path, Bound::Inherit(source.clone())));
                        }
                        None => problems.push(format!(
                            "has a computed attribute name {} in {source}",
                            attr.syntax().text()
                        )),
                    }
                }
            }
        }
    }
}

/// The name of an attribute: an identifier, or a string (also in `${…}`) without interpolation.
fn attr_name(attr: &ast::Attr) -> Option<String> {
    match attr {
        ast::Attr::Ident(ident) => Some(ident_name(ident)),
        ast::Attr::Str(text) => literal_string(text),
        ast::Attr::Dynamic(dynamic) => match dynamic.expr().map(unparen)? {
            ast::Expr::Str(text) => literal_string(&text),
            _ => None,
        },
    }
}

fn ident_name(ident: &ast::Ident) -> String {
    match ident.ident_token() {
        Some(token) => token.text().to_owned(),
        None => ident.syntax().text().to_string(),
    }
}

/// A string without interpolation.
fn literal_string(text: &ast::Str) -> Option<String> {
    text.normalized_parts()
        .into_iter()
        .map(|part| match part {
            ast::InterpolPart::Literal(literal) => Some(literal),
            ast::InterpolPart::Interpolation(_) => None,
        })
        .collect()
}

fn unparen(mut expr: ast::Expr) -> ast::Expr {
    while let ast::Expr::Paren(paren) = &expr {
        match paren.expr() {
            Some(inner) => expr = inner,
            None => break,
        }
    }
    expr
}

fn value(bound: &Bound) -> NixValue {
    let mut result = NixValue {
        string: None,
        boolean: None,
        integer: None,
        strings: None,
        dynamic: None,
    };
    let expr = match bound {
        Bound::Expr(expr) => expr,
        Bound::Inherit(source) => {
            result.dynamic = Some(source.clone());
            return result;
        }
    };
    match expr {
        ast::Expr::Str(text) => result.string = literal_string(text),
        ast::Expr::Literal(literal) => match literal.kind() {
            ast::LiteralKind::Integer(integer) => result.integer = integer.value().ok(),
            ast::LiteralKind::Uri(uri) => result.string = Some(uri.syntax().text().to_owned()),
            ast::LiteralKind::Float(_) => {}
        },
        ast::Expr::Ident(ident) => match ident_name(ident).as_str() {
            "true" => result.boolean = Some(true),
            "false" => result.boolean = Some(false),
            _ => {}
        },
        ast::Expr::UnaryOp(op) if op.operator() == Some(ast::UnaryOpKind::Negate) => {
            if let Some(ast::Expr::Literal(literal)) = op.expr().map(unparen)
                && let ast::LiteralKind::Integer(integer) = literal.kind()
            {
                result.integer = integer.value().ok().and_then(i64::checked_neg);
            }
        }
        ast::Expr::List(list) => {
            result.strings = list
                .items()
                .map(|item| match unparen(item) {
                    ast::Expr::Str(text) => literal_string(&text),
                    _ => None,
                })
                .collect();
        }
        _ => {}
    }
    if result.string.is_none()
        && result.boolean.is_none()
        && result.integer.is_none()
        && result.strings.is_none()
    {
        result.dynamic = Some(expr.syntax().text().to_string());
    }
    result
}

fn outputs(bound: &Bound) -> NixOutputs {
    let mut result = NixOutputs {
        args: Vec::new(),
        ellipsis: false,
        binding: None,
        dynamic: None,
    };
    let lambda = match bound {
        Bound::Expr(ast::Expr::Lambda(lambda)) => lambda,
        Bound::Expr(expr) => {
            result.dynamic = Some(expr.syntax().text().to_string());
            return result;
        }
        Bound::Inherit(source) => {
            result.dynamic = Some(source.clone());
            return result;
        }
    };
    match lambda.param() {
        Some(ast::Param::Pattern(pattern)) => {
            result.args = pattern
                .pat_entries()
                .filter_map(|entry| entry.ident())
                .map(|ident| ident_name(&ident))
                .collect();
            result.ellipsis = pattern.ellipsis_token().is_some();
            result.binding = pattern
                .pat_bind()
                .and_then(|bind| bind.ident())
                .map(|ident| ident_name(&ident));
        }
        Some(ast::Param::IdentParam(param)) => {
            result.binding = param.ident().map(|ident| ident_name(&ident));
        }
        None => result.dynamic = Some(lambda.syntax().text().to_string()),
    }
    result
}

/// What a top-level expression that is not an attribute set is.
fn expression_kind(expr: Option<&ast::Expr>) -> &'static str {
    match expr {
        None => "an empty file",
        Some(ast::Expr::LetIn(_) | ast::Expr::LegacyLet(_)) => "a `let … in` expression",
        Some(ast::Expr::With(_)) => "a `with` expression",
        Some(ast::Expr::Apply(_)) => "a function call",
        Some(ast::Expr::Lambda(_)) => "a function",
        Some(ast::Expr::Ident(_) | ast::Expr::Select(_)) => "a reference",
        Some(ast::Expr::IfElse(_)) => "an `if` expression",
        Some(ast::Expr::Assert(_)) => "an `assert` expression",
        Some(ast::Expr::BinOp(_)) => "an operator expression",
        Some(_) => "not an attribute set",
    }
}

/// `path` joined with dots, each part quoted when it is not a plain identifier.
fn dotted(path: &[String]) -> String {
    path.iter()
        .map(|part| {
            let plain = part
                .chars()
                .next()
                .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '\''));
            if plain {
                part.clone()
            } else {
                format!("{part:?}")
            }
        })
        .collect::<Vec<_>>()
        .join(".")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn string(text: &str) -> NixValue {
        NixValue {
            string: Some(text.to_owned()),
            ..empty()
        }
    }

    fn boolean(value: bool) -> NixValue {
        NixValue {
            boolean: Some(value),
            ..empty()
        }
    }

    fn dynamic(source: &str) -> NixValue {
        NixValue {
            dynamic: Some(source.to_owned()),
            ..empty()
        }
    }

    fn empty() -> NixValue {
        NixValue {
            string: None,
            boolean: None,
            integer: None,
            strings: None,
            dynamic: None,
        }
    }

    fn attr(name: &str, value: NixValue) -> NixAttr {
        NixAttr {
            name: name.to_owned(),
            value,
        }
    }

    const LOCK: &str = r#"{
      "nodes": {
        "flake-utils": {
          "inputs": { "systems": "systems" },
          "locked": {
            "lastModified": 1710146030, "narHash": "sha256-utils",
            "owner": "numtide", "repo": "flake-utils", "rev": "b1d9ab70", "type": "github"
          },
          "original": { "owner": "numtide", "repo": "flake-utils", "type": "github" }
        },
        "home-manager": {
          "inputs": { "nixpkgs": ["nixpkgs"] },
          "locked": {
            "lastModified": 1700000000, "narHash": "sha256-hm", "ref": "refs/heads/master",
            "rev": "0123abcd", "revCount": 42, "type": "git", "url": "https://example.com/hm.git"
          },
          "original": { "type": "git", "url": "https://example.com/hm.git" }
        },
        "local": {
          "flake": false,
          "locked": { "path": "./vendor/local", "type": "path" },
          "original": { "path": "./vendor/local", "type": "path" },
          "parent": []
        },
        "nixpkgs": {
          "locked": {
            "lastModified": 1720000000, "narHash": "sha256-pkgs",
            "owner": "NixOS", "repo": "nixpkgs", "rev": "deadbeef", "type": "github"
          },
          "original": {
            "owner": "NixOS", "ref": "nixos-unstable", "repo": "nixpkgs", "type": "github"
          }
        },
        "orphan": {
          "locked": { "type": "path", "path": "/x", "narHash": "sha256-x" },
          "original": { "type": "path", "path": "/x" }
        },
        "root": {
          "inputs": {
            "flake-utils": "flake-utils",
            "home-manager": "home-manager",
            "local": "local",
            "nixpkgs": "nixpkgs",
            "pkgs": ["home-manager", "nixpkgs"],
            "src": "src",
            "systems": ["flake-utils", "systems"]
          }
        },
        "src": {
          "flake": false,
          "locked": { "narHash": "sha256-src", "type": "tarball", "url": "https://example.com/src.tar.gz" },
          "original": { "type": "tarball", "url": "https://example.com/src.tar.gz" }
        },
        "systems": {
          "locked": {
            "lastModified": 1681028828, "narHash": "sha256-systems",
            "owner": "nix-systems", "repo": "default", "rev": "da67096a", "type": "github"
          },
          "original": { "owner": "nix-systems", "repo": "default", "type": "github" }
        }
      },
      "root": "root",
      "version": 7
    }"#;

    #[test]
    fn lock_reads_the_graph_from_the_root() {
        let (lock, problems) = parse_lock(LOCK).unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!((lock.version, lock.root.as_str()), (7, "root"));
        let keys: Vec<&str> = lock.nodes.iter().map(|node| node.key.as_str()).collect();
        // The unreachable `orphan` is left out, as Nix leaves it out.
        assert_eq!(
            keys,
            [
                "root",
                "flake-utils",
                "home-manager",
                "local",
                "nixpkgs",
                "src",
                "systems"
            ]
        );
        let node = |key: &str| lock.nodes.iter().find(|node| node.key == key).unwrap();

        let root = node("root");
        assert!(root.original.is_none() && root.locked.is_none() && root.flake);
        let targets: Vec<(&str, Option<&str>, Option<&str>)> = root
            .inputs
            .iter()
            .map(|input| {
                (
                    input.name.as_str(),
                    input.node.as_deref(),
                    input.target.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            targets,
            [
                ("flake-utils", Some("flake-utils"), Some("flake-utils")),
                ("home-manager", Some("home-manager"), Some("home-manager")),
                ("local", Some("local"), Some("local")),
                ("nixpkgs", Some("nixpkgs"), Some("nixpkgs")),
                // A follows chain: home-manager's nixpkgs follows the root's nixpkgs.
                ("pkgs", None, Some("nixpkgs")),
                ("src", Some("src"), Some("src")),
                ("systems", None, Some("systems")),
            ]
        );
        let pkgs = &root.inputs[4];
        assert_eq!(
            pkgs.follows.as_deref(),
            Some(&["home-manager".to_owned(), "nixpkgs".to_owned()][..])
        );
        let hm = node("home-manager");
        assert_eq!(
            hm.inputs[0].follows.as_deref(),
            Some(&["nixpkgs".to_owned()][..])
        );
        assert_eq!(hm.inputs[0].target.as_deref(), Some("nixpkgs"));

        // github
        let utils = node("flake-utils").locked.as_ref().unwrap();
        assert_eq!(utils.kind.as_deref(), Some("github"));
        assert_eq!(
            (
                utils.owner.as_deref(),
                utils.repo.as_deref(),
                utils.rev.as_deref()
            ),
            (Some("numtide"), Some("flake-utils"), Some("b1d9ab70"))
        );
        assert_eq!(utils.last_modified, Some(1_710_146_030));
        assert_eq!(utils.nar_hash.as_deref(), Some("sha256-utils"));
        assert!(utils.attrs.is_empty());
        let original = node("nixpkgs").original.as_ref().unwrap();
        assert_eq!(original.ref_name.as_deref(), Some("nixos-unstable"));
        assert!(original.rev.is_none() && original.last_modified.is_none());
        // git, with an attribute kept generically
        let git = hm.locked.as_ref().unwrap();
        assert_eq!(git.kind.as_deref(), Some("git"));
        assert_eq!(git.url.as_deref(), Some("https://example.com/hm.git"));
        assert_eq!(git.ref_name.as_deref(), Some("refs/heads/master"));
        assert_eq!(
            git.attrs,
            [LockAttr {
                name: "revCount".into(),
                value: "42".into()
            }]
        );
        // path, flake = false, with a parent
        let local = node("local");
        assert!(!local.flake);
        assert_eq!(local.parent.as_deref(), Some(&[][..]));
        let path = local.locked.as_ref().unwrap();
        assert_eq!(path.kind.as_deref(), Some("path"));
        assert_eq!(
            path.attrs,
            [LockAttr {
                name: "path".into(),
                value: "./vendor/local".into()
            }]
        );
        // tarball, flake = false
        let src = node("src");
        assert!(!src.flake && src.parent.is_none());
        let tarball = src.locked.as_ref().unwrap();
        assert_eq!(tarball.kind.as_deref(), Some("tarball"));
        assert_eq!(
            tarball.url.as_deref(),
            Some("https://example.com/src.tar.gz")
        );
        assert!(node("nixpkgs").flake);
    }

    #[test]
    fn lock_versions_and_broken_graphs() {
        // Version 5 may keep `lastModified` and `narHash` in `info`.
        let v5 = r#"{"version": 5, "root": "root", "nodes": {
            "root": {"inputs": {"a": "a"}},
            "a": {
              "info": {"lastModified": 3, "narHash": "sha256-a"},
              "locked": {"owner": "o", "repo": "r", "rev": "1234", "type": "github"},
              "original": {"owner": "o", "repo": "r", "type": "github"}
            }}}"#;
        let (lock, problems) = parse_lock(v5).unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        let locked = lock.nodes[1].locked.as_ref().unwrap();
        assert_eq!(locked.last_modified, Some(3));
        assert_eq!(locked.nar_hash.as_deref(), Some("sha256-a"));
        assert!(lock.nodes[1].original.as_ref().unwrap().nar_hash.is_none());

        let err =
            parse_lock(r#"{"version": 4, "root": "root", "nodes": {"root": {}}}"#).unwrap_err();
        assert_eq!(
            err,
            "has version 4, which is not supported (versions 5 to 7 are)"
        );
        assert!(parse_lock(r#"{"version": 8, "root": "r", "nodes": {"r": {}}}"#).is_err());
        assert_eq!(
            parse_lock(r#"{"root": "r"}"#).unwrap_err(),
            "has no version"
        );
        assert!(
            parse_lock("{")
                .unwrap_err()
                .starts_with("is not valid JSON")
        );
        assert_eq!(
            parse_lock(r#"{"version": 7, "root": "r", "nodes": {}}"#).unwrap_err(),
            "has no node for its root \"r\""
        );

        let broken = r#"{"version": 7, "root": "root", "nodes": {
            "root": {"inputs": {"a": ["b"], "b": ["a"], "c": ["nope"], "d": "ghost"}}}}"#;
        let (lock, problems) = parse_lock(broken).unwrap();
        assert_eq!(lock.nodes.len(), 1);
        assert!(
            lock.nodes[0]
                .inputs
                .iter()
                .all(|input| input.target.is_none())
        );
        assert_eq!(
            problems,
            [
                "input \"a\" of \"root\" follows a cycle: b -> a -> b",
                "input \"b\" of \"root\" follows a cycle: a -> b -> a",
                "input \"c\" of \"root\" follows \"nope\", which does not exist",
                "references the missing node \"ghost\"",
            ]
        );
    }

    #[test]
    fn nix_reads_nested_and_flat_inputs_config_and_outputs() {
        let text = r#"
{
  description = "A \"demo\" flake";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils = {
      url = "github:numtide/flake-utils";
      inputs.systems.follows = "systems";
    };
    src = { url = "https://example.com/src.tar.gz"; flake = false; };
  };
  inputs.home-manager.url = "git+https://example.com/hm.git";
  inputs.home-manager.inputs.nixpkgs.follows = "nixpkgs";
  inputs.systems = { type = "github"; owner = "nix-systems"; repo = "default"; };
  inputs.utils.follows = "flake-utils";
  inputs.pinned.url = "github:owner/repo/${rev}";
  inputs.extra = import ./extra.nix;

  nixConfig = {
    extra-substituters = [ "https://cache.example.com" ];
    sandbox = true;
    max-jobs = 4;
    bash-prompt = ''
      dev> '';
    extra-trusted-public-keys = [ key ];
  };
  nixConfig.accept-flake-config = false;

  outputs = { self, nixpkgs, flake-utils, ... }@inputs: { };
}
"#;
        let (nix, problems) = parse_nix(text);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(nix.not_attrset, None);
        assert_eq!(nix.description, Some(string("A \"demo\" flake")));
        let names: Vec<&str> = nix.inputs.iter().map(|input| input.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "nixpkgs",
                "flake-utils",
                "src",
                "home-manager",
                "systems",
                "utils",
                "pinned",
                "extra"
            ]
        );
        let input = |name: &str| nix.inputs.iter().find(|input| input.name == name).unwrap();
        assert_eq!(
            input("nixpkgs").url,
            Some(string("github:NixOS/nixpkgs/nixos-unstable"))
        );
        let utils = input("flake-utils");
        assert_eq!(utils.url, Some(string("github:numtide/flake-utils")));
        assert_eq!(
            utils.inputs,
            [NixFollows {
                name: "systems".into(),
                follows: string("systems")
            }]
        );
        assert_eq!(input("src").flake, Some(boolean(false)));
        let hm = input("home-manager");
        assert_eq!(hm.url, Some(string("git+https://example.com/hm.git")));
        assert_eq!(hm.inputs[0].follows, string("nixpkgs"));
        assert_eq!(
            input("systems").attrs,
            [
                attr("type", string("github")),
                attr("owner", string("nix-systems")),
                attr("repo", string("default")),
            ]
        );
        assert_eq!(input("utils").follows, Some(string("flake-utils")));
        assert_eq!(
            input("pinned").url,
            Some(dynamic("\"github:owner/repo/${rev}\""))
        );
        assert_eq!(input("extra").value, Some(dynamic("import ./extra.nix")));
        assert!(input("extra").url.is_none());

        assert_eq!(
            nix.nix_config,
            [
                attr(
                    "extra-substituters",
                    NixValue {
                        strings: Some(vec!["https://cache.example.com".into()]),
                        ..empty()
                    }
                ),
                attr("sandbox", boolean(true)),
                attr(
                    "max-jobs",
                    NixValue {
                        integer: Some(4),
                        ..empty()
                    }
                ),
                attr("bash-prompt", string("dev> ")),
                attr("extra-trusted-public-keys", dynamic("[ key ]")),
                attr("accept-flake-config", boolean(false)),
            ]
        );
        assert_eq!(
            nix.outputs,
            Some(NixOutputs {
                args: vec!["self".into(), "nixpkgs".into(), "flake-utils".into()],
                ellipsis: true,
                binding: Some("inputs".into()),
                dynamic: None,
            })
        );
        assert!(nix.attrs.is_empty());
    }

    #[test]
    fn nix_reports_computed_values_and_other_expressions() {
        let (nix, problems) = parse_nix(
            r#"{
  inherit (import ./meta.nix) description;
  inputs = import ./inputs.nix;
  ${"quoted"}.x = 1;
  "a.b" = -2;
  ${name}.url = "x";
  outputs = inputs: import ./outputs.nix inputs;
  packages = 1;
  packages.x = 2;
}"#,
        );
        assert_eq!(
            nix.description,
            Some(dynamic("inherit (import ./meta.nix) description;"))
        );
        assert_eq!(
            nix.outputs,
            Some(NixOutputs {
                args: vec![],
                ellipsis: false,
                binding: Some("inputs".into()),
                dynamic: None,
            })
        );
        assert!(nix.inputs.is_empty());
        assert_eq!(
            nix.attrs,
            [
                attr("inputs", dynamic("import ./inputs.nix")),
                attr(
                    "quoted.x",
                    NixValue {
                        integer: Some(1),
                        ..empty()
                    }
                ),
                attr(
                    "\"a.b\"",
                    NixValue {
                        integer: Some(-2),
                        ..empty()
                    }
                ),
                attr(
                    "packages",
                    NixValue {
                        integer: Some(1),
                        ..empty()
                    }
                ),
            ]
        );
        assert_eq!(
            problems,
            [
                "has a computed attribute name ${name} in ${name}.url",
                "defines packages more than once",
            ]
        );

        let (nix, _) = parse_nix("{ outputs = import ./outputs.nix; }");
        assert_eq!(
            nix.outputs.unwrap().dynamic.as_deref(),
            Some("import ./outputs.nix")
        );

        let (nix, problems) = parse_nix("let version = \"1\"; in { description = version; }");
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(nix.not_attrset.as_deref(), Some("a `let … in` expression"));
        assert!(nix.description.is_none() && nix.inputs.is_empty());
        let (nix, _) = parse_nix("with import ./lib.nix; { }");
        assert_eq!(nix.not_attrset.as_deref(), Some("a `with` expression"));
        let (nix, _) = parse_nix("");
        assert_eq!(nix.not_attrset.as_deref(), Some("an empty file"));

        let (nix, problems) = parse_nix("{ description = \"ok\"; inputs.a.url = ; }");
        assert_eq!(nix.description, Some(string("ok")));
        assert!(
            problems[0].starts_with("has a syntax error"),
            "{problems:?}"
        );
    }
}
