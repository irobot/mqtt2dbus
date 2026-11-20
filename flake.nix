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
    makeRustPackage = {enablePatchelf ? false}:
      pkgs.rustPlatform.buildRustPackage {
        inherit pname version;
        src = pkgs.lib.cleanSource ./.;
        meta.mainProgram = "mqtt2dbus";

        cargoLock = {
          lockFile = ./Cargo.lock;
        };

        rustc = toolchain;
        cargo = toolchain;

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

        buildInputs = with pkgs; [
          openssl
        ];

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
  in {
    packages.${system} = {
      default = defaultPackage;
      # For non-Nix Linux we need to patch the binary to use a standard interpreter
      genericLinux = genericLinuxPackage;
    };
    homeManagerModules.mqtt2dbus = {
      config,
      lib,
      ...
    }: {
      imports = [./modules/home.nix];
      config.services.mqtt2dbus.package = lib.mkDefault defaultPackage;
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
    checks.x86_64-linux.default = pkgs.rustPlatform.buildRustPackage {
      inherit pname version;
      src = pkgs.lib.cleanSource ./.;
      cargoLock = {lockFile = ./Cargo.lock;};
      rustc = toolchain;
      cargo = toolchain;

      buildInputs = with pkgs; [
        openssl
        pkg-config
      ];
      nativeBuildInputs = with pkgs; [
        toolchain
        pkg-config
      ];
      doCheck = true;
    };
  };
}
