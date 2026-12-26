{
  description = "Shelter: jj hosting on Treat, with its sandboxed CI guest";

  inputs = {
    # The checkout that setup links into Cargo (README "Set up a computer"). Update with
    # `nix flake update treat`, then run the setup diagnostic's exact `=version` pins.
    treat.url = "git+ssh://git@github.com/nasnasnasnas/treat-rewrite?ref=refs/heads/main&rev=19a0e08e0cef07aac0c52c94d3c4795f080ffa89";
    # The runner the server embeds; its revision is also the one in `Cargo.toml`.
    playpen.url = "git+ssh://git@github.com/webscale-labs/playpen.git?ref=refs/heads/master&rev=52719e8aa7cb0b28a7a4c16a00318689ff587704";
    nixpkgs.follows = "treat/nixpkgs";
  };

  outputs = { nixpkgs, treat, playpen, ... }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
    in {
      # The setup-linked environment, with the package root of the linked checkout on
      # the path of its script. Enter it once, then use the commands of the README:
      #   nix develop
      devShells.${system}.default = treat.devShells.${system}.default;

      checks.${system}.flake = pkgs.runCommand "shelter-flake" { }
        ''
          test -s ${./flake.nix}
          touch "$out"
        '';

      # The runtime and guest image of sandboxed CI, from the pinned Playpen:
      #   nix build .#ci-guest.vmm .#ci-guest.image
      ci-guest = {
        inherit (playpen.packages.${system}) vmm;
        image = playpen.packages.${system}.image-nix;
        x86_64-linux = {
          inherit (playpen.packages.x86_64-linux) vmm;
          image = playpen.packages.x86_64-linux.image-nix;
        };
        aarch64-linux = {
          inherit (playpen.packages.aarch64-linux) vmm;
          image = playpen.packages.aarch64-linux.image-nix;
        };
      };

      nixosModules.shelter-runner = import ./nix/runner-module.nix;
      nixosModules.shelter-ssh-ca = import ./nix/ssh-ca-module.nix;

      lib.effects.deployRs = args:
        let
          targetPkgs = args.pkgs or pkgs;
          builder = import ./nix/deploy-rs-effect.nix {
            pkgs = targetPkgs;
            deployRs = args.deployRs or targetPkgs.deploy-rs;
          };
        in
        builder (builtins.removeAttrs args [ "pkgs" "deployRs" ]);
    };
}
