{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    obelisk = {
      url = "github:obeli-sk/obelisk/v0.43.0-rc.22";
      inputs = {
        nixpkgs.follows = "nixpkgs";
        flake-utils.follows = "flake-utils";
      };
    };
    # Also the source of vendor/obelisknet-integrations, see scripts/update-integrations.sh.
    obelisknet-integrations = {
      url = "github:obeli-sk/obelisknet-integrations";
      inputs = {
        nixpkgs.follows = "nixpkgs";
        flake-utils.follows = "flake-utils";
        rust-overlay.follows = "rust-overlay";
      };
    };
  };
  outputs = { self, nixpkgs, flake-utils, rust-overlay, obelisk, obelisknet-integrations }:
    flake-utils.lib.eachSystem [ "x86_64-linux" ] (system:
      let
        pkgs = import nixpkgs { inherit system; overlays = [ (import rust-overlay) ]; };
        rustToolchain = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
        rustPlatform = pkgs.makeRustPlatform { cargo = rustToolchain; rustc = rustToolchain; };
        lightpanda = obelisknet-integrations.packages.${system}.lightpanda;
        browserRuntime = pkgs.closureInfo {
          rootPaths = [ lightpanda pkgs.glibc pkgs.stdenv.cc.cc.lib ];
        };
        local = rustPlatform.buildRustPackage {
          pname = "obelisknet-local";
          version = "0.1.0";
          src = pkgs.lib.cleanSource ./.;
          cargoLock.lockFile = ./Cargo.lock;
          cargoBuildFlags = [ "-p" "obelisknet-local" ];
          doCheck = false;
          # The SQL service bundles SQLite; nixpkgs' cargo hook would link the system library.
          preBuild = "export LIBSQLITE3_SYS_USE_PKG_CONFIG=0";
          # Reported by `obelisknet-local --version`.
          OBELISKNET_LOCAL_GIT_SHA = self.shortRev or self.dirtyShortRev or "";
          nativeBuildInputs = [ pkgs.makeWrapper ];
          postInstall = ''
            wrapProgram $out/bin/obelisknet-local \
              --set-default LIGHTPANDA ${lightpanda}/bin/lightpanda \
              --set-default OBELISKNET_BWRAP ${pkgs.bubblewrap}/bin/bwrap \
              --set-default OBELISKNET_BROWSER_CLOSURE ${browserRuntime}/store-paths \
              --set-default LIGHTPANDA_CA_CERT ${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt
          '';
        };
      in
      {
        packages = {
          inherit lightpanda;
          default = local;
        };
        devShells.default = pkgs.mkShell {
          packages = [ rustToolchain obelisk.packages.${system}.default lightpanda pkgs.just pkgs.curl ]
            # scripts/sync-branch-protection.sh
            ++ [ pkgs.gh pkgs.jq pkgs.yq-go ];
          LIGHTPANDA = "${lightpanda}/bin/lightpanda";
          OBELISKNET_BWRAP = "${pkgs.bubblewrap}/bin/bwrap";
          OBELISKNET_BROWSER_CLOSURE = "${browserRuntime}/store-paths";
          # `nix develop` never sets SSL_CERT_FILE from the shell's definition.
          LIGHTPANDA_CA_CERT = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
        };
      });
}
