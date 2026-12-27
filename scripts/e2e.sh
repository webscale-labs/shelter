#!/usr/bin/env bash
# End-to-end test: runs a real shelter-server and drives it with the
# `shl` CLI, the stock `jj` binary and `git`.
#
#   scripts/e2e.sh            # builds the release server (`npm run build`) and
#                             # the debug CLI first
#   KEEP=1 scripts/e2e.sh     # keep the temp directory for inspection
#
# Requires a completed `npm run setup`, plus `jj` (same version as the jj-lib
# this workspace depends on), `git` and `lsof` on PATH.
#
# Every request is made by alice, a server admin, or for the collaborators by
# Erin. Bob, Carol, and Dave are only the authors of commits.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
(cd "$ROOT" && npm run --silent build)
cargo build --quiet --manifest-path "$ROOT/Cargo.toml" -p shelter-cli
SH="$ROOT/target/debug/shl"

TMP="$(mktemp -d)"
PORT=$((20000 + RANDOM % 20000))
BASE="http://127.0.0.1:$PORT"
URL="$BASE/alice/demo"
SERVER_PID= LAUNCHER_PID=
# `npm start`'s launcher runs target/release/shelter-server inside the Treat
# checkout's Nix shell with the local Bun runtime. SERVER_PID is the server
# process itself, found by its port, so stopping it ends the launcher too. Until
# it listens, only the launcher is known, which gets a process group of its own.
start_server() {
  SERVER_PID=
  set -m
  node "$ROOT/scripts/treat.mjs" start --listen "127.0.0.1:$PORT" --data "$TMP/server-data" \
    >>"$TMP/server.log" 2>&1 &
  LAUNCHER_PID=$!
  set +m
  for _ in $(seq 600); do
    if curl -sf "$BASE/healthz" >/dev/null; then
      SERVER_PID="$(lsof -t -i "tcp:$PORT" -s tcp:LISTEN)"
      return
    fi
    sleep 0.1
  done
  echo "server did not start; see $TMP/server.log" >&2
  exit 1
}
stop_server() {
  if [[ -n "$SERVER_PID" ]]; then
    kill "$SERVER_PID" 2>/dev/null || true
  elif [[ -n "$LAUNCHER_PID" ]]; then
    kill -- "-$LAUNCHER_PID" 2>/dev/null || true
  fi
  wait "$LAUNCHER_PID" 2>/dev/null || true
}
cleanup() {
  stop_server
  if [[ -z "${KEEP:-}" ]]; then rm -rf "$TMP"; else echo "kept $TMP"; fi
}
trap cleanup EXIT
start_server

# Isolate from the user's jj, git and Shelter configuration.
export JJ_CONFIG="$TMP/jjconfig.toml"
export SHELTER_CREDENTIALS="$TMP/credentials.toml"
export SHELTER_SERVERS="$TMP/servers.toml"
export GIT_CONFIG_GLOBAL="$TMP/gitconfig" GIT_CONFIG_NOSYSTEM=1
touch "$JJ_CONFIG" "$GIT_CONFIG_GLOBAL"

# Signing in needs GitHub, so alice's account is written to the database, as her
# first sign-in would do. `shl` reads her token from SHELTER_TOKEN.
node --disable-warning=ExperimentalWarning - "$TMP/server-data/shelter.db" <<'JS'
const { DatabaseSync } = require("node:sqlite");
const db = new DatabaseSync(process.argv[2], { timeout: 10_000 });
const id = "user_01mafyd7jve1sr2b1hebsq25sk";
db.prepare(
  `INSERT INTO users (id, display_name, username, email, is_admin, created_at)
   VALUES (?, 'Alice', 'alice', 'alice@example.com', TRUE, ?)`,
).run(id, new Date().toISOString().replace("Z", "+00:00"));
db.prepare(
  `INSERT INTO treat_auth_accounts (user_id, session_version, email_verified, banned)
   VALUES (?, randomblob(16), FALSE, FALSE)`,
).run(id);
JS
SHELTER_TOKEN="$("$ROOT/target/release/shelter-server" token create --user alice --data "$TMP/server-data")"
export SHELTER_TOKEN
git config --global "http.$BASE/.extraHeader" "Authorization: Bearer $SHELTER_TOKEN"

step() { printf '\n\033[1m== %s\033[0m\n' "$*"; }
fail() { echo "FAIL: $*" >&2; exit 1; }
# Reads all input (unlike `grep -q`), so jj never fails with a broken pipe
# under `pipefail`.
contains() { grep -e "$1" >/dev/null; }
as() { export JJ_USER="$1" JJ_EMAIL="$(echo "$1" | tr '[:upper:]' '[:lower:]')@example.com"; }
commit_id() { jj log --no-pager --no-graph --ignore-working-copy -r "$1" -T 'commit_id'; }
has_bookmark() { jj bookmark list --all --no-pager --ignore-working-copy 2>/dev/null | contains "^$1"; }
op_id() { jj op log --no-pager --no-graph --ignore-working-copy -n 1 -T 'id'; }
# The Git ref a Shelter remote-tracking bookmark is mirrored to.
git_ref() { git --git-dir "$(jj git root --ignore-working-copy)" rev-parse --verify --quiet "refs/remotes/$1"; }

step "server aliases"
# The first server added becomes the default server.
"$SH" server add local "$BASE"
"$SH" server list | contains "^\* local $BASE\$" || fail "local is not the default server"

step "alice creates a project and pushes main"
as Alice
cd "$TMP"
"$SH" init alice
cd alice
mkdir src
printf 'fn main() {}\n' > src/main.rs
chmod +x src/main.rs
ln -s src/main.rs LINK
seq 1 20000 > numbers.txt
jj describe -m "Initial commit" && jj new && jj bookmark create main -r @-
"$SH" project create "$URL"
"$SH" push -b main

step "credentials in URLs are refused"
if "$SH" remote add creds "http://user:secret@127.0.0.1:$PORT/alice/demo" 2>/dev/null; then
  fail "URL with credentials was accepted"
fi

step "bob clones"
as Bob
cd "$TMP"
"$SH" clone local:alice/demo bob
cd bob
[[ -x src/main.rs ]] || fail "executable bit lost"
[[ "$(readlink LINK)" == "src/main.rs" ]] || fail "symlink lost"
[[ "$(commit_id main)" == "$(cd ../alice && commit_id main)" ]] || fail "commit ids differ"

step "bob pushes an edit (snapshot without running jj)"
sed -i.bak 's/^10000$/ten thousand/' numbers.txt && rm numbers.txt.bak
jj describe -m "Spell out 10000" && jj new && jj bookmark move main --to @-
echo "// unsnapshotted edit" >> src/main.rs
jj describe --ignore-working-copy -r @- -m "Spell out 10000 (edited)"
jj bookmark move main --to @- --ignore-working-copy
"$SH" push
jj file show --no-pager --ignore-working-copy -r @ src/main.rs | contains "unsnapshotted" \
  || fail "shelter push did not snapshot the working copy"

step "alice's stale push is rejected, fetch conflicts the bookmark"
as Alice
cd "$TMP/alice"
echo notes > notes.txt
jj describe -m "Alice notes" && jj bookmark move main --to @
if "$SH" push 2>/dev/null; then fail "stale push was accepted"; fi
"$SH" fetch
jj bookmark list --no-pager main | contains conflicted || fail "bookmark should be conflicted"
jj rebase -r @ -d main@origin && jj bookmark set main -r @ && "$SH" push

step "a push whose result was lost can be retried"
jj new main -m "Retry me" && echo retry > retry.txt && jj bookmark move main --to @
"$SH" push
jj undo
[[ "$(commit_id main@origin)" != "$(commit_id main)" ]] || fail "undo did not restore main@origin"
"$SH" push
[[ "$(commit_id main@origin)" == "$(commit_id main)" ]] || fail "retry did not record main@origin"

step "rewrites on the remote rebase local descendants"
jj new main -m "Alice's follow-up" && echo more > more.txt && jj new
as Bob
cd "$TMP/bob"
"$SH" fetch
jj describe -r main -m "Retry me (reworded by Bob)" --ignore-immutable
"$SH" push -b main
as Alice
cd "$TMP/alice"
old_main="$(commit_id main)"
"$SH" fetch
parent_desc="$(jj log --no-pager --no-graph -r 'description(substring:"follow-up")-' -T 'description')"
[[ "$parent_desc" == *"reworded by Bob"* ]] || fail "follow-up was not rebased onto the rewrite: $parent_desc"
jj evolog --no-pager --no-graph --ignore-working-copy -r main -T 'commit.commit_id() ++ "\n"' \
  | contains "^$old_main" || fail "the fetched rewrite has no evolog link to $old_main"

step "Git refs mirror the remote-tracking bookmarks"
[[ "$(git_ref origin/main)" == "$(commit_id main@origin)" ]] || fail "refs/remotes/origin/main is stale"
before="$(op_id)"
jj git import --ignore-working-copy
[[ "$(op_id)" == "$before" ]] || fail "jj git import changed something after shelter fetch"

step "push -c --dry-run leaves no bookmark behind"
jj new main -m "Dry run" && echo dry > dry.txt
"$SH" push -c @ --dry-run
if jj bookmark list --no-pager | contains '^push-'; then fail "dry run created a bookmark"; fi
jj abandon @

step "conflicted commits round-trip"
jj new main -m "side A" && echo A > c.txt && A="$(jj log --no-pager --no-graph -r @ -T change_id)"
jj new main -m "side B" && echo B > c.txt && B="$(jj log --no-pager --no-graph -r @ -T change_id)"
jj new "$A" "$B" -m "conflicted merge" && jj bookmark create conflicted -r @
"$SH" push -b conflicted
as Carol
cd "$TMP"
"$SH" clone "$URL" carol
cd carol
jj log --no-pager -r conflicted@origin | contains "(conflict)" || fail "conflict lost"
[[ "$(commit_id conflicted@origin)" == "$(cd ../alice && commit_id conflicted)" ]] || fail "conflicted commit id differs"

step "an untracked remote bookmark is not overwritten"
has_bookmark "conflicted@origin" || fail "carol should see conflicted@origin"
jj new main -m "Carol's unrelated work" && echo carol > carol.txt
jj bookmark create conflicted -r @
if "$SH" push -b conflicted 2>/dev/null; then fail "push overwrote an untracked remote bookmark"; fi
jj bookmark delete conflicted

step "deleting a bookmark"
as Alice
cd "$TMP/alice"
jj bookmark delete conflicted
"$SH" push
"$SH" project info | contains conflicted || fail "a bare push must not delete bookmarks"
"$SH" push --deleted
cd "$TMP/carol"
"$SH" fetch
if has_bookmark conflicted; then fail "deletion not fetched"; fi

step "snapshot.auto-track is honoured"
cd "$TMP/alice"
cp "$JJ_CONFIG" "$TMP/jjconfig.bak"
printf '[snapshot]\nauto-track = "none()"\n' >> "$JJ_CONFIG"
echo secret > secret.txt
"$SH" fetch
if jj file list --no-pager --ignore-working-copy -r @ | contains secret.txt; then
  fail "untracked file was snapshotted"
fi
rm secret.txt
cp "$TMP/jjconfig.bak" "$JJ_CONFIG"

step "history written by plain git round-trips"
cd "$TMP"
git init -q -b main gitsrc
(
  cd gitsrc
  echo a > a.txt && git add a.txt
  git -c user.name=G -c user.email=g@example.com commit -q -m "made by git"
  # A commit with headers jj doesn't model: an unknown header and a gpgsig.
  tree="$(git rev-parse HEAD^{tree})"
  parent="$(git rev-parse HEAD)"
  {
    printf 'tree %s\nparent %s\n' "$tree" "$parent"
    printf 'author G <g@example.com> 1700000000 +0130\ncommitter G <g@example.com> 1700000000 +0130\n'
    printf 'x-custom-header kept verbatim\n'
    printf 'gpgsig -----BEGIN SSH SIGNATURE-----\n U1NIU0lHAAAAAQ==\n -----END SSH SIGNATURE-----\n'
    printf '\nunusual commit\n'
  } > ../odd-commit
  odd="$(git hash-object -t commit -w --literally ../odd-commit)"
  git update-ref refs/heads/main "$odd"
)
jj git clone --no-colocate --quiet gitsrc fromgit
cd fromgit
if "$SH" remote add origin "$BASE/alice/fromgit" 2>/dev/null; then
  fail "a Shelter remote may not shadow the Git remote origin"
fi
"$SH" project create alice/fromgit --remote shelter
# Like `jj git push`, a bookmark that already tracks another remote must be
# tracked on the new remote before it is created there.
jj bookmark track main@shelter
"$SH" push --remote shelter -b main
cd "$TMP"
"$SH" clone "$BASE/alice/fromgit" fromgit-clone
[[ "$(cd fromgit-clone && commit_id main)" == "$(cd gitsrc && git rev-parse main)" ]] \
  || fail "git-made commit id changed in transit"

step "a project of another owner"
cd "$TMP/alice"
"$SH" project create "$BASE/acme/demo" --remote acme
jj bookmark track main@acme
"$SH" push --remote acme -b main
"$SH" project list local:acme | contains "acme/demo" || fail "acme's project not listed"

step "a colocated workspace with a Shelter remote"
as Dave
cd "$TMP"
jj git init --colocate --quiet dave
cd dave
"$SH" remote add origin "$URL"
"$SH" fetch
jj bookmark track main@origin
jj new main -m "Dave's change" && echo dave > dave.txt
jj bookmark move main --to @ && jj new
"$SH" push -b main
dave_main="$(commit_id main)"
jj log --no-pager >/dev/null && jj status --no-pager >/dev/null && jj new && jj abandon
[[ "$(commit_id main@origin)" == "$dave_main" ]] || fail "jj moved main@origin after the push"
[[ "$(git_ref origin/main)" == "$dave_main" ]] || fail "refs/remotes/origin/main not exported by push"
as Alice
cd "$TMP/alice"
"$SH" fetch
jj new main -m "Alice after Dave" && echo after > after.txt && jj bookmark move main --to @
"$SH" push -b main
alice_main="$(commit_id main)"
as Dave
cd "$TMP/dave"
"$SH" fetch
jj log --no-pager >/dev/null
[[ "$(commit_id main@origin)" == "$alice_main" ]] || fail "colocated fetch did not update main@origin"
[[ "$(commit_id main)" == "$alice_main" ]] || fail "colocated fetch did not move main"
[[ "$(git_ref origin/main)" == "$alice_main" ]] || fail "refs/remotes/origin/main is stale"
if jj bookmark list --all --no-pager main | contains conflict; then fail "main is conflicted"; fi
"$SH" remote remove origin
if git_ref origin/main >/dev/null; then fail "remote remove left refs/remotes/origin/main"; fi
jj log --no-pager >/dev/null
if has_bookmark "main@origin"; then fail "jj re-imported main@origin after remote remove"; fi

step "editing, moving and deleting a project"
as Alice
cd "$TMP/alice"
"$SH" project create alice/scratch --remote scratch --description "throwaway"
jj bookmark track main@scratch
"$SH" push --remote scratch -b main
if "$SH" project edit scratch 2>/dev/null; then fail "project edit without options was accepted"; fi
if "$SH" project edit scratch --path "$BASE/alice/elsewhere" 2>/dev/null; then
  fail "project edit --path accepted a URL"
fi
"$SH" project edit scratch --description "renamed scratch" --path alice/scratch-renamed
"$SH" remote list | contains "^scratch $BASE/alice/scratch-renamed\$" || fail "remote scratch was not re-pointed"
"$SH" fetch --remote scratch
"$SH" project info scratch | contains "^Project: *alice/scratch-renamed\$" || fail "project info after the move"
"$SH" project info scratch | contains "^Description: *renamed scratch\$" || fail "description not updated"
if "$SH" project info local:alice/scratch 2>/dev/null; then fail "the old path still names a project"; fi
if "$SH" project delete scratch </dev/null 2>/dev/null; then
  fail "project delete without --yes did not ask for confirmation"
fi
deletion="$("$SH" project delete scratch --yes 2>&1)"
contains "shl remote remove scratch" <<<"$deletion" || fail "project delete did not hint at removing the remote"
due="$(grep "will be permanently deleted on" <<<"$deletion")" || fail "project delete did not say when"
"$SH" project info scratch >/dev/null || fail "project delete deleted the project at once"
sleep 1
"$SH" project delete scratch --yes 2>&1 | contains "$due" || fail "a repeated delete moved the date"
"$SH" project delete scratch --cancel
[[ "$("$SH" project delete scratch --yes 2>&1 | grep "will be permanently")" != "$due" ]] \
  || fail "the cancelled deletion kept its date"
# The server deletes the projects that came due while it was stopped.
stop_server
node --disable-warning=ExperimentalWarning - "$TMP/server-data/shelter.db" <<'JS'
const { DatabaseSync } = require("node:sqlite");
new DatabaseSync(process.argv[2], { timeout: 10_000 }).exec("UPDATE shelter_deletions SET delete_at = 1");
JS
start_server
for _ in $(seq 50); do
  "$SH" project info scratch >/dev/null 2>&1 || break
  sleep 0.1
done
if "$SH" project info scratch 2>/dev/null; then fail "deleted project still exists"; fi
if "$SH" project list local:alice | contains scratch; then fail "deleted project still listed"; fi
"$SH" remote remove scratch

step "shl init and shl clone honor git.colocate and keep remotes.toml separate from .git/config"
cd "$TMP"
# Default jj config has git.colocate = true, so alice and bob are colocated.
[[ -d "$TMP/alice/.git" ]] || fail "shl init should colocate by default"
[[ -d "$TMP/bob/.git" ]] || fail "shl clone should colocate by default"
[[ -f "$TMP/bob/.jj/.gitignore" ]] || fail "colocated shl clone missing .jj/.gitignore"
[[ -z "$(git -C "$TMP/bob" remote)" ]] || fail "shl clone wrote a remote to .git/config"
[[ -f "$TMP/bob/.jj/repo/shelter/remotes.toml" ]] || fail "missing remotes.toml"
# Bob's workspace has moved on since it was cloned.
"$SH" clone local:alice/demo fresh
[[ -z "$(git -C "$TMP/fresh" status --porcelain)" ]] || fail "git status of a fresh colocated clone is not clean"
[[ "$(git -C "$TMP/fresh" rev-parse HEAD)" == "$(cd "$TMP/fresh" && commit_id main@origin)" ]] \
  || fail "Git HEAD of a fresh colocated clone does not match checked-out main"
"$SH" clone --no-colocate local:alice/demo bob-nocoloc
[[ ! -e "$TMP/bob-nocoloc/.git" ]] || fail "shl clone --no-colocate created .git"
printf '[git]\ncolocate = false\n' > "$TMP/jjconfig-nocoloc.toml"
JJ_CONFIG="$TMP/jjconfig-nocoloc.toml" "$SH" clone local:alice/demo bob-cfg-false
[[ ! -e "$TMP/bob-cfg-false/.git" ]] || fail "shl clone did not honor git.colocate = false"
JJ_CONFIG="$TMP/jjconfig-nocoloc.toml" "$SH" clone --colocate local:alice/demo bob-cfg-override
[[ -d "$TMP/bob-cfg-override/.git" ]] || fail "shl clone --colocate did not override git.colocate = false"

step "read-only Git Smart HTTP"
cd "$TMP"
git clone -q "$BASE/alice/demo.git" git-clone-v2
[[ "$(git -C git-clone-v2 rev-parse HEAD)" == "$(cd "$TMP/alice" && commit_id main)" ]] \
  || fail "git clone HEAD mismatch"
git -C git-clone-v2 fsck --full --strict --no-progress
git -c protocol.version=1 clone -q "$BASE/alice/demo" git-clone-v1
[[ "$(git -C git-clone-v1 rev-parse HEAD)" == "$(cd "$TMP/alice" && commit_id main)" ]] \
  || fail "git clone v1 HEAD mismatch"
git clone -q --depth 1 "$BASE/alice/demo.git" git-clone-shallow
[[ "$(git -C git-clone-shallow rev-list --count HEAD)" == 1 ]] || fail "git clone --depth 1 is not shallow"
git -C git-clone-shallow fetch -q --unshallow
git -C git-clone-shallow fsck --full --strict --no-progress
if git -C git-clone-v2 push origin main 2>/dev/null; then
  fail "git push over read-only Git HTTP succeeded"
fi

step "a public project without an account"
cd "$TMP"
"$SH" init open
cd open
mkdir src && seq 1 5000 > src/numbers.txt && jj describe -m "Numbers"
jj new -m "Open" && echo "the password" > notes.txt && jj bookmark create main -r @
"$SH" project create "$BASE/alice/open"
"$SH" push -b main
removed="$(commit_id main)"
jj edit --ignore-immutable main
echo "nothing to see" > notes.txt
jj describe --ignore-immutable -m "Open, cleaned up"
"$SH" push -b main
[[ "$(commit_id main)" != "$removed" ]] || fail "main was not rewritten"
jj new main -m "Released" && echo 1 > VERSION && jj bookmark create next -r @
"$SH" push -b next
tagged="$(commit_id next)"
rest() { curl -sfS -H "Authorization: Bearer $SHELTER_TOKEN" -H 'Content-Type: application/json' "$@"; }
API="$BASE/api/v1/projects/alice/open"
rest "$API/releases" -d '{"tag":"v1","revision":"next","title":"One","publish":true}' >/dev/null
# From here on, only the tag and the release have the commit.
jj bookmark delete next && "$SH" push --deleted
jj new main -m "Proposed" && echo proposed > proposed.txt
"$SH" pr
proposed="$(commit_id @)"
number="$(rest "$API/proposals?state=open" | node -pe 'JSON.parse(require("fs").readFileSync(0)).proposals[0].number')"
node --disable-warning=ExperimentalWarning - "$TMP/server-data/shelter.db" <<'JS'
const { DatabaseSync } = require("node:sqlite");
new DatabaseSync(process.argv[2], { timeout: 10_000 })
  .exec("UPDATE projects SET visibility = 'public' WHERE path = 'alice/open'");
JS
anyone() {
  env -u SHELTER_TOKEN SHELTER_CREDENTIALS="$TMP/no-credentials.toml" GIT_CONFIG_GLOBAL=/dev/null \
    GIT_TERMINAL_PROMPT=0 "$@"
}
cd "$TMP"
if anyone "$SH" clone "$URL" closed 2>/dev/null; then fail "a clone of a members project needed no account"; fi
anyone "$SH" clone "$BASE/alice/open" open-shl
anyone git clone -q "$BASE/alice/open.git" open-git
anyone git -c protocol.version=1 clone -q "$BASE/alice/open" open-git-v1
anyone git clone -q --depth 1 "$BASE/alice/open.git" open-shallow
cd open-shl
[[ "$(commit_id main@origin)" == "$(cd ../open && commit_id main)" ]] || fail "shl cloned another main"
[[ "$(commit_id v1)" == "$tagged" ]] || fail "shl cloned no tag"
cmp src/numbers.txt ../open/src/numbers.txt || fail "shl cloned other files"
anyone "$SH" pr fetch "$number"
[[ "$(commit_id "pr-$number@origin")" == "$proposed" ]] || fail "shl fetched no proposal"
cd ..
for clone in open-git open-git-v1; do
  [[ "$(git -C "$clone" rev-parse v1)" == "$tagged" ]] || fail "$clone has no tag"
  cmp "$clone/src/numbers.txt" open/src/numbers.txt || fail "$clone has other files"
  git -C "$clone" fsck --full --strict --no-progress
done
# A fetch brings what is new, also past a rewrite.
cd open
jj new main -m "More" && echo more > more.txt && jj bookmark move main --to @
"$SH" push -b main
jj describe --ignore-immutable main -m "More, reworded"
"$SH" push -b main
cd ../open-shl
anyone "$SH" fetch
[[ "$(commit_id main@origin)" == "$(cd ../open && commit_id main)" ]] || fail "shl fetched another main"
cd ..
for clone in open-git open-git-v1 open-shallow; do
  anyone git -C "$clone" pull -q --ff-only
  [[ "$(git -C "$clone" rev-parse HEAD)" == "$(cd open && commit_id main)" ]] || fail "$clone pulled another main"
done
anyone git -C open-shallow fetch -q --unshallow
git -C open-shallow fsck --full --strict --no-progress
# Files, by their path at the bookmark, the tag, and the proposal; and the download of the release.
for rev in main v1 "$proposed"; do
  curl -sfS "$API/raw/$rev/notes.txt" | contains "nothing to see" || fail "notes.txt at $rev"
done
curl -sfS "$API/releases/v1/open-1.tar.gz" | tar tz | contains "src/numbers.txt" || fail "the release has no archive"
# Not what was moved away from.
[[ "$(curl -s -o /dev/null -w '%{http_code}' "$API/raw/$removed/notes.txt")" == 404 ]] || fail "a removed file is public"
if anyone git -C open-git fetch -q origin "$removed" 2>/dev/null; then fail "a removed commit is public"; fi

step "collaborators"
cd "$TMP/alice"
node --disable-warning=ExperimentalWarning - "$TMP/server-data/shelter.db" <<'JS'
const { DatabaseSync } = require("node:sqlite");
const db = new DatabaseSync(process.argv[2], { timeout: 10_000 });
const id = "user_01mafyd7jve1sr2b1hebsq25sm";
db.prepare(
  `INSERT INTO users (id, display_name, username, email, is_admin, created_at)
   VALUES (?, 'Erin', 'erin', 'erin@example.com', FALSE, ?)`,
).run(id, new Date().toISOString().replace("Z", "+00:00"));
db.prepare(
  `INSERT INTO treat_auth_accounts (user_id, session_version, email_verified, banned)
   VALUES (?, randomblob(16), FALSE, FALSE)`,
).run(id);
JS
ERIN="$("$ROOT/target/release/shelter-server" token create --user erin --data "$TMP/server-data")"
people() { "$SH" project collaborators list | contains "$1"; }
"$SH" project collaborators invite erin
people "erin *contributor (invited)" || fail "the invite is not listed"
if SHELTER_TOKEN="$ERIN" "$SH" project collaborators list 2>/dev/null; then fail "an invitee lists the people"; fi
SHELTER_TOKEN="$ERIN" "$SH" project invites list --server local | contains "alice/demo" || fail "erin has no invite"
SHELTER_TOKEN="$ERIN" "$SH" project invites accept local:alice/demo
"$SH" project collaborators role erin maintainer
SHELTER_TOKEN="$ERIN" "$SH" project collaborators list | contains "erin *maintainer" || fail "erin is no maintainer"
SHELTER_TOKEN="$ERIN" "$SH" project collaborators leave --yes
if people erin; then fail "erin is still listed"; fi
"$SH" project collaborators invite erin
"$SH" project collaborators remove erin
if people erin; then fail "the cancelled invite is still listed"; fi

step "server state survives a restart"
cd "$TMP/alice"
stop_server
start_server
"$SH" project log -n 3
"$SH" fetch

printf '\n\033[1;32mAll end-to-end checks passed.\033[0m\n'
