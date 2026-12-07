#!/usr/bin/env bash
# Generates the `cronfmt` demo repository for presenting Shelter live.
#
# Usage:
#   scripts/seed-demo-repo.sh [TARGET_DIR] [--push OWNER/NAME]
#
# Examples:
#   scripts/seed-demo-repo.sh /tmp/cronfmt
#   scripts/seed-demo-repo.sh /tmp/cronfmt --push nealol/cronfmt
#
# What it creates:
#   - 6 clean commits on `main` (commit 5 is ready for Release `v0.1.0`;
#     commit 6 adds @hourly/@daily presets for file history & Compare).
#   - `wip/conflict-demo` bookmark with a real 2-way conflict in README.md.
#   - 3 unpushed, bookmark-less changes stacked on top of `main` ready for
#     the live `shl pr` + cut-points + auto-rebase demo:
#       1. Add --json output mode
#       2. Add --next N flag to preview upcoming run times
#       3. Document --json and --next flags in README.md
#
# If `--push OWNER/NAME` is passed, it also creates the project on your
# default Shelter server and pushes:
#   1. `main` at commit 5 first (so trunk CI builds & caches the v0.1.0 commit)
#   2. `main` at commit 6
#   3. `wip/conflict-demo` (with `--allow-conflicts`)
# while leaving the 3-change stack unpushed locally.
set -euo pipefail

TARGET_DIR="${1:-./demo-cronfmt}"
PUSH_PROJECT=""

shift || true
while [[ $# -gt 0 ]]; do
  case "$1" in
    --push)
      PUSH_PROJECT="${2:-}"
      if [[ -z "$PUSH_PROJECT" ]]; then
        echo "error: --push requires OWNER/NAME" >&2
        exit 1
      fi
      shift 2
      ;;
    -h|--help)
      sed -n '2,28p' "$0"
      exit 0
      ;;
    *)
      echo "error: unknown argument: $1" >&2
      exit 1
      ;;
  esac
done

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
if [[ -n "${SHL_BIN:-}" ]]; then
  SH="$SHL_BIN"
elif command -v shl >/dev/null 2>&1; then
  SH="$(command -v shl)"
elif [[ -x "$ROOT/target/debug/shl" ]]; then
  SH="$ROOT/target/debug/shl"
elif [[ -x "$ROOT/target/release/shl" ]]; then
  SH="$ROOT/target/release/shl"
else
  echo "error: could not find 'shl' on PATH or in target/{debug,release}/shl" >&2
  echo "Run: cargo build -p shelter-cli" >&2
  exit 1
fi

if [[ -e "$TARGET_DIR" ]]; then
  echo "error: target directory already exists: $TARGET_DIR" >&2
  echo "Remove it first or choose a different path." >&2
  exit 1
fi

echo "== Initializing demo repo at $TARGET_DIR using $SH"
"$SH" init "$TARGET_DIR"
cd "$TARGET_DIR"
mkdir -p src

# ---------------------------------------------------------------------------
# Commit 1: README, Cargo.toml, and initial flake.nix + pinned flake.lock
# ---------------------------------------------------------------------------
cat > README.md <<'EOF'
# cronfmt

A tiny, zero-dependency Rust CLI that explains cron expressions in plain English.

## Examples

```sh
cronfmt "*/15 * * * *"
# Every 15 minutes

cronfmt "30 9 * * 1-5"
# At 09:30, Monday through Friday
```

## Building with Nix

```sh
nix build
nix flake check
```
EOF

cat > Cargo.toml <<'EOF'
[package]
name = "cronfmt"
version = "0.1.0"
edition = "2021"
description = "Explain cron expressions in plain English"
EOF

cat > flake.nix <<'EOF'
{
  description = "Explain cron expressions in plain English";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
    in
    {
      packages.${system}.default = pkgs.stdenv.mkDerivation {
        pname = "cronfmt";
        version = "0.1.0";
        src = self;
        nativeBuildInputs = [ pkgs.rustc ];
        buildPhase = ''
          rustc --edition 2021 -O src/main.rs -o cronfmt
        '';
        installPhase = ''
          install -Dm755 cronfmt $out/bin/cronfmt
        '';
      };
    };
}
EOF

# Reuse Shelter's pinned nixpkgs revision so Playpen / local Nix already has it cached.
cat > flake.lock <<'EOF'
{
  "nodes": {
    "nixpkgs": {
      "locked": {
        "lastModified": 1790769526,
        "narHash": "sha256-5AIVFLRcx8YAwbFTVPTs7YhwJH7JyHfAQsvXmpovcXI=",
        "owner": "NixOS",
        "repo": "nixpkgs",
        "rev": "c9fe7d12cd78d1adcd12dd15e24432dde5b155a0",
        "type": "github"
      },
      "original": {
        "owner": "NixOS",
        "ref": "nixpkgs-unstable",
        "repo": "nixpkgs",
        "type": "github"
      }
    },
    "root": {
      "inputs": {
        "nixpkgs": "nixpkgs"
      }
    }
  },
  "root": "root",
  "version": 7
}
EOF

"$SH" describe -m "Initial commit: README, Cargo.toml, and flake.nix"

# ---------------------------------------------------------------------------
# Commit 2: Cron expression parser (src/parser.rs)
# ---------------------------------------------------------------------------
"$SH" new -m "Add cron expression parser and Schedule/Field types"
cat > src/parser.rs <<'EOF'
//! Minimal 5-field cron expression parser.

pub const FIELD_COUNT: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Field {
    Any,
    Value(u32),
    Step(u32),
    Range(u32, u32),
    List(Vec<u32>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schedule {
    pub minute: Field,
    pub hour: Field,
    pub day_of_month: Field,
    pub month: Field,
    pub day_of_week: Field,
}

impl Schedule {
    pub fn parse(expr: &str) -> Result<Self, String> {
        let parts: Vec<&str> = expr.split_whitespace().collect();
        if parts.len() != FIELD_COUNT {
            return Err(format!(
                "expected {} fields, got {}",
                FIELD_COUNT,
                parts.len()
            ));
        }
        Ok(Self {
            minute: parse_field(parts[0], 0, 59)?,
            hour: parse_field(parts[1], 0, 23)?,
            day_of_month: parse_field(parts[2], 1, 31)?,
            month: parse_field(parts[3], 1, 12)?,
            day_of_week: parse_field(parts[4], 0, 6)?,
        })
    }
}

pub fn parse_field(token: &str, min: u32, max: u32) -> Result<Field, String> {
    if token == "*" {
        return Ok(Field::Any);
    }
    if let Some(step) = token.strip_prefix("*/") {
        let n = parse_bound(step, 1, max)?;
        return Ok(Field::Step(n));
    }
    if let Some((start, end)) = token.split_once('-') {
        let a = parse_bound(start, min, max)?;
        let b = parse_bound(end, min, max)?;
        if a > b {
            return Err(format!("invalid range '{token}': start > end"));
        }
        return Ok(Field::Range(a, b));
    }
    if token.contains(',') {
        let mut values = Vec::new();
        for part in token.split(',') {
            values.push(parse_bound(part, min, max)?);
        }
        return Ok(Field::List(values));
    }
    Ok(Field::Value(parse_bound(token, min, max)?))
}

fn parse_bound(raw: &str, min: u32, max: u32) -> Result<u32, String> {
    let n: u32 = raw
        .parse()
        .map_err(|_| format!("invalid integer '{raw}'"))?;
    if n < min || n > max {
        return Err(format!("value {n} out of range {min}..={max}"));
    }
    Ok(n)
}
EOF

# ---------------------------------------------------------------------------
# Commit 3: Human-readable English formatter (src/format.rs)
# ---------------------------------------------------------------------------
"$SH" new -m "Add human-readable English formatter"
cat > src/format.rs <<'EOF'
//! Formats parsed cron schedules into readable English descriptions.

use crate::parser::{Field, Schedule};

pub const WEEKDAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

pub fn describe(schedule: &Schedule) -> String {
    let mut parts = Vec::new();

    match (&schedule.minute, &schedule.hour) {
        (Field::Any, Field::Any) => parts.push("Every minute".to_string()),
        (Field::Step(n), Field::Any) => parts.push(format!("Every {n} minutes")),
        (Field::Value(0), Field::Any) => parts.push("Every hour".to_string()),
        (Field::Value(m), Field::Value(h)) => parts.push(format!("At {h:02}:{m:02}")),
        (Field::Value(m), Field::Step(h)) => {
            parts.push(format!("At minute {m:02}, every {h} hours"))
        }
        _ => parts.push(format!(
            "Minute {:?}, hour {:?}",
            schedule.minute, schedule.hour
        )),
    }

    if let Some(dow) = describe_weekday(&schedule.day_of_week) {
        parts.push(dow);
    }

    if let Field::Value(dom) = schedule.day_of_month {
        parts.push(format!("on day {dom} of the month"));
    }

    parts.join(", ")
}

fn describe_weekday(field: &Field) -> Option<String> {
    match field {
        Field::Any => None,
        Field::Value(d) => Some(format!("on {}", WEEKDAYS[*d as usize])),
        Field::Range(a, b) => Some(format!(
            "{} through {}",
            WEEKDAYS[*a as usize], WEEKDAYS[*b as usize]
        )),
        Field::List(days) => {
            let names: Vec<&str> = days.iter().map(|d| WEEKDAYS[*d as usize]).collect();
            Some(format!("on {}", names.join(", ")))
        }
        Field::Step(n) => Some(format!("every {n} days of the week")),
    }
}
EOF

# ---------------------------------------------------------------------------
# Commit 4: CLI entrypoint and unit tests (src/main.rs)
# ---------------------------------------------------------------------------
"$SH" new -m "Add CLI entrypoint and unit tests"
cat > src/main.rs <<'EOF'
mod format;
mod parser;

use std::env;
use std::process::ExitCode;

use crate::parser::Schedule;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
        eprintln!("Usage: cronfmt \"<cron-expression>\"");
        return ExitCode::SUCCESS;
    }

    let expr = args.join(" ");
    match Schedule::parse(&expr) {
        Ok(schedule) => {
            println!("{}", format::describe(&schedule));
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explains_every_15_minutes() {
        let s = Schedule::parse("*/15 * * * *").unwrap();
        assert_eq!(format::describe(&s), "Every 15 minutes");
    }

    #[test]
    fn explains_weekday_morning() {
        let s = Schedule::parse("30 9 * * 1-5").unwrap();
        assert_eq!(format::describe(&s), "At 09:30, Monday through Friday");
    }

    #[test]
    fn rejects_short_expression() {
        assert!(Schedule::parse("* * *").is_err());
    }
}
EOF

# ---------------------------------------------------------------------------
# Commit 5: Full Nix flake (checks, devShell, apps) — Release v0.1.0 target
# ---------------------------------------------------------------------------
"$SH" new -m "Add Nix checks, devShell, and app outputs to flake.nix"
cat > flake.nix <<'EOF'
{
  description = "Explain cron expressions in plain English";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      cronfmt = pkgs.stdenv.mkDerivation {
        pname = "cronfmt";
        version = "0.1.0";
        src = self;
        nativeBuildInputs = [ pkgs.rustc ];
        buildPhase = ''
          rustc --edition 2021 -O src/main.rs -o cronfmt
        '';
        installPhase = ''
          install -Dm755 cronfmt $out/bin/cronfmt
        '';
      };
    in
    {
      packages.${system} = {
        default = cronfmt;
        inherit cronfmt;
      };

      apps.${system}.default = {
        type = "app";
        program = "${cronfmt}/bin/cronfmt";
      };

      devShells.${system}.default = pkgs.mkShell {
        packages = [ pkgs.rustc pkgs.rustfmt ];
      };

      checks.${system} = {
        unit-tests = pkgs.runCommand "cronfmt-unit-tests" {
          nativeBuildInputs = [ pkgs.rustc ];
        } ''
          cp -r ${self}/* .
          rustc --edition 2021 --test src/main.rs -o unit-tests
          ./unit-tests
          touch $out
        '';

        cli-smoke = pkgs.runCommand "cronfmt-cli-smoke" {} ''
          out="$(${cronfmt}/bin/cronfmt "*/15 * * * *")"
          test "$out" = "Every 15 minutes"
          touch $out
        '';
      };
    };
}
EOF

V010_CHANGE="$("$SH" log --no-graph -r @ -T 'change_id.short()')"
"$SH" bookmark create main -r @

# ---------------------------------------------------------------------------
# Commit 6: Support @hourly and @daily presets (touches parser.rs & main.rs)
# ---------------------------------------------------------------------------
"$SH" new -m "Support @hourly and @daily shorthand presets"
cat > src/parser.rs <<'EOF'
//! Minimal 5-field cron expression parser with shorthand presets.

pub const FIELD_COUNT: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Field {
    Any,
    Value(u32),
    Step(u32),
    Range(u32, u32),
    List(Vec<u32>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schedule {
    pub minute: Field,
    pub hour: Field,
    pub day_of_month: Field,
    pub month: Field,
    pub day_of_week: Field,
}

impl Schedule {
    pub fn parse(expr: &str) -> Result<Self, String> {
        let expanded = expand_preset(expr.trim());
        let parts: Vec<&str> = expanded.split_whitespace().collect();
        if parts.len() != FIELD_COUNT {
            return Err(format!(
                "expected {} fields, got {}",
                FIELD_COUNT,
                parts.len()
            ));
        }
        Ok(Self {
            minute: parse_field(parts[0], 0, 59)?,
            hour: parse_field(parts[1], 0, 23)?,
            day_of_month: parse_field(parts[2], 1, 31)?,
            month: parse_field(parts[3], 1, 12)?,
            day_of_week: parse_field(parts[4], 0, 6)?,
        })
    }
}

pub fn expand_preset(expr: &str) -> &str {
    match expr {
        "@hourly" => "0 * * * *",
        "@daily" | "@midnight" => "0 0 * * *",
        "@weekly" => "0 0 * * 0",
        other => other,
    }
}

pub fn parse_field(token: &str, min: u32, max: u32) -> Result<Field, String> {
    if token == "*" {
        return Ok(Field::Any);
    }
    if let Some(step) = token.strip_prefix("*/") {
        let n = parse_bound(step, 1, max)?;
        return Ok(Field::Step(n));
    }
    if let Some((start, end)) = token.split_once('-') {
        let a = parse_bound(start, min, max)?;
        let b = parse_bound(end, min, max)?;
        if a > b {
            return Err(format!("invalid range '{token}': start > end"));
        }
        return Ok(Field::Range(a, b));
    }
    if token.contains(',') {
        let mut values = Vec::new();
        for part in token.split(',') {
            values.push(parse_bound(part, min, max)?);
        }
        return Ok(Field::List(values));
    }
    Ok(Field::Value(parse_bound(token, min, max)?))
}

fn parse_bound(raw: &str, min: u32, max: u32) -> Result<u32, String> {
    let n: u32 = raw
        .parse()
        .map_err(|_| format!("invalid integer '{raw}'"))?;
    if n < min || n > max {
        return Err(format!("value {n} out of range {min}..={max}"));
    }
    Ok(n)
}
EOF

cat > src/main.rs <<'EOF'
mod format;
mod parser;

use std::env;
use std::process::ExitCode;

use crate::parser::Schedule;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
        eprintln!("Usage: cronfmt \"<cron-expression>\"");
        return ExitCode::SUCCESS;
    }

    let expr = args.join(" ");
    match Schedule::parse(&expr) {
        Ok(schedule) => {
            println!("{}", format::describe(&schedule));
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explains_every_15_minutes() {
        let s = Schedule::parse("*/15 * * * *").unwrap();
        assert_eq!(format::describe(&s), "Every 15 minutes");
    }

    #[test]
    fn explains_weekday_morning() {
        let s = Schedule::parse("30 9 * * 1-5").unwrap();
        assert_eq!(format::describe(&s), "At 09:30, Monday through Friday");
    }

    #[test]
    fn expands_shorthand_presets() {
        let hourly = Schedule::parse("@hourly").unwrap();
        assert_eq!(format::describe(&hourly), "Every hour");
        let daily = Schedule::parse("@daily").unwrap();
        assert_eq!(format::describe(&daily), "At 00:00");
    }

    #[test]
    fn rejects_short_expression() {
        assert!(Schedule::parse("* * *").is_err());
    }
}
EOF

MAIN_HEAD="$("$SH" log --no-graph -r @ -T 'change_id.short()')"
"$SH" bookmark set main -r @

# ---------------------------------------------------------------------------
# Side bookmark: wip/conflict-demo (intentional 2-way conflict in README.md)
# ---------------------------------------------------------------------------
"$SH" new "$MAIN_HEAD" -m "conflict side A: update README tagline"
sed -i 's/explains cron expressions in plain English\./turns cron schedules into human-friendly sentences./' README.md
SIDE_A="$("$SH" log --no-graph -r @ -T 'change_id.short()')"

"$SH" new "$MAIN_HEAD" -m "conflict side B: update README tagline"
sed -i 's/explains cron expressions in plain English\./formats and validates 5-field cron expressions./' README.md
SIDE_B="$("$SH" log --no-graph -r @ -T 'change_id.short()')"

"$SH" new "$SIDE_A" "$SIDE_B" -m "Merge README tagline ideas (conflicted)"
"$SH" bookmark create wip/conflict-demo -r @

# ---------------------------------------------------------------------------
# Live Demo Stack (3 unpushed, bookmark-less changes on top of main)
# ---------------------------------------------------------------------------

# Change 1 (Merge Group 1): --json output mode
"$SH" new main -m "Add --json output mode"
cat > src/format.rs <<'EOF'
//! Formats parsed cron schedules into readable English or JSON.

use crate::parser::{Field, Schedule};

pub const WEEKDAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

pub fn describe(schedule: &Schedule) -> String {
    let mut parts = Vec::new();

    match (&schedule.minute, &schedule.hour) {
        (Field::Any, Field::Any) => parts.push("Every minute".to_string()),
        (Field::Step(n), Field::Any) => parts.push(format!("Every {n} minutes")),
        (Field::Value(0), Field::Any) => parts.push("Every hour".to_string()),
        (Field::Value(m), Field::Value(h)) => parts.push(format!("At {h:02}:{m:02}")),
        (Field::Value(m), Field::Step(h)) => {
            parts.push(format!("At minute {m:02}, every {h} hours"))
        }
        _ => parts.push(format!(
            "Minute {:?}, hour {:?}",
            schedule.minute, schedule.hour
        )),
    }

    if let Some(dow) = describe_weekday(&schedule.day_of_week) {
        parts.push(dow);
    }

    if let Field::Value(dom) = schedule.day_of_month {
        parts.push(format!("on day {dom} of the month"));
    }

    parts.join(", ")
}

pub fn describe_json(expr: &str, schedule: &Schedule) -> String {
    let summary = describe(schedule).replace('"', "\\\"");
    let escaped_expr = expr.replace('"', "\\\"");
    format!("{{\"expression\":\"{escaped_expr}\",\"summary\":\"{summary}\"}}")
}

fn describe_weekday(field: &Field) -> Option<String> {
    match field {
        Field::Any => None,
        Field::Value(d) => Some(format!("on {}", WEEKDAYS[*d as usize])),
        Field::Range(a, b) => Some(format!(
            "{} through {}",
            WEEKDAYS[*a as usize], WEEKDAYS[*b as usize]
        )),
        Field::List(days) => {
            let names: Vec<&str> = days.iter().map(|d| WEEKDAYS[*d as usize]).collect();
            Some(format!("on {}", names.join(", ")))
        }
        Field::Step(n) => Some(format!("every {n} days of the week")),
    }
}
EOF

cat > src/main.rs <<'EOF'
mod format;
mod parser;

use std::env;
use std::process::ExitCode;

use crate::parser::Schedule;

fn main() -> ExitCode {
    let mut args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
        eprintln!("Usage: cronfmt [--json] \"<cron-expression>\"");
        return ExitCode::SUCCESS;
    }

    let json = if args[0] == "--json" {
        args.remove(0);
        true
    } else {
        false
    };

    let expr = args.join(" ");
    match Schedule::parse(&expr) {
        Ok(schedule) => {
            if json {
                println!("{}", format::describe_json(&expr, &schedule));
            } else {
                println!("{}", format::describe(&schedule));
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explains_every_15_minutes() {
        let s = Schedule::parse("*/15 * * * *").unwrap();
        assert_eq!(format::describe(&s), "Every 15 minutes");
    }

    #[test]
    fn explains_weekday_morning() {
        let s = Schedule::parse("30 9 * * 1-5").unwrap();
        assert_eq!(format::describe(&s), "At 09:30, Monday through Friday");
    }

    #[test]
    fn expands_shorthand_presets() {
        let hourly = Schedule::parse("@hourly").unwrap();
        assert_eq!(format::describe(&hourly), "Every hour");
        let daily = Schedule::parse("@daily").unwrap();
        assert_eq!(format::describe(&daily), "At 00:00");
    }

    #[test]
    fn formats_json_output() {
        let s = Schedule::parse("*/15 * * * *").unwrap();
        assert_eq!(
            format::describe_json("*/15 * * * *", &s),
            "{\"expression\":\"*/15 * * * *\",\"summary\":\"Every 15 minutes\"}"
        );
    }

    #[test]
    fn rejects_short_expression() {
        assert!(Schedule::parse("* * *").is_err());
    }
}
EOF

# Change 2 (Merge Group 2): --next N preview helper
"$SH" new -m "Add --next N flag to preview upcoming run times"
cat > src/schedule.rs <<'EOF'
//! Preview upcoming matching (hour, minute) slots within a 24-hour window.

use crate::parser::{Field, Schedule};

pub fn next_slots(schedule: &Schedule, count: usize) -> Vec<String> {
    let mut out = Vec::new();
    for hour in 0..24 {
        if !matches_field(&schedule.hour, hour) {
            continue;
        }
        for minute in 0..60 {
            if matches_field(&schedule.minute, minute) {
                out.push(format!("{hour:02}:{minute:02}"));
                if out.len() >= count {
                    return out;
                }
            }
        }
    }
    out
}

fn matches_field(field: &Field, value: u32) -> bool {
    match field {
        Field::Any => true,
        Field::Value(v) => *v == value,
        Field::Step(n) => *n > 0 && value % *n == 0,
        Field::Range(a, b) => value >= *a && value <= *b,
        Field::List(vs) => vs.contains(&value),
    }
}
EOF

cat > src/main.rs <<'EOF'
mod format;
mod parser;
mod schedule;

use std::env;
use std::process::ExitCode;

use crate::parser::Schedule;

fn main() -> ExitCode {
    let mut args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
        eprintln!("Usage: cronfmt [--json] [--next N] \"<cron-expression>\"");
        return ExitCode::SUCCESS;
    }

    let mut json = false;
    let mut next_count: Option<usize> = None;

    while let Some(arg) = args.first() {
        if arg == "--json" {
            json = true;
            args.remove(0);
        } else if arg == "--next" {
            args.remove(0);
            let raw = args.first().cloned().unwrap_or_default();
            if raw.is_empty() {
                eprintln!("error: --next requires a number");
                return ExitCode::FAILURE;
            }
            args.remove(0);
            match raw.parse::<usize>() {
                Ok(n) => next_count = Some(n),
                Err(_) => {
                    eprintln!("error: invalid --next count '{raw}'");
                    return ExitCode::FAILURE;
                }
            }
        } else {
            break;
        }
    }

    let expr = args.join(" ");
    match Schedule::parse(&expr) {
        Ok(sched) => {
            if json {
                println!("{}", format::describe_json(&expr, &sched));
            } else {
                println!("{}", format::describe(&sched));
            }
            if let Some(n) = next_count {
                let slots = schedule::next_slots(&sched, n);
                println!("Next: {}", slots.join(", "));
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explains_every_15_minutes() {
        let s = Schedule::parse("*/15 * * * *").unwrap();
        assert_eq!(format::describe(&s), "Every 15 minutes");
    }

    #[test]
    fn explains_weekday_morning() {
        let s = Schedule::parse("30 9 * * 1-5").unwrap();
        assert_eq!(format::describe(&s), "At 09:30, Monday through Friday");
    }

    #[test]
    fn expands_shorthand_presets() {
        let hourly = Schedule::parse("@hourly").unwrap();
        assert_eq!(format::describe(&hourly), "Every hour");
        let daily = Schedule::parse("@daily").unwrap();
        assert_eq!(format::describe(&daily), "At 00:00");
    }

    #[test]
    fn formats_json_output() {
        let s = Schedule::parse("*/15 * * * *").unwrap();
        assert_eq!(
            format::describe_json("*/15 * * * *", &s),
            "{\"expression\":\"*/15 * * * *\",\"summary\":\"Every 15 minutes\"}"
        );
    }

    #[test]
    fn previews_next_slots() {
        let s = Schedule::parse("*/15 * * * *").unwrap();
        assert_eq!(
            schedule::next_slots(&s, 4),
            vec!["00:00", "00:15", "00:30", "00:45"]
        );
    }

    #[test]
    fn rejects_short_expression() {
        assert!(Schedule::parse("* * *").is_err());
    }
}
EOF

# Change 3 (Merge Group 2): Document new flags in README.md
"$SH" new -m "Document --json and --next flags in README.md"
cat > README.md <<'EOF'
# cronfmt

A tiny, zero-dependency Rust CLI that explains cron expressions in plain English.

## Examples

```sh
cronfmt "*/15 * * * *"
# Every 15 minutes

cronfmt "30 9 * * 1-5"
# At 09:30, Monday through Friday

cronfmt --json "@hourly"
# {"expression":"@hourly","summary":"Every hour"}

cronfmt --next 4 "*/15 * * * *"
# Every 15 minutes
# Next: 00:00, 00:15, 00:30, 00:45
```

## Building with Nix

```sh
nix build
nix flake check
```
EOF

# Verify compilation & tests on the tip of the stack if rustc is available
if command -v rustc >/dev/null 2>&1; then
  echo "== Running rustc unit tests on demo stack tip"
  TMP_BIN="$(mktemp)"
  rustc --edition 2021 --test src/main.rs -o "$TMP_BIN"
  "$TMP_BIN"
  rm -f "$TMP_BIN"
fi

# ---------------------------------------------------------------------------
# Optional: create project & push base history (leaving 3-change stack local)
# ---------------------------------------------------------------------------
if [[ -n "$PUSH_PROJECT" ]]; then
  echo "== Creating Shelter project $PUSH_PROJECT"
  "$SH" project create "$PUSH_PROJECT"

  echo "== Pushing main at v0.1.0 commit ($V010_CHANGE) so trunk CI builds & caches it"
  "$SH" bookmark set main -r "$V010_CHANGE" --allow-backwards
  "$SH" push -b main

  echo "== Pushing main at latest commit ($MAIN_HEAD)"
  "$SH" bookmark set main -r "$MAIN_HEAD"
  "$SH" push -b main

  echo "== Pushing wip/conflict-demo"
  "$SH" push -b wip/conflict-demo --allow-conflicts
fi

echo ""
echo "== Demo repo ready at: $TARGET_DIR"
"$SH" log --no-pager -r 'all()' -T 'change_id.short() ++ " " ++ bookmarks ++ " " ++ description.first_line() ++ "\n"'
echo ""
echo "Next steps:"
if [[ -z "$PUSH_PROJECT" ]]; then
  echo "  1. cd $TARGET_DIR && shl project create <owner>/cronfmt"
  echo "  2. Push v0.1.0 commit ($V010_CHANGE) first if you want trunk CI to cache it, then push main ($MAIN_HEAD) & wip/conflict-demo"
fi
echo "  - Publish Release v0.1.0 at commit $V010_CHANGE in the Shelter UI"
echo "  - During the live demo, run:  shl pr -t \"Add --json and --next output modes\""
