# Hercules CI-compatible `deploy-rs` effect helper (`agent-docs/nix-forge-plan.md` §6).
#
# Evaluates the target node's profile path at eval time so its closure is staged in the effect's
# `inputDrvs` (nothing is evaluated inside the deploy VM). At run time:
# - Routes SSH over Playpen's HTTP CONNECT egress proxy (`ProxyCommand`) using the vsock-forwarded
#   host SSH agent (`SSH_AUTH_SOCK`) holding Shelter's short-lived OpenSSH user certificate.
# - Sets `ServerAliveInterval 30` and `ServerAliveCountMax 3` to avoid proxy idle timeouts during
#   deploy-rs activation/rollback waits.
# - Passes `-F <ssh_config>` via both `~/.ssh/config` and `NIX_SSHOPTS` so `nix copy` /
#   `nix-copy-closure` use the same tunnel and strict `known_hosts` verification.
# - Computes `effectTimeout` strictly greater than `activationTimeout + confirmTimeout`.
{ pkgs
, deployRs ? pkgs.deploy-rs
}:

{ node
, profile ? "system"
, name ? "deploy-${node.hostname or "node"}-${profile}"
, sshUser ? (node.sshUser or "root")
, sshPort ? (node.sshPort or 22)
, activationTimeout ? (node.activationTimeout or 240)
, confirmTimeout ? (node.confirmTimeout or 30)
, magicRollback ? (node.magicRollback or true)
, autoRollback ? (node.autoRollback or true)
, noSupersede ? false
, extraArgs ? [ ]
}:

let
  profileCfg = node.profiles.${profile};
  profilePath = profileCfg.path;
  hostname = node.hostname;
  # Timeout must exceed activation + confirm time plus closure copy/rollback headroom.
  effectTimeout = activationTimeout + confirmTimeout + 90;
  extraArgsStr = pkgs.lib.escapeShellArgs extraArgs;
  script = pkgs.writeShellScript "shelter-deploy-rs-${name}" ''
    set -euo pipefail

    mkdir -p "$HOME/.ssh"
    chmod 700 "$HOME/.ssh"

    KNOWN_HOSTS="''${SHELTER_KNOWN_HOSTS:-/tmp/shelter-known-hosts}"
    if [ ! -s "$KNOWN_HOSTS" ]; then
      echo "shelter-deploy-rs: missing or empty known_hosts at $KNOWN_HOSTS" >&2
      exit 1
    fi

    PROXY_URL="''${HTTPS_PROXY:-''${HTTP_PROXY:-}}"
    PROXY_LINE=""
    if [ -n "$PROXY_URL" ]; then
      PROXY_HOSTPORT="''${PROXY_URL#http://}"
      PROXY_HOSTPORT="''${PROXY_HOSTPORT#https://}"
      PROXY_HOSTPORT="''${PROXY_HOSTPORT%/}"
      PROXY_LINE="  ProxyCommand ${pkgs.netcat}/bin/nc -X connect -x $PROXY_HOSTPORT %h %p"
    fi

    SSH_CONFIG="$HOME/.ssh/config"
    cat > "$SSH_CONFIG" <<EOF
Host *
  User ${sshUser}
  Port ${toString sshPort}
  UserKnownHostsFile $KNOWN_HOSTS
  StrictHostKeyChecking yes
  BatchMode yes
  ServerAliveInterval 30
  ServerAliveCountMax 3
$PROXY_LINE
EOF
    chmod 600 "$SSH_CONFIG"

    export NIX_SSHOPTS="-F $SSH_CONFIG"
    echo "[shelter-deploy-rs] deploying profile '${profile}' (${profilePath}) to ${sshUser}@${hostname}:${toString sshPort}"

    exec ${deployRs}/bin/deploy \
      --skip-checks \
      --hostname "${hostname}" \
      --ssh-user "${sshUser}" \
      --ssh-opts "-F $SSH_CONFIG" \
      --activation-timeout "${toString activationTimeout}" \
      --confirm-timeout "${toString confirmTimeout}" \
      ${pkgs.lib.optionalString (!magicRollback) "--magic-rollback false"} \
      ${pkgs.lib.optionalString (!autoRollback) "--auto-rollback false"} \
      ${extraArgsStr} \
      ".#${hostname}.${profile}"
  '';
in
pkgs.stdenvNoCC.mkDerivation {
  inherit name;
  isEffect = true;
  inherit noSupersede effectTimeout;
  dontUnpack = true;
  dontBuild = true;
  installPhase = ''
    mkdir -p "$out/bin"
    ln -s ${script} "$out/bin/run-effect"
    echo "${profilePath}" > "$out/profile-path"
  '';
  passthru = {
    inherit profilePath hostname profile activationTimeout confirmTimeout effectTimeout;
  };
}
