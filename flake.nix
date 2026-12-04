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
      tlsBackend ? "native-tls",
      doCheck ? false,
    }:
      pkgs.rustPlatform.buildRustPackage {
        inherit pname version doCheck;
        src = pkgs.lib.cleanSource ./.;
        meta.mainProgram = "mqtt2dbus";

        cargoLock = {
          lockFile = ./Cargo.lock;
        };

        rustc = toolchain;
        cargo = toolchain;

        # The rustls variant is pure-Rust TLS with no system dependencies; the
        # default native-tls variant links against openssl.
        cargoBuildFlags = pkgs.lib.optionals (tlsBackend == "rustls") [
          "--no-default-features"
          "--features"
          "rustls"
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
    defaultPackage = makeRustPackage {};
    genericLinuxPackage = makeRustPackage {enablePatchelf = true;};
    rustlsPackage = makeRustPackage {tlsBackend = "rustls";};
    genericLinuxRustlsPackage = makeRustPackage {
      enablePatchelf = true;
      tlsBackend = "rustls";
    };
  in {
    packages.${system} = {
      default = defaultPackage;
      # For non-Nix Linux we need to patch the binary to use a standard interpreter
      genericLinux = genericLinuxPackage;
      # Pure-Rust TLS variants: no openssl dependency, portable without patchelf
      rustls = rustlsPackage;
      genericLinuxRustls = genericLinuxRustlsPackage;
    };
    homeManagerModules.mqtt2dbus = {lib, ...}: {
      imports = [./modules/home.nix];
      config.services.mqtt2dbus.backendPackages = lib.mkDefault {
        native-tls = defaultPackage;
        rustls = rustlsPackage;
      };
    };
    devShells.${system}.default = pkgs.mkShell {
      packages = with pkgs; [
        toolchain
        cargo-expand
        openssl
      ];
      buildInputs = with pkgs; [
        pkg-config
      ];
      env.RUST_LOG = builtins.concatStringsSep "," [
        "debug"
      ];
      shellHook = ''
        echo "> mqtt2dbus dev shell <"
      '';
    };
    checks.x86_64-linux.default = makeRustPackage {} // {doCheck = true;};
    checks.x86_64-linux.rustls = rustlsPackage // {doCheck = true;};
  };
}
