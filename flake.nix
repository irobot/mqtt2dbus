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
        # The nixpkgs cargo setup hook exports AWS_LC_SYS_USE_SYSTEM=1, which
        # fails when no system AWS-LC is present; this builds aws-lc-sys from
        # source instead.
        dontCargoUseSystemLibs = true;
        src = pkgs.lib.cleanSource ./.;
        meta.mainProgram = "mqtt2dbus";

        cargoLock = {
          lockFile = ./Cargo.lock;
        };

        rustc = toolchain;
        cargo = toolchain;

        # The default rustls backend is pure-Rust TLS with no system
        # dependencies, so it needs no feature flags; the native-tls
        # backend links against openssl and must opt out of the defaults.
        cargoBuildFlags = pkgs.lib.optionals (tlsBackend == "native-tls") [
          "--no-default-features"
          "--features"
          "native-tls"
        ];

        nativeBuildInputs = with pkgs;
          [
            toolchain
            pkg-config
            # openssl
          ]
          # needed to patch the resulting binaries so they can run on other machines.
          # Otherwise, the produced binaries refer to the "interpreter" (dynamic linker)
          # by absolute path somewhere in /nix/store and as such will crash on other machines.
          # ```bash
          # patchelf --set-interpreter /lib64/ld-linux-x86-64.so.2 my_binary
          # ```
          ++ pkgs.lib.optionals enablePatchelf [pkgs.patchelf];

        buildInputs = with pkgs;
          pkgs.lib.optionals (tlsBackend == "native-tls") [openssl];

        postFixup = pkgs.lib.optionalString enablePatchelf ''
          patchelf --set-interpreter /lib64/ld-linux-x86-64.so.2 $out/bin/mqtt2dbus
        '';

        meta = {
          description = "MQTT to D-Bus bridge";
          license = pkgs.lib.licenses.mit;
          # homepage = ...;
        };
      };
  in let
    # The default backend is rustls (pure-Rust TLS, no OpenSSL dependency);
    # the native-tls variant remains available for PKCS12-based setups.
    defaultPackage = makeRustPackage {};
    genericLinuxPackage = makeRustPackage {enablePatchelf = true;};
    nativeTlsPackage = makeRustPackage {tlsBackend = "native-tls";};

    # Dev shell for a given TLS backend. The default shell (rustls) needs
    # no wrapper: the crate's default features are rustls, and the
    # OpenSSL dependencies are not needed. The native-tls shell wraps
    # `cargo` so compile-invoking subcommands force the native-tls feature
    # set, because Cargo has no environment variable for feature selection;
    # other subcommands (e.g. `cargo fmt`) pass through unchanged, and the
    # OpenSSL dependencies for linking are provided alongside the wrapper.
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
      # For non-Nix Linux we need to patch the binary to use a standard interpreter
      genericLinux = genericLinuxPackage;
      # OpenSSL-based variant for setups that require a PKCS12 identity file
      nativeTls = nativeTlsPackage;
      # The default builds are rustls; kept as aliases for the historical names
      rustls = defaultPackage;
      genericLinuxRustls = genericLinuxPackage;
    };
    homeManagerModules.mqtt2dbus = {lib, ...}: {
      imports = [./modules/home.nix];
      config.services.mqtt2dbus.backendPackages = lib.mkDefault {
        native-tls = nativeTlsPackage;
        rustls = defaultPackage;
      };
    };
    devShells.${system} = {
      default = mkDevShell {};
      nativeTls = mkDevShell {tlsBackend = "native-tls";};
    };
    checks.x86_64-linux.default = defaultPackage // {doCheck = true;};
    checks.x86_64-linux.nativeTls = nativeTlsPackage // {doCheck = true;};
  };
}
