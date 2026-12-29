{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay.url = "github:oxalica/rust-overlay";
    home-manager = {
      url = "github:nix-community/home-manager";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };
  outputs =
    {
      nixpkgs,
      rust-overlay,
      ...
    }:
    let
      cargoToml = fromTOML (builtins.readFile ./Cargo.toml);
      pname = cargoToml.package.name;
      version = cargoToml.package.version;

      # Systems this flake builds for. x86_64-linux is the tested/verified
      # system; the aarch64-linux wiring is present but untested.
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];

      mkPkgs =
        system:
        import nixpkgs {
          inherit system;
          overlays = [ rust-overlay.overlays.default ];
        };

      # System-standard dynamic linker path for the genericLinux (non-Nix)
      # build, per architecture.
      interpreterFor =
        pkgs:
        if pkgs.stdenv.hostPlatform.system == "x86_64-linux" then
          "/lib64/ld-linux-x86-64.so.2"
        else if pkgs.stdenv.hostPlatform.system == "aarch64-linux" then
          "/lib/ld-linux-aarch64.so.1"
        else
          throw "genericLinux interpreter not defined for ${pkgs.stdenv.hostPlatform.system}";

      # makeRustPackage builds the daemon for the system of the given `pkgs`
      # (a nixpkgs instance with the rust-overlay applied); callers are
      # responsible for supplying the per-system instance.
      makeRustPackage =
        {
          pkgs,
          enablePatchelf ? false,
          tlsBackend ? "rustls",
          doCheck ? false,
        }:
        let
          toolchain = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
          interpreter = interpreterFor pkgs;
        in
        pkgs.rustPlatform.buildRustPackage {
          inherit pname version doCheck;
          # The nixpkgs cargo setup hook sets AWS_LC_SYS_USE_SYSTEM=1,
          # requiring a system AWS-LC. Disable that hook so aws-lc-sys
          # builds from source.
          dontCargoUseSystemLibs = true;
          src = pkgs.lib.cleanSource ./.;
          meta.mainProgram = "mqtt2dbus";

          cargoLock = {
            lockFile = ./Cargo.lock;
          };

          rustc = toolchain;
          cargo = toolchain;

          # The rustls backend needs no OpenSSL or system TLS library, so it
          # uses the crate's default features. The native-tls TLS backend
          # links OpenSSL and must opt out of those defaults.
          cargoBuildFlags = pkgs.lib.optionals (tlsBackend == "native-tls") [
            "--no-default-features"
            "--features"
            "native-tls"
          ];

          nativeBuildInputs =
            with pkgs;
            [
              toolchain
              pkg-config
            ]
            # Nix-built binaries embed the dynamic linker (the "interpreter")
            # by absolute path under /nix/store, which does not exist on
            # non-Nix systems, so the kernel cannot execute the binary there.
            # When enablePatchelf is set, patchelf rewrites the interpreter
            # to the system-standard path for this architecture (see
            # interpreterFor above).
            ++ pkgs.lib.optionals enablePatchelf [ pkgs.patchelf ];

          buildInputs = with pkgs; pkgs.lib.optionals (tlsBackend == "native-tls") [ openssl ];

          postFixup = pkgs.lib.optionalString enablePatchelf ''
            patchelf --set-interpreter ${interpreter} $out/bin/mqtt2dbus
          '';

          meta = {
            description = "MQTT to D-Bus bridge";
            license = pkgs.lib.licenses.mit;
          };
        };

      # mkDevShell builds a `cargo` wrapper that forces
      # `--no-default-features --features native-tls` for compile-invoking
      # subcommands (Cargo has no feature-selection environment variable);
      # other subcommands pass through. The wrapper is defined unconditionally
      # but only added to PATH for the native-tls shell, which also adds
      # OpenSSL/pkg-config. Like makeRustPackage, it takes the per-system
      # `pkgs` instance from the caller.
      mkDevShell =
        {
          pkgs,
          tlsBackend ? "rustls",
        }:
        let
          toolchain = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
          isNativeTls = tlsBackend == "native-tls";
          cargoNativeTls = pkgs.writeShellScriptBin "cargo" ''
            case "''${1-}" in
              build|run|check|test|clippy|bench|doc)
                exec ${toolchain}/bin/cargo "$1" --no-default-features --features native-tls "''${@:2}"
                ;;
              *)
                exec ${toolchain}/bin/cargo "$@"
              esac
          '';
        in
        pkgs.mkShell {
          packages = with pkgs; [
            toolchain
            cargo-expand
          ];
          buildInputs = pkgs.lib.optionals (tlsBackend == "native-tls") [
            pkgs.openssl
            pkgs.pkg-config
          ];
          env.RUST_LOG = "debug";
          shellHook =
            pkgs.lib.optionalString isNativeTls ''
              export PATH="${cargoNativeTls}/bin:$PATH"
            ''
            + ''
              echo "> mqtt2dbus dev shell (${tlsBackend} TLS backend) <"
            '';
        };

      packagesFor =
        system:
        let
          pkgs = mkPkgs system;
          defaultPackage = makeRustPackage { inherit pkgs; };
          genericLinuxPackage = makeRustPackage {
            inherit pkgs;
            enablePatchelf = true;
          };
          nativeTlsPackage = makeRustPackage {
            inherit pkgs;
            tlsBackend = "native-tls";
          };
        in
        {
          default = defaultPackage;
          # Non-Nix Linux build: the same package with the interpreter patched (see above).
          genericLinux = genericLinuxPackage;
          # native-tls package: OpenSSL TLS; mTLS identities are PKCS12
          # files (rustls uses PEM cert/key).
          nativeTls = nativeTlsPackage;
          # `rustls` and `genericLinuxRustls` are aliases of `default`
          # and `genericLinux` (both rustls).
          rustls = defaultPackage;
          genericLinuxRustls = genericLinuxPackage;
        };

      devShellsFor =
        system:
        let
          pkgs = mkPkgs system;
        in
        {
          default = mkDevShell { inherit pkgs; };
          nativeTls = mkDevShell {
            inherit pkgs;
            tlsBackend = "native-tls";
          };
        };

      # Same packages as above, but with tests enabled.
      checksFor =
        system:
        let
          pkgs = mkPkgs system;
        in
        {
          default = makeRustPackage {
            inherit pkgs;
            doCheck = true;
          };
          nativeTls = makeRustPackage {
            inherit pkgs;
            tlsBackend = "native-tls";
            doCheck = true;
          };
        };

      # Default backendPackages for the Home Manager module, built from the
      # Home Manager evaluation's own `pkgs` (extended with the rust-overlay
      # so the rust-bin toolchain is available). Building here, rather than
      # reusing a per-system package built above, means an aarch64 Home
      # Manager user gets packages for their own system, not x86_64-linux.
      backendPackagesFor =
        pkgs:
        let
          pkgsWithRust = pkgs.extend rust-overlay.overlays.default;
        in
        {
          native-tls = makeRustPackage {
            pkgs = pkgsWithRust;
            tlsBackend = "native-tls";
          };
          rustls = makeRustPackage { pkgs = pkgsWithRust; };
        };
    in
    {
      # genAttrs over the explicit `systems` list: nixpkgs.lib has no
      # eachSystem at the locked nixpkgs rev. Each builder takes the
      # system name as its single argument.
      packages = nixpkgs.lib.genAttrs systems packagesFor;
      devShells = nixpkgs.lib.genAttrs systems devShellsFor;
      checks = nixpkgs.lib.genAttrs systems checksFor;
      formatter = nixpkgs.lib.genAttrs systems (system: (mkPkgs system).nixfmt);
      homeManagerModules.mqtt2dbus =
        {
          lib,
          pkgs,
          ...
        }:
        {
          imports = [ ./modules/home.nix ];
          # Default backendPackages: the two non-patchelf TLS packages, built
          # from this Home Manager evaluation's own `pkgs` (see
          # backendPackagesFor above); mkDefault lets a user override this.
          config.services.mqtt2dbus.backendPackages = lib.mkDefault (backendPackagesFor pkgs);
        };
    };
}
