# NixOS module that lets the deployments of a Shelter project log in with short-lived certificates of
# the project's SSH CA (`agent-docs/nix-forge-plan.md` §2).
#
# Example:
#   services.shelter.sshCa = {
#     enable = true;
#     caPublicKeys = [ "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAI..." ];
#     authorizedPrincipals.root = [ "deploy" ];
#   };
{ config, lib, ... }:

let
  cfg = config.services.shelter.sshCa;
in
{
  options.services.shelter.sshCa = {
    enable = lib.mkEnableOption "logins with certificates of Shelter projects' SSH CAs";

    caPublicKeys = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAI..." ];
      description = "The public keys of the trusted CAs, from the projects' deploy settings.";
    };

    authorizedPrincipals = lib.mkOption {
      type = lib.types.attrsOf (lib.types.listOf lib.types.str);
      default = { };
      example = {
        root = [ "deploy" ];
      };
      description = ''
        The certificate principals that may log in as each user. A user that is not listed takes no
        certificate, not even one with the user's own name.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = cfg.caPublicKeys != [ ];
        message = "services.shelter.sshCa.caPublicKeys must list at least one CA public key when enabled.";
      }
      {
        assertion = cfg.authorizedPrincipals != { };
        message = "services.shelter.sshCa.authorizedPrincipals must name the users that deployments log in as.";
      }
    ];

    environment.etc."ssh/shelter-user-ca.pub".text = lib.concatStringsSep "\n" cfg.caPublicKeys + "\n";

    # Settings of NixOS's own module, not lines in `extraConfig`: sshd keeps the first value of an
    # option, and after a `Match` block a line only holds there.
    services.openssh.settings.TrustedUserCAKeys = "/etc/ssh/shelter-user-ca.pub";
    users.users = lib.mapAttrs (_: principals: { openssh.authorizedPrincipals = principals; }) cfg.authorizedPrincipals;
  };
}
