# A Hercules CI effect that deploys one profile of a deploy-rs node (`agent-docs/nix-forge-plan.md` §6).
#
#   herculesCI.onPush.default.outputs.effects.web1 =
#     shelter.lib.effects.deployRs { deploy = self.deploy; node = "web1"; };
#
# `node` is the name in `deploy.nodes`. The profile is built with the effect's other inputs, so the
# effect evaluates nothing: it copies the profile and runs the `activate-rs` in it, as `deploy` would,
# with the same settings (of the profile, the node, or `deploy`) and the same rollbacks.
#
# SSH goes through the sandbox's egress proxy, so the deploy settings must allow the host and have its
# key in `known_hosts`. The key is the job's certificate, in the agent at `SSH_AUTH_SOCK`.
#
# A dry run only says what it would deploy, or with SSH enabled for dry runs activates with
# `--dry-activate`.
{ pkgs, lib ? pkgs.lib }:

{ deploy
, node
, profile ? "system"
, name ? "deploy-${node}" + lib.optionalString (profile != "system") "-${profile}"
  # The `nixosConfigurations` this deploys, for Shelter's Fleet page.
, nixosHosts ? [ node ]
, noSupersede ? false
}:

let
  nodeConfig = deploy.nodes.${node} or (throw "deploy.nodes has no node ${node}");
  profileConfig = nodeConfig.profiles.${profile} or (throw "deploy.nodes.${node} has no profile ${profile}");
  levels = [ profileConfig nodeConfig deploy ];
  setting = option: default:
    let set = lib.filter (level: (level.${option} or null) != null) levels; in
    if set == [ ] then default else (lib.head set).${option};

  hostname = nodeConfig.hostname;
  sshUser = setting "sshUser" "root";
  user = setting "user" sshUser;
  sudo = lib.optionalString (user != sshUser) "${setting "sudo" "sudo -u"} ${user} ";
  sshOpts = lib.concatMap (level: level.sshOpts or [ ]) (lib.reverseList levels);
  tempPath = setting "tempPath" "/tmp";
  activationTimeout = setting "activationTimeout" 240;
  confirmTimeout = setting "confirmTimeout" 30;
  magicRollback = setting "magicRollback" true;
  autoRollback = setting "autoRollback" true;

  path = profileConfig.path;
  activateRs = command: "${sudo}${path}/activate-rs ${command} '${path}' --temp-path '${tempPath}'";
  activate = lib.concatStringsSep " " ([
    (activateRs "activate")
    (if (profileConfig.profilePath or null) != null
    then "--profile-path '${profileConfig.profilePath}'"
    else "--profile-user ${user} --profile-name ${profile}")
    "--confirm-timeout ${toString confirmTimeout}"
  ] ++ lib.optional autoRollback "--auto-rollback");

  script = pkgs.writeShellScript "shelter-deploy-rs" ''
    set -euo pipefail
    export PATH=${lib.makeBinPath [ pkgs.coreutils pkgs.netcat pkgs.nix pkgs.openssh ]}
    export HOME="$NIX_BUILD_TOP/home"
    target=${lib.escapeShellArg "${sshUser}@${hostname}"}
    profile=${path}
    remote() { ssh "''${ssh_options[@]}" "$target" "$@"; }

    if [ "''${SHELTER_DRY_RUN:-}" = 1 ] && [ "''${SHELTER_DRY_RUN_SSH:-}" != 1 ]; then
      echo "Dry run: would deploy $profile to $target."
      exit 0
    fi
    if [ ! -s "$SHELTER_KNOWN_HOSTS" ]; then
      echo "The project's deploy settings have no known_hosts, so the key of ${hostname} cannot be checked." >&2
      exit 1
    fi

    mkdir -p "$HOME/.ssh"
    config="$HOME/.ssh/config"
    proxy=''${HTTPS_PROXY#http://}
    {
      echo "Host *"
      echo "  UserKnownHostsFile $SHELTER_KNOWN_HOSTS"
      echo "  StrictHostKeyChecking yes"
      echo "  BatchMode yes"
      # The proxy closes quiet connections, and an activation can be quiet for minutes.
      echo "  ServerAliveInterval 30"
      echo "  ServerAliveCountMax 3"
      echo "  ProxyCommand nc -X connect -x ''${proxy%/} %h %p"
    } >"$config"
    ssh_options=(-F "$config" ${lib.escapeShellArgs sshOpts})
    export NIX_SSHOPTS="''${ssh_options[*]}"

    echo "Copying $profile to $target."
    nix --extra-experimental-features nix-command copy --no-check-sigs --substitute-on-destination \
      --to "ssh://$target" "$profile"

    if [ "''${SHELTER_DRY_RUN:-}" = 1 ]; then
      remote ${lib.escapeShellArg "${activate} --dry-activate"}
      exit 0
    fi
    echo "Activating it."
    ${if !magicRollback then "remote ${lib.escapeShellArg activate}" else ''
      # The host rolls back unless this deletes the canary over a new connection.
      remote ${lib.escapeShellArg "${activate} --magic-rollback"} &
      activation=$!
      remote ${lib.escapeShellArg "${activateRs "wait"} --activation-timeout ${toString activationTimeout}"} &
      waiting=$!
      status=0
      wait -n -p ended "$activation" "$waiting" || status=$?
      if [ "$ended" = "$activation" ] || [ "$status" != 0 ]; then
        kill "$waiting" 2>/dev/null || true
        # Its output says why. If it did activate, it now rolls back.
        wait "$activation" || true
        echo "The profile was not activated." >&2
        exit 1
      fi
      canary=''${profile#/nix/store/}
      remote "${sudo}rm ${tempPath}/deploy-rs-canary-''${canary%%-*}"
      echo "Confirmed the activation."
      wait "$activation"
    ''}
    echo "Deployed ${profile} of ${node}."
  '';
in
pkgs.stdenvNoCC.mkDerivation {
  inherit name noSupersede;
  isEffect = true;
  phases = [ "effectPhase" ];
  effectPhase = "exec ${script}";
  # The activation is limited on its own. The rest is for copying the closure and rolling back.
  effectTimeout = activationTimeout + confirmTimeout + 900;
  passthru.shelterHosts = nixosHosts;
}
