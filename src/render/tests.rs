use super::*;
use std::collections::HashMap;

fn tmpl(s: &str) -> crate::template::Template {
    s.into()
}

fn arg_template(s: &str) -> ArgTemplate {
    ArgTemplate::new(tmpl(s))
}

fn url_template(s: &str) -> UrlTemplate {
    UrlTemplate::new(tmpl(s))
}

fn render_ctx(json: &str) -> Value {
    serde_json::from_str(json).expect("failed to parse render context as JSON")
}

/// Build a message environment with an `env()` function backed by
/// the provided map — no global process env involved.
fn test_env(vars: &[(&str, &str)]) -> MessageEnvironment {
    let map: HashMap<String, String> = vars
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let mut env = Environment::new();
    env.add_function("env", move |name: String| -> Value {
        map.get(name.as_str())
            .map(Value::from)
            .unwrap_or(Value::UNDEFINED)
    });
    MessageEnvironment::from_environment_for_test(env)
}

/// Build a test load environment from the production load-time
/// factory, so the `read()` tests exercise the real registration.
fn test_env_with_read() -> LoadEnvironment {
    build_load_environment()
}

/// Fresh empty message environment for tests that only need plain
/// template rendering (no `env()`/`read()` functions).
fn test_msg_env() -> MessageEnvironment {
    MessageEnvironment::empty_for_test()
}

/// Fresh empty load environment for tests that call load-time APIs
/// (e.g. `AllowedHosts::from_templates`).
fn test_load_env() -> LoadEnvironment {
    LoadEnvironment::empty_for_test()
}

mod topic {
    use super::*;

    #[test]
    fn test_render_drops_empty_image() {
        let env = test_msg_env();
        let ctx = render_ctx("{}");

        let topic = Topic {
            pattern: "frigate/events".into(),
            title: tmpl("Title"),
            body: tmpl("Body"),
            image: Some(tmpl("")),
            actions: Vec::new(),
            app_name: None,
            icon: None,
            event_key: None,
            renotify_on: Vec::new(),
            retain: None,
            ignore: Default::default(),
        };

        let rendered = topic.render(&env, &ctx).unwrap();
        assert_eq!(rendered.image, None);
    }

    #[test]
    fn test_render_propagates_error() {
        let env = test_msg_env();
        let ctx = render_ctx("{}");

        let topic = Topic {
            pattern: "frigate/events".into(),
            title: tmpl("{{ "),
            body: tmpl("Body"),
            image: None,
            actions: Vec::new(),
            app_name: None,
            icon: None,
            event_key: None,
            renotify_on: Vec::new(),
            retain: None,
            ignore: Default::default(),
        };

        assert!(topic.render(&env, &ctx).is_err());
    }

    #[test]
    fn test_render_replaces_template_variables() {
        let env = test_msg_env();
        let ctx = render_ctx(r#"{"camera_name": "front_door"}"#);

        let topic = Topic {
            pattern: "frigate/events".into(),
            title: tmpl("{{ camera_name }} snapshot"),
            body: tmpl("Motion detected on {{ camera_name }}"),
            image: None,
            actions: Vec::new(),
            app_name: None,
            icon: None,
            event_key: None,
            renotify_on: Vec::new(),
            retain: None,
            ignore: Default::default(),
        };

        let rendered = topic.render(&env, &ctx).unwrap();
        assert_eq!(rendered.title.as_str(), "front_door snapshot");
        assert_eq!(rendered.body.as_str(), "Motion detected on front_door");
    }

    #[test]
    fn test_render_replaces_nested_template_variables() {
        let env = test_msg_env();
        let ctx = render_ctx(
            r#"{
                    "after": {
                        "id": 42,
                        "camera": "front_door",
                        "severity": "record",
                        "data": { "objects": ["person", "car"] }
                    }
                }"#,
        );

        let topic = Topic {
            pattern: "frigate/reviews".into(),
            title: tmpl("{{ after.severity | capitalize }}"),
            body: tmpl("A {{ after.data.objects | join(', ') }} detected: {{ after.camera }}"),
            image: None,
            actions: Vec::new(),
            app_name: None,
            icon: None,
            event_key: None,
            renotify_on: Vec::new(),
            retain: None,
            ignore: Default::default(),
        };

        let rendered = topic.render(&env, &ctx).unwrap();
        assert_eq!(rendered.title.as_str(), "Record");
        assert_eq!(rendered.body.as_str(), "A person, car detected: front_door");
    }

    #[test]
    fn test_render_image_template_with_settings() {
        let mut env = test_msg_env();
        env.add_global(
            "settings",
            Value::from_pairs([("frigate_base_url", "https://frigate.example.com")]),
        );
        let ctx =
            render_ctx(r#"{"after": {"camera": "front_door", "id": "1718987128.947436-g92ztx"}}"#);

        let topic = Topic {
            pattern: "frigate/reviews".into(),
            title: tmpl("Event"),
            body: tmpl("Body"),
            image: Some(tmpl(
                "{{ settings.frigate_base_url }}/api/events/{{ after.id }}/thumbnail.jpg",
            )),
            actions: Vec::new(),
            app_name: None,
            icon: None,
            event_key: None,
            renotify_on: Vec::new(),
            retain: None,
            ignore: Default::default(),
        };

        let rendered = topic.render(&env, &ctx).unwrap();
        assert_eq!(
            rendered.image.as_ref().map(Rendered::as_str),
            Some("https://frigate.example.com/api/events/1718987128.947436-g92ztx/thumbnail.jpg")
        );
    }

    #[test]
    fn test_render_topic_with_valid_actions() {
        let env = test_msg_env();
        let ctx = render_ctx(r#"{"camera": "front"}"#);

        let topic = Topic {
            pattern: "test".into(),
            title: tmpl("T"),
            body: tmpl("B"),
            image: None,
            actions: vec![
                LabeledAction {
                    label: tmpl("Open {{ camera }}"),
                    action: Action::Url(url_template("https://ex.com/{{ camera }}")),
                },
                LabeledAction {
                    label: tmpl("Play"),
                    action: Action::Command(CommandAction {
                        command: "mpv".into(),
                        args: vec![arg_template("{{ camera }}.m3u8")],
                    }),
                },
            ],
            app_name: None,
            icon: None,
            event_key: None,
            renotify_on: Vec::new(),
            retain: None,
            ignore: Default::default(),
        };

        let rendered = topic.render(&env, &ctx).unwrap();
        assert_eq!(rendered.actions.len(), 2);
        assert_eq!(rendered.actions[0].label.as_str(), "Open front");
        // Action payloads stay raw (templates intact) for click time.
        match &rendered.actions[0].action {
            Action::Url(url) => {
                assert_eq!(url, &url_template("https://ex.com/{{ camera }}"))
            }
            _ => panic!("expected Url"),
        }
        assert_eq!(rendered.actions[1].label.as_str(), "Play");
        match &rendered.actions[1].action {
            Action::Command(cmd) => {
                assert_eq!(cmd.command, "mpv");
                assert_eq!(cmd.args, vec![arg_template("{{ camera }}.m3u8")]);
            }
            _ => panic!("expected Command"),
        }
    }

    #[test]
    fn test_render_app_name_default() {
        let env = test_msg_env();
        let ctx = render_ctx("{}");

        let topic = Topic {
            pattern: "frigate/events".into(),
            title: tmpl("T"),
            body: tmpl("B"),
            image: None,
            actions: Vec::new(),
            app_name: None,
            icon: None,
            event_key: None,
            renotify_on: Vec::new(),
            retain: None,
            ignore: Default::default(),
        };

        let rendered = topic.render(&env, &ctx).unwrap();
        assert_eq!(rendered.app_name.as_str(), "mqtt2dbus");
    }

    #[test]
    fn test_render_app_name_payload_rendered() {
        // The icon is finalized at config load time, not per message;
        // app_name stays payload-rendered (display-label only).
        let env = test_msg_env();
        let ctx = render_ctx(r#"{"camera": "front_door"}"#);

        let topic = Topic {
            pattern: "frigate/events".into(),
            title: tmpl("T"),
            body: tmpl("B"),
            image: None,
            actions: Vec::new(),
            app_name: Some(tmpl("Frigate {{ camera }}")),
            icon: None,
            event_key: None,
            renotify_on: Vec::new(),
            retain: None,
            ignore: Default::default(),
        };

        let rendered = topic.render(&env, &ctx).unwrap();
        assert_eq!(rendered.app_name.as_str(), "Frigate front_door");
    }
}

mod actions {
    use super::*;

    #[test]
    fn test_render_labeled_action() {
        let env = test_msg_env();
        let ctx = render_ctx(r#"{"camera_name": "front_door"}"#);

        let labeled = LabeledAction {
            label: tmpl("Open {{ camera_name }}"),
            action: Action::Url(url_template("https://example.com/{{ camera_name }}")),
        };

        let label = labeled.render_label(&env, &ctx).unwrap();
        assert_eq!(label.as_str(), "Open front_door");
        match &labeled.action {
            Action::Url(url) => {
                assert_eq!(url, &url_template("https://example.com/{{ camera_name }}"))
            }
            _ => panic!("expected an Action::Url"),
        }
    }

    #[test]
    fn test_render_action_command_renders_args() {
        let env = test_msg_env();
        let ctx = render_ctx(r#"{"camera_name": "front_door"}"#);

        let action = Action::Command(CommandAction {
            command: "mpv".to_string(),
            args: vec![
                arg_template("{{ camera_name }}/index.m3u8"),
                arg_template("--gpu-api=opengl"),
            ],
        });

        let rendered = action
            .to_executable(&env, &ctx, &AllowedHosts::default())
            .unwrap();
        match rendered {
            ExecutableAction::Command(ExecutableCommandAction { command, args }) => {
                assert_eq!(command, "mpv");
                assert_eq!(args.len(), 2);
                assert_eq!(args[0].as_str(), "front_door/index.m3u8");
                assert_eq!(args[1].as_str(), "--gpu-api=opengl");
            }
            _ => panic!("expected an ExecutableAction::Command"),
        }
    }

    #[test]
    fn test_render_action_command_does_not_render_command_field() {
        let env = test_msg_env();
        let ctx = render_ctx(r#"{"camera_name": "evil"}"#);
        let action = Action::Command(CommandAction {
            command: "{{ camera_name }}".to_string(),
            args: vec![],
        });
        let rendered = action
            .to_executable(&env, &ctx, &AllowedHosts::default())
            .unwrap();
        match rendered {
            ExecutableAction::Command(ExecutableCommandAction { command, .. }) => {
                assert_eq!(command, "{{ camera_name }}");
            }
            _ => panic!("expected an ExecutableAction::Command"),
        }
    }

    #[test]
    fn test_render_action_url() {
        let env = test_msg_env();
        let ctx = render_ctx(r#"{"camera_name": "front_door"}"#);

        let action = Action::Url(url_template("https://example.com/{{ camera_name }}"));

        let rendered = action
            .to_executable(&env, &ctx, &AllowedHosts::default())
            .unwrap();
        match rendered {
            ExecutableAction::Url(url) => {
                assert_eq!(url.as_str(), "https://example.com/front_door")
            }
            _ => panic!("expected an ExecutableAction::Url"),
        }
    }

    #[test]
    fn test_executable_command_new_rejects_empty() {
        let err = ExecutableCommandAction::new(String::new(), vec![]).unwrap_err();
        assert!(err.contains("must not be empty"));
    }

    #[test]
    fn test_executable_command_new_rejects_null_byte_in_command() {
        let err = ExecutableCommandAction::new("bad\0cmd".into(), vec![]).unwrap_err();
        assert!(err.contains("null byte"));
    }

    #[test]
    fn test_executable_command_new_rejects_long_command() {
        let long = "x".repeat(MAX_COMMAND_AND_ARG_LEN + 1);
        let err = ExecutableCommandAction::new(long, vec![]).unwrap_err();
        assert!(err.contains("max"));
    }

    #[test]
    fn test_executable_command_new_accepts_valid() {
        let rendered_arg = arg_template("-q")
            .render(&test_msg_env(), &Value::UNDEFINED)
            .unwrap();
        let exec = ExecutableCommandAction::new("mpv".into(), vec![rendered_arg]).unwrap();
        assert_eq!(exec.command, "mpv");
        assert_eq!(exec.args[0].as_str(), "-q");
    }

    #[test]
    fn test_render_action_mqtt_renders_payload_against_context() {
        let mut env = test_env(&[("DOOR_TOKEN", "s3cret")]);
        env.add_global(
            "settings",
            Value::from_pairs([("door_prefix", "home/door")]),
        );
        let ctx = render_ctx(r#"{"after": {"camera": "front_door"}}"#);
        let action = Action::Mqtt(MqttAction {
            topic: "home/door/lock/set".to_string(),
            payload: tmpl("{{ after.camera }}:{{ env('DOOR_TOKEN') }}"),
        });
        let rendered = action
            .to_executable(&env, &ctx, &AllowedHosts::default())
            .unwrap();
        match rendered {
            ExecutableAction::Mqtt(ExecutableMqttAction { topic, payload }) => {
                assert_eq!(topic, "home/door/lock/set");
                assert_eq!(payload.as_str(), "front_door:s3cret");
            }
            _ => panic!("expected an ExecutableAction::Mqtt"),
        }
    }

    #[test]
    fn test_render_action_mqtt_topic_not_rendered() {
        let env = test_msg_env();
        let ctx = render_ctx(r#"{"camera": "evil"}"#);
        let action = Action::Mqtt(MqttAction {
            topic: "home/door/lock/set".to_string(),
            payload: tmpl("{{ camera }}"),
        });
        let rendered = action
            .to_executable(&env, &ctx, &AllowedHosts::default())
            .unwrap();
        match rendered {
            ExecutableAction::Mqtt(ExecutableMqttAction { topic, .. }) => {
                assert_eq!(topic, "home/door/lock/set");
            }
            _ => panic!("expected an ExecutableAction::Mqtt"),
        }
    }

    #[test]
    fn test_render_action_mqtt_empty_payload_allowed() {
        let env = test_msg_env();
        let ctx = render_ctx(r#"{"missing": "x"}"#);
        let action = Action::Mqtt(MqttAction {
            topic: "home/door/lock/set".to_string(),
            payload: tmpl("{{ absent }}"),
        });
        let rendered = action
            .to_executable(&env, &ctx, &AllowedHosts::default())
            .unwrap();
        match rendered {
            ExecutableAction::Mqtt(ExecutableMqttAction { payload, .. }) => {
                assert_eq!(payload.as_str(), "");
            }
            _ => panic!("expected an ExecutableAction::Mqtt"),
        }
    }

    #[test]
    fn test_render_action_mqtt_over_cap_payload_rejected() {
        let env = test_msg_env();
        let action = Action::Mqtt(MqttAction {
            topic: "home/door/lock/set".to_string(),
            payload: tmpl("{{ big }}"),
        });
        let ctx = render_ctx(
            &serde_json::json!({"big": "x".repeat(MAX_PUBLISH_PAYLOAD_LEN + 1)}).to_string(),
        );
        let err = action
            .to_executable(&env, &ctx, &AllowedHosts::default())
            .expect_err("over-cap payload should be rejected");
        assert!(
            format!("{err:#}").contains("mqtt action validation failed"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn test_render_action_mqtt_null_byte_payload_rejected() {
        let env = test_msg_env();
        let ctx = render_ctx(r#"{"value": "a\u0000b"}"#);
        let action = Action::Mqtt(MqttAction {
            topic: "home/door/lock/set".to_string(),
            payload: tmpl("{{ value }}"),
        });
        assert!(
            action
                .to_executable(&env, &ctx, &AllowedHosts::default())
                .is_err(),
            "payload with a null byte should be rejected"
        );
    }

    #[test]
    fn test_render_action_mqtt_template_error_propagates() {
        let env = test_msg_env();
        let ctx = render_ctx(r#"{"value": 42}"#);
        let action = Action::Mqtt(MqttAction {
            topic: "home/door/lock/set".to_string(),
            payload: tmpl("{{ value | unknown_filter }}"),
        });
        assert!(
            action
                .to_executable(&env, &ctx, &AllowedHosts::default())
                .is_err(),
            "template error should propagate"
        );
    }

    #[test]
    fn test_executable_mqtt_new_rejects_invalid_topic() {
        let err =
            ExecutableMqttAction::new("home/#/set".into(), Rendered::literal("x")).unwrap_err();
        assert!(err.contains("wildcard"), "unexpected error: {err}");
        let err =
            ExecutableMqttAction::new("home door/set".into(), Rendered::literal("x")).unwrap_err();
        assert!(err.contains("whitespace"), "unexpected error: {err}");
        let err =
            ExecutableMqttAction::new("home/{{x}}/set".into(), Rendered::literal("x")).unwrap_err();
        assert!(err.contains("template syntax"), "unexpected error: {err}");
    }

    #[test]
    fn test_executable_mqtt_new_accepts_valid() {
        let exec =
            ExecutableMqttAction::new("home/door/lock/set".into(), Rendered::literal("unlock"))
                .unwrap();
        assert_eq!(exec.topic, "home/door/lock/set");
        assert_eq!(exec.payload.as_str(), "unlock");
    }

    #[test]
    fn test_render_topic_with_invalid_command_fails_at_click_time() {
        let env = test_msg_env();
        let ctx = render_ctx("{}");

        let topic = Topic {
            pattern: "test".into(),
            title: tmpl("T"),
            body: tmpl("B"),
            image: None,
            actions: vec![LabeledAction {
                label: tmpl("Bad"),
                action: Action::Command(CommandAction {
                    command: String::new(),
                    args: vec![],
                }),
            }],
            app_name: None,
            icon: None,
            event_key: None,
            renotify_on: Vec::new(),
            retain: None,
            ignore: Default::default(),
        };

        // Dispatch-time rendering does not validate action payloads;
        // the invalid command fails only when the action is executed.
        let rendered = topic.render(&env, &ctx).expect("render should succeed");
        let err = rendered.actions[0]
            .action
            .to_executable(&env, &ctx, &AllowedHosts::default())
            .expect_err("click-time validation should reject the empty command");
        assert!(err.to_string().contains("command action validation failed"));
        assert!(format!("{err:#}").contains("must not be empty"));
    }

    #[test]
    fn test_payload_controlled_file_url_passes_render_rejected_at_click() {
        // Dispatch-time rendering keeps the raw action unrendered; the
        // scheme allow-list applies only when the action is rendered at
        // click time.
        let env = test_msg_env();
        let ctx = render_ctx(r#"{"url": "file:///etc/shadow"}"#);

        let topic = Topic {
            pattern: "test".into(),
            title: tmpl("T"),
            body: tmpl("B"),
            image: None,
            actions: vec![LabeledAction {
                label: tmpl("Open"),
                action: Action::Url(url_template("{{ url }}")),
            }],
            app_name: None,
            icon: None,
            event_key: None,
            renotify_on: Vec::new(),
            retain: None,
            ignore: Default::default(),
        };

        let rendered = topic.render(&env, &ctx).expect("render should succeed");
        let action = &rendered.actions[0].action;
        assert!(
            action
                .to_executable(&env, &ctx, &AllowedHosts::default())
                .is_err(),
            "click-time validation should reject the file:// URL"
        );
    }

    #[test]
    fn test_payload_controlled_url_to_allowed_host_passes_at_click() {
        let env = test_msg_env();
        let ctx = render_ctx(r#"{"url": "http://example.com/open"}"#);
        let allowed_hosts = AllowedHosts::from_templates(
            vec![crate::urlpolicy::HostTemplate::new(tmpl("example.com"))],
            &test_load_env(),
        )
        .expect("valid test allow-list");

        let topic = Topic {
            pattern: "test".into(),
            title: tmpl("T"),
            body: tmpl("B"),
            image: None,
            actions: vec![LabeledAction {
                label: tmpl("Open"),
                action: Action::Url(url_template("{{ url }}")),
            }],
            app_name: None,
            icon: None,
            event_key: None,
            renotify_on: Vec::new(),
            retain: None,
            ignore: Default::default(),
        };

        let rendered = topic.render(&env, &ctx).expect("render should succeed");
        let action = &rendered.actions[0].action;
        let executable = action
            .to_executable(&env, &ctx, &allowed_hosts)
            .expect("allowed host should pass click-time validation");
        match executable {
            ExecutableAction::Url(url) => {
                assert_eq!(url.as_str(), "http://example.com/open")
            }
            _ => panic!("expected an ExecutableAction::Url"),
        }
    }
}

/// Literal-prefix rule tests: the rendered arg may start with `-` only
/// when the raw template starts with `-` (author-literal prefix).
mod args {
    use super::*;

    fn render_arg(template: &str, ctx_json: &str) -> Result<RenderedArg> {
        let env = test_msg_env();
        let ctx = render_ctx(ctx_json);
        arg_template(template).render(&env, &ctx)
    }

    #[test]
    fn test_static_dash_arg_passes() {
        assert_eq!(render_arg("-e", "{}").unwrap().as_str(), "-e");
    }

    #[test]
    fn test_payload_minted_flag_rejected() {
        let err = render_arg("{{ x }}", r#"{"x": "--no-config"}"#).unwrap_err();
        assert!(err.to_string().contains("flag injection"), "got: {err}");
    }

    #[test]
    fn test_literal_prefix_before_expression_passes() {
        let rendered = render_arg("--url={{ x }}", r#"{"x": "evil"}"#).unwrap();
        assert_eq!(rendered.as_str(), "--url=evil");
    }

    #[test]
    fn test_leading_literal_text_hides_payload_flag() {
        let rendered = render_arg("foo{{ x }}", r#"{"x": "--flag"}"#).unwrap();
        assert_eq!(rendered.as_str(), "foo--flag");
    }

    #[test]
    fn test_payload_rendering_without_leading_dash_passes() {
        let rendered = render_arg("{{ x }}", r#"{"x": "normal"}"#).unwrap();
        assert_eq!(rendered.as_str(), "normal");
    }

    #[test]
    fn test_template_that_is_exactly_a_dash_passes() {
        let rendered = render_arg("-", "{}").unwrap();
        assert_eq!(rendered.as_str(), "-");
    }

    #[test]
    fn test_empty_render_passes() {
        let rendered = render_arg("{{ x }}", r#"{"x": ""}"#).unwrap();
        assert_eq!(rendered.as_str(), "");
    }

    #[test]
    fn test_whitespace_control_does_not_grant_trust() {
        // `{{-` starts with `{`, not `-`, so the rendered output is not
        // trusted even though the expression is payload-controlled.
        let err = render_arg("{{- x }}", r#"{"x": "--flag"}"#).unwrap_err();
        assert!(err.to_string().contains("flag injection"), "got: {err}");
        let rendered = render_arg("{{- x }}", r#"{"x": "ok"}"#).unwrap();
        assert_eq!(rendered.as_str(), "ok");
    }

    #[test]
    fn test_arg_template_rejects_null_byte_in_rendered_arg() {
        // NUL arrives via the payload context; the literal-prefix rule is
        // not triggered, the null-byte check is.
        let err = render_arg("{{ x }}", r#"{"x": "a\u0000b"}"#).unwrap_err();
        assert!(err.to_string().contains("null byte"), "got: {err}");
    }

    #[test]
    fn test_arg_template_rejects_over_length_arg() {
        let long = arg_template(&"x".repeat(MAX_COMMAND_AND_ARG_LEN + 1));
        let err = long.render(&test_msg_env(), &render_ctx("{}")).unwrap_err();
        assert!(err.to_string().contains("max"), "got: {err}");
    }

    #[test]
    fn test_end_to_end_hostile_payload_rejected() {
        let env = test_msg_env();
        let ctx = render_ctx(r#"{"x": "--config=/evil"}"#);
        let action = Action::Command(CommandAction {
            command: "someapp".to_string(),
            args: vec![arg_template("{{ x }}")],
        });
        let err = action
            .to_executable(&env, &ctx, &AllowedHosts::default())
            .unwrap_err();
        assert!(err.to_string().contains("flag injection"), "got: {err}");
    }

    #[test]
    fn test_end_to_end_literal_prefixed_template_passes() {
        let env = test_msg_env();
        let ctx = render_ctx(r#"{"x": "opengl"}"#);
        let action = Action::Command(CommandAction {
            command: "someapp".to_string(),
            args: vec![arg_template("--gpu-api={{ x }}")],
        });
        let rendered = action
            .to_executable(&env, &ctx, &AllowedHosts::default())
            .unwrap();
        match rendered {
            ExecutableAction::Command(ExecutableCommandAction { command, args }) => {
                assert_eq!(command, "someapp");
                assert_eq!(args[0].as_str(), "--gpu-api=opengl");
            }
            _ => panic!("expected an ExecutableAction::Command"),
        }
    }
}

mod url_template {
    use super::*;

    fn render_url(
        template: &str,
        ctx_json: &str,
        allowed_hosts: &AllowedHosts,
    ) -> Result<Rendered> {
        let env = test_msg_env();
        let ctx = render_ctx(ctx_json);
        url_template(template).render(&env, &ctx, allowed_hosts)
    }

    #[test]
    fn test_url_scheme_http_allowed() {
        let rendered = render_url("http://example.com", r#"{}"#, &AllowedHosts::default()).unwrap();
        assert_eq!(rendered.as_str(), "http://example.com");
    }

    #[test]
    fn test_url_scheme_https_allowed() {
        let rendered =
            render_url("https://example.com", r#"{}"#, &AllowedHosts::default()).unwrap();
        assert_eq!(rendered.as_str(), "https://example.com");
    }

    #[test]
    fn test_url_scheme_file_rejected() {
        assert!(render_url("file:///etc/passwd", r#"{}"#, &AllowedHosts::default()).is_err());
    }

    #[test]
    fn test_url_scheme_custom_app_rejected() {
        assert!(render_url("myapp://open/something", r#"{}"#, &AllowedHosts::default()).is_err());
    }

    #[test]
    fn test_url_scheme_payload_controlled_rejected() {
        // Simulates a compromised publisher injecting a file:// URL through the `{{ url }}` template.
        assert!(
            render_url(
                "{{ url }}",
                r#"{"url": "file:///etc/shadow"}"#,
                &AllowedHosts::default()
            )
            .is_err()
        );
    }

    #[test]
    fn test_url_scheme_invalid_url_rejected() {
        assert!(render_url("not a url", r#"{}"#, &AllowedHosts::default()).is_err());
    }

    #[test]
    fn test_payload_controlled_url_to_disallowed_host_rejected() {
        let allowed_hosts = AllowedHosts::from_templates(
            vec![crate::urlpolicy::HostTemplate::new(tmpl("example.com"))],
            &test_load_env(),
        )
        .expect("valid test allow-list");
        let err = render_url(
            "{{ url }}",
            r#"{"url": "http://169.254.169.254/latest/meta-data"}"#,
            &allowed_hosts,
        )
        .expect_err("validation should reject the disallowed host");
        assert!(err.to_string().contains("allowed_hosts"), "got: {err}");
    }

    #[test]
    fn test_url_template_on_allowed_host_returns_rendered_url() {
        let allowed_hosts = AllowedHosts::from_templates(
            vec![crate::urlpolicy::HostTemplate::new(tmpl("example.com"))],
            &test_load_env(),
        )
        .expect("valid test allow-list");
        let rendered = render_url(
            "https://example.com/{{ id }}",
            r#"{"id": "42"}"#,
            &allowed_hosts,
        )
        .unwrap();
        assert_eq!(rendered.as_str(), "https://example.com/42");
    }

    #[test]
    fn test_url_template_render_failure_carries_context() {
        let err = render_url("{{ unclosed", r#"{}"#, &AllowedHosts::default())
            .expect_err("broken template should fail");
        assert!(
            err.to_string()
                .contains("failed to render action URL template"),
            "got: {err}"
        );
    }
}

mod environments {
    use super::*;

    #[test]
    fn test_render_env_function_resolves_var() {
        let env = test_env(&[("MY_VAR", "render_value")]);
        let ctx = render_ctx("{}");

        let topic = Topic {
            pattern: "t".into(),
            title: tmpl("{{ env('MY_VAR') }}"),
            body: tmpl("b"),
            image: None,
            actions: Vec::new(),
            app_name: None,
            icon: None,
            event_key: None,
            renotify_on: Vec::new(),
            retain: None,
            ignore: Default::default(),
        };

        let rendered = topic.render(&env, &ctx).unwrap();
        assert_eq!(rendered.title.as_str(), "render_value");
    }

    #[test]
    fn test_render_env_function_missing_var_empty() {
        let env = test_env(&[]);
        let ctx = render_ctx("{}");

        let topic = Topic {
            pattern: "t".into(),
            title: tmpl("[{{ env('DOES_NOT_EXIST') }}]"),
            body: tmpl("b"),
            image: None,
            actions: Vec::new(),
            app_name: None,
            icon: None,
            event_key: None,
            renotify_on: Vec::new(),
            retain: None,
            ignore: Default::default(),
        };

        let rendered = topic.render(&env, &ctx).unwrap();
        assert_eq!(rendered.title.as_str(), "[]");
    }

    #[test]
    fn test_render_env_function_no_recursion() {
        let env = test_env(&[("RECUR", "{{ env('OTHER') }}")]);
        let ctx = render_ctx("{}");

        let topic = Topic {
            pattern: "t".into(),
            title: tmpl("{{ env('RECUR') }}"),
            body: tmpl("b"),
            image: None,
            actions: Vec::new(),
            app_name: None,
            icon: None,
            event_key: None,
            renotify_on: Vec::new(),
            retain: None,
            ignore: Default::default(),
        };

        let rendered = topic.render(&env, &ctx).unwrap();
        // The function returns the raw string; it is NOT re-parsed as a template.
        assert_eq!(rendered.title.as_str(), "{{ env('OTHER') }}");
    }

    #[test]
    fn test_render_read_function_reads_file() {
        let mut file = tempfile::NamedTempFile::new().expect("failed to create temp file");
        use std::io::Write;
        file.write_all(b"my_secret_value\n")
            .expect("failed to write temp file");

        let env = test_env_with_read();
        let ctx = render_ctx("{}");

        // `read()` is a load-time capability: it is exercised through a
        // plain Template rendered by the load environment, not through
        // `Topic::render` (which only accepts a MessageEnvironment).
        let template = tmpl(&format!("{{{{ read('{}') }}}}", file.path().display()));
        let rendered = env.render(&template, &ctx).unwrap();
        assert_eq!(rendered.as_str(), "my_secret_value");
    }

    #[test]
    fn test_render_read_function_missing_file_empty() {
        // Create a temp file then delete it, leaving a unique non-existent path.
        let temp = tempfile::NamedTempFile::new().expect("failed to create temp file");
        let path = temp.path().to_path_buf();
        std::fs::remove_file(&path).expect("failed to remove temp file");

        let env = test_env_with_read();
        let ctx = render_ctx("{}");

        let template = tmpl(&format!("[{{{{ read('{}') }}}}]", path.display()));
        let rendered = env.render(&template, &ctx).unwrap();
        assert_eq!(rendered.as_str(), "[]");
    }

    #[test]
    fn test_render_read_function_trims_trailing_newline() {
        let mut file = tempfile::NamedTempFile::new().expect("failed to create temp file");
        use std::io::Write;
        file.write_all(b"line1\nline2\n")
            .expect("failed to write temp file");

        let env = test_env_with_read();
        let ctx = render_ctx("{}");

        let template = tmpl(&format!("[{{{{ read('{}') }}}}]", file.path().display()));
        let rendered = env.render(&template, &ctx).unwrap();
        // Only the final trailing newline is trimmed; internal newlines preserved.
        assert_eq!(rendered.as_str(), "[line1\nline2]");
    }

    #[test]
    fn test_newtype_render_delegates_to_template_render() {
        // Both newtypes delegate `Template` rendering to `Template::render`.
        let load_env = test_load_env();
        let message_env = test_msg_env();
        let ctx = render_ctx(r#"{"k": "v"}"#);
        assert_eq!(
            load_env.render(&tmpl("static"), &ctx).unwrap().as_str(),
            "static"
        );
        assert_eq!(
            message_env.render(&tmpl("{{ k }}"), &ctx).unwrap().as_str(),
            "v"
        );
    }

    #[test]
    fn test_message_environment_has_env_but_not_read() {
        let env = build_message_environment();
        let ctx = render_ctx("{}");

        assert!(
            env.test_environment()
                .render_str("[{{ env('NO_SUCH_VAR') }}]", &ctx)
                .is_ok()
        );
        let err = env
            .test_environment()
            .render_str("{{ read('/etc/hostname') }}", &ctx)
            .expect_err("read() must not be callable in the message environment");
        assert!(err.to_string().contains("unknown"), "got: {err}");
    }

    #[test]
    fn test_load_environment_has_env_and_read() {
        let mut file = tempfile::NamedTempFile::new().expect("failed to create temp file");
        use std::io::Write;
        file.write_all(b"load-secret\n")
            .expect("failed to write temp file");

        let env = build_load_environment();
        let ctx = render_ctx("{}");

        assert!(
            env.environment()
                .render_str("[{{ env('NO_SUCH_VAR') }}]", &ctx)
                .is_ok()
        );
        assert_eq!(
            env.environment()
                .render_str(
                    &format!("{{{{ read('{}') }}}}", file.path().display()),
                    &ctx
                )
                .unwrap(),
            "load-secret"
        );
    }

    #[test]
    fn test_load_environment_reads_file_via_template_render() {
        let mut file = tempfile::NamedTempFile::new().expect("failed to create temp file");
        use std::io::Write;
        file.write_all(b"secret-from-file\n")
            .expect("failed to write temp file");

        let env = build_load_environment();
        let ctx = render_ctx("{}");
        let template = tmpl(&format!("{{{{ read('{}') }}}}", file.path().display()));
        let rendered = env.render(&template, &ctx).unwrap();
        assert_eq!(rendered.as_str(), "secret-from-file");
    }
}
