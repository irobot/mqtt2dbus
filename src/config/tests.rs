use super::mqtt::RenderedTls;
use super::topic::{IconTemplate, Port, PortError, TopicPattern};
use super::*;
use crate::path::DottedPath;
use crate::render::{ArgTemplate, UrlTemplate};
use crate::secrets::SecretString;
use crate::template::Template;
use minijinja::Environment;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

fn tpl(s: &str) -> Template {
    s.into()
}

fn arg(s: &str) -> ArgTemplate {
    ArgTemplate::new(tpl(s))
}

fn url_tpl(s: &str) -> UrlTemplate {
    UrlTemplate::new(tpl(s))
}

fn icon_tpl(s: &str) -> IconTemplate {
    IconTemplate::new(tpl(s))
}

fn rendered(s: &str) -> Rendered {
    Rendered::literal(s)
}

/// `Option<Rendered>` → `Option<&str>` for concise assertions.
fn rstr(opt: &Option<Rendered>) -> Option<&str> {
    opt.as_ref().map(Rendered::as_str)
}

fn secret(s: &str) -> SecretString {
    SecretString::new(Rendered::literal(s))
}

/// `Option<SecretString>` → `Option<&str>` for concise assertions.
fn rsecret(opt: &Option<SecretString>) -> Option<&str> {
    opt.as_ref().map(SecretString::as_str)
}

fn pattern(s: &str) -> TopicPattern {
    s.into()
}

fn dotted(s: &str) -> DottedPath {
    s.into()
}

fn port_n(v: u16) -> Port {
    Port::try_from(v).expect("test port should be valid")
}

/// Format an error with its full cause chain. `Display` on an anyhow
/// error shows only the outermost context, hiding the underlying
/// deserialization/validation message we want to assert on.
fn err_chain(err: &anyhow::Error) -> String {
    let mut msg = err.to_string();
    let mut source = err.source();
    while let Some(src) = source {
        msg.push_str(": ");
        msg.push_str(&src.to_string());
        source = src.source();
    }
    msg
}

/// Create a uniquely-named temp file with the given contents and a .toml suffix.
fn write_temp_config(contents: &str) -> tempfile::NamedTempFile {
    let mut builder = tempfile::Builder::new();
    builder.suffix(".toml");
    let mut file = builder.tempfile().expect("failed to create temp config");
    use std::io::Write;
    file.write_all(contents.as_bytes())
        .expect("failed to write temp config");
    file
}

/// Create a uniquely-named temp file with the given contents and a .json suffix.
fn write_temp_json_config(contents: &str) -> tempfile::NamedTempFile {
    let mut builder = tempfile::Builder::new();
    builder.suffix(".json");
    let mut file = builder
        .tempfile()
        .expect("failed to create temp json config");
    use std::io::Write;
    file.write_all(contents.as_bytes())
        .expect("failed to write temp json config");
    file
}

/// Build a load-time environment with an `env()` function backed by
/// the provided map — no global process env involved.
fn test_env(vars: &[(&str, &str)]) -> LoadEnvironment {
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
    LoadEnvironment::from_environment_for_test(env)
}

/// Fresh empty load environment for tests that do not need any
/// template functions.
fn test_load_env() -> LoadEnvironment {
    LoadEnvironment::empty_for_test()
}

const VALID_CONFIG: &str = r#"
        [settings]
        camera = "front_door"

        [[topics]]
        match = "frigate/events"
        title = "Front door event"
        body = "Someone is at the front door"

        [mqtt]
        host = "localhost"
    "#;

const VALID_JSON_CONFIG: &str = r#"{
        "settings": {"camera": "front_door"},
        "topics": [{"match": "frigate/events", "title": "Front door event", "body": "Someone is at the front door"}],
        "mqtt": {"host": "localhost"}
    }"#;

const TOPICS_ONLY_JSON: &str = r#"{
        "topics": [{"match": "frigate/events", "title": "Front door event", "body": "Someone is at the front door"}]
    }"#;

mod patterns {
    use super::*;

    #[test]
    fn test_exact_match() {
        assert!(pattern("frigate/events").matches("frigate/events"));
        assert!(!pattern("frigate/events").matches("frigate/other"));
        // A shared prefix is not a match: exact means the whole topic.
        assert!(!pattern("frigate/events").matches("frigate/events2"));
    }

    #[test]
    fn test_wildcard_match() {
        assert!(
            pattern("homeassistant/notifications/#").matches("homeassistant/notifications/kitchen")
        );
        assert!(pattern("homeassistant/notifications/#").matches("homeassistant/notifications"));
        assert!(!pattern("homeassistant/notifications/#").matches("homeassistant/something/else"));
    }

    #[test]
    fn test_wildcard_nested_match() {
        // `/#` should match all descendants, not just direct children
        assert!(pattern("frigate/events/#").matches("frigate/events/camera1"));
        assert!(pattern("frigate/events/#").matches("frigate/events/camera1/subdir"));
    }

    #[test]
    fn test_wildcard_prefix_boundary() {
        // Must not match similarly-prefixed topics that aren't real children
        assert!(!pattern("frigate/events/#").matches("frigate/events-other"));
        assert!(!pattern("frigate/events/#").matches("frigate"));
    }

    #[test]
    fn test_validate_pattern_exact_ok() {
        assert!(validate_topic_pattern(&pattern("frigate/events")).is_ok());
        assert!(validate_topic_pattern(&pattern("a/b/c")).is_ok());
        assert!(validate_topic_pattern(&pattern("single")).is_ok());
    }

    #[test]
    fn test_validate_pattern_trailing_hash_ok() {
        assert!(validate_topic_pattern(&pattern("frigate/#")).is_ok());
        assert!(validate_topic_pattern(&pattern("a/b/c/#")).is_ok());
    }

    #[test]
    fn test_validate_pattern_plus_rejected() {
        for candidate in ["frigate/+", "+/events", "a/+/c"] {
            let err =
                validate_topic_pattern(&pattern(candidate)).expect_err("'+' should be rejected");
            assert!(
                err.to_string().contains("unsupported wildcard '+'"),
                "error should mention the unsupported '+' reason, got: {err}"
            );
        }
    }

    #[test]
    fn test_validate_pattern_bare_hash_rejected() {
        let err = validate_topic_pattern(&pattern("#")).expect_err("bare '#' should be rejected");
        assert!(
            err.to_string().contains("'#' in an unsupported position"),
            "error should mention the unsupported-position reason, got: {err}"
        );
    }

    #[test]
    fn test_validate_pattern_mid_hash_rejected() {
        for candidate in ["frigate/#/events", "#/frigate/events"] {
            let err = validate_topic_pattern(&pattern(candidate))
                .expect_err("mid-pattern '#' should be rejected");
            assert!(
                err.to_string().contains("'#' in an unsupported position"),
                "error should mention the unsupported-position reason, got: {err}"
            );
        }
    }

    #[test]
    fn test_validate_pattern_multiple_hash_rejected() {
        for candidate in ["a/#/b/#", "#/#"] {
            let err = validate_topic_pattern(&pattern(candidate))
                .expect_err("multiple '#' wildcards should be rejected");
            assert!(
                err.to_string().contains("multiple '#' wildcards"),
                "error should mention the multiple-'#' reason, got: {err}"
            );
        }
    }

    #[test]
    fn test_load_rejects_plus_wildcard() -> Result<()> {
        let path =
            write_temp_config("[[topics]]\nmatch = \"frigate/+\"\ntitle = \"t\"\nbody = \"b\"\n");
        let err = load_config_files(&[path.path().to_path_buf()], &test_load_env())
            .expect_err("pattern with '+' should be rejected at load time");
        let chain = err_chain(&err);
        assert!(
            chain.contains("unsupported wildcard '+"),
            "error should mention the unsupported '+', got: {chain}"
        );
        Ok(())
    }

    #[test]
    fn test_load_accepts_trailing_hash() -> Result<()> {
        let path = write_temp_config(
            r#"
                [settings]

                [[topics]]
                match = "frigate/events/#"
                title = "t"
                body = "b"

                [mqtt]
                host = "localhost"
            "#,
        );
        let config = load_config_files(&[path.path().to_path_buf()], &test_load_env())?;
        assert_eq!(config.topics[0].rule.pattern.as_str(), "frigate/events/#");
        Ok(())
    }
}

mod topics {
    use super::*;

    #[test]
    fn test_topic_parses_match_key() {
        let raw = r#"
            match = "frigate/events"
            title = "Front door"
            body = "Someone is home"
        "#;
        let topic: Topic = toml::from_str(raw).unwrap();

        assert_eq!(topic.pattern.as_str(), "frigate/events");
        assert_eq!(topic.title, tpl("Front door"));
        assert_eq!(topic.body, tpl("Someone is home"));
    }

    #[test]
    fn test_topic_missing_required_fields_error() {
        let no_match = r#"
        title = "t"
        body = "b"
        "#;

        let no_title = r#"
        match = "t"
        body = "b"
        "#;

        let no_body = r#"
        match = "t"
        title = "s"
        "#;

        for (name, raw, missing) in [
            ("no_match", no_match, "match"),
            ("no_title", no_title, "title"),
            ("no_body", no_body, "body"),
        ] {
            let err = toml::from_str::<Topic>(raw)
                .expect_err(&format!("{name}: missing field should fail to parse"));
            let msg = err.to_string();
            assert!(
                msg.contains(&format!("missing field `{missing}`")),
                "{name}: error should name the missing `{missing}` field, got: {msg}"
            );
        }
    }

    #[test]
    fn test_topic_optional_fields_default() {
        let raw = r#"
        match = "a"
        title = "t"
        body = "b"
        "#;
        let topic: Topic = toml::from_str(raw).unwrap();

        // Every serde-defaulted field on a minimal topic rule.
        assert!(topic.image.is_none());
        assert!(topic.actions.is_empty());
        assert!(topic.app_name.is_none());
        assert!(topic.icon.is_none());
        assert_eq!(topic.event_key, None);
        assert!(topic.renotify_on.is_empty());
        assert_eq!(topic.retain, None);
        assert!(topic.ignore.is_empty());
        // The derived default, not a serde default.
        assert_eq!(topic.retain_strategy(), RetainStrategy::Last);
    }

    #[test]
    fn test_topic_reject_unknown_fields() {
        let raw = r#"
        match = "a"
        title = "t"
        body = "b"
        pattern = "e"
        "#;

        let result = toml::from_str::<Topic>(raw);
        let err = result.expect_err("unknown field should be rejected by deny_unknown_fields");
        assert!(
            err.to_string().contains("pattern"),
            "error message should mention the unknown field name, got: {err}"
        );
    }

    #[test]
    fn test_topic_event_fields_parse() {
        let raw = r#"
        match = "frigate/events"
        title = "t"
        body = "b"
        event_key = "after.id"
        renotify_on = ["after.severity"]
        retain = "first"
        "#;
        let topic: Topic = toml::from_str(raw).unwrap();

        assert_eq!(topic.event_key, Some(dotted("after.id")));
        assert_eq!(topic.renotify_on, vec![dotted("after.severity")]);
        assert_eq!(topic.retain, Some(RetainStrategy::First));
        assert_eq!(topic.retain_strategy(), RetainStrategy::First);

        let raw_last = r#"
        match = "frigate/events"
        title = "t"
        body = "b"
        event_key = "after.id"
        retain = "last"
        "#;
        let topic: Topic = toml::from_str(raw_last).unwrap();
        assert_eq!(topic.retain, Some(RetainStrategy::Last));
        assert_eq!(topic.retain_strategy(), RetainStrategy::Last);
    }

    #[test]
    fn test_retain_strategy_unknown_variant_rejected() {
        // An unknown strategy name must be rejected rather than silently ignored.
        let raw = r#"
        match = "a"
        title = "t"
        body = "b"
        event_key = "after.id"
        retain = "merge"
        "#;
        let err =
            toml::from_str::<Topic>(raw).expect_err("unknown retain strategy should be rejected");
        assert!(
            err.to_string().contains("merge"),
            "error should mention the unknown variant, got: {err}"
        );
    }

    #[test]
    fn test_topic_event_field_typo_rejected() {
        let raw = r#"
        match = "a"
        title = "t"
        body = "b"
        eventkey = "after.id"
        "#;
        let err = toml::from_str::<Topic>(raw)
            .expect_err("typo'd field should be rejected by deny_unknown_fields");
        assert!(
            err.to_string().contains("eventkey"),
            "error should mention the unknown field name, got: {err}"
        );
    }

    #[test]
    fn test_renotify_on_without_event_key_rejected_at_load() -> Result<()> {
        let path = write_temp_config(
            "[[topics]]\nmatch = \"frigate/events\"\ntitle = \"t\"\nbody = \"b\"\nrenotify_on = [\"after.severity\"]\n",
        );
        let err = load_config_files(&[path.path().to_path_buf()], &test_load_env())
            .expect_err("renotify_on without event_key should fail to load");
        let chain = err_chain(&err);
        assert!(
            chain.contains("renotify_on") && chain.contains("event_key"),
            "error should mention both fields, got: {chain}"
        );
        Ok(())
    }

    #[test]
    fn test_retain_without_event_key_rejected_at_load() -> Result<()> {
        let path = write_temp_config(
            "[[topics]]\nmatch = \"frigate/events\"\ntitle = \"t\"\nbody = \"b\"\nretain = \"first\"\n",
        );
        let err = load_config_files(&[path.path().to_path_buf()], &test_load_env())
            .expect_err("retain without event_key should fail to load");
        let chain = err_chain(&err);
        assert!(
            chain.contains("retain") && chain.contains("event_key"),
            "error should mention both fields, got: {chain}"
        );
        Ok(())
    }

    #[test]
    fn test_invalid_event_paths_rejected_at_load() -> Result<()> {
        for bad_path in ["", "a..b", "a[x]", "a[0][1]"] {
            let topic_toml = format!(
                "[[topics]]\nmatch = \"frigate/events\"\ntitle = \"t\"\nbody = \"b\"\nevent_key = {bad_path:?}\n"
            );
            let path = write_temp_config(&topic_toml);
            let err = load_config_files(&[path.path().to_path_buf()], &test_load_env())
                .expect_err("invalid event_key path should fail to load");
            let chain = err_chain(&err);
            assert!(
                chain.contains("event_key"),
                "error should mention the offending field, got: {chain}"
            );

            let topic_toml = format!(
                "[[topics]]\nmatch = \"frigate/events\"\ntitle = \"t\"\nbody = \"b\"\nevent_key = \"after.id\"\nrenotify_on = [{bad_path:?}]\n"
            );
            let path = write_temp_config(&topic_toml);
            let err = load_config_files(&[path.path().to_path_buf()], &test_load_env())
                .expect_err("invalid renotify_on path should fail to load");
            let chain = err_chain(&err);
            assert!(
                chain.contains("renotify_on"),
                "error should mention the offending field, got: {chain}"
            );

            // No event_key here: `ignore` validation must not be
            // skipped by the keyless early return.
            let topic_toml = format!(
                "[[topics]]\nmatch = \"frigate/events\"\ntitle = \"t\"\nbody = \"b\"\nignore = {{ {bad_path:?} = [\"x\"] }}\n"
            );
            let path = write_temp_config(&topic_toml);
            let err = load_config_files(&[path.path().to_path_buf()], &test_load_env())
                .expect_err("invalid ignore path should fail to load");
            let chain = err_chain(&err);
            assert!(
                chain.contains("ignore"),
                "error should mention the offending field, got: {chain}"
            );
        }
        Ok(())
    }

    #[test]
    fn test_valid_event_fields_load() -> Result<()> {
        let path = write_temp_config(
            "[[topics]]\nmatch = \"frigate/events\"\ntitle = \"t\"\nbody = \"b\"\nevent_key = \"after.data.detections[0]\"\nrenotify_on = [\"after.severity\", \"after.end_time\"]\nretain = \"last\"\n",
        );
        let config = load_config_files(&[path.path().to_path_buf()], &test_load_env())?;

        let topic = &config.topics[0].rule;
        assert_eq!(topic.event_key, Some(dotted("after.data.detections[0]")));
        assert_eq!(
            topic.renotify_on,
            vec![dotted("after.severity"), dotted("after.end_time")]
        );
        assert_eq!(topic.retain_strategy(), RetainStrategy::Last);
        Ok(())
    }

    #[test]
    fn test_topic_ignore_parsed_from_toml_inline_table() {
        let raw = r#"
            match = "frigate/events"
            title = "t"
            body = "b"
            ignore = { "after.data.person" = ["me", "alice"] }
            "#;
        let topic: Topic = toml::from_str(raw).unwrap();
        assert_eq!(
            topic.ignore,
            BTreeMap::from([(
                dotted("after.data.person"),
                vec!["me".to_string(), "alice".to_string()],
            )])
        );
    }

    #[test]
    fn test_topic_ignore_parsed_from_toml_sub_table() {
        let raw = r#"
            match = "frigate/events"
            title = "t"
            body = "b"
            [ignore]
            "after.data.person" = ["me"]
            "#;
        let topic: Topic = toml::from_str(raw).unwrap();
        assert_eq!(
            topic.ignore,
            BTreeMap::from([(dotted("after.data.person"), vec!["me".to_string()])])
        );
    }

    #[test]
    fn test_topic_ignore_parsed_from_json() -> Result<()> {
        let path = write_temp_json_config(
            r#"{"topics": [{"match": "frigate/events", "title": "t", "body": "b", "ignore": {"after.data.person": ["me", "alice"]}}], "mqtt": {"host": "localhost"}}"#,
        );
        let config = load_config_files(&[path.path().to_path_buf()], &test_load_env())?;
        assert_eq!(
            config.topics[0].rule.ignore,
            BTreeMap::from([(
                dotted("after.data.person"),
                vec!["me".to_string(), "alice".to_string()],
            )])
        );
        Ok(())
    }

    #[test]
    fn test_topic_ignore_without_event_key_loads() -> Result<()> {
        let path = write_temp_config(
            "[[topics]]\nmatch = \"frigate/events\"\ntitle = \"t\"\nbody = \"b\"\nignore = { \"after.data.person\" = [\"me\"] }\n",
        );
        let config = load_config_files(&[path.path().to_path_buf()], &test_load_env())?;
        assert_eq!(config.topics[0].rule.event_key, None);
        assert_eq!(
            config.topics[0].rule.ignore,
            BTreeMap::from([(dotted("after.data.person"), vec!["me".to_string()])])
        );
        Ok(())
    }

    #[test]
    fn test_topic_ignore_empty_literal_list_rejected() {
        let path = write_temp_config(
            "[[topics]]\nmatch = \"frigate/events\"\ntitle = \"t\"\nbody = \"b\"\nignore = { \"after.data.person\" = [] }\n",
        );
        let err = load_config_files(&[path.path().to_path_buf()], &test_load_env())
            .expect_err("empty ignore literal list should fail to load");
        let chain = err_chain(&err);
        assert!(
            chain.contains("ignore"),
            "error should mention the offending field, got: {chain}"
        );
    }

    #[test]
    fn test_topic_ignore_non_string_literal_rejected() {
        let raw = r#"
            match = "frigate/events"
            title = "t"
            body = "b"
            ignore = { "after.x" = [42] }
            "#;
        let result = toml::from_str::<Topic>(raw);
        assert!(
            result.is_err(),
            "non-string ignore literal should fail to parse"
        );
    }

    #[test]
    fn test_topic_app_name_and_icon_parsed() {
        let raw = r#"
            match = "frigate/events"
            title = "Front door"
            body = "Someone is home"
            app_name = "Frigate"
            icon = "video-camera"
        "#;
        let topic: Topic = toml::from_str(raw).unwrap();

        assert_eq!(topic.app_name, Some(tpl("Frigate")));
        assert_eq!(topic.icon, Some(icon_tpl("video-camera")));
    }
}

mod actions {
    use super::*;

    #[test]
    fn test_action_url() {
        let action: Action =
            serde_json::from_str(r#"{"navigate": "https://example.com"}"#).unwrap();
        let Action::Url(u) = action else {
            panic!("expected Action::Url");
        };
        assert_eq!(u, url_tpl("https://example.com"));
        let action: Action = toml::from_str(r#"navigate = "https://example.com""#).unwrap();
        let Action::Url(u) = action else {
            panic!("expected Action::Url");
        };
        assert_eq!(u, url_tpl("https://example.com"));
    }

    #[test]
    fn test_action_command_with_args() {
        let action: Action = serde_json::from_str(
            r#"{"exec": {"command": "somecommand", "args": ["-e", "display notification"]}}"#,
        )
        .unwrap();
        let Action::Command(CommandAction { command, args }) = action else {
            panic!("expected Action::Command");
        };
        assert_eq!(command, "somecommand");
        assert_eq!(args, vec![arg("-e"), arg("display notification")]);
    }

    #[test]
    fn test_action_command_without_args() {
        // Requires #[serde(default)] on args in the Command variant.
        let action: Action = serde_json::from_str(r#"{"exec": {"command": "mpv"}}"#).unwrap();
        let Action::Command(CommandAction { command, args }) = action else {
            panic!("expected Action::Command");
        };
        assert_eq!(command, "mpv");
        assert!(args.is_empty());
    }

    #[test]
    fn test_action_mqtt_json() {
        let action: Action = serde_json::from_str(
                r#"{"publish": {"topic": "home/door/lock/set", "payload": "{{ after.camera }}:unlock"}}"#,
            )
            .unwrap();
        let Action::Mqtt(MqttAction { topic, payload }) = action else {
            panic!("expected Action::Mqtt");
        };
        assert_eq!(topic, "home/door/lock/set");
        assert_eq!(payload, tpl("{{ after.camera }}:unlock"));
    }

    #[test]
    fn test_action_mqtt_toml() {
        let action: Action =
            toml::from_str(r#"publish = { topic = "home/door/lock/set", payload = "unlock" }"#)
                .unwrap();
        let Action::Mqtt(MqttAction { topic, payload }) = action else {
            panic!("expected Action::Mqtt");
        };
        assert_eq!(topic, "home/door/lock/set");
        assert_eq!(payload, tpl("unlock"));
    }

    #[test]
    fn test_action_mqtt_preserves_topic_verbatim_at_parse() {
        // Parsing only: template delimiters in a literal topic are
        // preserved here and rejected later, at load time.
        let action: Action = serde_json::from_str(
            r#"{"publish": {"topic": "home/{{ after.camera }}/set", "payload": "unlock"}}"#,
        )
        .unwrap();
        let Action::Mqtt(MqttAction { topic, .. }) = action else {
            panic!("expected Action::Mqtt");
        };
        assert_eq!(topic, "home/{{ after.camera }}/set");
    }

    #[test]
    fn test_action_mqtt_requires_topic_and_payload() {
        let result: Result<Action, _> =
            serde_json::from_str(r#"{"publish": {"topic": "home/door/set"}}"#);
        assert!(result.is_err(), "missing payload should be rejected");
        let result: Result<Action, _> =
            serde_json::from_str(r#"{"publish": {"payload": "unlock"}}"#);
        assert!(result.is_err(), "missing topic should be rejected");
        let result: Result<Action, _> =
            serde_json::from_str(r#"{"publish": {"topic": 123, "payload": "unlock"}}"#);
        assert!(result.is_err(), "non-string topic should be rejected");
        let result: Result<Action, _> = serde_json::from_str(r#"{"topic": "home/door/set"}"#);
        assert!(
            result.is_err(),
            "bare top-level topic is an unknown variant"
        );
    }

    #[test]
    fn test_action_two_variants_rejected() {
        let result: Result<Action, _> = serde_json::from_str(
            r#"{"navigate": "https://example.com", "publish": {"topic": "home/door/set", "payload": "unlock"}}"#,
        );
        assert!(result.is_err(), "navigate + publish should be rejected");
        let result: Result<Action, _> = serde_json::from_str(
            r#"{"exec": {"command": "mpv"}, "publish": {"topic": "home/door/set", "payload": "unlock"}}"#,
        );
        assert!(result.is_err(), "exec + publish should be rejected");
        let result: Result<Action, _> = serde_json::from_str(
            r#"{"navigate": "https://example.com", "exec": {"command": "mpv"}}"#,
        );
        assert!(result.is_err(), "navigate + exec should be rejected");
    }

    #[test]
    fn test_validate_publish_topic_accepts_valid() {
        for topic in ["home/door/lock/set", "single", "a/b/c", "home-1/door_2"] {
            assert!(
                validate_publish_topic(topic).is_ok(),
                "'{topic}' should be accepted"
            );
        }
    }

    #[test]
    fn test_validate_publish_topic_rejects_wildcards_and_empty() {
        for topic in ["", "home/#", "home/door/+", "#", "+", "home/#/set"] {
            let err = validate_publish_topic(topic).expect_err("should be rejected");
            assert!(!err.is_empty());
        }
    }

    #[test]
    fn test_validate_publish_topic_rejects_control_and_whitespace() {
        for topic in ["home/door\0set", "home/door\nset", "home/door\u{7f}set"] {
            assert!(
                validate_publish_topic(topic).is_err(),
                "control character in '{topic}' should be rejected"
            );
        }
        for topic in [
            "home door/set",
            "home/door\tset",
            " home/door/set",
            "home/door/set ",
        ] {
            let err = validate_publish_topic(topic)
                .expect_err("whitespace in publish topic should be rejected");
            assert!(
                err.contains("whitespace"),
                "error should mention whitespace, got: {err}"
            );
        }
    }

    #[test]
    fn test_validate_publish_topic_rejects_template_delimiters() {
        for topic in [
            "home/{{after.camera}}/set",
            "home/{%ifx%}/set",
            "home/{#note#}/set",
        ] {
            let err = validate_publish_topic(topic)
                .expect_err("template syntax in literal topic should be rejected");
            assert!(
                err.contains("template syntax"),
                "error should mention template syntax, got: {err}"
            );
        }
    }

    #[test]
    fn test_validate_publish_topic_rejects_overlong() {
        let topic = "a".repeat(65536);
        assert!(validate_publish_topic(&topic).is_err());
        assert!(validate_publish_topic(&"a".repeat(65535)).is_ok());
    }

    #[test]
    fn test_load_mqtt_action() -> Result<()> {
        let path = write_temp_config(
            r#"
                [[topics]]
                match = "frigate/events"
                title = "t"
                body = "b"

                [[topics.actions]]
                label = "Unlock"
                publish = { topic = "home/door/lock/set", payload = "{{ after.camera }}:unlock" }

                [mqtt]
                host = "localhost"
            "#,
        );
        let config = load_config_files(&[path.path().to_path_buf()], &test_load_env())?;
        match &config.topics[0].rule.actions[0].action {
            Action::Mqtt(MqttAction { topic, payload }) => {
                assert_eq!(topic, "home/door/lock/set");
                assert_eq!(payload, &tpl("{{ after.camera }}:unlock"));
            }
            other => panic!("expected Action::Mqtt, got: {other:?}"),
        }
        Ok(())
    }

    #[test]
    fn test_load_rejects_invalid_mqtt_publish_topic() -> Result<()> {
        for bad_topic in [
            "home/#/set",
            "home/door/+",
            "",
            "home/{{ after.camera }}/set",
        ] {
            let path = write_temp_config(&format!(
                "[[topics]]\nmatch = \"frigate/events\"\ntitle = \"t\"\nbody = \"b\"\n\n[[topics.actions]]\nlabel = \"Unlock\"\npublish = {{ topic = \"{bad_topic}\", payload = \"unlock\" }}\n\n[mqtt]\nhost = \"localhost\"\n"
            ));
            let err = load_config_files(&[path.path().to_path_buf()], &test_load_env())
                .expect_err("invalid publish topic should be rejected at load time");
            let chain = err_chain(&err);
            assert!(
                chain.contains("invalid mqtt action publish topic"),
                "error should mention the publish topic, got: {chain}"
            );
        }
        Ok(())
    }

    #[test]
    fn test_action_requires_exactly_one_variant() {
        let result: Result<Action, _> = serde_json::from_str(r#"{}"#);
        assert!(result.is_err());
        // Wrong type for the navigate payload.
        let result: Result<Action, _> = serde_json::from_str(r#"{"navigate": 123}"#);
        assert!(result.is_err());
        // Unknown field inside a valid exec variant.
        let result: Result<Action, _> =
            serde_json::from_str(r#"{"exec": {"command": "x", "bogus": 1}}"#);
        assert!(result.is_err());
        // Wrong type for the exec command.
        let result: Result<Action, _> = serde_json::from_str(r#"{"exec": {"command": 123}}"#);
        assert!(result.is_err());
        // navigate is a scalar template, not a nested table.
        let result: Result<Action, _> =
            serde_json::from_str(r#"{"navigate": {"url": "https://example.com"}}"#);
        assert!(result.is_err());
        // exec is a table, not a bare string.
        let result: Result<Action, _> = serde_json::from_str(r#"{"exec": "mpv"}"#);
        assert!(result.is_err());
        // publish requires topic and payload.
        let result: Result<Action, _> = serde_json::from_str(r#"{"publish": {"topic": "t"}}"#);
        assert!(result.is_err());
        // LabeledAction requires a label, and a label alone is not
        // an action: one variant key is still required.
        let result: Result<LabeledAction, _> =
            serde_json::from_str(r#"{"navigate": "https://example.com"}"#);
        assert!(result.is_err());
        let result: Result<LabeledAction, _> = serde_json::from_str(r#"{"label": "Open"}"#);
        assert!(result.is_err());
        // The bare `url` key is not a variant.
        let result: Result<LabeledAction, _> =
            serde_json::from_str(r#"{"label": "Open", "url": "https://example.com"}"#);
        assert!(result.is_err());
    }

    #[test]
    fn test_load_actions_toml_both_variants() -> Result<()> {
        let path = write_temp_config(
            r#"
                [[topics]]
                match = "frigate/events"
                title = "Front door event"
                body = "Someone is at the front door"

                [[topics.actions]]
                label = "Open"
                navigate = "https://example.com/{{ camera }}"

                [[topics.actions]]
                label = "Play"
                exec = { command = "mpv", args = ["{{ camera }}"] }

                [mqtt]
                host = "localhost"
            "#,
        );
        let config = load_config_files(&[path.path().to_path_buf()], &test_load_env())?;

        assert_eq!(config.topics.len(), 1);
        let actions = &config.topics[0].rule.actions;
        assert_eq!(actions.len(), 2, "expected both actions to parse");

        // First action: Url variant.
        assert_eq!(actions[0].label, tpl("Open"));
        match &actions[0].action {
            Action::Url(u) => {
                assert_eq!(u, &url_tpl("https://example.com/{{ camera }}"));
            }
            other => panic!("expected Action::Url for first action, got: {other:?}"),
        }

        // Second action: Command variant with args.
        assert_eq!(actions[1].label, tpl("Play"));
        match &actions[1].action {
            Action::Command(CommandAction { command, args }) => {
                assert_eq!(command, "mpv");
                assert_eq!(args.as_slice(), [arg("{{ camera }}")]);
            }
            other => panic!("expected Action::Command for second action, got: {other:?}"),
        }
        Ok(())
    }

    #[test]
    fn test_load_action_with_url_and_command_rejected() -> Result<()> {
        let path = write_temp_config(
            "[[topics]]\nmatch = \"frigate/events\"\ntitle = \"t\"\nbody = \"b\"\n\n[[topics.actions]]\nlabel = \"Both\"\nnavigate = \"https://example.com\"\nexec = { command = \"mpv\" }\n",
        );
        let err = load_config_files(&[path.path().to_path_buf()], &test_load_env())
            .expect_err("an action with both `navigate` and `exec` should be rejected");
        let chain = err_chain(&err);
        assert!(
            chain.contains("failed to parse TOML config"),
            "expected a TOML parse error, got: {chain}"
        );
        assert!(
            !chain.contains("did not match any variant of untagged enum"),
            "the exactly-one error message is the public contract, got: {chain}"
        );
        assert!(
            chain.contains("exactly one of 'navigate', 'exec', or 'publish'"),
            "error should name the exactly-one rule, got: {chain}"
        );
        Ok(())
    }
}

#[test]
fn test_labeled_action_flatten_json_navigate() {
    let labeled: LabeledAction =
        serde_json::from_str(r#"{"label": "Open", "navigate": "https://example.com"}"#).unwrap();
    assert_eq!(labeled.label, tpl("Open"));
    match &labeled.action {
        Action::Url(u) => assert_eq!(u, &url_tpl("https://example.com")),
        other => panic!("expected Action::Url, got: {other:?}"),
    }
}

#[test]
fn test_labeled_action_flatten_toml_navigate() {
    let labeled: LabeledAction = toml::from_str(
        r#"label = "Open"
navigate = "https://example.com""#,
    )
    .unwrap();
    assert_eq!(labeled.label, tpl("Open"));
    match &labeled.action {
        Action::Url(u) => assert_eq!(u, &url_tpl("https://example.com")),
        other => panic!("expected Action::Url, got: {other:?}"),
    }
}

#[test]
fn test_labeled_action_flatten_exec_and_publish_json() {
    let labeled: LabeledAction =
        serde_json::from_str(r#"{"label": "Play", "exec": {"command": "mpv", "args": ["x"]}}"#)
            .unwrap();
    match &labeled.action {
        Action::Command(CommandAction { command, args }) => {
            assert_eq!(command, "mpv");
            assert_eq!(args.as_slice(), [arg("x")]);
        }
        other => panic!("expected Action::Command, got: {other:?}"),
    }
    let labeled: LabeledAction = serde_json::from_str(
        r#"{"label": "Unlock", "publish": {"topic": "home/door/set", "payload": "unlock"}}"#,
    )
    .unwrap();
    match &labeled.action {
        Action::Mqtt(MqttAction { topic, payload }) => {
            assert_eq!(topic, "home/door/set");
            assert_eq!(payload, &tpl("unlock"));
        }
        other => panic!("expected Action::Mqtt, got: {other:?}"),
    }
}

#[test]
fn test_load_actions_toml_all_variants() -> Result<()> {
    let path = write_temp_config(
        r#"
                [[topics]]
                match = "frigate/events"
                title = "t"
                body = "b"

                [[topics.actions]]
                label = "Open"
                navigate = "https://example.com"

                [[topics.actions]]
                label = "Play"
                exec.command = "mpv"
                exec.args = ["{{ camera }}"]

                [[topics.actions]]
                label = "Unlock"
                publish = { topic = "home/door/set", payload = "unlock" }

                [mqtt]
                host = "localhost"
            "#,
    );
    let config = load_config_files(&[path.path().to_path_buf()], &test_load_env())?;
    let actions = &config.topics[0].rule.actions;
    assert_eq!(actions.len(), 3);
    assert!(matches!(&actions[0].action, Action::Url(_)));
    assert!(matches!(&actions[1].action, Action::Command(_)));
    assert!(matches!(&actions[2].action, Action::Mqtt(_)));
    Ok(())
}

#[test]
fn test_load_actions_json_all_variants() -> Result<()> {
    let path = write_temp_json_config(
        r#"{"topics": [{"match": "t", "title": "t", "body": "b", "actions": [
                    {"label": "Open", "navigate": "https://example.com"},
                    {"label": "Play", "exec": {"command": "mpv"}},
                    {"label": "Unlock", "publish": {"topic": "home/door/set", "payload": "unlock"}}
                ]}], "mqtt": {"host": "localhost"}}"#,
    );
    let config = load_config_files(&[path.path().to_path_buf()], &test_load_env())?;
    let actions = &config.topics[0].rule.actions;
    assert_eq!(actions.len(), 3);
    assert!(matches!(&actions[0].action, Action::Url(_)));
    assert!(matches!(&actions[1].action, Action::Command(_)));
    assert!(matches!(&actions[2].action, Action::Mqtt(_)));
    Ok(())
}

#[test]
fn test_action_unknown_variant_rejected() {
    let result: Result<Action, _> = serde_json::from_str(r#"{"bogus": "x"}"#);
    assert!(result.is_err(), "unknown variant should be rejected");
    let result: Result<Action, _> = serde_json::from_str(r#"{"url": "https://example.com"}"#);
    assert!(result.is_err(), "the bare `url` key is not a variant");
}

#[test]
fn test_labeled_action_two_non_adjacent_variant_keys_rejected() {
    let err = serde_json::from_str::<LabeledAction>(
            r#"{"label": "Both", "navigate": "https://example.com", "publish": {"topic": "t", "payload": "p"}}"#,
        )
        .expect_err("two variant keys should be rejected");
    assert!(
        err.to_string()
            .contains("exactly one of 'navigate', 'exec', or 'publish'"),
        "error should name the exactly-one rule, got: {err}"
    );
}

#[test]
fn test_labeled_action_zero_variant_keys_error_message() {
    let err = serde_json::from_str::<LabeledAction>(r#"{"label": "Open"}"#)
        .expect_err("a label alone should be rejected");
    assert!(
        err.to_string()
            .contains("exactly one of 'navigate', 'exec', or 'publish'"),
        "error should name all variant keys, got: {err}"
    );
}

mod loading {
    use super::*;

    #[test]
    fn test_load_valid_config() -> Result<()> {
        let path = write_temp_config(VALID_CONFIG);
        let config = load_config_files(&[path.path().to_path_buf()], &test_load_env())?;

        assert_eq!(rstr(&config.mqtt.host), Some("localhost"));
        assert_eq!(config.mqtt.port, None);
        assert_eq!(
            config.settings.get("camera"),
            Some(&serde_json::json!("front_door"))
        );
        assert_eq!(config.topics.len(), 1);
        assert_eq!(config.topics[0].rule.pattern.as_str(), "frigate/events");
        Ok(())
    }

    #[test]
    fn test_load_missing_file() -> Result<()> {
        let temp = write_temp_config("");
        let path = temp.path().to_path_buf();
        std::fs::remove_file(&path).expect("failed to remove temp file");

        let err = load_config_files(&[path], &test_load_env())
            .expect_err("missing file should fail to load");
        let chain = err_chain(&err);
        assert!(
            chain.contains("failed to read config file"),
            "expected a file-read error, got: {chain}"
        );
        Ok(())
    }

    #[test]
    fn test_load_rejects_config_exceeding_cap() -> Result<()> {
        let path =
            write_temp_config(&"x".repeat(crate::secrets::MAX_CONFIG_FILE_BYTES as usize + 1));
        let err = load_config_files(&[path.path().to_path_buf()], &test_load_env())
            .expect_err("oversize config file should fail to load");
        let chain = err_chain(&err);
        assert!(
            chain.contains("failed to read config file") && chain.contains("exceeds max"),
            "expected a capped file-read error, got: {chain}"
        );
        Ok(())
    }

    #[test]
    fn test_load_accepts_parent_dir_component_in_config_path() -> Result<()> {
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        std::fs::create_dir(dir.path().join("sub")).expect("failed to create sub dir");
        std::fs::write(dir.path().join("config.toml"), "[settings]\n")
            .expect("failed to write config file");
        let path = dir.path().join("sub/../config.toml");
        let config = load_config_files(&[path], &test_load_env())?;
        assert!(config.topics.is_empty());
        Ok(())
    }

    #[test]
    fn test_load_invalid_toml() -> Result<()> {
        let path = write_temp_config("this is {{{ not valid toml");
        let err = load_config_files(&[path.path().to_path_buf()], &test_load_env())
            .expect_err("invalid TOML should fail to load");
        let chain = err_chain(&err);
        assert!(
            chain.contains("failed to parse TOML config"),
            "expected a TOML parse error, got: {chain}"
        );
        Ok(())
    }

    #[test]
    fn test_load_minimal_config_defaults() -> Result<()> {
        let path = write_temp_config("[settings]\n");
        let config = load_config_files(&[path.path().to_path_buf()], &test_load_env())?;

        assert!(config.topics.is_empty());
        assert_eq!(config.mqtt.host, None);
        assert_eq!(config.mqtt.port, None);
        Ok(())
    }

    #[test]
    fn test_load_mqtt_without_host_defaults_to_none() -> Result<()> {
        let path = write_temp_config("[mqtt]\nport = 1883\n");
        let config = load_config_files(&[path.path().to_path_buf()], &test_load_env())?;

        // Unset fields stay None here; the concrete defaults
        // (empty host, 1883) materialize only in resolve().
        assert_eq!(config.mqtt.host, None);
        assert_eq!(config.mqtt.port, Some(port_n(1883)));
        assert_eq!(config.mqtt.username, None);
        assert!(config.mqtt.password.is_none());
        assert!(config.mqtt.tls.is_none());
        Ok(())
    }

    #[test]
    fn test_load_topic_missing_required_fields() -> Result<()> {
        let path = write_temp_config(
            "[mqtt]\nhost = \"localhost\"\n\n[[topics]]\nmatch = \"frigate/events\"\nbody = \"hello\"\n",
        );
        let err = load_config_files(&[path.path().to_path_buf()], &test_load_env())
            .expect_err("topic missing `title` should fail to load");
        let chain = err_chain(&err);
        assert!(
            chain.contains("failed to parse TOML config"),
            "expected a TOML parse error, got: {chain}"
        );
        assert!(
            chain.contains("title"),
            "error should mention the missing `title` field, got: {chain}"
        );
        Ok(())
    }

    #[test]
    fn test_load_rejects_unknown_top_level_field() -> Result<()> {
        let path = write_temp_config("brocker = \"localhost\"\n");
        let err = load_config_files(&[path.path().to_path_buf()], &test_load_env())
            .expect_err("unknown top-level field should be rejected at load time");
        let chain = err_chain(&err);
        assert!(
            chain.contains("failed to parse TOML config"),
            "expected a TOML parse error, got: {chain}"
        );
        assert!(
            chain.contains("brocker"),
            "error should mention the unknown field name, got: {chain}"
        );
        Ok(())
    }

    #[test]
    fn test_load_rejects_unknown_mqtt_field() -> Result<()> {
        let path = write_temp_config("[mqtt]\nkeep_alive = 60\n");
        let err = load_config_files(&[path.path().to_path_buf()], &test_load_env())
            .expect_err("unknown mqtt field should be rejected at load time");
        let chain = err_chain(&err);
        assert!(
            chain.contains("failed to parse TOML config"),
            "expected a TOML parse error, got: {chain}"
        );
        assert!(
            chain.contains("keep_alive"),
            "error should mention the unknown field name, got: {chain}"
        );
        Ok(())
    }

    #[test]
    fn test_load_json_valid_config() -> Result<()> {
        let path = write_temp_json_config(VALID_JSON_CONFIG);
        let config = load_config_files(&[path.path().to_path_buf()], &test_load_env())?;

        assert_eq!(rstr(&config.mqtt.host), Some("localhost"));
        assert_eq!(config.mqtt.port, None);
        assert_eq!(
            config.settings.get("camera"),
            Some(&serde_json::json!("front_door"))
        );
        assert_eq!(config.topics.len(), 1);
        assert_eq!(config.topics[0].rule.pattern.as_str(), "frigate/events");
        Ok(())
    }

    #[test]
    fn test_load_json_topics_only() -> Result<()> {
        let path = write_temp_json_config(TOPICS_ONLY_JSON);
        let config = load_config_files(&[path.path().to_path_buf()], &test_load_env())?;

        // Absent `mqtt` and `settings` keys take the defaulting
        // path, distinct from a config that sets them explicitly.
        assert_eq!(config.mqtt.host, None);
        assert_eq!(config.mqtt.port, None);
        assert_eq!(config.mqtt.username, None);
        assert!(config.mqtt.password.is_none());
        assert!(config.mqtt.tls.is_none());
        assert!(config.settings.is_empty());
        assert_eq!(config.topics.len(), 1);
        let topic = &config.topics[0];
        assert_eq!(topic.rule.pattern.as_str(), "frigate/events");
        assert_eq!(topic.rule.title, tpl("Front door event"));
        assert_eq!(topic.rule.body, tpl("Someone is at the front door"));
        assert!(topic.resolved.icon.is_none());
        assert!(topic.rule.image.is_none());
        assert!(topic.rule.actions.is_empty());
        Ok(())
    }

    #[test]
    fn test_load_json_rejects_unknown_fields() -> Result<()> {
        let path = write_temp_json_config(
            r#"{"topics": [], "mqtt": {"host": "localhost"}, "unknown_field": 1}"#,
        );
        let err = load_config_files(&[path.path().to_path_buf()], &test_load_env())
            .expect_err("unknown field should be rejected");
        let chain = err_chain(&err);
        assert!(
            chain.contains("failed to parse JSON config"),
            "expected a JSON parse error, got: {chain}"
        );
        assert!(
            chain.contains("unknown_field"),
            "error should mention the unknown field name, got: {chain}"
        );
        Ok(())
    }

    #[test]
    fn test_load_json_action_url() -> Result<()> {
        let path = write_temp_json_config(
            r#"{"topics": [{"match": "t", "title": "t", "body": "b", "actions": [{"label": "Open", "navigate": "https://example.com"}]}], "mqtt": {"host": "localhost"}}"#,
        );
        let config = load_config_files(&[path.path().to_path_buf()], &test_load_env())?;

        assert_eq!(config.topics[0].rule.actions.len(), 1);
        assert_eq!(config.topics[0].rule.actions[0].label, tpl("Open"));
        match &config.topics[0].rule.actions[0].action {
            Action::Url(u) => assert_eq!(u, &url_tpl("https://example.com")),
            other => panic!("expected Action::Url, got: {other:?}"),
        }
        Ok(())
    }

    #[test]
    fn test_load_json_action_command() -> Result<()> {
        let path = write_temp_json_config(
            r#"{"topics": [{"match": "t", "title": "t", "body": "b", "actions": [{"label": "Run", "exec": {"command": "/bin/echo", "args": ["hi"]}}]}], "mqtt": {"host": "localhost"}}"#,
        );
        let config = load_config_files(&[path.path().to_path_buf()], &test_load_env())?;

        assert_eq!(config.topics[0].rule.actions.len(), 1);
        assert_eq!(config.topics[0].rule.actions[0].label, tpl("Run"));
        match &config.topics[0].rule.actions[0].action {
            Action::Command(CommandAction { command, args }) => {
                assert_eq!(command, "/bin/echo");
                assert_eq!(args.as_slice(), [arg("hi")]);
            }
            other => panic!("expected Action::Command, got: {other:?}"),
        }
        Ok(())
    }

    #[test]
    fn test_load_config_files_no_extension() -> Result<()> {
        let builder = tempfile::Builder::new();
        // No suffix — the file has no extension
        let file = builder.tempfile().expect("failed to create temp file");
        std::fs::write(file.path(), "[mqtt]\nhost = \"localhost\"\n")?;

        let err = load_config_files(&[file.path().to_path_buf()], &test_load_env())
            .expect_err("no extension should fail");
        let chain = err_chain(&err);
        assert!(
            chain.contains("has no file extension"),
            "expected a no-extension error, got: {chain}"
        );
        Ok(())
    }

    #[test]
    fn test_load_config_files_unsupported_extension() -> Result<()> {
        let mut builder = tempfile::Builder::new();
        builder.suffix(".yaml");
        let file = builder.tempfile().expect("failed to create temp file");
        std::fs::write(file.path(), "host: localhost\n")?;

        let err = load_config_files(&[file.path().to_path_buf()], &test_load_env())
            .expect_err("unsupported extension should fail");
        let chain = err_chain(&err);
        assert!(
            chain.contains("unsupported config file extension"),
            "expected an unsupported-extension error, got: {chain}"
        );
        Ok(())
    }

    #[test]
    fn test_load_config_files_empty_list() -> Result<()> {
        let err = load_config_files(&[], &test_load_env()).expect_err("empty list should fail");
        assert!(err.to_string().contains("no config files specified"));
        Ok(())
    }
}

mod merging {
    use super::*;

    #[test]
    fn test_merge_settings_union_later_wins() -> Result<()> {
        let file1 = write_temp_config("[settings]\nkey_a = \"first\"\nshared = \"from_first\"\n");
        let file2 = write_temp_config("[settings]\nkey_b = \"second\"\nshared = \"from_second\"\n");

        let config = load_config_files(
            &[file1.path().to_path_buf(), file2.path().to_path_buf()],
            &test_load_env(),
        )?;

        assert_eq!(
            config.settings.get("key_a"),
            Some(&serde_json::json!("first"))
        );
        assert_eq!(
            config.settings.get("key_b"),
            Some(&serde_json::json!("second"))
        );
        assert_eq!(
            config.settings.get("shared"),
            Some(&serde_json::json!("from_second"))
        );
        Ok(())
    }

    #[test]
    fn test_merge_topics_append() -> Result<()> {
        let file1 = write_temp_config("[[topics]]\nmatch = \"a\"\ntitle = \"t1\"\nbody = \"b1\"\n");
        let file2 = write_temp_config("[[topics]]\nmatch = \"b\"\ntitle = \"t2\"\nbody = \"b2\"\n");

        let config = load_config_files(
            &[file1.path().to_path_buf(), file2.path().to_path_buf()],
            &test_load_env(),
        )?;

        assert_eq!(config.topics.len(), 2);
        assert_eq!(config.topics[0].rule.pattern.as_str(), "a");
        assert_eq!(config.topics[1].rule.pattern.as_str(), "b");
        assert_eq!(config.topics[0].rule.title, tpl("t1"));
        assert_eq!(config.topics[0].rule.body, tpl("b1"));
        assert_eq!(config.topics[1].rule.title, tpl("t2"));
        assert_eq!(config.topics[1].rule.body, tpl("b2"));
        Ok(())
    }

    #[test]
    fn test_merge_mqtt_per_field_override() -> Result<()> {
        let file1 = write_temp_config("[mqtt]\nhost = \"first\"\nport = 1234\n");
        let file2 = write_temp_config("[mqtt]\nhost = \"second\"\n");

        let config = load_config_files(
            &[file1.path().to_path_buf(), file2.path().to_path_buf()],
            &test_load_env(),
        )?;

        assert_eq!(rstr(&config.mqtt.host), Some("second"));
        assert_eq!(config.mqtt.port, Some(port_n(1234))); // retained from first file
        Ok(())
    }

    #[test]
    fn test_load_config_files_mixed_formats() -> Result<()> {
        let toml_file = write_temp_config("[settings]\nfrom_toml = \"yes\"\n[mqtt]\nport = 9999\n");
        let json_file = write_temp_json_config(
            r#"{"settings": {"from_json": "yes"}, "mqtt": {"host": "json-broker"}}"#,
        );

        let config = load_config_files(
            &[
                toml_file.path().to_path_buf(),
                json_file.path().to_path_buf(),
            ],
            &test_load_env(),
        )?;

        assert_eq!(
            config.settings.get("from_toml"),
            Some(&serde_json::json!("yes"))
        );
        assert_eq!(
            config.settings.get("from_json"),
            Some(&serde_json::json!("yes"))
        );
        assert_eq!(rstr(&config.mqtt.host), Some("json-broker"));
        assert_eq!(config.mqtt.port, Some(port_n(9999)));
        Ok(())
    }
}

mod allowed_hosts {
    use super::*;

    #[test]
    fn test_load_valid_toml_allowed_hosts() -> Result<()> {
        let path = write_temp_config("allowed_hosts = [\"Frigate.Example.com\"]\n");
        let config = load_config_files(&[path.path().to_path_buf()], &test_load_env())?;

        let allowed_hosts = config
            .allowed_hosts
            .expect("field should be present as Some");
        assert!(!allowed_hosts.is_empty());
        // Entries are lowercased at load; matching is case-insensitive.
        assert!(allowed_hosts.check_host("frigate.example.com").is_ok());
        assert!(allowed_hosts.check_host("evil.com").is_err());
        Ok(())
    }

    #[test]
    fn test_load_valid_json_allowed_hosts() -> Result<()> {
        let path = write_temp_json_config(r#"{"allowed_hosts": ["example.com"]}"#);
        let config = load_config_files(&[path.path().to_path_buf()], &test_load_env())?;

        let allowed_hosts = config
            .allowed_hosts
            .expect("field should be present as Some");
        assert!(!allowed_hosts.is_empty());
        assert!(allowed_hosts.check_host("example.com").is_ok());
        Ok(())
    }

    #[test]
    fn test_invalid_entries_fail_load() {
        // Static entries hit the bare-hostname rule directly; env-sourced
        // entries can only be checked after expansion, so they exercise the
        // same post-render validation branch a template would take.
        for (name, entry, via_env) in [
            ("port in entry", "example.com:8080", false),
            ("scheme in entry", "http://example.com", false),
            ("wildcard entry", "*.example.com", false),
            ("empty string entry", "", false),
            ("path in entry", "example.com/path", false),
            ("userinfo entry", "user@example.com", false),
            ("scheme via env", "http://example.com", true),
            ("port via env", "example.com:8080", true),
            ("path via env", "example.com/path", true),
            ("space via env", "exam ple.com", true),
            ("empty via env", "", true),
        ] {
            let source = if via_env {
                "allowed_hosts = [\"{{ env('BAD_HOST') }}\"]\n".to_string()
            } else {
                format!("allowed_hosts = [\"{entry}\"]\n")
            };
            let path = write_temp_config(&source);
            let env = test_env(&[("BAD_HOST", entry)]);
            let err = load_config_files(&[path.path().to_path_buf()], &env)
                .expect_err("invalid entry should be rejected at load");
            let chain = err_chain(&err);
            assert!(
                chain.contains("allowed_hosts"),
                "{name}: error should mention allowed_hosts, got: {chain}"
            );
            if entry.is_empty() {
                // chain.contains("") would be vacuous; assert the
                // empty-entry reason instead.
                assert!(
                    chain.contains("allowed_hosts entry must not be empty"),
                    "{name}: error should mention the empty-entry reason, got: {chain}"
                );
            } else {
                // Holds for static and env-sourced entries alike:
                // the post-render validation names the rendered value.
                assert!(
                    chain.contains(entry),
                    "{name}: error should name the offending entry, got: {chain}"
                );
            }
        }
    }

    #[test]
    fn test_entries_expand_templates_via_env() -> Result<()> {
        let path = write_temp_config("allowed_hosts = [\"{{ env('ALLOWED_HOST') }}\"]\n");
        let env = test_env(&[("ALLOWED_HOST", "frigate.example.com")]);
        let config = load_config_files(&[path.path().to_path_buf()], &env)?;

        let allowed_hosts = config
            .allowed_hosts
            .expect("field should be present as Some");
        assert!(allowed_hosts.check_host("frigate.example.com").is_ok());
        assert!(allowed_hosts.check_host("evil.com").is_err());
        Ok(())
    }

    #[test]
    fn test_absent_field_is_none() -> Result<()> {
        let path = write_temp_config("[settings]\n");
        let config = load_config_files(&[path.path().to_path_buf()], &test_load_env())?;

        assert!(config.allowed_hosts.is_none());
        Ok(())
    }

    #[test]
    fn test_empty_list_is_some_empty() -> Result<()> {
        let path = write_temp_config("allowed_hosts = []\n");
        let config = load_config_files(&[path.path().to_path_buf()], &test_load_env())?;

        let allowed_hosts = config
            .allowed_hosts
            .expect("empty list should finalize as Some(empty)");
        assert!(allowed_hosts.is_empty());
        Ok(())
    }

    #[test]
    fn test_merge_later_file_overrides() -> Result<()> {
        let file1 = write_temp_config("allowed_hosts = [\"first.com\"]\n");
        let file2 = write_temp_config("allowed_hosts = [\"second.com\"]\n");

        let config = load_config_files(
            &[file1.path().to_path_buf(), file2.path().to_path_buf()],
            &test_load_env(),
        )?;

        let allowed_hosts = config.allowed_hosts.expect("field should be present");
        assert!(allowed_hosts.check_host("second.com").is_ok());
        assert!(allowed_hosts.check_host("first.com").is_err());
        Ok(())
    }

    #[test]
    fn test_merge_absent_keeps_base() -> Result<()> {
        let file1 = write_temp_config("allowed_hosts = [\"base.com\"]\n");
        let file2 = write_temp_config("[settings]\nkey = \"value\"\n");

        let config = load_config_files(
            &[file1.path().to_path_buf(), file2.path().to_path_buf()],
            &test_load_env(),
        )?;

        let allowed_hosts = config.allowed_hosts.expect("base value should be kept");
        assert!(allowed_hosts.check_host("base.com").is_ok());
        // The second file's settings still merge in even though it
        // omits allowed_hosts.
        assert_eq!(
            config.settings.get("key"),
            Some(&serde_json::json!("value"))
        );
        Ok(())
    }
}

mod mqtt {
    use super::*;

    #[test]
    fn test_mqtt_resolve_defaults() {
        let mqtt = RenderedMqtt::default();
        let resolved = mqtt.resolve().unwrap();
        assert_eq!(resolved.host.as_str(), "");
        assert_eq!(resolved.port, port_n(1883));
        assert!(resolved.username.is_none());
        assert!(resolved.password.is_none());
    }

    #[test]
    fn test_mqtt_resolve_preserves_values() {
        let mqtt = RenderedMqtt {
            host: Some(rendered("myhost")),
            port: Some(port_n(9999)),
            username: Some(rendered("user")),
            password: Some(secret("pass")),
            tls: None,
        };
        let resolved = mqtt.resolve().unwrap();
        assert_eq!(resolved.host, rendered("myhost"));
        assert_eq!(resolved.port, port_n(9999));
        assert_eq!(rstr(&resolved.username), Some("user"));
        assert_eq!(rsecret(&resolved.password), Some("pass"));
    }

    #[test]
    fn test_mqtt_merge_from_overrides_present_fields() {
        let mut base = RenderedMqtt {
            host: Some(rendered("base")),
            port: Some(port_n(1111)),
            username: None,
            password: Some(secret("base-pass")),
            tls: Some(RenderedTls {
                ca_cert: Some(PathBuf::from("/base/ca.pem")),
                #[cfg(feature = "rustls")]
                cert: None,
                #[cfg(feature = "rustls")]
                key: None,
                #[cfg(feature = "native-tls")]
                pkcs12: None,
                #[cfg(feature = "native-tls")]
                pkcs12_password: None,
            }),
        };
        let other = RenderedMqtt {
            host: Some(rendered("other")),
            port: None,
            username: Some(rendered("u")),
            password: None,
            tls: Some(RenderedTls {
                ca_cert: Some(PathBuf::from("/other/ca.pem")),
                #[cfg(feature = "rustls")]
                cert: None,
                #[cfg(feature = "rustls")]
                key: None,
                #[cfg(feature = "native-tls")]
                pkcs12: None,
                #[cfg(feature = "native-tls")]
                pkcs12_password: None,
            }),
        };
        base.merge_from(other);
        assert_eq!(rstr(&base.host), Some("other"));
        assert_eq!(base.port, Some(port_n(1111))); // retained
        assert_eq!(rstr(&base.username), Some("u"));
        assert_eq!(rsecret(&base.password), Some("base-pass")); // retained
        // TLS present on both sides delegates to RenderedTls::merge_from.
        assert_eq!(
            base.tls.as_ref().and_then(|tls| tls.ca_cert.as_deref()),
            Some(Path::new("/other/ca.pem"))
        );

        // TLS absent on the base side is adopted wholesale.
        let mut base_no_tls = RenderedMqtt::default();
        base_no_tls.merge_from(RenderedMqtt {
            tls: Some(RenderedTls {
                ca_cert: Some(PathBuf::from("/adopted/ca.pem")),
                #[cfg(feature = "rustls")]
                cert: None,
                #[cfg(feature = "rustls")]
                key: None,
                #[cfg(feature = "native-tls")]
                pkcs12: None,
                #[cfg(feature = "native-tls")]
                pkcs12_password: None,
            }),
            ..Default::default()
        });
        assert_eq!(
            base_no_tls
                .tls
                .as_ref()
                .and_then(|tls| tls.ca_cert.as_deref()),
            Some(Path::new("/adopted/ca.pem"))
        );
    }
}

mod tls {
    use super::*;

    #[test]
    fn test_tls_parses_ca_cert_only() -> Result<()> {
        let path = write_temp_config(
            r#"
            [mqtt]
            host = "localhost"

            [mqtt.tls]
            ca_cert = "/etc/ssl/ca.pem"
        "#,
        );
        let config = load_config_files(&[path.path().to_path_buf()], &test_load_env())?;
        let tls = config.mqtt.tls.expect("tls section should be present");
        assert_eq!(tls.ca_cert.as_deref(), Some(Path::new("/etc/ssl/ca.pem")));
        Ok(())
    }

    #[cfg(feature = "rustls")]
    #[test]
    fn test_tls_loads_cert_and_key_pair() -> Result<()> {
        let path = write_temp_config(
            r#"
            [mqtt]
            host = "localhost"

            [mqtt.tls]
            ca_cert = "/etc/ssl/ca.pem"
            cert    = "/etc/ssl/client.pem"
            key     = "/etc/ssl/client.key"
        "#,
        );
        let config = load_config_files(&[path.path().to_path_buf()], &test_load_env())?;
        let tls = config.mqtt.tls.expect("tls section should be present");
        assert_eq!(tls.ca_cert.as_deref(), Some(Path::new("/etc/ssl/ca.pem")));
        assert_eq!(tls.cert.as_deref(), Some(Path::new("/etc/ssl/client.pem")));
        assert_eq!(tls.key.as_deref(), Some(Path::new("/etc/ssl/client.key")));
        Ok(())
    }

    #[cfg(feature = "rustls")]
    #[test]
    fn test_tls_loads_cert_without_key() -> Result<()> {
        // Loading deserializes and finalizes only; cert/key pairing
        // is a separate structural check that runs after merging and
        // CLI overrides, so a lone cert loads successfully.
        let path = write_temp_config(
            r#"
            [mqtt]
            host = "localhost"

            [mqtt.tls]
            ca_cert = "/etc/ssl/ca.pem"
            cert    = "/etc/ssl/client.pem"
        "#,
        );
        let config = load_config_files(&[path.path().to_path_buf()], &test_load_env())?;
        let tls = config.mqtt.tls.expect("tls section should be present");
        assert_eq!(tls.cert.as_deref(), Some(Path::new("/etc/ssl/client.pem")));
        assert_eq!(tls.key, None);
        Ok(())
    }

    #[test]
    fn test_tls_requires_ca_cert() -> Result<()> {
        // Missing ca_cert should fail validation, regardless of which
        // backend-specific fields (cert/key on rustls, pkcs12 on
        // native-tls) are present (structural check)
        let tls = RenderedTls {
            ca_cert: None,
            #[cfg(feature = "rustls")]
            cert: Some(PathBuf::from("/etc/ssl/client.pem")),
            #[cfg(feature = "rustls")]
            key: Some(PathBuf::from("/etc/ssl/client.key")),
            #[cfg(feature = "native-tls")]
            pkcs12: None,
            #[cfg(feature = "native-tls")]
            pkcs12_password: None,
        };
        let err = validate_tls(&tls).expect_err("should fail");
        let chain = err_chain(&err);
        assert!(
            chain.contains("requires 'ca_cert'"),
            "error should mention the ca_cert requirement, got: {chain}"
        );
        Ok(())
    }

    #[cfg(feature = "rustls")]
    #[test]
    fn test_tls_cert_without_key_rejected() {
        let tls = RenderedTls {
            ca_cert: Some(PathBuf::from("/etc/ssl/ca.pem")),
            cert: Some(PathBuf::from("/etc/ssl/client.pem")),
            key: None,
        };
        let err = validate_tls(&tls).expect_err("cert without key should fail");
        let chain = err_chain(&err);
        assert!(
            chain.contains("cert"),
            "error should mention cert, got: {chain}"
        );
    }

    #[cfg(feature = "rustls")]
    #[test]
    fn test_tls_key_without_cert_rejected() {
        let tls = RenderedTls {
            ca_cert: Some(PathBuf::from("/etc/ssl/ca.pem")),
            cert: None,
            key: Some(PathBuf::from("/etc/ssl/client.key")),
        };
        let err = validate_tls(&tls).expect_err("key without cert should fail");
        let chain = err_chain(&err);
        assert!(
            chain.contains("cert"),
            "error should mention cert, got: {chain}"
        );
    }

    #[cfg(feature = "native-tls")]
    #[test]
    fn test_tls_pkcs12_requires_password() {
        let tls = RenderedTls {
            ca_cert: Some(PathBuf::from("/etc/ssl/ca.pem")),
            pkcs12: Some(PathBuf::from("/etc/ssl/identity.p12")),
            pkcs12_password: None,
        };
        let err = validate_tls(&tls).expect_err("pkcs12 without password should fail");
        let chain = err_chain(&err);
        assert!(
            chain.contains("pkcs12_password"),
            "error should mention pkcs12_password, got: {chain}"
        );
    }

    #[test]
    fn test_validate_tls_accepts_ca_only() {
        let tls = RenderedTls {
            ca_cert: Some(PathBuf::from("/etc/ssl/ca.pem")),
            #[cfg(feature = "rustls")]
            cert: None,
            #[cfg(feature = "rustls")]
            key: None,
            #[cfg(feature = "native-tls")]
            pkcs12: None,
            #[cfg(feature = "native-tls")]
            pkcs12_password: None,
        };
        validate_tls(&tls).expect("ca_cert alone should validate");
    }

    #[cfg(feature = "rustls")]
    #[test]
    fn test_validate_tls_accepts_cert_and_key() {
        let tls = RenderedTls {
            ca_cert: Some(PathBuf::from("/etc/ssl/ca.pem")),
            cert: Some(PathBuf::from("/etc/ssl/client.pem")),
            key: Some(PathBuf::from("/etc/ssl/client.key")),
        };
        validate_tls(&tls).expect("ca_cert with a cert/key pair should validate");
    }

    #[cfg(feature = "native-tls")]
    #[test]
    fn test_validate_tls_accepts_pkcs12_with_password() {
        let tls = RenderedTls {
            ca_cert: Some(PathBuf::from("/etc/ssl/ca.pem")),
            pkcs12: Some(PathBuf::from("/etc/ssl/identity.p12")),
            pkcs12_password: Some(secret("secret")),
        };
        validate_tls(&tls).expect("ca_cert with pkcs12 and password should validate");
    }

    #[test]
    fn test_resolve_tls_missing_ca_cert_errors() {
        let mqtt = RenderedMqtt {
            tls: Some(RenderedTls {
                ca_cert: None,
                #[cfg(feature = "rustls")]
                cert: None,
                #[cfg(feature = "rustls")]
                key: None,
                #[cfg(feature = "native-tls")]
                pkcs12: None,
                #[cfg(feature = "native-tls")]
                pkcs12_password: None,
            }),
            ..Default::default()
        };
        let err = mqtt
            .resolve()
            .expect_err("TLS without ca_cert should fail to resolve");
        let chain = err_chain(&err);
        assert!(
            chain.contains("[mqtt.tls] requires 'ca_cert'"),
            "error should mention the ca_cert requirement, got: {chain}"
        );
    }

    #[cfg(feature = "rustls")]
    #[test]
    fn test_resolve_tls_cert_key_pair_becomes_client_auth() {
        let mqtt = RenderedMqtt {
            tls: Some(RenderedTls {
                ca_cert: Some(PathBuf::from("/etc/ssl/ca.pem")),
                cert: Some(PathBuf::from("/etc/ssl/client.pem")),
                key: Some(PathBuf::from("/etc/ssl/client.key")),
            }),
            ..Default::default()
        };
        let resolved = mqtt.resolve().unwrap();
        let tls = resolved.tls.expect("TLS should be resolved");
        // Order matters: the first element is the certificate, the
        // second is the private key.
        assert_eq!(
            tls.client_auth,
            Some((
                PathBuf::from("/etc/ssl/client.pem"),
                PathBuf::from("/etc/ssl/client.key")
            ))
        );
    }

    #[cfg(feature = "native-tls")]
    #[test]
    fn test_resolve_tls_pkcs12_pair_becomes_pkcs12_identity() {
        let mqtt = RenderedMqtt {
            tls: Some(RenderedTls {
                ca_cert: Some(PathBuf::from("/etc/ssl/ca.pem")),
                pkcs12: Some(PathBuf::from("/etc/ssl/identity.p12")),
                pkcs12_password: Some(secret("secret")),
            }),
            ..Default::default()
        };
        let resolved = mqtt.resolve().unwrap();
        let tls = resolved.tls.expect("TLS should be resolved");
        // `SecretString` has no `PartialEq`, so destructure and
        // assert the path and value separately.
        let (path, password) = tls
            .pkcs12_identity
            .expect("PKCS12 pair should become pkcs12_identity");
        assert_eq!(path, PathBuf::from("/etc/ssl/identity.p12"));
        assert_eq!(password.as_str(), "secret");
    }

    #[test]
    fn test_tls_rejects_unknown_field() -> Result<()> {
        let path = write_temp_config(
            r#"
            [mqtt]
            host = "localhost"

            [mqtt.tls]
            ca_cert = "/etc/ssl/ca.pem"
            bogus   = true
        "#,
        );
        let err = load_config_files(&[path.path().to_path_buf()], &test_load_env())
            .expect_err("unknown tls field should be rejected");
        let chain = err_chain(&err);
        assert!(
            chain.contains("bogus"),
            "error should mention 'bogus', got: {chain}"
        );
        Ok(())
    }

    #[test]
    fn test_tls_absent_by_default() -> Result<()> {
        let path = write_temp_config("[mqtt]\nhost = \"localhost\"\n");
        let config = load_config_files(&[path.path().to_path_buf()], &test_load_env())?;
        assert!(config.mqtt.tls.is_none());
        Ok(())
    }

    #[test]
    fn test_tls_port_defaults_to_8883() {
        let mqtt = RenderedMqtt {
            host: Some(rendered("broker.example.com")),
            port: None,
            username: None,
            password: None,
            tls: Some(RenderedTls {
                ca_cert: Some(PathBuf::from("/etc/ssl/ca.pem")),
                #[cfg(feature = "rustls")]
                cert: None,
                #[cfg(feature = "rustls")]
                key: None,
                #[cfg(feature = "native-tls")]
                pkcs12: None,
                #[cfg(feature = "native-tls")]
                pkcs12_password: None,
            }),
        };
        let resolved = mqtt.resolve().unwrap();
        assert_eq!(resolved.port, port_n(8883));
        let tls = resolved.tls.expect("TLS should be resolved");
        assert_eq!(tls.ca_cert.as_path(), Path::new("/etc/ssl/ca.pem"));
        #[cfg(feature = "rustls")]
        assert!(tls.client_auth.is_none());
        #[cfg(feature = "native-tls")]
        assert!(tls.pkcs12_identity.is_none());
    }

    #[test]
    fn test_tls_explicit_port_overrides_default() {
        let mqtt = RenderedMqtt {
            host: Some(rendered("broker.example.com")),
            port: Some(port_n(9443)),
            username: None,
            password: None,
            tls: Some(RenderedTls {
                ca_cert: Some(PathBuf::from("/etc/ssl/ca.pem")),
                #[cfg(feature = "rustls")]
                cert: None,
                #[cfg(feature = "rustls")]
                key: None,
                #[cfg(feature = "native-tls")]
                pkcs12: None,
                #[cfg(feature = "native-tls")]
                pkcs12_password: None,
            }),
        };
        let resolved = mqtt.resolve().unwrap();
        assert_eq!(resolved.port, port_n(9443));
        let tls = resolved.tls.expect("TLS should be resolved");
        assert_eq!(tls.ca_cert.as_path(), Path::new("/etc/ssl/ca.pem"));
        #[cfg(feature = "rustls")]
        assert!(tls.client_auth.is_none());
        #[cfg(feature = "native-tls")]
        assert!(tls.pkcs12_identity.is_none());
    }

    #[test]
    fn test_tls_merge_from_overrides_fields() {
        let mut base = RenderedTls {
            ca_cert: Some(PathBuf::from("/base/ca.pem")),
            #[cfg(feature = "rustls")]
            cert: Some(PathBuf::from("/base/cert.pem")),
            #[cfg(feature = "rustls")]
            key: None,
            #[cfg(feature = "native-tls")]
            pkcs12: Some(PathBuf::from("/base/id.p12")),
            #[cfg(feature = "native-tls")]
            pkcs12_password: Some(secret("base-pass")),
        };
        let other = RenderedTls {
            ca_cert: Some(PathBuf::from("/other/ca.pem")),
            #[cfg(feature = "rustls")]
            cert: None,
            #[cfg(feature = "rustls")]
            key: Some(PathBuf::from("/other/key.pem")),
            #[cfg(feature = "native-tls")]
            pkcs12: None,
            #[cfg(feature = "native-tls")]
            pkcs12_password: Some(secret("other-pass")),
        };
        base.merge_from(other);
        assert_eq!(base.ca_cert.as_deref(), Some(Path::new("/other/ca.pem")));
        #[cfg(feature = "rustls")]
        {
            // cert retained from base (other was None), key taken from other
            assert_eq!(base.cert.as_deref(), Some(Path::new("/base/cert.pem")));
            assert_eq!(base.key.as_deref(), Some(Path::new("/other/key.pem")));
        }
        #[cfg(feature = "native-tls")]
        {
            // pkcs12 retained from base (other was None), password taken from other
            assert_eq!(base.pkcs12.as_deref(), Some(Path::new("/base/id.p12")));
            assert_eq!(rsecret(&base.pkcs12_password), Some("other-pass"));
        }
    }

    #[cfg(feature = "native-tls")]
    #[test]
    fn test_tls_pkcs12_password_rendered_at_load() -> Result<()> {
        let path = write_temp_config(
            r#"
                [mqtt]
                host = "localhost"

                [mqtt.tls]
                ca_cert         = "/etc/ssl/ca.pem"
                pkcs12          = "/etc/ssl/id.p12"
                pkcs12_password = "{{ env('PKCS12_PASS') }}"
            "#,
        );
        let env = test_env(&[("PKCS12_PASS", "s3kr1t")]);
        let config = load_config_files(&[path.path().to_path_buf()], &env)?;
        let tls = config.mqtt.tls.expect("tls should be present");
        assert_eq!(rsecret(&tls.pkcs12_password), Some("s3kr1t"));
        Ok(())
    }

    #[test]
    fn test_tls_json_config_parses() -> Result<()> {
        let path = write_temp_json_config(
            r#"{"mqtt": {"host": "localhost", "tls": {"ca_cert": "/etc/ssl/ca.pem"}}}"#,
        );
        let config = load_config_files(&[path.path().to_path_buf()], &test_load_env())?;
        let tls = config.mqtt.tls.expect("tls section should be present");
        assert_eq!(tls.ca_cert.as_deref(), Some(Path::new("/etc/ssl/ca.pem")));
        Ok(())
    }
}

mod port {
    use super::*;

    #[test]
    fn test_port_try_from_accepts_valid_range() {
        assert_eq!(Port::try_from(1u16).unwrap(), port_n(1));
        assert_eq!(Port::try_from(1883u16).unwrap(), port_n(1883));
        assert_eq!(Port::try_from(65535u16).unwrap(), port_n(65535));
    }

    #[test]
    fn test_port_rejects_zero() {
        let err = Port::try_from(0u16).expect_err("port 0 should be rejected");
        assert_eq!(
            err.to_string(),
            "mqtt port must be between 1 and 65535, got 0"
        );
        // FromStr is u16::parse + try_from; assert the same message through
        // the public string entry point.
        let err = "0".parse::<Port>().expect_err("port 0 should be rejected");
        assert_eq!(
            err.to_string(),
            "mqtt port must be between 1 and 65535, got 0"
        );
    }

    #[test]
    fn test_port_from_str_accepts_valid_values() {
        assert_eq!("1".parse::<Port>().unwrap(), port_n(1));
        assert_eq!("1883".parse::<Port>().unwrap(), port_n(1883));
        assert_eq!("65535".parse::<Port>().unwrap(), port_n(65535));
    }

    #[test]
    fn test_port_from_str_rejects_non_numeric() {
        let err = "abc"
            .parse::<Port>()
            .expect_err("non-numeric port should be rejected");
        assert!(matches!(err, PortError::NotANumber(_)));
        assert_eq!(
            err.to_string(),
            "mqtt port must be a number: invalid digit found in string"
        );
        // Out of u16 range takes the same NotANumber variant, with
        // the overflow message from ParseIntError.
        let err = "70000"
            .parse::<Port>()
            .expect_err("port above 65535 should be rejected");
        assert!(matches!(err, PortError::NotANumber(_)));
        assert_eq!(
            err.to_string(),
            "mqtt port must be a number: number too large to fit in target type"
        );
    }

    #[test]
    fn test_port_serde_rejects_zero_toml() -> Result<()> {
        let path = write_temp_config("[mqtt]\nport = 0\n");
        let err = load_config_files(&[path.path().to_path_buf()], &test_load_env())
            .expect_err("port 0 should be rejected");
        let chain = err_chain(&err);
        assert!(
            chain.contains("mqtt port must be between 1 and 65535, got 0"),
            "expected a port-range error, got: {chain}"
        );
        Ok(())
    }

    #[test]
    fn test_port_serde_accepts_valid_port() -> Result<()> {
        let path = write_temp_config("[mqtt]\nport = 8883\n");
        let config = load_config_files(&[path.path().to_path_buf()], &test_load_env())?;
        assert_eq!(config.mqtt.port, Some(port_n(8883)));
        Ok(())
    }
}

mod cli {
    use super::*;

    #[test]
    fn test_resolve_paths_cli_wins_over_env() -> Result<()> {
        let cli = Cli {
            config_files: vec![PathBuf::from("/cli/a.toml"), PathBuf::from("/cli/b.json")],
            ..Default::default()
        };
        let paths = resolve_config_paths(&cli, Some("/env/config.toml".into()))?;
        assert_eq!(
            paths,
            vec![PathBuf::from("/cli/a.toml"), PathBuf::from("/cli/b.json")]
        );
        Ok(())
    }

    #[test]
    fn test_resolve_paths_env_when_no_cli() -> Result<()> {
        let cli = Cli::default();
        let paths = resolve_config_paths(&cli, Some("/env/config.toml".into()))?;
        assert_eq!(paths, vec![PathBuf::from("/env/config.toml")]);
        Ok(())
    }

    #[test]
    fn test_resolve_paths_default_when_nothing() -> Result<()> {
        let cli = Cli::default();
        let result = resolve_config_paths(&cli, None);
        if dirs::config_dir().is_none() {
            let err = result.expect_err("no config directory should be an error");
            assert!(
                err_chain(&err).contains("no config directory could be determined"),
                "unexpected error: {}",
                err_chain(&err)
            );
            return Ok(());
        }
        let paths = result?;
        assert_eq!(paths.len(), 1);
        assert!(
            paths[0].ends_with("mqtt2dbus/config.toml"),
            "expected default path to end with mqtt2dbus/config.toml, got: {}",
            paths[0].display()
        );
        Ok(())
    }

    #[test]
    fn test_default_config_path_errors_without_config_dir() {
        let err = default_config_path(None).expect_err("None config dir should error");
        let chain = err_chain(&err);
        assert!(
            chain.contains("no config directory could be determined"),
            "error should name the missing config directory, got: {chain}"
        );
        assert!(
            chain.contains("--config-file") && chain.contains("MQTT2DBUS_CONFIG"),
            "error should name the explicit-path remedies, got: {chain}"
        );
    }

    #[test]
    fn test_default_config_path_joins_config_dir() -> Result<()> {
        let path = default_config_path(Some(PathBuf::from("/home/user/.config")))?;
        assert_eq!(
            path,
            PathBuf::from("/home/user/.config/mqtt2dbus/config.toml")
        );
        Ok(())
    }

    #[tokio::test]
    async fn apply_overrides_reads_password_file_via_bounded_path() -> Result<()> {
        let mut file = tempfile::NamedTempFile::new()?;
        file.write_all(b"s3kr3t\n")?;
        file.flush()?;

        let cli = Cli {
            password_file: Some(file.path().to_path_buf()),
            ..Default::default()
        };
        let mut mqtt = RenderedMqtt::default();
        cli.apply_overrides(&mut mqtt).await?;
        assert_eq!(rsecret(&mqtt.password), Some("s3kr3t"));
        Ok(())
    }

    #[tokio::test]
    async fn apply_overrides_password_file_rejects_parent_dir() {
        let cli = Cli {
            password_file: Some(PathBuf::from("../secret")),
            ..Default::default()
        };
        let mut mqtt = RenderedMqtt::default();
        let err = cli
            .apply_overrides(&mut mqtt)
            .await
            .expect_err("'..' password file path should be rejected");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("Failed to read password file") && msg.contains("'..' component"),
            "unexpected error: {msg}"
        );
    }

    #[tokio::test]
    async fn apply_overrides_scalar_overrides_are_verbatim_literals() -> Result<()> {
        let mut mqtt = RenderedMqtt {
            host: Some(rendered("base-host")),
            port: Some(port_n(1883)),
            username: Some(rendered("base-user")),
            password: Some(secret("base-pass")),
            tls: None,
        };
        let cli = Cli {
            host: Some("{{ env('MQTT_HOST') }}".to_string()),
            port: Some(port_n(9443)),
            username: Some("cli-user".to_string()),
            password: Some("cli-pass".to_string()),
            ..Default::default()
        };
        cli.apply_overrides(&mut mqtt).await?;
        // CLI values are deliberate literals: the template-looking
        // host is stored verbatim, never rendered through minijinja.
        assert_eq!(rstr(&mqtt.host), Some("{{ env('MQTT_HOST') }}"));
        assert_eq!(mqtt.port, Some(port_n(9443)));
        assert_eq!(rstr(&mqtt.username), Some("cli-user"));
        assert_eq!(rsecret(&mqtt.password), Some("cli-pass"));
        assert!(mqtt.tls.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn apply_overrides_no_flags_leaves_config_unchanged() -> Result<()> {
        let mut mqtt = RenderedMqtt {
            host: Some(rendered("base-host")),
            port: Some(port_n(1883)),
            username: Some(rendered("base-user")),
            password: Some(secret("base-pass")),
            tls: Some(RenderedTls {
                ca_cert: Some(PathBuf::from("/base/ca.pem")),
                #[cfg(feature = "rustls")]
                cert: None,
                #[cfg(feature = "rustls")]
                key: None,
                #[cfg(feature = "native-tls")]
                pkcs12: None,
                #[cfg(feature = "native-tls")]
                pkcs12_password: None,
            }),
        };
        Cli::default().apply_overrides(&mut mqtt).await?;
        assert_eq!(rstr(&mqtt.host), Some("base-host"));
        assert_eq!(mqtt.port, Some(port_n(1883)));
        assert_eq!(rstr(&mqtt.username), Some("base-user"));
        assert_eq!(rsecret(&mqtt.password), Some("base-pass"));
        let tls = mqtt.tls.expect("tls section should be unchanged");
        assert_eq!(tls.ca_cert.as_deref(), Some(Path::new("/base/ca.pem")));
        #[cfg(feature = "rustls")]
        {
            assert_eq!(tls.cert, None);
            assert_eq!(tls.key, None);
        }
        #[cfg(feature = "native-tls")]
        {
            assert_eq!(tls.pkcs12, None);
            assert!(tls.pkcs12_password.is_none());
        }
        Ok(())
    }

    #[tokio::test]
    async fn apply_overrides_tls_ca_cert_creates_tls_section() -> Result<()> {
        let mut mqtt = RenderedMqtt::default();
        let cli = Cli {
            tls_ca_cert: Some(PathBuf::from("/cli/ca.pem")),
            ..Default::default()
        };
        cli.apply_overrides(&mut mqtt).await?;
        let tls = mqtt.tls.expect("tls section should be created");
        assert_eq!(tls.ca_cert.as_deref(), Some(Path::new("/cli/ca.pem")));
        #[cfg(feature = "rustls")]
        {
            assert_eq!(tls.cert, None);
            assert_eq!(tls.key, None);
        }
        #[cfg(feature = "native-tls")]
        {
            assert_eq!(tls.pkcs12, None);
            assert!(tls.pkcs12_password.is_none());
        }
        Ok(())
    }

    #[cfg(feature = "rustls")]
    #[tokio::test]
    async fn apply_overrides_tls_cert_and_key() -> Result<()> {
        let mut mqtt = RenderedMqtt {
            tls: Some(RenderedTls {
                ca_cert: Some(PathBuf::from("/base/ca.pem")),
                cert: Some(PathBuf::from("/base/cert.pem")),
                key: None,
            }),
            ..Default::default()
        };
        let cli = Cli {
            tls_cert: Some(PathBuf::from("/cli/cert.pem")),
            tls_key: Some(PathBuf::from("/cli/key.pem")),
            ..Default::default()
        };
        cli.apply_overrides(&mut mqtt).await?;
        let tls = mqtt.tls.expect("tls section should be present");
        assert_eq!(tls.ca_cert.as_deref(), Some(Path::new("/base/ca.pem")));
        assert_eq!(tls.cert.as_deref(), Some(Path::new("/cli/cert.pem")));
        assert_eq!(tls.key.as_deref(), Some(Path::new("/cli/key.pem")));

        // A key flag alone also enables TLS, creating the section
        // with only that field set.
        let mut mqtt = RenderedMqtt::default();
        let cli = Cli {
            tls_key: Some(PathBuf::from("/cli/key.pem")),
            ..Default::default()
        };
        cli.apply_overrides(&mut mqtt).await?;
        let tls = mqtt.tls.expect("tls section should be created");
        assert_eq!(tls.ca_cert, None);
        assert_eq!(tls.cert, None);
        assert_eq!(tls.key.as_deref(), Some(Path::new("/cli/key.pem")));
        Ok(())
    }

    #[cfg(feature = "native-tls")]
    #[tokio::test]
    async fn apply_overrides_tls_pkcs12_and_password() -> Result<()> {
        let mut mqtt = RenderedMqtt {
            tls: Some(RenderedTls {
                ca_cert: Some(PathBuf::from("/base/ca.pem")),
                pkcs12: Some(PathBuf::from("/base/id.p12")),
                pkcs12_password: Some(secret("base-pass")),
            }),
            ..Default::default()
        };
        let cli = Cli {
            tls_pkcs12: Some(PathBuf::from("/cli/id.p12")),
            tls_pkcs12_password: Some("cli-pass".to_string()),
            ..Default::default()
        };
        cli.apply_overrides(&mut mqtt).await?;
        let tls = mqtt.tls.expect("tls section should be present");
        assert_eq!(tls.ca_cert.as_deref(), Some(Path::new("/base/ca.pem")));
        assert_eq!(tls.pkcs12.as_deref(), Some(Path::new("/cli/id.p12")));
        assert_eq!(rsecret(&tls.pkcs12_password), Some("cli-pass"));

        // A password flag alone also enables TLS, creating the
        // section with only the literal password set.
        let mut mqtt = RenderedMqtt::default();
        let cli = Cli {
            tls_pkcs12_password: Some("cli-pass".to_string()),
            ..Default::default()
        };
        cli.apply_overrides(&mut mqtt).await?;
        let tls = mqtt.tls.expect("tls section should be created");
        assert_eq!(tls.ca_cert, None);
        assert_eq!(tls.pkcs12, None);
        assert_eq!(rsecret(&tls.pkcs12_password), Some("cli-pass"));
        Ok(())
    }

    #[tokio::test]
    async fn apply_overrides_password_file_rejects_oversize() -> Result<()> {
        let mut file = tempfile::NamedTempFile::new()?;
        // One byte over the cap: rejected by the metadata size check.
        file.write_all(&vec![
            b'x';
            crate::secrets::MAX_READ_FILE_BYTES as usize + 1
        ])?;
        file.flush()?;

        let cli = Cli {
            password_file: Some(file.path().to_path_buf()),
            ..Default::default()
        };
        let mut mqtt = RenderedMqtt::default();
        let err = cli
            .apply_overrides(&mut mqtt)
            .await
            .expect_err("oversize password file should be rejected");
        assert!(
            format!("{err:#}").contains("exceeds max"),
            "unexpected error: {err:#}"
        );
        Ok(())
    }
}

mod finalize {
    use super::*;

    #[test]
    fn test_load_resolves_settings_env_refs() -> Result<()> {
        let path = write_temp_config(
            r#"
                [settings]
                api_key = "{{ env('API_KEY') }}"
                plain = "no_ref_here"
                count = 42
                enabled = true
                nested = { key = "value" }
                list = ["a", "b"]

                [[topics]]
                match = "t"
                title = "t"
                body = "b"

                [mqtt]
                host = "localhost"
            "#,
        );
        let env = test_env(&[("API_KEY", "resolved_value")]);
        let config = load_config_files(&[path.path().to_path_buf()], &env)?;

        assert_eq!(
            config.settings.get("api_key"),
            Some(&serde_json::json!("resolved_value"))
        );
        assert_eq!(
            config.settings.get("plain"),
            Some(&serde_json::json!("no_ref_here"))
        );
        // Non-string values are not templates: they pass through
        // unchanged.
        assert_eq!(config.settings.get("count"), Some(&serde_json::json!(42)));
        assert_eq!(
            config.settings.get("enabled"),
            Some(&serde_json::json!(true))
        );
        assert_eq!(
            config.settings.get("nested"),
            Some(&serde_json::json!({"key": "value"}))
        );
        assert_eq!(
            config.settings.get("list"),
            Some(&serde_json::json!(["a", "b"]))
        );

        // A malformed template in a string setting aborts the load.
        let bad = write_temp_config("[settings]\nbad = \"{{ \"\n");
        let err = load_config_files(&[bad.path().to_path_buf()], &test_load_env())
            .expect_err("malformed setting template should fail the load");
        let chain = err_chain(&err);
        assert!(
            chain.contains("failed to render setting 'bad'"),
            "expected a setting render error, got: {chain}"
        );
        Ok(())
    }

    #[test]
    fn test_load_resolves_mqtt_host_env_ref() -> Result<()> {
        let path = write_temp_config(
            r#"
                [settings]

                [[topics]]
                match = "t"
                title = "t"
                body = "b"

                [mqtt]
                host = "{{ env('MQTT_HOST') }}"
            "#,
        );
        let env = test_env(&[("MQTT_HOST", "broker.example.com")]);
        let config = load_config_files(&[path.path().to_path_buf()], &env)?;

        assert_eq!(rstr(&config.mqtt.host), Some("broker.example.com"));
        Ok(())
    }

    #[test]
    fn test_load_resolves_settings_read_ref_via_load_environment() -> Result<()> {
        // Integration test for the production `read()` registration: setting
        // values are rendered through the load environment, which has
        // `read()` available.
        let mut secret = tempfile::NamedTempFile::new().expect("failed to create temp file");
        use std::io::Write;
        secret
            .write_all(b"file-secret-value\n")
            .expect("failed to write temp file");

        let path = write_temp_config(&format!(
            r#"
                [settings]
                api_key = "{{{{ read('{}') }}}}"

                [[topics]]
                match = "t"
                title = "t"
                body = "b"

                [mqtt]
                host = "localhost"
            "#,
            secret.path().display()
        ));
        let env = crate::render::build_load_environment();
        let config = load_config_files(&[path.path().to_path_buf()], &env)?;

        // Trailing newline is trimmed by the read() registration.
        assert_eq!(
            config.settings.get("api_key"),
            Some(&serde_json::json!("file-secret-value"))
        );
        Ok(())
    }

    #[test]
    fn test_load_resolves_mqtt_password_env_ref() -> Result<()> {
        let path = write_temp_config(
            r#"
                [settings]

                [[topics]]
                match = "t"
                title = "t"
                body = "b"

                [mqtt]
                host = "localhost"
                password = "{{ env('MQTT_PASS') }}"
            "#,
        );
        let env = test_env(&[("MQTT_PASS", "s3cret")]);
        let config = load_config_files(&[path.path().to_path_buf()], &env)?;

        assert_eq!(rsecret(&config.mqtt.password), Some("s3cret"));
        Ok(())
    }

    #[test]
    fn test_load_resolves_mqtt_username_env_ref() -> Result<()> {
        let path = write_temp_config(
            r#"
                [settings]

                [[topics]]
                match = "t"
                title = "t"
                body = "b"

                [mqtt]
                host = "localhost"
                username = "{{ env('MQTT_USER') }}"
            "#,
        );
        let env = test_env(&[("MQTT_USER", "alice")]);
        let config = load_config_files(&[path.path().to_path_buf()], &env)?;

        assert_eq!(rstr(&config.mqtt.username), Some("alice"));

        // A malformed username template aborts the load with the
        // username-specific context.
        let bad = write_temp_config("[mqtt]\nhost = \"localhost\"\nusername = \"{{ \"\n");
        let err = load_config_files(&[bad.path().to_path_buf()], &test_load_env())
            .expect_err("malformed username template should fail the load");
        let chain = err_chain(&err);
        assert!(
            chain.contains("failed to render mqtt username"),
            "expected a username render error, got: {chain}"
        );
        Ok(())
    }

    #[test]
    fn test_load_resolves_icon_env_ref() -> Result<()> {
        let path = write_temp_config(
            r#"
                [[topics]]
                match = "t"
                title = "t"
                body = "b"
                icon = "{{ env('ICON_NAME') }}"

                [mqtt]
                host = "localhost"
            "#,
        );
        let env = test_env(&[("ICON_NAME", "mail-send")]);
        let config = load_config_files(&[path.path().to_path_buf()], &env)?;

        assert_eq!(
            config.topics[0]
                .resolved
                .icon
                .as_ref()
                .map(Rendered::as_str),
            Some("mail-send")
        );
        Ok(())
    }

    #[test]
    fn test_load_icon_payload_vars_render_empty() -> Result<()> {
        // Payload variables have no context at load time: minijinja's
        // lenient mode renders a bare undefined variable as empty, so
        // the daemon default applies. (Property access on undefined,
        // e.g. `{{ after.camera }}`, is a hard render error at load —
        // the asymmetry is the same as in per-message rendering.)
        let path = write_temp_config(
            r#"
                [[topics]]
                match = "t"
                title = "t"
                body = "b"
                icon = "{{ camera }}"

                [mqtt]
                host = "localhost"
            "#,
        );
        let env = test_env(&[]);
        let config = load_config_files(&[path.path().to_path_buf()], &env)?;

        assert!(config.topics[0].resolved.icon.is_none());

        // Property access on an undefined payload variable is a hard
        // render error at load time, unlike the bare variable above.
        let path = write_temp_config(
            r#"
                [[topics]]
                match = "t"
                title = "t"
                body = "b"
                icon = "{{ after.camera }}"

                [mqtt]
                host = "localhost"
            "#,
        );
        let err = load_config_files(&[path.path().to_path_buf()], &test_env(&[]))
            .expect_err("payload property access in an icon should fail the load");
        let chain = err_chain(&err);
        assert!(
            chain.contains("topic 't': icon"),
            "expected an icon render error with topic context, got: {chain}"
        );
        Ok(())
    }

    #[test]
    fn test_load_icon_absent_is_none() -> Result<()> {
        let path = write_temp_config(
            r#"
                [[topics]]
                match = "t"
                title = "t"
                body = "b"

                [mqtt]
                host = "localhost"
            "#,
        );
        let config = load_config_files(&[path.path().to_path_buf()], &test_load_env())?;

        assert!(config.topics[0].resolved.icon.is_none());
        Ok(())
    }
}

mod redaction {
    use super::*;

    #[test]
    fn rendered_mqtt_debug_masks_password() {
        let mqtt = RenderedMqtt {
            host: Some(rendered("broker.local")),
            username: Some(rendered("alice")),
            password: Some(secret("hunter2")),
            ..Default::default()
        };
        let debug = format!("{mqtt:?}");
        assert!(!debug.contains("hunter2"), "password leaked: {debug}");
        assert!(
            debug.contains(crate::secrets::REDACTED_PLACEHOLDER),
            "placeholder missing: {debug}"
        );
        // Non-secret fields stay visible: over-masking breaks the
        // useful log line.
        assert!(debug.contains("broker.local"), "host missing: {debug}");
        assert!(debug.contains("alice"), "username missing: {debug}");
    }

    #[test]
    fn resolved_mqtt_debug_masks_password() {
        let mqtt = ResolvedMqtt {
            host: rendered("broker.local"),
            port: port_n(1883),
            username: None,
            password: Some(secret("hunter2")),
            tls: None,
        };
        let debug = format!("{mqtt:?}");
        assert!(!debug.contains("hunter2"), "password leaked: {debug}");
        assert!(
            debug.contains(crate::secrets::REDACTED_PLACEHOLDER),
            "placeholder missing: {debug}"
        );
        assert!(debug.contains("broker.local"), "host missing: {debug}");
    }

    #[cfg(feature = "native-tls")]
    #[test]
    fn rendered_tls_debug_masks_pkcs12_password() {
        let tls = RenderedTls {
            ca_cert: Some(PathBuf::from("/etc/ssl/ca.pem")),
            pkcs12: Some(PathBuf::from("/etc/ssl/id.p12")),
            pkcs12_password: Some(secret("p12pass")),
        };
        let debug = format!("{tls:?}");
        assert!(!debug.contains("p12pass"), "password leaked: {debug}");
        assert!(
            debug.contains(crate::secrets::REDACTED_PLACEHOLDER),
            "placeholder missing: {debug}"
        );
        assert!(debug.contains("ca.pem"), "ca_cert path missing: {debug}");
    }

    #[cfg(feature = "native-tls")]
    #[test]
    fn resolved_tls_debug_masks_pkcs12_password() {
        let tls = ResolvedTls {
            ca_cert: PathBuf::from("/etc/ssl/ca.pem"),
            pkcs12_identity: Some((PathBuf::from("/etc/ssl/id.p12"), secret("p12pass"))),
        };
        let debug = format!("{tls:?}");
        assert!(!debug.contains("p12pass"), "password leaked: {debug}");
        assert!(
            debug.contains(crate::secrets::REDACTED_PLACEHOLDER),
            "placeholder missing: {debug}"
        );
        assert!(
            debug.contains("id.p12"),
            "pkcs12 path should stay visible: {debug}"
        );
    }

    #[test]
    fn rendered_mqtt_debug_without_password_shows_no_placeholder() {
        let mqtt = RenderedMqtt {
            host: Some(rendered("broker.local")),
            username: Some(rendered("alice")),
            password: None,
            ..Default::default()
        };
        let debug = format!("{mqtt:?}");
        assert!(
            !debug.contains(crate::secrets::REDACTED_PLACEHOLDER),
            "absent password should not show a placeholder: {debug}"
        );
        assert!(debug.contains("broker.local"), "host missing: {debug}");
    }

    #[test]
    fn resolved_mqtt_debug_without_password_shows_no_placeholder() {
        let mqtt = ResolvedMqtt {
            host: rendered("broker.local"),
            port: port_n(1883),
            username: None,
            password: None,
            tls: None,
        };
        let debug = format!("{mqtt:?}");
        assert!(
            !debug.contains(crate::secrets::REDACTED_PLACEHOLDER),
            "absent password should not show a placeholder: {debug}"
        );
        assert!(debug.contains("broker.local"), "host missing: {debug}");
    }

    #[cfg(feature = "native-tls")]
    #[test]
    fn rendered_tls_debug_without_pkcs12_password_shows_no_placeholder() {
        let tls = RenderedTls {
            ca_cert: Some(PathBuf::from("/etc/ssl/ca.pem")),
            pkcs12: None,
            pkcs12_password: None,
        };
        let debug = format!("{tls:?}");
        assert!(
            !debug.contains(crate::secrets::REDACTED_PLACEHOLDER),
            "absent password should not show a placeholder: {debug}"
        );
        assert!(debug.contains("ca.pem"), "ca_cert path missing: {debug}");
    }

    #[cfg(feature = "native-tls")]
    #[test]
    fn resolved_tls_debug_without_pkcs12_identity_shows_no_placeholder() {
        let tls = ResolvedTls {
            ca_cert: PathBuf::from("/etc/ssl/ca.pem"),
            pkcs12_identity: None,
        };
        let debug = format!("{tls:?}");
        assert!(
            !debug.contains(crate::secrets::REDACTED_PLACEHOLDER),
            "absent identity should not show a placeholder: {debug}"
        );
        assert!(debug.contains("ca.pem"), "ca_cert path missing: {debug}");
    }

    #[test]
    fn finalized_config_debug_masks_password() {
        let config = FinalizedConfig {
            settings: HashMap::from([("camera".to_string(), serde_json::json!("front_door"))]),
            mqtt: RenderedMqtt {
                host: Some(rendered("broker.local")),
                username: Some(rendered("alice")),
                password: Some(secret("hunter2")),
                ..Default::default()
            },
            ..Default::default()
        };
        let debug = format!("{config:?}");
        assert!(!debug.contains("hunter2"), "password leaked: {debug}");
        assert!(
            debug.contains(crate::secrets::REDACTED_PLACEHOLDER),
            "placeholder missing: {debug}"
        );
        assert!(debug.contains("broker.local"), "host missing: {debug}");
        assert!(debug.contains("alice"), "username missing: {debug}");
        assert!(debug.contains("front_door"), "settings missing: {debug}");
    }
}
