# NixOS module configuring OpenSSH to trust a Shelter project's per-project SSH CA
# (`agent-docs/nix-forge-plan.md` §2).
#
# Example:
#   services.shelter.sshCa = {
#     enable = true;
#     caPublicKeys = [ "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAI..." ];
#   };
{ config, lib, ... }:

let
  cfg = config.services.shelter.sshCa;
in
{
  options.services.shelter.sshCa = {
    enable = lib.mkEnableOption "Shelter per-project SSH certificate authority trust";

    caPublicKeys = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAI..." ];
      description = "OpenSSH public keys of Shelter project SSH CAs trusted to sign short-lived user deploy certificates.";
    };

    authorizedPrincipals = lib.mkOption {
      type = lib.types.attrsOf (lib.types.listOf lib.types.str);
      default = { };
      example = {
        root = [ "deploy" ];
        deploy = [ "deploy" ];
      };
      description = "Optional mapping from local Unix username to allowed certificate principals (written to /etc/ssh/auth_principals/<user>).";
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = cfg.caPublicKeys != [ ];
        message = "services.shelter.sshCa.caPublicKeys must list at least one CA public key when enabled.";
      }
    ];

    environment.etc = {
      "ssh/shelter-user-ca.pub" = {
        text = lib.concatStringsSep "\n" cfg.caPublicKeys + "\n";
        mode = "0644";
      };
    } // lib.mapAttrs'
      (user: principals: lib.nameValuePair "ssh/auth_principals/${user}" {
        text = lib.concatStringsSep "\n" principals + "\n";
        mode = "0644";
      })
      cfg.authorizedPrincipals;

    services.openssh.extraConfig = lib.mkAfter (
      "TrustedUserCAKeys /etc/ssh/shelter-user-ca.pub\n"
      + lib.optionalString (cfg.authorizedPrincipals != { })
        "AuthorizedPrincipalsFile /etc/ssh/auth_principals/%u\n"
    );
  };
}
