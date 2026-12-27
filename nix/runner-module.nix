# NixOS module for running a remote Shelter CI agent (`services.shelter-runner`).
#
# Example configuration, with the module of the flake, which sets `package`, `vmm` and `image`:
#   imports = [ inputs.shelter.nixosModules.shelter-runner ];
#   services.shelter-runner = {
#     enable = true;
#     serverUrl = "https://shelter.example";
#     tokenFile = "/run/secrets/shelter-runner-token";
#     labels = [ "big-ram" "nvme" ];
#     concurrency = 2;
#   };
{ config, lib, ... }:

let
  cfg = config.services.shelter-runner;
  # `toString` keeps a path literal such as ./token from being copied to the store.
  tokenFile = toString cfg.tokenFile;
  stateDir = toString cfg.stateDir;
in
{
  options.services.shelter-runner = {
    enable = lib.mkEnableOption "Shelter remote sandboxed Nix CI runner";

    package = lib.mkOption {
      type = lib.types.package;
      description = "Package providing the `shelter-runner` binary.";
    };

    serverUrl = lib.mkOption {
      type = lib.types.str;
      example = "https://shelter.example";
      description = "Base HTTPS URL of the Shelter server to poll for CI jobs.";
    };

    tokenFile = lib.mkOption {
      type = lib.types.path;
      example = "/run/secrets/shelter-runner-token";
      description = ''
        Path to a file containing the `shlr_...` runner enrollment token. systemd reads it as root. It
        can't be in the Nix store, which every user of the machine can read.
      '';
    };

    vmm = lib.mkOption {
      type = lib.types.path;
      description = "Absolute path to the trusted `playpen-vmm` executable.";
    };

    image = lib.mkOption {
      type = lib.types.path;
      description = "Path to the Playpen Nix guest image directory (`ci-guest.image`).";
    };

    stateDir = lib.mkOption {
      type = lib.types.path;
      default = "/var/lib/shelter-runner";
      description = "Directory for persistent Playpen build/dependency caches and temporary exports.";
    };

    labels = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ "big-ram" "nvme" ];
      description = ''
        Labels of this runner, for its log. Which jobs it gets depends on the labels that it was
        registered with on the server.
      '';
    };

    concurrency = lib.mkOption {
      type = lib.types.ints.positive;
      default = 1;
      description = "Maximum number of concurrent Playpen microVMs.";
    };

    cpus = lib.mkOption {
      type = lib.types.ints.positive;
      default = 2;
      description = "vCPUs allocated to each Playpen microVM.";
    };

    memoryMib = lib.mkOption {
      type = lib.types.ints.positive;
      default = 4096;
      description = "Memory (MiB) allocated to each Playpen microVM.";
    };

    checkTimeoutSecs = lib.mkOption {
      type = lib.types.ints.positive;
      default = 300;
      description = "Maximum build/check duration in seconds per job.";
    };

    stopTimeoutSecs = lib.mkOption {
      type = lib.types.ints.positive;
      default = 7200;
      description = ''
        How long the service may take to stop. It takes no new jobs and lets the running ones end, so
        that an effect is not cut off halfway through a deployment. What still runs then is killed.
      '';
    };

    buildCacheMib = lib.mkOption {
      type = lib.types.ints.unsigned;
      default = 20480;
      description = "Maximum persistent build cache size on disk (MiB).";
    };

    publicCacheMib = lib.mkOption {
      type = lib.types.ints.unsigned;
      default = 20480;
      description = "Maximum shared public dependency cache size on disk (MiB).";
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = !(lib.hasPrefix "${builtins.storeDir}/" tokenFile);
        message = ''
          services.shelter-runner.tokenFile is ${tokenFile}, in the Nix store, where every user can read
          the token. Name a file outside of it as a string, such as "/run/secrets/shelter-runner-token".
        '';
      }
    ];

    # Also of one that is not below /var/lib. It has the sources and builds of private projects.
    systemd.tmpfiles.settings.shelter-runner.${stateDir}.d = {
      user = "shelter-runner";
      group = "shelter-runner";
      mode = "0700";
    };

    users.users.shelter-runner = {
      isSystemUser = true;
      group = "shelter-runner";
      extraGroups = [ "kvm" ];
      home = stateDir;
    };
    users.groups.shelter-runner = { };

    systemd.services.shelter-runner = {
      description = "Shelter Remote CI Runner";
      wantedBy = [ "multi-user.target" ];
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];

      serviceConfig = {
        Type = "simple";
        User = "shelter-runner";
        Group = "shelter-runner";
        SupplementaryGroups = [ "kvm" ];
        UMask = "0077";
        LoadCredential = "token:${tokenFile}";
        Delegate = true;
        Restart = "always";
        RestartSec = 5;
        # Only the runner gets SIGTERM, and not the VMs of the jobs that it waits for.
        KillMode = "mixed";
        TimeoutStopSec = cfg.stopTimeoutSecs;

        ExecStart = lib.escapeShellArgs ([
          "${cfg.package}/bin/shelter-runner"
          "--server" cfg.serverUrl
          "--token-file" "%d/token"
          "--vmm" (toString cfg.vmm)
          "--image" (toString cfg.image)
          "--state-dir" stateDir
          "--cgroup" "self"
          "--concurrency" (toString cfg.concurrency)
          "--cpus" (toString cfg.cpus)
          "--memory-mib" (toString cfg.memoryMib)
          "--check-timeout-secs" (toString cfg.checkTimeoutSecs)
          "--build-cache-mib" (toString cfg.buildCacheMib)
          "--public-cache-mib" (toString cfg.publicCacheMib)
        ] ++ lib.concatMap (l: [ "--label" l ]) cfg.labels);

        # Hardening (while keeping /dev/kvm & cgroup delegation accessible for Playpen)
        NoNewPrivileges = true;
        PrivateTmp = true;
        ProtectSystem = "strict";
        ProtectHome = true;
        ReadWritePaths = [ stateDir ];
      };
    };
  };
}
