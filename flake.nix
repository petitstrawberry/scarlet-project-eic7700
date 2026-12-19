{
  description = "Scarlet on ESWIN EIC7700 boards";

  nixConfig = {
    extra-substituters = [ "https://scarlet-rust-toolchain.cachix.org" ];
    extra-trusted-public-keys = [
      "scarlet-rust-toolchain.cachix.org-1:p+coBExi0nNTIvWF/oM9H9/1/GhwFtqGZ2Vs+4pYl6o="
    ];
  };

  inputs = {
    # The Scarlet revision the kernel and userspace come from; it must match
    # the revision the projects and drivers pin. The SDK, toolchain and
    # package set are Scarlet's own, so its cached builds are reused.
    scarlet.url = "github:petitstrawberry/Scarlet/876f6cc2b93b0f94094216a56ff108430679bcc4";
    nixpkgs.follows = "scarlet/nixpkgs";
    scarlet-rust-toolchain.follows = "scarlet/scarlet-rust-toolchain";
    scarlet-sdk.follows = "scarlet/scarlet-sdk";
  };

  outputs =
    {
      nixpkgs,
      scarlet,
      scarlet-rust-toolchain,
      scarlet-sdk,
      ...
    }:
    let
      forAllSystems =
        f:
        nixpkgs.lib.genAttrs [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" ] (
          system: f system (import nixpkgs { inherit system; })
        );
    in
    {
      packages = forAllSystems (
        system: pkgs:
        import ./nix/packages.nix {
          inherit pkgs scarlet scarlet-sdk;
          rustNix = scarlet-rust-toolchain;
        }
      );

      devShells = forAllSystems (
        system: pkgs:
        let
          toolchain = scarlet-rust-toolchain.packages.${system}.scarlet-rust-toolchain;
        in
        {
          default = pkgs.mkShell {
            packages = [
              scarlet-sdk.packages.${system}.cargo-scarlet
              scarlet-sdk.packages.${system}.cargo-scarlet-plugin-limine
              pkgs.dtc
              pkgs.e2fsprogs
              pkgs.mtools
              pkgs.minicom
            ];
            shellHook = ''
              export PATH="${toolchain}/bin:$PATH"
              export SCARLET_RUST_ACTIVE_BIN="${toolchain}/bin"
              export SCARLET_RUST_TOOLCHAIN="${toolchain}"
              export CARGO_NET_GIT_FETCH_WITH_CLI=true
            '';
          };
        }
      );
    };
}
