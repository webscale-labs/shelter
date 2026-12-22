{
  description = "Shelter: jj hosting on Treat, with its sandboxed CI guest";

  inputs = {
    # The checkout that setup links into Cargo (README "Set up a computer"). Update with
    # `nix flake update treat`, then run the setup diagnostic's exact `=version` pins.
    treat.url = "git+ssh://git@github.com/nasnasnasnas/treat-rewrite?ref=refs/heads/main&rev=cb8132240502e1a2e77a4c05fe2a596180d81d72";
    # The runner the server embeds; its revision is also the one in `Cargo.toml`.
    playpen.url = "git+ssh://git@github.com/webscale-labs/playpen.git?ref=refs/heads/master&rev=edf95ed130f0facf31dc5b5d6ed0dc6c9bc0bf31";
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
      };
    };
}
