{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    obelisk = {
      url = "github:obeli-sk/obelisk/v0.43.0";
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
    flake-utils.lib.eachSystem [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" ] (system:
      let
        pkgs = import nixpkgs { inherit system; overlays = [ (import rust-overlay) ]; };
        rustToolchain = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
        rustPlatform = pkgs.makeRustPlatform { cargo = rustToolchain; rustc = rustToolchain; };
        inherit (pkgs.stdenv.hostPlatform) isLinux;
        lightpanda = obelisknet-integrations.packages.${system}.lightpanda;
        # On Apple silicon, the release's Linux-built cross binary, which references no store
        # paths: substituted from Cachix instead of building obelisk from source. Without the
        # cache entry this needs an x86_64-linux builder.
        obeliskPkg =
          if system == "aarch64-darwin"
          then obelisk.packages.x86_64-linux.obeliskCross-aarch64-apple-darwin
          else obelisk.packages.${system}.default;
        browserRuntime = pkgs.closureInfo {
          rootPaths = [ lightpanda pkgs.glibc pkgs.stdenv.cc.cc.lib ];
        };
        caBundle = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
        # Linux sandboxes Lightpanda with Bubblewrap; macOS with its own sandbox-exec.
        browserEnv = {
          LIGHTPANDA = "${lightpanda}/bin/lightpanda";
          LIGHTPANDA_CA_CERT = caBundle;
        } // pkgs.lib.optionalAttrs isLinux {
          OBELISKNET_LOCAL_BWRAP = "${pkgs.bubblewrap}/bin/bwrap";
          OBELISKNET_LOCAL_BROWSER_CLOSURE = "${browserRuntime}/store-paths";
        };
        local = rustPlatform.buildRustPackage {
          pname = "obelisknet-local";
          version = "0.1.0";
          src = pkgs.lib.cleanSource ./.;
          cargoLock.lockFile = ./Cargo.lock;
          cargoBuildFlags = [ "-p" "obelisknet-local" ];
          doCheck = false;
          # SQLite and AWS-LC (rustls) are bundled; nixpkgs' cargo hook would link system libraries.
          preBuild = "export LIBSQLITE3_SYS_USE_PKG_CONFIG=0 AWS_LC_SYS_USE_SYSTEM=0";
          # Reported by `obelisknet-local --version`.
          OBELISKNET_LOCAL_GIT_SHA = self.shortRev or self.dirtyShortRev or "";
          nativeBuildInputs = [ pkgs.makeWrapper ];
          postInstall = "wrapProgram $out/bin/obelisknet-local "
            + pkgs.lib.concatStringsSep " "
              (pkgs.lib.mapAttrsToList (name: value: "--set-default ${name} ${value}") browserEnv);
        };
      in
      {
        packages = {
          inherit lightpanda;
          default = local;
        };
        # `nix develop` never sets SSL_CERT_FILE from the shell's definition, so the browser gets
        # LIGHTPANDA_CA_CERT.
        devShells.default = pkgs.mkShell ({
          packages = [ rustToolchain obeliskPkg lightpanda pkgs.just pkgs.curl ]
            # scripts/sync-branch-protection.sh
            ++ [ pkgs.gh pkgs.jq pkgs.yq-go ];
        } // browserEnv);
      });
}
