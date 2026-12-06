{
  config,
  lib,
  pkgs,
  ...
}: let
  cfg = config.services.mqtt2dbus;

  effectivePackage =
    if cfg.package != null then cfg.package
    else lib.getAttr cfg.tlsBackend cfg.backendPackages;

  mqttAssertions = m: [
    {
      msg = "mqtt2dbus: mqtt.password and mqtt.passwordFile are mutually exclusive";
      assertion = !(m ? password && m ? passwordFile);
    }
    {
      msg = "mqtt2dbus: mqtt.passwordFile does not exist on the build host";
      assertion = !(m ? passwordFile) || (lib.isString m.passwordFile && builtins.pathExists m.passwordFile);
    }
    {
      msg = "mqtt2dbus: mqtt.passwordFile must not contain a single quote (it is interpolated into a minijinja template)";
      assertion = !(m ? passwordFile) || (lib.isString m.passwordFile && !lib.strings.hasInfix "'" m.passwordFile);
    }
    {
      msg = "mqtt2dbus: mqtt.port must be an integer";
      assertion = !(m ? port) || lib.isInt m.port;
    }
    {
      msg = "mqtt2dbus: mqtt fields must not be null; omit the field instead";
      assertion = lib.all (_: v: v != null) (lib.attrValues m);
    }
    {
      msg = "mqtt2dbus: mqtt.tls.caCert is required when any other TLS field is set";
      assertion = !(m ? tls) || (m.tls == {}) || m.tls.caCert != null;
    }
    {
      msg = "mqtt2dbus: mqtt.tls.cert and mqtt.tls.key must both be set or both absent";
      assertion = !(m ? tls) || ((m.tls.cert or null) == null) == ((m.tls.key or null) == null);
    }
    {
      msg = "mqtt2dbus: mqtt.tls.pkcs12 is mutually exclusive with cert/key";
      assertion = !(m ? tls) || (m.tls.pkcs12 or null) == null || ((m.tls.cert or null) == null && (m.tls.key or null) == null);
    }
    {
      msg = "mqtt2dbus: mqtt.tls.pkcs12Password is required when pkcs12 is set";
      assertion = !(m ? tls) || (m.tls.pkcs12 or null) == null || m.tls.pkcs12Password != null;
    }
  ];

  assertTopic = t:
    lib.isString (t.match or null)
    && lib.isString (t.title or null)
    && lib.isString (t.body or null)
    && ((t.image or null) == null || lib.isString t.image)
    && ((t.appName or null) == null || lib.isString t.appName)
    && ((t.icon or null) == null || lib.isString t.icon)
    && lib.isList (t.actions or [])
    && ((t.dedupKey or null) == null || lib.isString t.dedupKey)
    && lib.isList (t.renotifyOn or [])
    && lib.all lib.isString (t.renotifyOn or [])
    && ((t.retain or null) == null || lib.elem t.retain ["first" "last"])
    && ((t.renotifyOn or []) == [] || (t.dedupKey or null) != null)
    && ((t.retain or null) == null || (t.dedupKey or null) != null);

  assertAction = a:
    lib.isString (a.label or null)
    && ((a.url or null) == null || lib.isString a.url)
    && ((a.command or null) == null || lib.isString a.command)
    && lib.isList (a.args or []);

  topicAssertions = topics: [
    {
      msg = "mqtt2dbus: each topic must have string 'match', 'title', 'body'; optional 'image'/'appName'/'icon'/'dedupKey' are string or null; 'renotifyOn' is a list of strings; 'retain' is 'first' or 'last'; 'actions' is a list; 'renotifyOn' and 'retain' require 'dedupKey'";
      assertion = lib.all assertTopic topics;
    }
    {
      msg = "mqtt2dbus: each action must have string 'label'; 'url'/'command' are string or null; 'args' is a list";
      assertion = lib.all (t: lib.all assertAction (t.actions or [])) topics;
    }
    {
      msg = "mqtt2dbus: each action must have exactly one of 'url' or 'command'; 'args' is only allowed with 'command'";
      assertion = lib.all (topic:
        lib.all (
          action: let
            hasUrl = (action.url or null) != null;
            hasCmd = (action.command or null) != null;
          in
            (hasUrl != hasCmd) && (!hasUrl || (action.args or []) == [])
        ) (topic.actions or []))
      topics;
    }
  ];

  serializeAction = action:
    (lib.optionalAttrs ((action.url or null) != null) {url = action.url;})
    // (lib.optionalAttrs ((action.command or null) != null) {command = action.command;})
    // (lib.optionalAttrs ((action.args or []) != []) {args = action.args;})
    // {label = action.label;};

  serializeTopic = topic:
    (lib.optionalAttrs ((topic.image or null) != null) {image = topic.image;})
    // (lib.optionalAttrs ((topic.appName or null) != null) {app_name = topic.appName;})
    // (lib.optionalAttrs ((topic.icon or null) != null) {icon = topic.icon;})
    // (lib.optionalAttrs ((topic.dedupKey or null) != null) {dedup_key = topic.dedupKey;})
    // (lib.optionalAttrs ((topic.renotifyOn or []) != []) {renotify_on = topic.renotifyOn;})
    // (lib.optionalAttrs ((topic.retain or null) != null) {retain = topic.retain;})
    // {
      match = topic.match;
      title = topic.title;
      body = topic.body;
      actions = map serializeAction (topic.actions or []);
    };

  # Map Nix option names to config field names. passwordFile uses the
  # minijinja read() template since MqttSettings.password is rendered at load time.
  serializeMqtt = m:
    (lib.filterAttrs (_: v: v != null) {
      host = m.host or null;
      port = m.port or null;
      username = m.username or null;
      password = m.password or null;
    })
    // (lib.optionalAttrs (m ? passwordFile)
      {password = "{{ read('${m.passwordFile}') }}";})
    // (lib.optionalAttrs (m ? tls && m.tls != {}) {
      tls = lib.filterAttrs (_: v: v != null) {
        ca_cert         = m.tls.caCert or null;
        cert            = m.tls.cert or null;
        key             = m.tls.key or null;
        pkcs12          = m.tls.pkcs12 or null;
        pkcs12_password = m.tls.pkcs12Password or null;
      };
    });

  generatedConfig =
    (lib.optionalAttrs (cfg.topics != []) {topics = map serializeTopic cfg.topics;})
    // (lib.optionalAttrs (serializeMqtt cfg.mqtt != {}) {mqtt = serializeMqtt cfg.mqtt;})
    // (lib.optionalAttrs (cfg.settings != {}) {settings = cfg.settings;});
in {
  options.services.mqtt2dbus = {
    enable = lib.mkEnableOption "mqtt2dbus";

    tlsBackend = lib.mkOption {
      type = lib.types.enum ["native-tls" "rustls"];
      default = "rustls";
      description = ''
        TLS backend for the MQTT connection.

        - "native-tls": links against OpenSSL (system dependency)
        - "rustls": pure-Rust TLS, no system dependencies

        Used to select the package from `backendPackages` when `package` is null.
      '';
    };

    package = lib.mkOption {
      type = lib.types.nullOr lib.types.package;
      default = null;
      description = "The mqtt2dbus package. If null, selected from backendPackages based on tlsBackend.";
    };

    backendPackages = lib.mkOption {
      type = lib.types.attrsOf lib.types.package;
      default = {};
      description = "Mapping from TLS backend name to package. Populated by the flake's homeManagerModules entry.";
    };

    configFile = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default = null;
      description = "Path to a base mqtt2dbus config file (TOML or JSON). Loaded before the generated config.";
    };

    mqtt = lib.mkOption {
      type = lib.types.attrs;
      default = {};
      description = "MQTT connection settings. Fields: host, port, username, password, passwordFile, tls (attrset with caCert, cert, key, pkcs12, pkcs12Password).";
    };

    topics = lib.mkOption {
      type = lib.types.listOf lib.types.attrs;
      default = [];
      description = ''
        Topic rules. When non-empty, included in the generated JSON config.

        Each topic is an attrset with:
        - match (string, required): MQTT topic pattern
        - title (string, required): Minijinja template
        - body (string, required): Minijinja template
        - image (string or null, optional): Minijinja template for image URL
        - appName (string or null, optional): App name in notification center
        - icon (string or null, optional): Icon name or file URI
        - actions (list, optional): List of action attrsets with label, url/command, args
        - dedupKey (string or null, optional): Dotted JSON path identifying duplicate
          events; the first message per key value notifies, identical repeats are suppressed
        - renotifyOn (list of strings, optional): Dotted JSON paths; a suppressed message
          re-notifies when any of these changes value. Requires dedupKey
        - retain (string, optional): "first" or "last" (last); selects which payload is
          kept per dedup key. Requires dedupKey
      '';
    };

    settings = lib.mkOption {
      type = lib.types.json;
      default = {};
      description = "Extra settings for the template `settings` global.";
    };
  };

  config =
    {
      assertions =
        mqttAssertions cfg.mqtt
        ++ topicAssertions cfg.topics
        ++ [
          {
            msg = "mqtt2dbus: no package available for tlsBackend '${cfg.tlsBackend}'; set 'package' explicitly or ensure backendPackages contains a '${cfg.tlsBackend}' entry";
            assertion = !cfg.enable || cfg.package != null || lib.isAttrBy cfg.tlsBackend cfg.backendPackages;
          }
        ];
    }
    // lib.mkIf cfg.enable {
      systemd.user.services.mqtt2dbus = {
        Unit.Description = "Relay notification messages from MQTT to D-Bus";
        Service.Type = "simple";
        Service.ExecStart =
          lib.getExe effectivePackage
          + lib.optionalString (cfg.configFile != null) " --config-file ${cfg.configFile}"
          + lib.optionalString (generatedConfig != {}) " --config-file ${pkgs.writeText "mqtt2dbus-config.json" (builtins.toJSON generatedConfig)}";
        Install.WantedBy = ["default.target"];
      };
    };
}
