{
  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/nixos-unstable";
    flake-parts.url = "github:hercules-ci/flake-parts";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    inputs@{
      flake-parts,
      nixpkgs,
      rust-overlay,
      ...
    }:
    flake-parts.lib.mkFlake { inherit inputs; } {
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];

      perSystem =
        { system, ... }:
        let
          pkgs = import nixpkgs {
            inherit system;
            overlays = [ (import rust-overlay) ];
          };
        in
        {
          packages.default = pkgs.rustPlatform.buildRustPackage {
            pname = "flake-env";
            # Flake inputs are pinned by revision, so the revision is the
            # version. Tagging would add a second name for the same thing.
            version = inputs.self.shortRev or "dirty";
            FLAKE_ENV_VERSION = inputs.self.shortRev or "dirty";
            src = pkgs.lib.cleanSourceWith {
              src = ./.;
              filter =
                path: _type:
                !(builtins.elem (baseNameOf path) [
                  "target"
                  ".direnv"
                  "result"
                ]);
            };
            cargoLock.lockFile = ./Cargo.lock;

            # The direnvrc calls the binary by absolute path: the config runs a
            # strict shell that rebuilds PATH from the login profile.
            postInstall = ''
              mkdir -p $out/share/flake-env
              cat > $out/share/flake-env/direnvrc <<EOF
              use_flake() {
                local script
                script=\$(${placeholder "out"}/bin/flake-env "\$@") || return 1
                eval "\$script"
              }
              EOF
            '';
          };

          devShells.default = pkgs.mkShell {
            packages = with pkgs; [
              (rust-bin.fromRustupToolchainFile ./rust-toolchain.toml)
              bash
              coreutils
              direnv
              git
              hyperfine
              jq
              just
              pinact
              shellcheck
              zizmor
            ];
          };
        };
    };
}
