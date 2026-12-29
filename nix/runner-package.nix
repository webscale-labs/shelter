# The `shelter-runner` program. `playpen` is the source of the Playpen revision that `Cargo.toml` names.
{ lib, rustPlatform, formats, runCommand, writeText, playpen }:

let
  root = ../.;
  manifest = lib.importTOML ../Cargo.toml;
  crates = [ "shelter-proto" "shelter-effects" "shelter-runner" "shelter-testing" ];
  # The whole workspace has the server too, which needs a checkout of Treat.
  workspace = (formats.toml { }).generate "Cargo.toml" {
    workspace = removeAttrs manifest.workspace [ "exclude" ] // {
      members = map (name: "crates/${name}") crates;
    };
    patch."ssh://git@github.com/webscale-labs/playpen.git" =
      lib.genAttrs [ "playpen" "playpen-nix" ] (name: { path = "${playpen}/crates/${name}"; });
  };
  # Playpen comes from the flake, so its crates have no source to fetch.
  lock = lib.concatStringsSep "\n" (lib.filter
    (line: !lib.hasPrefix ''source = "git+ssh://git@github.com/webscale-labs/playpen.git'' line)
    (lib.splitString "\n" (lib.readFile ../Cargo.lock)));
  sources = lib.fileset.toSource {
    inherit root;
    fileset = lib.fileset.unions (map (name: root + "/crates/${name}") crates);
  };
in
rustPlatform.buildRustPackage {
  pname = "shelter-runner";
  inherit (manifest.workspace.package) version;
  src = runCommand "shelter-runner-source" { } ''
    cp -r --no-preserve=mode ${sources} "$out"
    cp ${workspace} "$out/Cargo.toml"
    cp ${writeText "Cargo.lock" lock} "$out/Cargo.lock"
  '';
  cargoLock.lockFileContents = lock;
  cargoBuildFlags = [ "-p" "shelter-runner" ];
  # They start virtual machines.
  doCheck = false;
  meta = {
    description = "Remote sandboxed Nix CI runner for Shelter";
    mainProgram = "shelter-runner";
    platforms = [ "x86_64-linux" "aarch64-linux" ];
  };
}
