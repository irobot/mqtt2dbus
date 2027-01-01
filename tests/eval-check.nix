# Standalone eval check for modules/home.nix — no flake or experimental
# features required.
#
# Evaluates the module against nixpkgs and home-manager sources pulled in as
# plain fetchTarball sources (no builtins.getFlake), supplies the
# home.stateVersion that home-manager's option set requires, configures a
# small example topic set, and forces the mqtt2dbus option tree plus the
# generated systemd ExecStart so type errors, false assertions, and
# serializer wiring errors surface as eval errors. The xdg.configFile
# source of the generated TOML config is forced too, so pkgs.formats.toml
# wiring errors surface at eval time.
#
# Callers must pass --impure: this file is imported by a relative path, which
# resolves to an absolute path outside the Nix store, and pure evaluation mode
# forbids access to such paths. The same applies to the ../modules/home.nix
# import below. Only local file reads are impure; nixpkgs and home-manager are
# fetched with fetchTarball hashes.
#
# The default sources use the revisions in flake.lock. Override
# nixpkgsSrc/home-managerSrc with any expression evaluating to a nixpkgs /
# home-manager source (e.g. a local checkout path) to evaluate against
# something else — tests/negative-cases.sh wires this up to the
# MQTT2DBUS_NIXPKGS / MQTT2DBUS_HOME_MANAGER environment variables.
#
# Positive run (expect the merged topic/mqtt attrsets and an ExecStart):
#   nix eval --impure --expr '(import ./tests/eval-check.nix) { }'
#
# Negative run (expect rejection; used by tests/negative-cases.sh):
#   nix eval --impure --expr '(import ./tests/eval-check.nix) {
#     expectFailure = true;
#     extraModules = [ { config.services.mqtt2dbus.topics = [ { match = "a"; body = "b"; } ]; } ];
#   }'
#
# expectFailure output contract: evaluation errors propagate to stderr with
# their full text and nix exits non-zero (rejection); on success nix exits 0
# and prints the forced result. tests/negative-cases.sh interprets the exit
# code and matches the expected rejection reason against the error text.
{
  # nixpkgs source; defaults to the revision recorded in flake.lock.
  nixpkgsSrc ?
    fetchTarball {
      url = "https://github.com/NixOS/nixpkgs/archive/7fd4004d0511991fff3a0524856a9be09e28c5f0.tar.gz";
      sha256 = "i5qk1kLiit98rRbh1AXmWBNT9QXC/y4l5Wk/u5EdpDQ=";
    },
  # home-manager source; defaults to the revision recorded in flake.lock.
  home-managerSrc ?
    fetchTarball {
      url = "https://github.com/nix-community/home-manager/archive/095fef2f265c3c0da4fe315efba8f8a04495ab34.tar.gz";
      sha256 = "X6xa6sGA7RnJQuZGbFMC+K+KToWAlBDCCjJXfTwEPsw=";
    },
  system ? builtins.currentSystem,
  extraModules ? [],
  expectFailure ? false,
  # When true the fixture sets `package` to pkgs.hello; when false the
  # option keeps its null default, exercising the backendPackages-selection
  # assertion (tests/negative-cases.sh passes packageSet = false for that
  # case).
  packageSet ? true,
  # When true the fixture leaves mqtt, settings, and topics all empty, so
  # the generated config is empty: no xdg.configFile entry and no second
  # --config-file flag (tests/negative-cases.sh exercises this bare case).
  emptyGenerated ? false,
  # "toml", "json", or "txt" sets services.mqtt2dbus.configFile to the
  # matching fixture under ./fixtures (paths relative to this file); null
  # (the default) leaves the option at its null default.
  configFile ? null,
}: let
  pkgs = import nixpkgsSrc {inherit system;};
  lib = pkgs.lib;

  configFileValue =
    if configFile == "toml"
    then ./fixtures/empty.toml
    else if configFile == "json"
    then ./fixtures/empty.json
    else if configFile == "txt"
    then ./fixtures/empty.txt
    else if configFile == null
    then null
    else
      throw "mqtt2dbus: eval-check configFile must be \"toml\", \"json\", \"txt\", or null";
  home-manager = import home-managerSrc {inherit pkgs;};

  config =
    (home-manager.lib.homeManagerConfiguration {
      inherit pkgs;
      modules =
        [../modules/home.nix]
        ++ extraModules
        ++ [
          {
            # home-manager's option set requires home.stateVersion; any
            # YY.MM string is accepted — use the one matching your
            # home-manager release.
            config.home.stateVersion = "26.05";
            config.home.username = "mqtt2dbus-test";
            config.home.homeDirectory = "/home/mqtt2dbus-test";

            config.services.mqtt2dbus = {
              # `package` is a stand-in so `enable` can be exercised without
              # the flake's rust toolchain. packageSet = false leaves it
              # null so the backendPackages-selection assertion is reachable.
              enable = true;
              package = if packageSet then pkgs.hello else null;
              configFile = configFileValue;
              mqtt = if emptyGenerated then {} else { host = "localhost"; };
              settings = if emptyGenerated then {} else { site = "home"; };
              topics = if emptyGenerated then [] else [
                {
                  match = "frigate/events";
                  title = "Motion on {{ after.camera }}";
                  body = "Detected {{ data.detections | length }} object(s)";
                  eventKey = "after.id";
                  renotifyOn = ["after.id"];
                  ignore = { "after.data.person" = ["me"]; };
                  actions = [
                    {
                      label = "Watch";
                      navigate = "https://example.com/watch";
                    }
                    {
                      label = "Snapshot";
                      exec = {
                        command = "notify-send";
                        args = ["mqtt2dbus"];
                      };
                    }
                    {
                      label = "Unlock front door";
                      publish = {
                        topic = "home/door/lock/set";
                        payload = "{{ after.camera }}:unlock";
                      };
                    }
                  ];
                }
              ];
            };
          }
        ];
    }).config;

  failedAssertions = builtins.filter (a: !a.assertion) config.assertions;

  # Forcing `forced` surfaces: option type errors (missing required fields,
  # bad enums, unknown attributes), false assertions (top-level and inside
  # submodules), serializer/wiring errors reachable from ExecStart, and
  # pkgs.formats.toml wiring reachable by forcing the xdg.configFile
  # source (generation itself happens when the generated file is built).
  forced =
    if failedAssertions != []
    then
      throw (
        "mqtt2dbus: failed assertions:\n"
        + builtins.concatStringsSep "\n" (map (a: "- " + a.message) failedAssertions)
      )
    else let
      # ExecStart is a list of command strings in the evaluated config;
      # normalize to the single command string before string operations.
      execStart =
        let
          raw = config.systemd.user.services.mqtt2dbus.Service.ExecStart;
        in
        if builtins.isList raw then builtins.head raw else raw;
      # Split on the flag: element 0 is the binary, the rest are the
      # --config-file arguments in order.
      configFileFlags = lib.splitString "--config-file " execStart;
      # The generated config is present whenever the fixture has any
      # mqtt, settings, or topics content (the non-bare fixture does).
      generatedPresent = !emptyGenerated;
      expectedFlags =
        (if configFile != null then 1 else 0)
        + (if generatedPresent then 1 else 0);
      stableGeneratedPath =
        "${config.xdg.configHome}/mqtt2dbus/generated-config.toml";
      # Forcing the source path exercises the pkgs.formats.toml wiring;
      # generation itself happens when the generated file is built.
      generatedSource =
        if generatedPresent
        then config.xdg.configFile."mqtt2dbus/generated-config.toml".source
        else null;
      generatedFilePresent =
        builtins.hasAttr "mqtt2dbus/generated-config.toml" config.xdg.configFile;
      extensionPreserved =
        if configFile == "toml" then lib.hasInfix ".toml" execStart
        else if configFile == "json" then lib.hasInfix ".json" execStart
        else true;
    in
      # When configFile is set, the first --config-file argument must be a
      # Nix store path (the materialized copy, loaded before the generated
      # config), not the raw fixture path, and its extension must survive.
      # The last argument, when a generated config exists, must be the
      # stable, quoted generated-config.toml path under the XDG config
      # home (a symlink into the store), never a store path itself.
      if builtins.length configFileFlags - 1 != expectedFlags
      then throw "mqtt2dbus: expected ${toString expectedFlags} --config-file flag(s) in ExecStart, got: ${execStart}"
      else if configFile != null && !(builtins.length configFileFlags > 1 && lib.hasPrefix "/nix/store/" (builtins.elemAt configFileFlags 1))
      then throw "mqtt2dbus: first --config-file argument is not a Nix store path: ${execStart}"
      else if configFile != null && lib.hasInfix "fixtures/empty" execStart
      then throw "mqtt2dbus: ExecStart leaks the raw configFile path instead of a store path: ${execStart}"
      else if !extensionPreserved
      then throw "mqtt2dbus: ExecStart configFile path does not preserve the .${configFile} extension: ${execStart}"
      else if generatedPresent && !(builtins.length configFileFlags > 1 && builtins.elemAt configFileFlags (builtins.length configFileFlags - 1) == "\"${stableGeneratedPath}\"")
      then throw "mqtt2dbus: last --config-file argument is not the stable generated TOML path: ${execStart}"
      else if generatedPresent && !lib.hasPrefix "/nix/store/" (toString generatedSource)
      then throw "mqtt2dbus: generated config source is not a Nix store path: ${toString generatedSource}"
      else if generatedPresent != generatedFilePresent
      then throw "mqtt2dbus: xdg.configFile generated-config.toml presence does not match generated config presence"
      else {
        topics = config.services.mqtt2dbus.topics;
        mqtt = config.services.mqtt2dbus.mqtt;
        inherit execStart generatedSource;
      };

in
  # In expectFailure mode `forced` is evaluated unguarded: the eval error
  # reaches stderr with its full text so callers can attribute the rejection
  # to a specific assertion or type check. builtins.tryEval discards the
  # thrown payload and cannot carry it, so it is not used here. deepSeq
  # surfaces option type errors that only trigger when option values are
  # demanded; success evaluates to `true` (exit 0).
  if expectFailure
  then builtins.deepSeq forced true
  else forced
