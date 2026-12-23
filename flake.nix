{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay.url = "github:oxalica/rust-overlay";
    home-manager = {
      url = "github:nix-community/home-manager";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };
  outputs = {
    nixpkgs,
    rust-overlay,
    ...
  }: let
    pname = "mqtt2dbus";
    version = "0.1.0";
    # This flake targets x86_64-linux only.
    system = "x86_64-linux";
    pkgs = import nixpkgs {
      inherit system;
      overlays = [rust-overlay.overlays.default];
    };
    toolchain = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
    makeRustPackage = {
      enablePatchelf ? false,
      tlsBackend ? "rustls",
      doCheck ? false,
    }:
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

        nativeBuildInputs = with pkgs;
          [
            toolchain
            pkg-config
          ]
          # Nix-built binaries embed the dynamic linker (the "interpreter")
          # by absolute path under /nix/store, which does not exist on
          # non-Nix systems, so the kernel cannot execute the binary there.
          # When enablePatchelf is set, patchelf rewrites the interpreter
          # to the system-standard /lib64/ld-linux-x86-64.so.2.
          ++ pkgs.lib.optionals enablePatchelf [pkgs.patchelf];

        buildInputs = with pkgs;
          pkgs.lib.optionals (tlsBackend == "native-tls") [openssl];

        postFixup = pkgs.lib.optionalString enablePatchelf ''
          patchelf --set-interpreter /lib64/ld-linux-x86-64.so.2 $out/bin/mqtt2dbus
        '';

        meta = {
          description = "MQTT to D-Bus bridge";
          license = pkgs.lib.licenses.mit;
        };
      };
  in let
    defaultPackage = makeRustPackage {};
    genericLinuxPackage = makeRustPackage {enablePatchelf = true;};
    nativeTlsPackage = makeRustPackage {tlsBackend = "native-tls";};

    # mkDevShell builds a `cargo` wrapper that forces
    # `--no-default-features --features native-tls` for compile-invoking
    # subcommands (Cargo has no feature-selection environment variable);
    # other subcommands pass through. The wrapper is defined unconditionally
    # but only added to PATH for the native-tls shell, which also adds
    # OpenSSL/pkg-config.
    mkDevShell = {tlsBackend ? "rustls"}: let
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
        packages = with pkgs; [toolchain cargo-expand];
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
  in {
    packages.${system} = {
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
    homeManagerModules.mqtt2dbus = {lib, ...}: {
      imports = [./modules/home.nix];
      # Default backendPackages: the two non-patchelf TLS packages;
      # mkDefault lets a user override this.
      config.services.mqtt2dbus.backendPackages = lib.mkDefault {
        native-tls = nativeTlsPackage;
        rustls = defaultPackage;
      };
    };
    devShells.${system} = {
      default = mkDevShell {};
      nativeTls = mkDevShell {tlsBackend = "native-tls";};
    };
    # Same packages as above, but with tests enabled.
    checks.x86_64-linux.default = defaultPackage // {doCheck = true;};
    checks.x86_64-linux.nativeTls = nativeTlsPackage // {doCheck = true;};
  };
}
