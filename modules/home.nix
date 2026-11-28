{
  config,
  lib,
  pkgs,
  ...
}: let
  cfg = config.services.mqtt2dbus;

  assertTopic = t:
    lib.isString (t.match or null)
    && lib.isString (t.title or null)
    && lib.isString (t.body or null)
    && ((t.image or null) == null || lib.isString t.image)
    && ((t.appName or null) == null || lib.isString t.appName)
    && ((t.icon or null) == null || lib.isString t.icon)
    && lib.isList (t.actions or [ ]);

  assertAction = a:
    lib.isString (a.label or null)
    && ((a.url or null) == null || lib.isString a.url)
    && ((a.command or null) == null || lib.isString a.command)
    && lib.isList (a.args or [ ]);

  serializeAction = action:
    (lib.optionalAttrs ((action.url or null) != null) { url = action.url; })
    // (lib.optionalAttrs ((action.command or null) != null) { command = action.command; })
    // (lib.optionalAttrs ((action.args or [ ]) != [ ]) { args = action.args; })
    // { label = action.label; };

  serializeTopic = topic:
    (lib.optionalAttrs ((topic.image or null) != null) { image = topic.image; })
    // (lib.optionalAttrs ((topic.appName or null) != null) { app_name = topic.appName; })
    // (lib.optionalAttrs ((topic.icon or null) != null) { icon = topic.icon; })
    // {
      match = topic.match;
      title = topic.title;
      body = topic.body;
      actions = map serializeAction (topic.actions or [ ]);
    };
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
      type = lib.types.attrs;
      default = { };
      description = "MQTT connection settings. All fields optional; passed as CLI overrides.";
    };

    topics = lib.mkOption {
      type = lib.types.listOf lib.types.attrs;
      default = [ ];
      description = ''
        Topic rules. When non-empty, the module generates a JSON config containing
        only topics and passes it via --config-json-file (mutually exclusive with configFile).

        Each topic is an attrset with:
        - match (string, required): MQTT topic pattern
        - title (string, required): Minijinja template
        - body (string, required): Minijinja template
        - image (string or null, optional): Minijinja template for image URL
        - appName (string or null, optional): App name in notification center
        - icon (string or null, optional): Icon name or file URI
        - actions (list, optional): List of action attrsets with label, url/command, args
      '';
    };

    settings = lib.mkOption {
      type = lib.types.json;
      default = {};
      description = "Extra settings for the template `settings` global.";
    };
  };

  config = lib.mkIf cfg.enable (
    lib.mkAssert (lib.all assertTopic cfg.topics)
      "mqtt2dbus: each topic must have string 'match', 'title', 'body'; optional 'image'/'appName'/'icon' are string or null; 'actions' is a list"

      (lib.mkAssert (lib.all (t: lib.all assertAction (t.actions or [ ])) cfg.topics)
        "mqtt2dbus: each action must have string 'label'; 'url'/'command' are string or null; 'args' is a list"

        (lib.mkAssert (lib.all (topic: lib.all (action:
          let
            hasUrl = (action.url or null) != null;
            hasCmd = (action.command or null) != null;
          in
            (hasUrl != hasCmd) && (!hasUrl || (action.args or [ ]) == [ ])
        ) (topic.actions or [ ])) cfg.topics)
          "mqtt2dbus: each action must have exactly one of 'url' or 'command'; 'args' is only allowed with 'command'"

          (lib.mkAssert (cfg.configFile == null || cfg.topics == [ ])
            "mqtt2dbus: configFile and topics are mutually exclusive; use one or the other"

            {
              systemd.user.services.mqtt2dbus = {
                Unit.Description = "Relay notification messages from MQTT to D-Bus";
                Service.Type = "simple";
                Service.ExecStart = lib.getExe cfg.package
                  + lib.optionalString (cfg.topics != [ ]) " --config-json-file ${pkgs.writeText "mqtt2dbus-config.json" (builtins.toJSON { topics = map serializeTopic cfg.topics; })}"
                  + lib.optionalString (cfg.topics == [ ] && cfg.configFile != null) " --config-file ${cfg.configFile}"
                  + lib.optionalString ((cfg.mqtt.host or null) != null) " --mqtt-host ${cfg.mqtt.host}"
                  + lib.optionalString ((cfg.mqtt.port or null) != null) " --mqtt-port ${toString cfg.mqtt.port}"
                  + lib.optionalString ((cfg.mqtt.username or null) != null) " --mqtt-username ${cfg.mqtt.username}"
                  + lib.optionalString ((cfg.mqtt.password or null) != null) " --mqtt-password ${cfg.mqtt.password}"
                  + lib.optionalString ((cfg.mqtt.passwordFile or null) != null) " --mqtt-password-file ${cfg.mqtt.passwordFile}"
                  + lib.optionalString (cfg.settings != {}) " --settings-json-file ${pkgs.writeText "mqtt2dbus-settings.json" (builtins.toJSON cfg.settings)}";
                Install.WantedBy = [ "default.target" ];
              };
            })
        ))
  );
}
