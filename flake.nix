{
  description = "Shelter: jj hosting on Treat, with its sandboxed CI guest";

  inputs = {
    # The checkout that setup links into Cargo (README "Set up a computer"). Update with
    # `nix flake update treat`, then run the setup diagnostic's exact `=version` pins.
    treat.url = "git+ssh://git@github.com/nasnasnasnas/treat-rewrite?ref=refs/heads/green&rev=b6036d3f04f721cdafd99d4673b71e5f2583a4ee";
    # The runner the server embeds; its revision is also the one in `Cargo.toml`.
    playpen.url = "git+ssh://git@github.com/webscale-labs/playpen.git?ref=refs/heads/master&rev=42a91964de9f86eeb330db813b170c7003ec6a69";
    nixpkgs.follows = "treat/nixpkgs";
  };

  outputs = { nixpkgs, treat, playpen, ... }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      runnerSystems = [ "x86_64-linux" "aarch64-linux" ];
      runnerFor = runnerSystem: nixpkgs.legacyPackages.${runnerSystem}.callPackage ./nix/runner-package.nix {
        playpen = playpen.outPath;
      };
    in {
      # The setup-linked environment, with the package root of the linked checkout on
      # the path of its script. Enter it once, then use the commands of the README:
      #   nix develop
      devShells.${system}.default = treat.devShells.${system}.default.overrideAttrs (shell: {
        nativeBuildInputs = shell.nativeBuildInputs ++ [ pkgs.cargo-nextest ];
      });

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

      # The program of a remote CI runner: nix build .#shelter-runner
      packages = nixpkgs.lib.genAttrs runnerSystems (runnerSystem: {
        shelter-runner = runnerFor runnerSystem;
        # The app of the tests with microVMs, as SHELTER_TEST_APP.
        test-app = nixpkgs.legacyPackages.${runnerSystem}.writers.writeRustBin "test-app"
          { rustcArgs = [ "--edition=2024" ]; }
          (builtins.readFile ./nix/test-app.rs);
        # Databases and their usual clients, for the same tests, as SHELTER_TEST_DATABASES. The program `test-databases`
        # is an app that stores numbers in its own.
        test-databases =
          let
            pkgs = nixpkgs.legacyPackages.${runnerSystem};
            python = pkgs.python3.withPackages (packages: [ packages.psycopg2 ]);
            stores = pkgs.writeShellScriptBin "test-databases" ''
              export PATH=${nixpkgs.lib.makeBinPath [ python pkgs.postgresql pkgs.coreutils ]}
              exec python3 ${./nix/test-databases.py}
            '';
          in
          pkgs.buildEnv {
            name = "test-databases";
            paths = with pkgs; [ bash coreutils curl openssl postgresql redis stores ];
            pathsToLink = [ "/bin" ];
          };
      });

      # With the runner, the VMM and the guest image that belong together.
      nixosModules.shelter-runner = { lib, pkgs, ... }:
        let
          host = pkgs.stdenv.hostPlatform.system;
          guest = playpen.packages.${host};
        in {
          imports = [ ./nix/runner-module.nix ];
          services.shelter-runner = {
            package = lib.mkDefault (runnerFor host);
            vmm = lib.mkDefault "${guest.vmm}/bin/playpen-vmm";
            image = lib.mkDefault guest.image-nix;
          };
        };
      nixosModules.shelter-ssh-ca = import ./nix/ssh-ca-module.nix;

      # `pkgs` is that of the system that runs the effect.
      lib.effects.deployRs = args:
        import ./nix/deploy-rs-effect.nix { pkgs = args.pkgs or pkgs; } (builtins.removeAttrs args [ "pkgs" ]);
    };
}
