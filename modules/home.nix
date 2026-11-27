{
  config,
  lib,
  pkgs,
  ...
}: let
  cfg = config.services.mqtt2dbus;
in {
  options.services.mqtt2dbus = {
    enable = lib.mkEnableOption "mqtt2dbus";

    package = lib.mkOption {
      type = lib.types.package;
      description = "The mqtt2dbus package.";
    };

    configFile = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default = null;
      description = "Path to mqtt2dbus config file.";
    };

    mqttHost = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "MQTT broker host (overrides config file).";
    };

    mqttPort = lib.mkOption {
      type = lib.types.nullOr lib.types.ints.u16;
      default = null;
      description = "MQTT broker port (overrides config file).";
    };

    mqttUsername = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "MQTT username (overrides config file).";
    };

    mqttPassword = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "MQTT password (overrides config file; mutually exclusive with mqttPasswordFile).";
    };

    mqttPasswordFile = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default = null;
      description = "Path to a file containing the MQTT password (overrides config file; mutually exclusive with mqttPassword).";
    };

    settings = lib.mkOption {
      type = lib.types.json;
      default = {};
      description = "Extra settings merged into the template `settings` global (overrides config.toml `[settings]` on key collision). Supports strings, numbers, booleans, lists, and nested attrsets.";
    };
  };

  config = lib.mkIf cfg.enable (
    lib.mkAssert (!(cfg.mqttPassword != null && cfg.mqttPasswordFile != null))
      "mqtt2dbus: mqttPassword and mqttPasswordFile are mutually exclusive"
      {
        systemd.user.services.mqtt2dbus = {
          Unit.Description = "Relay notification messages from MQTT to D-Bus";
          Service.Type = "simple";
          Service.ExecStart = lib.getExe cfg.package + lib.optionalString (cfg.configFile != null) " --config-file ${cfg.configFile}"
            + lib.optionalString (cfg.mqttHost != null) " --mqtt-host ${cfg.mqttHost}"
            + lib.optionalString (cfg.mqttPort != null) " --mqtt-port ${toString cfg.mqttPort}"
            + lib.optionalString (cfg.mqttUsername != null) " --mqtt-username ${cfg.mqttUsername}"
            + lib.optionalString (cfg.mqttPassword != null) " --mqtt-password ${cfg.mqttPassword}"
            + lib.optionalString (cfg.mqttPasswordFile != null) " --mqtt-password-file ${toString cfg.mqttPasswordFile}"
            + lib.optionalString (cfg.settings != {}) " --settings-json-file ${pkgs.writeText "mqtt2dbus-settings.json" (builtins.toJSON cfg.settings)}";
          Install.WantedBy = [ "default.target" ];
        };
      }
  );
}
