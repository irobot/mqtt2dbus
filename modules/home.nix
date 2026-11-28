{
  config,
  lib,
  pkgs,
  ...
}: let
  cfg = config.services.mqtt2dbus;

  serializeAction = action:
    (lib.optionalAttrs (action.url != null) { url = action.url; })
    // (lib.optionalAttrs (action.command != null) { command = action.command; })
    // (lib.optionalAttrs (action.args != [ ]) { args = action.args; })
    // { label = action.label; };

  serializeTopic = topic:
    (lib.optionalAttrs (topic.image != null) { image = topic.image; })
    // (lib.optionalAttrs (topic.appName != null) { app_name = topic.appName; })
    // (lib.optionalAttrs (topic.icon != null) { icon = topic.icon; })
    // {
      match = topic.match;
      title = topic.title;
      body = topic.body;
      actions = map serializeAction topic.actions;
    };

  jsonConfig = { topics = map serializeTopic cfg.topics; };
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
      description = "Path to mqtt2dbus config file (TOML). Mutually exclusive with topics.";
    };

    mqtt = lib.mkOption {
      type = lib.types.submodule ({ ... }: {
        options = {
          host = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
            description = "MQTT broker hostname.";
          };
          port = lib.mkOption {
            type = lib.types.nullOr lib.types.int;
            default = null;
            description = "MQTT broker port (default 1883).";
          };
          username = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
            description = "MQTT username.";
          };
          password = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
            description = "MQTT password.";
          };
          passwordFile = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
            description = "Path to file containing MQTT password.";
          };
        };
      });
      default = { };
      description = "MQTT connection settings. All fields optional; passed as CLI overrides.";
    };

    topics = lib.mkOption {
      type = lib.types.listOf (lib.types.submodule ({ ... }: {
        options = {
          match = lib.mkOption {
            type = lib.types.str;
            description = "MQTT topic pattern (exact or trailing /# wildcard).";
          };
          title = lib.mkOption {
            type = lib.types.str;
            description = "Minijinja template for notification title.";
          };
          body = lib.mkOption {
            type = lib.types.str;
            description = "Minijinja template for notification body.";
          };
          image = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
            description = "Minijinja template for image URL (null to omit).";
          };
          appName = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
            description = "App name shown in notification center (null for default).";
          };
          icon = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
            description = "Icon name or file URI (null for default).";
          };
          actions = lib.mkOption {
            type = lib.types.listOf (lib.types.submodule ({ ... }: {
              options = {
                label = lib.mkOption {
                  type = lib.types.str;
                  description = "Button label.";
                };
                url = lib.mkOption {
                  type = lib.types.nullOr lib.types.str;
                  default = null;
                  description = "URL to open (mutually exclusive with command).";
                };
                command = lib.mkOption {
                  type = lib.types.nullOr lib.types.str;
                  default = null;
                  description = "Command to spawn (mutually exclusive with url).";
                };
                args = lib.mkOption {
                  type = lib.types.listOf lib.types.str;
                  default = [ ];
                  description = "Arguments for the command (only when command is set).";
                };
              };
            }));
            default = [ ];
            description = "Action buttons for this topic rule.";
          };
        };
      }));
      default = [ ];
      description = "Topic rules. When non-empty, the module generates a JSON config containing only topics and passes it via --config-json-file (mutually exclusive with configFile).";
    };

    settings = lib.mkOption {
      type = lib.types.json;
      default = {};
      description = "Extra settings merged into the template `settings` global (overrides config.toml `[settings]` on key collision). Supports strings, numbers, booleans, lists, and nested attrsets.";
    };
  };

  config = lib.mkIf cfg.enable (
    lib.mkAssert (lib.all (topic: lib.all topic.actions (action:
      let
        hasUrl = action.url != null;
        hasCmd = action.command != null;
      in
        (hasUrl != hasCmd) && (!hasUrl || action.args == [ ])
    )) cfg.topics)
      "mqtt2dbus: each action must have exactly one of 'url' or 'command'; 'args' is only allowed with 'command'"

      (lib.mkAssert (cfg.configFile == null || cfg.topics == [ ])
        "mqtt2dbus: configFile and topics are mutually exclusive; use one or the other"

        {
          systemd.user.services.mqtt2dbus = {
            Unit.Description = "Relay notification messages from MQTT to D-Bus";
            Service.Type = "simple";
            Service.ExecStart = lib.getExe cfg.package
              + lib.optionalString (cfg.topics != [ ]) " --config-json-file ${pkgs.writeText "mqtt2dbus-config.json" (builtins.toJSON jsonConfig)}"
              + lib.optionalString (cfg.topics == [ ] && cfg.configFile != null) " --config-file ${cfg.configFile}"
              + lib.optionalString (cfg.mqtt.host != null) " --mqtt-host ${cfg.mqtt.host}"
              + lib.optionalString (cfg.mqtt.port != null) " --mqtt-port ${toString cfg.mqtt.port}"
              + lib.optionalString (cfg.mqtt.username != null) " --mqtt-username ${cfg.mqtt.username}"
              + lib.optionalString (cfg.mqtt.password != null) " --mqtt-password ${cfg.mqtt.password}"
              + lib.optionalString (cfg.mqtt.passwordFile != null) " --mqtt-password-file ${cfg.mqtt.passwordFile}"
              + lib.optionalString (cfg.settings != {}) " --settings-json-file ${pkgs.writeText "mqtt2dbus-settings.json" (builtins.toJSON cfg.settings)}";
            Install.WantedBy = [ "default.target" ];
          };
        })
  );
}
