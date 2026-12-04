{
  description = "Pinned rustc and OpenSSL for native-tls builds";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    # mbx (mr boxington) shares compiler outputs across checkouts. Its cargo
    # wrapper goes first on PATH below, so plain `cargo` builds through it.
    mbx = {
      # Pinned to mbx 2.0.0. The CI benchmark uses the same release through
      # jdx/mr-boxington-action's `version` input, so a cache format change
      # lands in both places together.
      url = "github:jdx/mr-boxington/v2.0.0";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      nixpkgs,
      rust-overlay,
      mbx,
      ...
    }:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs {
        inherit system;
        overlays = [ rust-overlay.overlays.default ];
      };
      rustToolchain = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
      mbxPackage = mbx.packages.${system}.mbx;
      # Pinned nightly (rust-toolchain.toml): `[profile.release] rustflags`
      # (unwind tables off) and `.cargo/config.toml`'s in-tree std both need a
      # nightly toolchain with `rust-src`.
      runtimeLibs = pkgs.lib.makeLibraryPath [
        # mbx 2.0 links aws-lc's unversioned libcrypto.so, and the OpenSSL
        # below also ships an unversioned libcrypto.so. aws-lc must come
        # first, or the loader hands mbx OpenSSL's library and it aborts with
        # a missing EVP_aead symbol. openssl-sys binaries ask for the
        # versioned SONAME and still load OpenSSL.
        pkgs.aws-lc
        pkgs.openssl
        pkgs.stdenv.cc.cc
      ];
      # cargo test binaries are unwrapped, so libssl and libstdc++ must be
      # on the loader path at runtime. Prepend so the NixOS session path
      # (gcc, GL) stays behind this shell.
      # mise rust=1 shims must not shadow the overlay toolchain.
      # Build outputs are mbx's: it keeps a managed target directory per
      # checkout under /mnt/ssd/mbx and a `target` symlink here, collected
      # under a disk budget, and 2.0 also sweeps unused build units from every
      # target it builds into. Do not set CARGO_TARGET_DIR; that turns managed
      # targets off. mbx's cargo wrapper must come before the nix toolchain's
      # cargo so plain `cargo` builds through the shared cache.
      shellHook = ''
        export LD_LIBRARY_PATH="${runtimeLibs}''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
        export MISE_DISABLE_TOOLS="rust''${MISE_DISABLE_TOOLS:+,$MISE_DISABLE_TOOLS}"
        export PATH="${mbxPackage}/libexec/mbx:$PATH"
      '';
    in
    {
      devShells.${system} = {
        default = pkgs.mkShell {
          strictDeps = true;
          nativeBuildInputs = [
            rustToolchain
            mbxPackage
            pkgs.pkg-config
            pkgs.nodejs_24
            pkgs.valgrind
            (pkgs.python3.withPackages (ps: [ ps.mako ]))
          ];
          buildInputs = [
            pkgs.openssl
          ];
          env = {
            OPENSSL_NO_VENDOR = "1";
          };
          inherit shellHook;
        };
      };
    };
}
