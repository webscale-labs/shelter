{ playpenSource }:

# The sandboxed CI guest used by `src/server/ci_guest.rs`, `src/server/ci_dependencies.rs`, and
# `src/server/ci_automation.rs` (whose published packages `src/server/nix_cache.rs` serves).
#
#   shelter-ci-eval [DIR]       DIR is `/source` (the default, and the only accepted value).
#                               Evaluate that tree with pure, offline Nix and print one JSON
#                               manifest on stdout; every diagnostic goes to stderr.
#   shelter-ci-check [DRV...]   Build each DRV (a prevalidated x86_64-linux derivation path,
#                               built as `DRV^*`), then run `nix flake check path:/source`.
#                               Without arguments it only runs the checks. Checks run even
#                               when package builds fail.
#
# Dependency transfer between two disposable VMs (network, then offline workload):
#   shelter-ci-fetch-sources OWNER REPO REV NARHASH ...   Fetch each pinned public GitHub
#                               archive, export the trees to a file binary cache together
#                               with Nix's fetcher cache, and stream that bundle as a tar on
#                               stdout. No project is mounted here.
#   shelter-ci-import-sources   Read `/dependencies/sources.tar`, import the trees and install
#                               the fetcher cache so every bundled lock pin resolves offline.
#   shelter-ci-closure-plan [DRV...]  Describe the selected packages' and checks' output
#                               dependencies in the offline workload VM.
#   shelter-ci-fetch-closure    Read the validated output graph on stdin in an isolated
#                               fetch VM. Stream a tar of verified inputs on stdout.
#
# Build results leave the offline workload as a binary cache for the project:
#   shelter-ci-export-cache [STORE PATH...]  Dump each path and its runtime closure as NARs,
#                               with metadata, into a tar that the host validates, signs, and
#                               serves as the project's Nix binary cache.
#
# The workload mounts `/source` read-only and has no egress or host credentials. Fetch guests
# never mount `/source` or receive Nix derivations, and repository `nixConfig` is ignored.
let
  playpen = playpenSource;
  system = "x86_64-linux";
  pkgs = playpen.inputs.nixpkgs.legacyPackages.${system};
  # Playpen's kernel/toolchain pin predates ROM in nixpkgs.
  rom = (builtins.getFlake "github:manic-systems/rom/243f994c06a760e1efdbed632306c7ea5e82c212").packages.${system}.rom;
  nix = "${pkgs.nix}/bin/nix";
  nixInstantiate = "${pkgs.nix}/bin/nix-instantiate";
  jq = "${pkgs.jq}/bin/jq";
  tar = "${pkgs.gnutar}/bin/tar";

  # The evaluator expression is a store file so it needs no untracked checkout file. The
  # script passes it inline: `--file /nix/store/...` would be an absolute path that pure
  # evaluation refuses.
  evalExpression = pkgs.writeText "shelter-ci-eval.nix" ''
    { source, metadata }:
    let
      b = builtins;
      inherit (b) attrNames concatMap concatStringsSep elemAt filter foldl' genList getAttr
        hasAttr isAttrs isString length map match stringLength trace tryEval;
      meta = b.fromJSON metadata;
      # A locked reference is what pure evaluation accepts; `flake metadata` resolved it
      # offline and yielded the content hash, so the same tree always yields the same paths.
      flake = b.getFlake ("path:" + source + "?narHash=" + meta.locked.narHash);
      description =
        if hasAttr "description" meta && isString meta.description && stringLength meta.description <= 4096
        then meta.description
        else null;
      # Standard flake outputs with a stable identity. `legacyPackages` is deliberately not
      # enumerated: it is an unbounded package set, not a list of buildable outputs.
      kinds = [ "apps" "checks" "devShells" "packages" ];
      localSystem = "x86_64-linux";
      take = n: xs:
        let len = length xs; m = if len < n then len else n; in
        genList (i: elemAt xs i) m;
      join = concatStringsSep "\n";
      label = entry: entry.kind + "." + entry.system + "." + entry.name;
      drvPathPattern = "/nix/store/[0-9abcdfghijklmnpqrsvwxyz]{32}-[A-Za-z0-9+._?=-]{1,180}\\.drv";
      validDrv = path: isString path && match drvPathPattern path != null;
      kindSet = kind: if hasAttr kind flake then getAttr kind flake else null;
      # Every system the flake names is listed; only x86_64-linux is ever built.
      entriesFor = kind:
        let set = kindSet kind; in
        if !(isAttrs set) then [ ]
        else concatMap
          (system:
            let evaluated = tryEval (getAttr system set); in
            if !evaluated.success || !(isAttrs evaluated.value) then
              let problem = "shelter-ci-eval: " + kind + "." + system + " is not an evaluable attribute set"; in
              if system == localSystem then throw problem else trace problem [ ]
            else
              let systemSet = evaluated.value; in
              map
                (name:
                  let value = tryEval (getAttr name systemSet); in
                  { inherit kind system name; ok = value.success; value = value.value; })
                (attrNames systemSet))
          (attrNames set);
      entries = concatMap entriesFor kinds;
      # A package set (nested attribute set) or any other non-derivation value is not an
      # output: it is skipped with a warning. A value that throws is a broken flake.
      drvOf = entry:
        if !entry.ok then { drv = null; broken = true; problem = label entry + " does not evaluate"; }
        else if !(isAttrs entry.value) then
          { drv = null; broken = false; problem = label entry + " is not a derivation"; }
        else if !(hasAttr "drvPath" entry.value) then
          { drv = null; broken = false; problem = label entry + " has no drvPath"; }
        else
          let evaluated = tryEval entry.value.drvPath; in
          if !evaluated.success || !(isString evaluated.value)
          then { drv = null; broken = true; problem = label entry + " drvPath does not evaluate"; }
          else if !validDrv evaluated.value
          then { drv = null; broken = true; problem = label entry + " drvPath is not a store derivation path"; }
          else { drv = evaluated.value; broken = false; problem = null; };
      # An app has no derivation. Its program string is the identity the host diffs.
      fingerprintOf = entry:
        if entry.kind != "apps" || !entry.ok || !(isAttrs entry.value) || !(hasAttr "program" entry.value)
        then null
        else
          let evaluated = tryEval entry.value.program; in
          if evaluated.success && isString evaluated.value && stringLength evaluated.value <= 512
          then evaluated.value
          else null;
      rendered = map
        (entry:
          let d = drvOf entry; f = fingerprintOf entry; in {
            inherit entry;
            derivation = d.drv;
            broken = d.broken;
            problem = d.problem;
            fingerprint = f;
            output = { inherit (entry) kind system name; derivation = d.drv; fingerprint = f; };
          })
        entries;
      isLocal = r: r.entry.system == localSystem;
      publishable = r: r.derivation != null || (r.entry.kind == "apps" && r.fingerprint != null);
      # A throwing entry on this VM's system makes the manifest an error: the flake is broken
      # rather than partially listed. Broken entries for other systems are only warnings.
      hardErrors = map (r: r.problem) (filter (r: r.broken && isLocal r) rendered);
      skipped = filter (r: !(publishable r) && !(r.broken && isLocal r)) rendered;
      kept = filter publishable rendered;
      outputs = map (r: r.output) kept;
      warnings = map (r: "skipping " + r.problem) skipped;
      invalid = filter
        (o: stringLength o.name > 256 || stringLength o.system > 64 || stringLength o.kind > 64)
        outputs;
      announce = list:
        let
          n = length list;
          shown = take 16 list;
          rest = if n > 16 then [ ("... and " + b.toString (n - 16) + " more diagnostics") ] else [ ];
        in b.seq (foldl' (acc: line: trace ("shelter-ci-eval: " + line) acc) null (shown ++ rest)) null;
      fail = message: throw ("shelter-ci-eval: " + message);
    in
    if length outputs > 1024 then fail "the flake exposes more than 1024 outputs"
    else if hardErrors != [ ] then b.seq (announce hardErrors) (fail (join (take 16 hardErrors)))
    else if invalid != [ ] then fail "an output name, system or kind is too long"
    else b.seq (announce warnings) { inherit description; outputs = outputs; }
  '';

  eval = pkgs.writeShellScriptBin "shelter-ci-eval" ''
    export HOME=/root TMPDIR=/tmp TERM=dumb NO_COLOR=1
    cd /tmp

    dir="''${1:-/source}"
    case "$dir" in
      /source) ;;
      *)
        echo "shelter-ci-eval: expected /source, got '$dir'" >&2
        exit 125
        ;;
    esac
    if [[ ! -f "$dir/flake.nix" ]]; then
      echo "shelter-ci-eval: $dir/flake.nix does not exist" >&2
      exit 1
    fi

    # Offline and never writing to the read-only source. Metadata yields the content hash that
    # makes the following getFlake valid under pure evaluation.
    meta=$(mktemp)
    out=$(mktemp)
    trap 'rm -f "$meta" "$out"' EXIT
    ${nix} flake metadata --offline --no-write-lock-file --no-update-lock-file \
      --option accept-flake-config false --option flake-registry "" \
      --json "path:$dir" >"$meta"
    status=$?
    (( status == 0 )) || exit "$status"

    # --read-write-mode registers each drvPath in this VM's store, so `shelter-ci-check` can
    # build the manifest's derivations by path in the same VM.
    expression=$(cat ${evalExpression})
    ${nixInstantiate} --eval --strict --json --read-write-mode \
      --option pure-eval true --option accept-flake-config false --option flake-registry "" \
      --option substituters "" --option download-attempts 1 \
      --expr "$expression" \
      --argstr source "$dir" --arg-from-file metadata "$meta" >"$out"
    status=$?
    (( status == 0 )) || exit "$status"
    cat "$out"
  '';

  check = pkgs.writeShellScriptBin "shelter-ci-check" ''
    export HOME=/root TMPDIR=/tmp TERM=dumb NO_COLOR=1
    cd /tmp

    nix=${nix}
    rom=${rom}/bin/rom
    common=(
      --log-format internal-json --print-build-logs
      --option sandbox false --option accept-flake-config false --option flake-registry ""
    )
    rom_failed() {
      echo 'Shelter CI: ROM failed' >&2
      exit 125
    }

    # Optional arguments are local derivation paths only, never options or output selectors.
    build_status=0
    build_rom=0
    if (( $# > 0 )); then
      targets=()
      for drv in "$@"; do
        if [[ ! $drv =~ ^/nix/store/[0-9abcdfghijklmnpqrsvwxyz]{32}-[A-Za-z0-9+._?=-]{1,180}\.drv$ ]]; then
          echo "Shelter CI: not a Nix derivation path: $drv" >&2
          exit 125
        fi
        if [[ ! -f $drv ]]; then
          echo "Shelter CI: derivation is not present in this VM: $drv" >&2
          exit 125
        fi
        # Derive(..., "platform", builder, ...): reject other systems before building.
        header=$(<"$drv")
        if [[ $header != *',"x86_64-linux",'* ]]; then
          echo "Shelter CI: derivation is not for this VM's system: $drv" >&2
          exit 125
        fi
        targets+=("$drv^*")
      done
      echo "Shelter CI: building ''${#targets[@]} changed package derivation(s)." >&2
      "$nix" "''${common[@]}" build --offline --no-link --keep-going "''${targets[@]}" 2>&1 \
        | "$rom" --format=plain --icons=unicode
      statuses=("''${PIPESTATUS[@]}")
      build_status="''${statuses[0]}"
      build_rom="''${statuses[1]}"
    fi

    # Checks run in both modes, and after failed package builds: a bad package must not hide
    # them. `--keep-going` reports every failing check.
    echo 'Shelter CI: running flake checks.' >&2
    "$nix" "''${common[@]}" flake check --offline --no-write-lock-file --no-update-lock-file \
      --keep-going path:/source 2>&1 \
      | "$rom" --format=plain --icons=unicode
    statuses=("''${PIPESTATUS[@]}")
    check_status="''${statuses[0]}"
    check_rom="''${statuses[1]}"

    # Optional structured results; never affects the status decided by exit codes below.
    ${pkgs.python3}/bin/python3 ${collectCheckReport} || true

    # The failing command decides the status; ROM only reports an error when Nix passed.
    if (( check_status != 0 )); then
      exit "$check_status"
    fi
    if (( build_status != 0 )); then
      exit "$build_status"
    fi
    (( check_rom == 0 && build_rom == 0 )) || rom_failed
    exit 0
  '';
  # ---------------------------------------------------------------------------------------
  # Dependency transfer between the two disposable VMs.
  #
  # A network VM may fetch pinned public GitHub archives and public cache.nixos.org paths,
  # but it never mounts or executes a project. The offline workload VM receives one tar
  # stream through the read-only `/dependencies` mount.
  #
  # The offline workload needs both the registered source tree and Nix's fetcher cache, which
  # maps a locked GitHub commit to its store path. Bundle both; evaluation still resolves the
  # original lock file unchanged in a VM without network egress.

  # Strict validators shared by every dependency command. They accept only what the host
  # already validated, so a caller cannot smuggle an option, a URL or a traversal.
  dependencyLib = ''
    die() { echo "shelter-ci: $*" >&2; exit 125; }
    usage_die() { echo "shelter-ci-''${0##*/}: $*" >&2; exit 125; }
    valid_name() { [[ $1 =~ ^[A-Za-z0-9._-]{1,100}$ ]] && [[ $1 != . && $1 != .. ]]; }
    valid_rev() { [[ $1 =~ ^[0-9a-f]{40}$ ]]; }
    valid_narhash() { [[ $1 =~ ^sha256-[A-Za-z0-9+/]{43}=$ ]]; }
    valid_store_path() { [[ $1 =~ ^/nix/store/[0-9abcdfghijklmnpqrsvwxyz]{32}-[A-Za-z0-9+._?=-]{1,211}$ ]]; }
    bounded_log() { tail -c 60000 "$1" >&2 2>/dev/null || true; }
  '';

  fetchSources = pkgs.writeShellScriptBin "shelter-ci-fetch-sources" ''
    ${dependencyLib}
    work=$(mktemp -d)
    trap 'rm -rf "$work"' EXIT
    export HOME="$work/home" TMPDIR="$work/tmp" TERM=dumb NO_COLOR=1
    unset NIX_CACHE_HOME XDG_CACHE_HOME
    mkdir -p "$HOME" "$TMPDIR" "$work/cache"

    (($# > 0)) || usage_die "expected owner repo rev narHash groups"
    (($# % 4 == 0)) || usage_die "arguments must come in owner repo rev narHash groups"
    (( $# / 4 <= 128 )) || usage_die "more than 128 pinned inputs"

    args=("$@")
    declare -A seen=()
    pin_paths=()
    pin_nars=()
    for ((i = 0; i < ''${#args[@]}; i += 4)); do
      owner="''${args[i]}" repo="''${args[i+1]}" rev="''${args[i+2]}" nar="''${args[i+3]}"
      valid_name "$owner" || usage_die "invalid GitHub owner"
      valid_name "$repo" || usage_die "invalid GitHub repository"
      valid_rev "$rev" || usage_die "invalid GitHub revision"
      valid_narhash "$nar" || usage_die "invalid narHash"
      key="$owner/$repo/$rev"
      [[ -z ''${seen[$key]+x} ]] || continue
      seen[$key]=1
      expr="builtins.fetchTree { type = \"github\"; owner = \"$owner\"; repo = \"$repo\"; rev = \"$rev\"; narHash = \"$nar\"; }"
      # The fetcher verifies the pinned narHash before the tree enters the store.
      path=$(${nix} eval --impure --raw --expr "$expr" 2>"$work/fetch.err") || {
        echo "shelter-ci-fetch-sources: could not fetch $key" >&2
        bounded_log "$work/fetch.err"
        exit 1
      }
      path="''${path%$'\n'}"
      valid_store_path "$path" || die "fetch of $key returned an unexpected store path"
      pin_paths+=("$path")
      pin_nars+=("$nar")
    done
    (( ''${#pin_paths[@]} > 0 )) || die "no pinned inputs to fetch"

    # Re-read each registered hash: a tree that does not match its pin never leaves the VM.
    for idx in "''${!pin_paths[@]}"; do
      actual=$(${nix} path-info --json "''${pin_paths[idx]}" 2>/dev/null \
        | ${jq} -r '.[].narHash // empty' 2>/dev/null)
      [[ $actual == "''${pin_nars[idx]}" ]] || die "a fetched source does not match its pinned narHash"
    done

    # A file binary cache keeps the trees content-addressed and signature-free (fixed output).
    ${nix} copy --to "file://$work/cache" "''${pin_paths[@]}" 2>"$work/copy.err" || {
      echo "shelter-ci-fetch-sources: could not export the pinned sources" >&2
      bounded_log "$work/copy.err"
      exit 1
    }
    shopt -s nullglob
    records=("$work"/cache/*.narinfo)
    (( ''${#records[@]} > 0 )) || die "the source cache is empty"

    # Nix's fetcher cache is what turns a locked `github:` input into a store path offline.
    fetcher="$HOME/.cache/nix"
    db=("$fetcher"/fetcher-cache-*.sqlite)
    (( ''${#db[@]} > 0 )) || die "the fetcher cache for the pinned inputs is incomplete"
    [[ -d "$fetcher/tarball-cache-v2" ]] || die "the fetcher cache lacks its tarball cache"

    mkdir -p "$work/bundle"
    mv "$work/cache" "$work/bundle/cache"
    mv "$fetcher" "$work/bundle/fetcher"
    # Only the tar goes to stdout; every diagnostic stays on stderr.
    exec ${tar} -C "$work/bundle" -cf - cache fetcher
  '';

  importSources = pkgs.writeShellScriptBin "shelter-ci-import-sources" ''
    ${dependencyLib}
    work=$(mktemp -d)
    trap 'rm -rf "$work"' EXIT
    export HOME=/root TMPDIR=/tmp TERM=dumb NO_COLOR=1
    unset NIX_CACHE_HOME XDG_CACHE_HOME
    mkdir -p "$work/unpack"

    archive=/dependencies/sources.tar
    [[ -f $archive && ! -L $archive ]] || die "the sources archive is missing"
    [[ -s $archive ]] || die "the sources archive is empty"
    ${tar} --no-same-owner --no-same-permissions -C "$work/unpack" -xf "$archive" \
      || die "the sources archive is not a readable tar"
    [[ -d "$work/unpack/cache" && -d "$work/unpack/fetcher" ]] \
      || die "the sources archive lacks its caches"

    # Content-addressed trees: Nix verifies every narHash while importing.
    ${nix} copy --all --quiet --from "file://$work/unpack/cache" 2>"$work/import.err" || {
      echo "shelter-ci-import-sources: could not import the pinned sources" >&2
      bounded_log "$work/import.err"
      exit 1
    }

    # Install the fetcher cache where the offline commands look (`$HOME/.cache/nix`).
    mkdir -p "$HOME/.cache"
    rm -rf "$HOME/.cache/nix"
    cp -a "$work/unpack/fetcher" "$HOME/.cache/nix"
  '';

  closurePlan = pkgs.writeShellScriptBin "shelter-ci-closure-plan" ''
    ${dependencyLib}
    work=$(mktemp -d)
    trap 'rm -rf "$work"' EXIT
    export HOME=/root TMPDIR=/tmp TERM=dumb NO_COLOR=1
    unset NIX_CACHE_HOME XDG_CACHE_HOME

    roots=()
    for drv in "$@"; do
      valid_store_path "$drv" || usage_die "not a Nix store path: $drv"
      [[ $drv == *.drv ]] || usage_die "not a derivation: $drv"
      [[ -f $drv ]] || usage_die "derivation is not present in this VM: $drv"
      roots+=("$drv")
    done

    # Also include checks when a trunk build passes changed-package roots.
    if /bin/shelter-ci-eval /source >"$work/manifest"; then
      mapfile -t checks < <(${jq} -r '.outputs[] | select(.kind == "checks" and .system == "x86_64-linux") | .derivation // empty' "$work/manifest")
      roots+=("''${checks[@]}")
    fi
    if (( ''${#roots[@]} == 0 )); then
      echo '{"roots":[],"present":[],"derivations":{}}'
      exit 0
    fi

    ${nix} derivation show --recursive --offline --option accept-flake-config false \
      --option flake-registry "" "''${roots[@]}" >"$work/derivations.json" || exit 1
    exec ${pkgs.python3}/bin/python3 ${closurePlanJson} "$work/derivations.json" "''${roots[@]}"
  '';

  closurePlanJson = pkgs.writeText "shelter-ci-closure-plan.py" ''
    import json
    import os
    import sys

    with open(sys.argv[1], "rb") as f:
        graph = json.load(f)
    if not isinstance(graph, dict) or not all(
        isinstance(entry, dict) for entry in graph.values()
    ):
        raise SystemExit("shelter-ci-closure-plan: derivation graph is incomplete")
    present = set()
    keep = ("url", "urls", "name", "outputHash", "outputHashAlgo", "outputHashMode")
    for drv in graph.values():
        if "outputs" not in drv or "name" not in drv:
            raise SystemExit(
                "shelter-ci-closure-plan: derivation graph is incomplete"
            )
    for key, drv in graph.items():
        for out in drv["outputs"].values():
            path = out.get("path")
            if isinstance(path, str) and os.path.lexists(path):
                present.add(path)
        env = drv.get("env", {})
        small_env = {field: env[field] for field in keep if field in env}
        if "__json" in env:
            try:
                attrs = json.loads(env["__json"])
                small_env["__json"] = json.dumps({field: attrs[field] for field in keep if field in attrs})
            except (TypeError, ValueError):
                pass
        graph[key] = {field: drv[field] for field in ("name", "system", "outputs", "inputDrvs") if field in drv}
        if small_env:
            graph[key]["env"] = small_env
    json.dump({"roots": sys.argv[2:], "present": sorted(present), "derivations": graph}, sys.stdout, separators=(",", ":"))
  '';

  fetchClosure = pkgs.writeShellScriptBin "shelter-ci-fetch-closure" ''
    exec ${pkgs.python3}/bin/python3 ${fetchClosureScript}
  '';

  fetchClosureScript = pkgs.writeText "shelter-ci-fetch-closure.py" ''
    import collections
    import concurrent.futures
    import json
    import os
    import pathlib
    import subprocess
    import sys
    import tempfile
    import time

    # This command receives only the host-validated output plan. It never evaluates a flake
    # or reads or executes a derivation, even a fixed-output derivation from that plan.
    nix = "${nix}"
    public_cache = "https://cache.nixos.org"
    options = ["--option", "connect-timeout", "8", "--option", "download-attempts", "1"]
    end = time.monotonic() + 185

    def run(args):
        remaining = end - time.monotonic()
        if remaining < 1:
            return None
        try:
            return subprocess.run([nix, *options, *args], capture_output=True,
                                  timeout=min(remaining, 85), check=False)
        except subprocess.TimeoutExpired:
            return None

    def staged(cache, path):
        index = cache / (path.removeprefix("/nix/store/").split("-", 1)[0] + ".narinfo")
        try:
            fields = index.read_text().splitlines()
        except FileNotFoundError:
            return False
        return ("StorePath: " + path in fields
                and any(line.startswith(("Sig: cache.nixos.org-1:", "CA: fixed:")) for line in fields))

    def provision(cache, path, node):
        if staged(cache, path):
            return "covered", None
        to = "file://" + str(cache)
        hit = run(["copy", "--quiet", "--from", public_cache, "--to", to, path])
        if hit is not None and hit.returncode == 0 and staged(cache, path):
            return "signed", None
        source = node.get("source")
        if source is None:
            return "build", None
        if time.monotonic() >= end:
            return "deferred", None
        name = path.removeprefix("/nix/store/").split("-", 1)[1]
        args = ["store", "prefetch-file", "--json", "--expected-hash", source["hash"], "--name", name]
        if source["unpack"]:
            args.append("--unpack")
        fetched = run([*args, source["url"]])
        if fetched is None:
            return "build", f"Source fetch timed out for {name}"
        if fetched.returncode != 0:
            detail = fetched.stderr.decode(errors="replace").strip().splitlines()[-3:]
            return "build", f"Source fetch rejected for {name}: {'; '.join(detail)[:500]}"
        if json.loads(fetched.stdout)["storePath"] != path:
            return "build", f"Source for {name} did not reproduce the requested Nix store path"
        copied = run(["copy", "--quiet", "--to", to, path])
        if copied is not None and copied.returncode == 0 and staged(cache, path):
            return "source", None
        return "build", f"Could not stage verified source {name}"

    def fetch(plan, cache):
        graph = plan["nodes"]
        queue = collections.deque(plan["roots"])
        seen = set()
        counts = collections.Counter()
        diagnostics = collections.deque(maxlen=3)
        with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:
            pending = {}
            while queue or pending:
                while queue and len(pending) < 8 and time.monotonic() < end:
                    path = queue.popleft()
                    if path in seen:
                        continue
                    seen.add(path)
                    node = graph[path]
                    if not node["present"]:
                        pending[pool.submit(provision, cache, path, node)] = path
                if not pending:
                    break
                done, _ = concurrent.futures.wait(pending, return_when=concurrent.futures.FIRST_COMPLETED)
                for future in done:
                    path = pending.pop(future)
                    state, detail = future.result()
                    counts[state] += 1
                    if detail:
                        diagnostics.append(detail)
                    if state == "build":
                        queue.extend(graph[path]["deps"])
        for message in diagnostics:
            print(message, file=sys.stderr)
        print(f"Build inputs: {counts['signed']} signed substitutes, {counts['source']} pinned sources, "
              f"{counts['build']} cache misses to build offline"
              + ("; fetch time limit reached." if queue or counts["deferred"] else "."),
              file=sys.stderr)

    plan = json.load(sys.stdin)
    with tempfile.TemporaryDirectory() as work:
        home = pathlib.Path(work) / "home"
        home.mkdir()
        os.environ["HOME"] = str(home)
        for name in ("NIX_CACHE_HOME", "XDG_CACHE_HOME"):
            os.environ.pop(name, None)
        cache = pathlib.Path(work) / "cache"
        cache.mkdir()
        fetch(plan, cache)
        if any(cache.glob("*.narinfo")):
            subprocess.run(["${tar}", "-C", work, "-cf", "-", "cache"], check=True)
  '';

  # Optional structured results: a flake check that wants them writes `report.json` into its
  # output path. The guest aggregates every present report into one file the host reads; a
  # missing, malformed, or oversized report is skipped here and never turns a failure green.
  collectCheckReport = pkgs.writeText "shelter-ci-collect-report.py" ''
    import json, os, subprocess, sys

    nix = "${nix}"
    source = "path:/source"
    out = "/tmp/shelter-ci-report.json"
    limit = 64 * 1024
    statuses = {"passed", "failed", "skipped", "error"}

    def nix_json(*args):
        try:
            done = subprocess.run([nix, "eval", "--offline", "--json", "--option",
                                   "accept-flake-config", "false", "--option",
                                   "flake-registry", "", *args],
                                  capture_output=True, env=os.environ, timeout=60)
        except Exception:
            return None
        if done.returncode != 0:
            return None
        try:
            return json.loads(done.stdout)
        except Exception:
            return None

    checks = source + "#checks.x86_64-linux"
    names = nix_json("--apply", "x: builtins.attrNames x", checks)
    results = []
    if isinstance(names, list) and all(isinstance(n, str) for n in names):
        for name in names[:256]:
            if any(c not in "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-_.+" for c in name):
                continue
            path = nix_json("--raw", checks + "." + name + ".outPath")
            if not isinstance(path, str) or not path.startswith("/nix/store/"):
                continue
            report = os.path.join(path, "report.json")
            try:
                with open(report, "rb") as handle:
                    raw = handle.read(limit + 1)
            except Exception:
                continue
            if len(raw) > limit:
                print("shelter-ci-check: ignoring oversized report of " + name, file=sys.stderr)
                continue
            try:
                parsed = json.loads(raw)
            except Exception:
                print("shelter-ci-check: ignoring malformed report of " + name, file=sys.stderr)
                continue
            items = parsed.get("results") if isinstance(parsed, dict) else parsed
            if not isinstance(items, list):
                continue
            for item in items[:256]:
                if not isinstance(item, dict):
                    continue
                status = str(item.get("status", "")).lower()
                unit = str(item.get("name", ""))[:256]
                if status not in statuses or not unit:
                    continue
                entry = {"check": name[:256], "name": unit, "status": status}
                duration = item.get("duration_ms")
                if isinstance(duration, int) and not isinstance(duration, bool):
                    entry["duration_ms"] = max(0, min(duration, 86_400_000))
                message = item.get("message")
                if isinstance(message, str) and message:
                    entry["message"] = message[:4096]
                results.append(entry)
                if len(results) >= 256:
                    break
            if len(results) >= 256:
                break
    try:
        with open(out, "w", encoding="utf-8") as handle:
            json.dump({"results": results}, handle, separators=(",", ":"))
    except Exception:
        pass
  '';

  importCache = pkgs.writeShellScriptBin "shelter-ci-import-cache" ''
    ${dependencyLib}
    work=$(mktemp -d)
    trap 'rm -rf "$work"' EXIT
    export HOME=/root TMPDIR=/tmp TERM=dumb NO_COLOR=1
    unset NIX_CACHE_HOME XDG_CACHE_HOME
    mkdir -p "$work/unpack"

    archive=/dependencies/cache.tar
    [[ -f $archive && ! -L $archive ]] || die "the cache archive is missing"
    [[ -s $archive ]] || die "the cache archive is empty"
    ${tar} --no-same-owner --no-same-permissions -C "$work/unpack" -xf "$archive" \
      || die "the cache archive is not a readable tar"
    [[ -d "$work/unpack/cache" ]] || die "the cache archive lacks its binary cache"

    # Signature checking stays on: the image trusts cache.nixos.org, and a path it cannot
    # verify is rejected rather than imported.
    if ! ${nix} copy --all --quiet --from "file://$work/unpack/cache" 2>"$work/import.err"; then
      echo "shelter-ci-import-cache: wholesale import failed; importing path by path" >&2
      bounded_log "$work/import.err"
      imported=0
      for info in "$work"/unpack/cache/*.narinfo; do
        [[ -e $info ]] || continue
        path=$(${pkgs.gnused}/bin/sed -n 's/^StorePath: //p' "$info" | head -n 1)
        valid_store_path "$path" || continue
        ${nix} copy --quiet --from "file://$work/unpack/cache" "$path" 2>/dev/null \
          && imported=$((imported + 1)) \
          || printf 'shelter-ci-import-cache: could not import %s\n' "$path" >&2
      done
      (( imported > 0 )) || die "no path in the cache archive could be imported"
    fi
  '';

  # Exports built outputs and their runtime closure as NARs, with the metadata the host needs
  # to sign and serve them. The guest never holds a signing key: it dumps content and says what
  # it is, and the host validates every hash, size, and reference before it signs anything.
  #
  # The tar holds `manifest.json` (one entry per store path) and `nar/<hash>.nar` files. The
  # host re-hashes every NAR, so a truncated stream loses files rather than misdescribing them.
  exportCacheScript = pkgs.writeText "shelter-ci-export-cache.py" ''
    import io, json, os, re, subprocess, sys, tarfile, tempfile

    nix_store = "${pkgs.nix}/bin/nix-store"
    store_path = re.compile(r"^/nix/store/[0-9abcdfghijklmnpqrsvwxyz]{32}-[A-Za-z0-9+._?=-]{1,211}$")
    hash_re = re.compile(r"^[0-9abcdfghijklmnpqrsvwxyz]{52}$")
    limit = 512  # store paths per export; the host caps far smaller

    def run(*args):
        return subprocess.run(args, capture_output=True, check=True).stdout

    def die(message):
        print("shelter-ci-export-cache: " + message, file=sys.stderr)
        sys.exit(125)

    # Each argument is a derivation path or an output path; a derivation contributes its
    # outputs, matching what Nix actually built.
    wanted = []
    for argument in sys.argv[1:]:
        if not store_path.match(argument) and not (argument.endswith(".drv") and store_path.match(argument[:-4])):
            die("not a store path: " + argument)
        if argument.endswith(".drv"):
            try:
                wanted.extend(run(nix_store, "-q", "--outputs", argument).decode().splitlines())
            except Exception as error:
                die("cannot read the outputs of " + argument + ": " + str(error))
        else:
            wanted.append(argument)
    if not wanted:
        die("no output paths to export")
    # Every path in the runtime closure of each output, the outputs included.
    paths = []
    seen = set()
    for output in wanted:
        try:
            closure = run(nix_store, "-q", "--requisites", output).decode().splitlines()
        except Exception as error:
            die("cannot read the closure of " + output + ": " + str(error))
        for path in closure:
            if path not in seen:
                seen.add(path)
                paths.append(path)
                if len(paths) > limit:
                    die("the closure exceeds the export limit")

    entries = []
    with tempfile.TemporaryDirectory() as work:
        nars = os.path.join(work, "nar")
        os.makedirs(nars)
        for path in paths:
            if not store_path.match(path):
                die("closure holds a non-store path: " + path)
            try:
                hash_out = run(nix_store, "-q", "--hash", path).decode().strip()
                size_out = run(nix_store, "-q", "--size", path).decode().strip()
                refs_out = run(nix_store, "-q", "--references", path).decode().splitlines()
            except Exception as error:
                die("cannot read the metadata of " + path + ": " + str(error))
            if not hash_out.startswith("sha256:"):
                die("unexpected hash for " + path)
            nar_hash = hash_out[len("sha256:"):]
            if not hash_re.match(nar_hash):
                die("unexpected NAR hash for " + path)
            if not size_out.isdigit():
                die("unexpected size for " + path)
            references = sorted({r for r in refs_out if r != path})
            for reference in references:
                if not store_path.match(reference):
                    die("closure holds a non-store reference: " + reference)
            deriver = None
            try:
                deriver_out = run(nix_store, "-q", "--deriver", path).decode().strip()
                if store_path.match(deriver_out):
                    deriver = deriver_out
            except Exception:
                pass
            nar_file = os.path.join(nars, nar_hash + ".nar")
            with open(nar_file, "wb") as handle:
                try:
                    subprocess.run([nix_store, "--dump", path], stdout=handle, check=True)
                except Exception as error:
                    die("cannot dump " + path + ": " + str(error))
            entries.append({
                "nar_hash": nar_hash,
                "store_path": path,
                "nar_size": int(size_out),
                "references": references,
                "deriver": deriver,
            })

        with tarfile.open(fileobj=sys.stdout.buffer, mode="w|") as tar:
            manifest = json.dumps({"entries": entries}, separators=(",", ":")).encode()
            info = tarfile.TarInfo("manifest.json")
            info.size = len(manifest)
            info.mode = 0o644
            tar.addfile(info, io.BytesIO(manifest))
            for entry in entries:
                nar_file = os.path.join(nars, entry["nar_hash"] + ".nar")
                info = tarfile.TarInfo("nar/" + entry["nar_hash"] + ".nar")
                info.size = os.path.getsize(nar_file)
                info.mode = 0o644
                with open(nar_file, "rb") as handle:
                    tar.addfile(info, handle)
  '';

  exportCache = pkgs.writeShellScriptBin "shelter-ci-export-cache" ''
    export HOME=/root TMPDIR=/tmp TERM=dumb NO_COLOR=1
    exec ${pkgs.python3}/bin/python3 ${exportCacheScript} "$@"
  '';
in
{
  inherit (playpen.packages.${system}) vmm;
  image = playpen.lib.${system}.mkNixImage {
    name = "shelter-ci-playpen";
    packages = [ check eval fetchSources importSources closurePlan fetchClosure importCache exportCache ];
  };
}
