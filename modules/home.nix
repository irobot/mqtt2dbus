{
  config,
  lib,
  pkgs,
  ...
}: let
  cfg = config.services.mqtt2dbus;

  # The submodules below declare no freeformType, so unknown attributes are
  # rejected at eval time, matching the daemon's deny_unknown_fields schemas.

  # `exec` action variant: a program plus its arguments.
  execModule = lib.types.submodule {
    options = {
      command = lib.mkOption {
        type = lib.types.str;
        description = ''
          Program spawned without a shell. Static string, never rendered
          through templates.
        '';
      };
      args = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [];
        description = "Command arguments (each entry a minijinja template). A template may render to a leading '-' only if the template itself starts with '-'; otherwise such args are rejected at click time.";
      };
    };
  };

  # `publish` action variant: an MQTT topic plus a payload template.
  publishModule = lib.types.submodule {
    options = {
      topic = lib.mkOption {
        type = lib.types.str;
        description = ''
          MQTT publish topic (literal string, never rendered through templates).
          The daemon publishes `payload` to this topic on the configured broker
          when the button is clicked, with QoS 0 and no retain. Wildcards,
          whitespace, and template delimiters (`{{` / `}}`) are rejected at
          daemon config load.
        '';
      };
      payload = lib.mkOption {
        type = lib.types.str;
        description = ''
          Payload, rendered as a minijinja template at click time against
          the retained event payload. The rendered result is capped at 64 KiB
          and must not contain null bytes.
        '';
      };
    };
  };

  # Action button: `label` plus exactly one of the Action variants
  # (`navigate`, `exec`, or `publish`).
  actionModule = lib.types.submodule {
    options = {
      label = lib.mkOption {
        type = lib.types.str;
        description = "Button label (minijinja template rendered per message).";
      };
      navigate = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = ''
          URL opened via xdg-open when the button is clicked (minijinja
          template rendered at click time). Must use the http or https scheme
          and, when `allowedHosts` is non-empty, target an allowed host; both
          are enforced by the daemon at click time. Mutually exclusive with
          exec and publish.
        '';
      };
      exec = lib.mkOption {
        type = lib.types.nullOr execModule;
        default = null;
        description = "Spawn `exec.command` with `exec.args` when the button is clicked (no shell). Mutually exclusive with navigate and publish.";
      };
      publish = lib.mkOption {
        type = lib.types.nullOr publishModule;
        default = null;
        description = "Publish `publish.payload` to `publish.topic` when the button is clicked (QoS 0, not retained). Mutually exclusive with navigate and exec.";
      };
    };
  };

  # Topic rule; mirrors the Rust Topic schema.
  topicModule = lib.types.submodule {
    options = {
      match = lib.mkOption {
        type = lib.types.str;
        description = "MQTT topic pattern: exact match, or a trailing '/#' matching the parent topic and its descendants.";
      };
      title = lib.mkOption {
        type = lib.types.str;
        description = "Notification title (minijinja template). Rendered per message against the MQTT JSON payload.";
      };
      body = lib.mkOption {
        type = lib.types.str;
        description = "Notification body (minijinja template). Rendered per message against the MQTT JSON payload.";
      };
      image = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Image URL fetched as thumbnail (minijinja template). Rendered per message against the MQTT JSON payload. null omits it from the generated config.";
      };
      appName = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "App name shown in the notification center. Rendered per message against the MQTT JSON payload. null uses the daemon default (\"mqtt2dbus\").";
      };
      icon = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Freedesktop icon theme name or file URI. Resolved once at daemon config load (env()/read() templates available); payload variables do not apply. null uses the daemon default.";
      };
      eventKey = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Dotted JSON path identifying duplicate events (not a template). null disables deduplication. Deduplication is per rule. E.g. `after.id`.";
      };
      renotifyOn = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [];
        description = "Dotted JSON paths; a duplicate re-notifies when any of these differs from its value at the last emitted notification for the key. Requires eventKey.";
      };
      retain = lib.mkOption {
        type = lib.types.nullOr (lib.types.enum ["first" "last"]);
        default = null;
        description = "Payload used to render action targets at click time, per event key: \"first\" renders against the first sighting of the key while its notification is live; \"last\" renders against the newest observed payload, including suppressed duplicates. null means the daemon default (\"last\"). Requires eventKey; only relevant when the topic has actions.";
      };
      ignore = lib.mkOption {
        type = lib.types.attrsOf (lib.types.listOf lib.types.str);
        default = {};
        description = "Dotted JSON paths mapped to string literals; a message whose string value at any listed path exactly matches one of its literals is suppressed before deduplication and before click-time observation recording. Missing or non-string values do not suppress. No eventKey required.";
      };
      actions = lib.mkOption {
        type = lib.types.listOf actionModule;
        default = [];
        description = "Action buttons, shown in list order. Each action has exactly one of `navigate`, `exec`, or `publish`; labels are rendered per message, and action targets (URL, command args, publish payload) are rendered and validated at click time.";
      };
    };
  };

  # Mirrors the Rust TlsSettings schema. cert/key exist only in rustls builds
  # and pkcs12/pkcs12Password only in native-tls builds, but all fields are
  # accepted here because `package` may override `tlsBackend`; a
  # backend-mismatched field is rejected by the daemon at config load.
  mqttTlsModule = lib.types.submodule {
    options = {
      caCert = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Path to a CA certificate (PEM). Required when any other TLS field is set. Setting `caCert` alone enables TLS.";
      };
      cert = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Client certificate chain (PEM); rustls backend only. Must pair with key.";
      };
      key = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Client private key (PEM); rustls backend only. Must pair with cert.";
      };
      pkcs12 = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "PKCS12 identity file (DER); native-tls backend only. Mutually exclusive with cert/key.";
      };
      pkcs12Password = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Password for the PKCS12 file; native-tls backend only. Rendered as a minijinja template at config load. Required when `pkcs12` is set. Like `mqtt.password`, a plaintext value set here is written into the world-readable Nix store; prefer a `{{ env('PKCS12_PASS') }}`-style template with the variable supplied out-of-band at runtime.";
      };
    };
  };

  # Mirrors the Rust MqttSettings schema, plus the Nix-only passwordFile
  # (serialized as a minijinja read() template).
  mqttModule = lib.types.submodule {
    options = {
      host = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "MQTT broker host, rendered as a minijinja template at config load. Required unless supplied by `configFile`: the daemon rejects an empty host at startup. null omits it from the generated config.";
      };
      port = lib.mkOption {
        type = lib.types.nullOr lib.types.port;
        default = null;
        description = "Broker port. null omits it; the daemon then defaults to 1883, or 8883 when TLS is configured.";
      };
      username = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Auth username. Rendered as a minijinja template at config load. null omits it. Startup fails when only one of username and password (or `passwordFile`) is set; set both or neither.";
      };
      password = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Auth password. Rendered as a minijinja template at config load. Mutually exclusive with passwordFile. Startup fails when only one of password (or `passwordFile`) and username is set; set both or neither. Should be avoided in production: a plaintext password set here is written into the generated config file in the Nix store, which is world-readable, so any local user can read it. Prefer passwordFile, or a template such as {{ env('MQTT_PASS') }} referencing a variable supplied out-of-band at service runtime.";
      };
      passwordFile = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = ''
          Path to a file containing the password. This is the recommended
          file-based way to supply the password: the secret stays out of the
          Nix store. Serialized into the generated config as a minijinja
          read() template, read by the daemon at startup on the host running
          the service. Must be an absolute path and must not contain a single
          quote or backslash (it is interpolated into a minijinja string
          literal). Mutually exclusive with password. Existence is not
          checked at evaluation time: the file lives on the service host, not
          necessarily on the eval host, and pathExists is unreliable for
          out-of-store paths under the pure evaluation flake commands enforce.
          Make sure the file exists on the service host with permissions that
          restrict it to the service user (e.g. mode 0600).
        '';
      };
      tls = lib.mkOption {
        type = lib.types.nullOr mqttTlsModule;
        default = null;
        description = "TLS settings. Any non-null field enables TLS mode in the daemon; an all-null `tls` is omitted from the generated config.";
      };
    };
  };

  # `assertions` is declared only at the root of a module system; submodules
  # are separate module systems and cannot define it. Cross-field checks for
  # submodule values therefore live in these helpers, called from the
  # top-level `config.assertions` below.
  actionAssertions = action: [
    {
      message = "mqtt2dbus: each action must have exactly one of 'navigate', 'exec', or 'publish'";
      assertion =
        (if action.navigate != null then 1 else 0)
        + (if action.exec != null then 1 else 0)
        + (if action.publish != null then 1 else 0) == 1;
    }
  ];

  topicAssertions = topic: [
    {
      message = "mqtt2dbus: topic 'renotifyOn' requires 'eventKey'";
      assertion = topic.renotifyOn == [] || topic.eventKey != null;
    }
    {
      message = "mqtt2dbus: topic 'retain' requires 'eventKey'";
      assertion = topic.retain == null || topic.eventKey != null;
    }
  ];

  mqttTlsAssertions = tls: [
    {
      # An entirely empty tls attrset is allowed and omitted from the
      # generated config; caCert is required as soon as any field is set.
      message = "mqtt2dbus: mqtt.tls.caCert is required when any TLS field is set";
      assertion =
        tls.caCert
        != null
        || lib.all (v: v == null) [tls.cert tls.key tls.pkcs12 tls.pkcs12Password];
    }
    {
      message = "mqtt2dbus: mqtt.tls.cert and mqtt.tls.key must both be set or both absent";
      assertion = (tls.cert != null) == (tls.key != null);
    }
    {
      message = "mqtt2dbus: mqtt.tls.pkcs12 is mutually exclusive with cert/key";
      assertion = tls.pkcs12 == null || (tls.cert == null && tls.key == null);
    }
    {
      message = "mqtt2dbus: mqtt.tls.pkcs12Password is required when pkcs12 is set";
      assertion = tls.pkcs12 == null || tls.pkcs12Password != null;
    }
  ];

  # `passwordFile` existence is not checked here; the daemon reads it at
  # startup on the service host. Only string properties are verified.
  mqttAssertions = m:
    [
      {
        message = "mqtt2dbus: mqtt.password and mqtt.passwordFile are mutually exclusive";
        assertion = m.password == null || m.passwordFile == null;
      }
      {
        message = "mqtt2dbus: mqtt.passwordFile must be an absolute path";
        assertion = m.passwordFile == null || lib.hasPrefix "/" m.passwordFile;
      }
      {
        message = "mqtt2dbus: mqtt.passwordFile must not contain a single quote or backslash (it is interpolated into a minijinja string literal)";
        assertion = m.passwordFile == null
          || (!lib.strings.hasInfix "'" m.passwordFile && !lib.strings.hasInfix "\\" m.passwordFile);
      }
    ]
    ++ lib.optionals (m.tls != null) (mqttTlsAssertions m.tls);

  effectivePackage =
    if cfg.package != null
    then cfg.package
    else lib.getAttr cfg.tlsBackend cfg.backendPackages;

  # Option defaults guarantee every key exists; null values and empty lists
  # are omitted so the generated TOML matches the daemon's serde defaults.
  serializeAction = action:
    {label = action.label;}
    // (lib.optionalAttrs (action.navigate != null) {navigate = action.navigate;})
    // (lib.optionalAttrs (action.exec != null) {
      exec =
        {command = action.exec.command;}
        // (lib.optionalAttrs (action.exec.args != []) {args = action.exec.args;});
    })
    // (lib.optionalAttrs (action.publish != null) {
      publish = {topic = action.publish.topic; payload = action.publish.payload;};
    });

  serializeTopic = topic:
    (lib.optionalAttrs (topic.image != null) {image = topic.image;})
    // (lib.optionalAttrs (topic.appName != null) {app_name = topic.appName;})
    // (lib.optionalAttrs (topic.icon != null) {icon = topic.icon;})
    // (lib.optionalAttrs (topic.eventKey != null) {event_key = topic.eventKey;})
    // (lib.optionalAttrs (topic.renotifyOn != []) {renotify_on = topic.renotifyOn;})
    // (lib.optionalAttrs (topic.retain != null) {retain = topic.retain;})
    // (lib.optionalAttrs (topic.ignore != {}) {ignore = topic.ignore;})
    // {
      match = topic.match;
      title = topic.title;
      body = topic.body;
      actions = map serializeAction topic.actions;
    };

  # Shared eval-time warning for secrets serialized verbatim into the
  # generated config file. The generated TOML is a Nix store file, and the
  # stable path under the XDG config home is a read-only symlink into the
  # store, so the secret remains world-readable either way.
  plaintextSecretWarning = name: optionName: ''
    mqtt2dbus: services.mqtt2dbus.${name} is serialized in plaintext into a
    generated TOML config file in the Nix store, which is world-readable:
    the stable path under the XDG config home
    (mqtt2dbus/generated-config.toml) is a symlink into the store, so any
    local user can read it via the ExecStart --config-file argument or
    through that symlink.
    Safer alternatives: set ${optionName} to a template such as
    {{ env('MY_SECRET') }} and supply the variable out-of-band at service
    runtime, or use a Nix option that reads the secret from a permission-
    restricted file on the host (e.g. mqtt.passwordFile). For more advanced
    cases consider systemd Service.LoadCredential.
  '';

  # passwordFile uses the minijinja read() template since
  # MqttSettings.password is rendered at load time.
  serializeMqtt = m: let
    tlsJson =
      if m.tls == null
      then {}
      else
        lib.filterAttrs (_: v: v != null) {
          ca_cert = m.tls.caCert;
          cert = m.tls.cert;
          key = m.tls.key;
          pkcs12 = m.tls.pkcs12;
          pkcs12_password =
            lib.warnIf (m.tls.pkcs12Password != null)
            (plaintextSecretWarning "mqtt.tls.pkcs12Password" "mqtt.tls.pkcs12Password")
            m.tls.pkcs12Password;
        };
  in
    (lib.filterAttrs (_: v: v != null) {
      host = m.host;
      port = m.port;
      username = m.username;
      password =
        if m.passwordFile != null
        then "{{ read('${m.passwordFile}') }}"
        else
          lib.warnIf (m.password != null)
          (plaintextSecretWarning "mqtt.password" "mqtt.passwordFile")
          m.password;
    })
    // (lib.optionalAttrs (tlsJson != {}) {tls = tlsJson;});

  # Extension of the user-supplied configFile (for example "toml"), taken
  # from the file name so the store copy below keeps the suffix the daemon
  # uses to select its TOML or JSON parser. A file name without a dot
  # yields "".
  configFileExtension =
    if cfg.configFile == null
    then ""
    else let
      parts = lib.splitString "." (baseNameOf cfg.configFile);
    in
      if builtins.length parts < 2 then "" else lib.last parts;

  # Copy the user-supplied `configFile` into the Nix store, preserving its
  # extension, so `ExecStart` uses a fixed store path. Lazy: a null
  # `configFile` or a disabled service never reads the file.
  materializedConfigFile =
    if cfg.configFile == null
    then null
    else
      pkgs.writeText ("mqtt2dbus-config." + configFileExtension) (builtins.readFile cfg.configFile);

  # Eval-time warning for an empty `allowedHosts`. `lib.warnIf` is lazy, so
  # force it via `generatedConfig` and the assertions list (assertions are
  # forced even when disabled; `generatedConfig` is lazy under `mkIf`) so
  # the warning fires even when the service is disabled.
  allowedHostsForced = lib.warnIf (cfg.allowedHosts == [])
    "mqtt2dbus: services.mqtt2dbus.allowedHosts is empty: image and action URLs may target any host, including localhost and cloud metadata endpoints"
    true;

  generatedConfig =
    (lib.optionalAttrs (cfg.topics != []) {topics = map serializeTopic cfg.topics;})
    // (lib.optionalAttrs (serializeMqtt cfg.mqtt != {}) {mqtt = serializeMqtt cfg.mqtt;})
    // (lib.optionalAttrs (cfg.settings != {}) {settings = cfg.settings;})
    // (lib.optionalAttrs (cfg.allowedHosts != []) {allowed_hosts = cfg.allowedHosts;})
    // (lib.optionalAttrs allowedHostsForced {});

  # Stable path of the Home Manager-managed generated config: a read-only
  # symlink into the Nix store, created by the xdg.configFile entry below.
  generatedConfigPath =
    "${config.xdg.configHome}/mqtt2dbus/generated-config.toml";

  # TOML form of generatedConfig, generated with pkgs.formats.toml. Lazy
  # like generatedConfig: only realized when the service is enabled and
  # generatedConfig is non-empty. `null` values in `settings` have no TOML
  # representation and fail when the generated file is built.
  generatedConfigFile =
    (pkgs.formats.toml {}).generate "mqtt2dbus-generated-config.toml" generatedConfig;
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
      description = "The mqtt2dbus package. If null, selected from `backendPackages` based on `tlsBackend`. When set, `tlsBackend` is ignored for package selection (TLS fields are then checked against the actual package's backend at daemon config load).";
    };

    backendPackages = lib.mkOption {
      type = lib.types.attrsOf lib.types.package;
      default = {};
      description = "Mapping from `tlsBackend` value (\"native-tls\" or \"rustls\") to package, used only when `package` is null. Normally leave unset: the flake's `homeManagerModules` entry supplies a default; set it only to override the mapping.";
    };

    configFile = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default = null;
      description = "Path to a base mqtt2dbus config file (TOML or JSON, by file extension). The file is copied into the Nix store at evaluation time, preserving its extension, and the store copy is loaded before the generated config. The generated config is loaded after this file, so generated values override it per-field.";
    };

    mqtt = lib.mkOption {
      type = mqttModule;
      default = {};
      description = ''
        MQTT connection settings, serialized into the generated TOML config.
        Fields mirror the [mqtt] and [mqtt.tls] config-file sections (camelCase
        names), plus the Nix-only passwordFile; unknown fields are rejected at
        eval time. null values are omitted from the generated config.
      '';
    };

    topics = lib.mkOption {
      type = lib.types.listOf topicModule;
      default = [];
      description = ''
        Topic rules. When non-empty, included in the generated TOML config.
        Fields mirror the [[topics]] and [[topics.actions]] config-file
        sections (camelCase names, e.g. appName for app_name); unknown fields
        are rejected at eval time. The first matching rule in list order
        handles a message.
      '';
    };

    settings = lib.mkOption {
      type = lib.types.json;
      default = {};
      description = "Values exposed to templates as `settings.<key>` (e.g. `{{ settings.camera }}`), serialized into the generated TOML config. String values are rendered at daemon config load, so `env()` and `read()` are available. Values must be TOML-representable; `null` is not supported (TOML has no null) and fails when the generated config is built.";
    };

    allowedHosts = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [];
      description = ''
        Exact hostnames (no scheme/port/wildcards) that image URLs and action
        URLs may target. Matching is case-insensitive and exact: subdomains of
        a listed host are not matched. Entries are plain strings but are
        expanded as minijinja templates at daemon config load (env()/read()
        available), so "{{ env('...') }}" entries work; each rendered value
        must be a bare hostname. Empty (the default) means no
        restriction: image and action URLs may
        target any host, including localhost and cloud metadata endpoints.
        Evaluation emits a warning in that case, and the field is omitted
        from the generated config so the daemon default applies.
      '';
    };
  };

  config = {
    xdg.configFile = lib.mkIf (cfg.enable && generatedConfig != {}) {
      "mqtt2dbus/generated-config.toml".source = generatedConfigFile;
    };

    assertions =
      mqttAssertions cfg.mqtt
      ++ lib.concatMap (
        topic: topicAssertions topic ++ lib.concatMap actionAssertions topic.actions
      )
      cfg.topics
      ++ [
        {
          message = "mqtt2dbus: no package available for tlsBackend '${cfg.tlsBackend}'; set 'package' explicitly or ensure backendPackages contains a '${cfg.tlsBackend}' entry";
          assertion = !cfg.enable || cfg.package != null || (lib.hasAttr cfg.tlsBackend cfg.backendPackages);
        }
        {
          message = "mqtt2dbus: services.mqtt2dbus.configFile must have a .toml or .json extension";
          assertion = !cfg.enable || cfg.configFile == null || lib.elem configFileExtension ["toml" "json"];
        }
      ]
      # Contributes nothing; forces the allowedHosts eval-time warning even
      # when the service is disabled.
      ++ lib.optionals allowedHostsForced [];

    systemd.user.services.mqtt2dbus = lib.mkIf cfg.enable {
      Unit.Description = "Relay notification messages from MQTT to D-Bus";
      Service.Type = "simple";
      Service.Restart = "on-failure";
      Service.RestartSec = "5s";
      # The first --config-file argument is a Nix store path (the
      # materialized configFile), whose characters are structurally safe
      # for systemd's ExecStart parser, so it needs no quoting. The second
      # argument is the stable, Home Manager-managed generated-config
      # path, which follows the user-controlled config home, so it is
      # double-quoted. The user-supplied file comes first, then the
      # generated config, so generated values win per-field.
      Service.ExecStart =
        lib.getExe effectivePackage
        + lib.optionalString (cfg.configFile != null) " --config-file ${materializedConfigFile}"
        + lib.optionalString (generatedConfig != {}) " --config-file \"${generatedConfigPath}\"";
      Install.WantedBy = ["default.target"];
    };
  };
}
