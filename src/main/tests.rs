use super::*;
use crate::config::Resolved;
use serde_json::json;

#[test]
fn escape_for_log_leaves_plain_strings_unchanged() {
    assert_eq!(escape_for_log("camera-1/front_door"), "camera-1/front_door");
}

#[test]
fn payload_preview_escapes_control_characters() {
    let out = payload_preview(b"line1\nline2\t\x1b[31m\x00");
    assert!(
        !out.chars().any(|c| c.is_control()),
        "escaped preview must contain no control chars: {out:?}"
    );
    assert!(!out.contains('\n'), "escaped preview must be single-line");
    assert!(out.contains("line1\\nline2\\t\\u{1b}[31m\\u{0}"));
}

#[test]
fn payload_preview_escapes_non_ascii() {
    assert_eq!(payload_preview("caf\u{e9}".as_bytes()), "caf\\u{e9}");
}

#[test]
fn payload_preview_truncates_to_256_chars() {
    let out = payload_preview("a".repeat(300).as_bytes());
    assert_eq!(out.len(), 256);
    assert_eq!(out, "a".repeat(256));
}

#[test]
fn payload_preview_handles_invalid_utf8() {
    assert_eq!(payload_preview(&[0xff, 0xfe]), "<invalid utf-8>");
}

fn test_env() -> MessageEnvironment {
    let mut env = build_message_environment();
    env.add_global(
        "settings",
        minijinja::Value::from_pairs([("host", "10.0.0.1")]),
    );
    env
}

fn to_bytes(value: &serde_json::Value) -> Vec<u8> {
    serde_json::to_vec(value).expect("value should serialize")
}

fn runtime(rule: Topic) -> TopicRuntime {
    TopicRuntime {
        finalized: FinalizedTopic {
            rule,
            resolved: Resolved { icon: None },
        },
        store: EventStore::default(),
    }
}

mod selection {
    use super::*;

    #[test]
    fn select_rule_returns_none_when_no_rule_matches() {
        let mut runtimes: Vec<TopicRuntime> = vec![];
        assert!(select_rule(&mut runtimes, "some/topic").is_none());
    }

    #[test]
    fn select_rule_picks_first_match_in_config_order() {
        let make_topic = |pattern: &str| Topic {
            pattern: pattern.into(),
            title: "T".into(),
            body: "B".into(),
            image: None,
            actions: vec![],
            app_name: None,
            icon: None,
            event_key: None,
            renotify_on: Vec::new(),
            retain: None,
            ignore: Default::default(),
        };
        let mut runtimes: Vec<TopicRuntime> = vec![
            runtime(make_topic("cam/#")),
            runtime(make_topic("cam/1")),
            runtime(make_topic("other/#")),
        ];
        // Both "cam/#" and "cam/1" match "cam/1"; the first in config order
        // wins, and the returned index identifies the rule.
        let (idx, selected) = select_rule(&mut runtimes, "cam/1").expect("should match");
        assert_eq!(idx, RuleIndex::from(0));
        assert_eq!(selected.finalized.rule.pattern.as_str(), "cam/#");
    }
}

mod input {
    use super::*;

    #[test]
    fn non_object_payload_returns_none() {
        let mut rt = runtime(Topic {
            pattern: "cam/#".into(),
            title: "T".into(),
            body: "B".into(),
            image: None,
            actions: vec![],
            app_name: None,
            icon: None,
            event_key: None,
            renotify_on: Vec::new(),
            retain: None,
            ignore: Default::default(),
        });
        let active = ActiveEvents::default();
        let result = screen_payload(&mut rt, RuleIndex::from(0), &active, "cam/1", b"[1,2,3]");
        assert!(result.unwrap().is_none());
    }

    #[test]
    fn invalid_json_returns_err() {
        let mut rt = runtime(Topic {
            pattern: "t".into(),
            title: "T".into(),
            body: "B".into(),
            image: None,
            actions: vec![],
            app_name: None,
            icon: None,
            event_key: None,
            renotify_on: Vec::new(),
            retain: None,
            ignore: Default::default(),
        });
        let active = ActiveEvents::default();
        let result = screen_payload(&mut rt, RuleIndex::from(0), &active, "t", b"not json");
        assert!(result.is_err());
    }

    fn ignore_topic(event_key: Option<&str>) -> Topic {
        Topic {
            pattern: "t".into(),
            title: "T".into(),
            body: "B".into(),
            image: None,
            actions: vec![config::LabeledAction {
                label: "Open".into(),
                action: Action::Url(crate::render::UrlTemplate::new(
                    "https://example.com".into(),
                )),
            }],
            app_name: None,
            icon: None,
            event_key: event_key.map(Into::into),
            renotify_on: Vec::new(),
            retain: None,
            ignore: std::collections::BTreeMap::from([(
                "after.data.person".into(),
                vec!["me".to_string(), "alice".to_string()],
            )]),
        }
    }

    fn ignore_topic_two_paths() -> Topic {
        let mut topic = ignore_topic(None);
        topic
            .ignore
            .insert("after.data.camera".into(), vec!["porch".to_string()]);
        topic
    }

    #[test]
    fn ignore_suppresses_exact_match_without_committing_dedup() {
        let mut rt = runtime(ignore_topic(Some("after.id")));
        let active = ActiveEvents::default();

        let ignored = json!({"after": {"id": "abc", "data": {"person": "me"}}});
        assert!(
            screen_payload(
                &mut rt,
                RuleIndex::from(0),
                &active,
                "t",
                &to_bytes(&ignored)
            )
            .unwrap()
            .is_none(),
            "deny-list match should be dropped"
        );

        // Same key, non-matching value: proceeds, proving the ignored
        // message did not commit dedup state.
        let other = json!({"after": {"id": "abc", "data": {"person": "bob"}}});
        assert!(
            screen_payload(&mut rt, RuleIndex::from(0), &active, "t", &to_bytes(&other))
                .unwrap()
                .is_some(),
            "non-matching message with the same key should proceed"
        );

        // Repeating the non-matching payload is now dedup-suppressed.
        assert!(
            screen_payload(&mut rt, RuleIndex::from(0), &active, "t", &to_bytes(&other))
                .unwrap()
                .is_none(),
            "repeat should be suppressed by dedup"
        );
    }

    #[test]
    fn ignore_records_no_observation() {
        let mut rt = runtime(ignore_topic(Some("after.id")));
        let active = ActiveEvents::default();
        let ignored = json!({"after": {"id": "abc", "data": {"person": "me"}}});
        assert!(
            screen_payload(
                &mut rt,
                RuleIndex::from(0),
                &active,
                "t",
                &to_bytes(&ignored)
            )
            .unwrap()
            .is_none()
        );

        active.insert(
            1,
            ActiveEvent {
                rule_idx: RuleIndex::from(0),
                event_key: Some(EventKey::from("abc")),
                payload: json!({"stale": true}),
                actions: HashMap::new(),
                retain: RetainStrategy::Last,
            },
        );
        let taken = active.take(1).expect("entry should be present");
        assert_eq!(
            taken.payload,
            json!({"stale": true}),
            "ignored message must not record an observation"
        );
    }

    #[test]
    fn ignore_case_sensitive() {
        let mut rt = runtime(ignore_topic(None));
        let active = ActiveEvents::default();
        let payload = json!({"after": {"data": {"person": "Me"}}});
        assert!(
            screen_payload(
                &mut rt,
                RuleIndex::from(0),
                &active,
                "t",
                &to_bytes(&payload)
            )
            .unwrap()
            .is_some()
        );
    }

    #[test]
    fn ignore_matches_second_literal() {
        let mut rt = runtime(ignore_topic(None));
        let active = ActiveEvents::default();
        let payload = json!({"after": {"data": {"person": "alice"}}});
        assert!(
            screen_payload(
                &mut rt,
                RuleIndex::from(0),
                &active,
                "t",
                &to_bytes(&payload)
            )
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn ignore_matches_second_path() {
        let mut rt = runtime(ignore_topic_two_paths());
        let active = ActiveEvents::default();
        let payload = json!({"after": {"data": {"person": "bob", "camera": "porch"}}});
        assert!(
            screen_payload(
                &mut rt,
                RuleIndex::from(0),
                &active,
                "t",
                &to_bytes(&payload)
            )
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn ignore_missing_path_fails_open() {
        let mut rt = runtime(ignore_topic(None));
        let active = ActiveEvents::default();
        let payload = json!({"after": {}});
        assert!(
            screen_payload(
                &mut rt,
                RuleIndex::from(0),
                &active,
                "t",
                &to_bytes(&payload)
            )
            .unwrap()
            .is_some()
        );
    }

    #[test]
    fn ignore_non_scalar_fails_open() {
        for value in [json!(["me"]), json!({"name": "me"}), json!(null), json!(42)] {
            let mut rt = runtime(ignore_topic(None));
            let active = ActiveEvents::default();
            let payload = json!({"after": {"data": {"person": value}}});
            assert!(
                screen_payload(
                    &mut rt,
                    RuleIndex::from(0),
                    &active,
                    "t",
                    &to_bytes(&payload)
                )
                .unwrap()
                .is_some(),
                "non-string value {value} must fail open"
            );
        }
        // Literal "42" must not match numeric 42: strings only.
        let mut rt = runtime(Topic {
            ignore: std::collections::BTreeMap::from([(
                "after.data.count".into(),
                vec!["42".to_string()],
            )]),
            ..ignore_topic(None)
        });
        let active = ActiveEvents::default();
        let payload = json!({"after": {"data": {"count": 42}}});
        assert!(
            screen_payload(
                &mut rt,
                RuleIndex::from(0),
                &active,
                "t",
                &to_bytes(&payload)
            )
            .unwrap()
            .is_some()
        );
    }

    #[test]
    fn ignore_without_event_key_suppresses() {
        let mut rt = runtime(ignore_topic(None));
        let active = ActiveEvents::default();
        let payload = json!({"after": {"data": {"person": "me"}}});
        assert!(
            screen_payload(
                &mut rt,
                RuleIndex::from(0),
                &active,
                "t",
                &to_bytes(&payload)
            )
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn event_key_resolved_and_observation_recorded() {
        let mut rt = runtime(Topic {
            pattern: "t".into(),
            title: "T".into(),
            body: "B".into(),
            image: None,
            actions: vec![config::LabeledAction {
                label: "Open".into(),
                action: Action::Url(crate::render::UrlTemplate::new(
                    "https://example.com".into(),
                )),
            }],
            app_name: None,
            icon: None,
            event_key: Some("after.id".into()),
            renotify_on: Vec::new(),
            retain: None,
            ignore: Default::default(),
        });
        let active = ActiveEvents::default();
        let payload = json!({"after": {"id": "abc", "severity": "alert"}});

        // The observation is recorded before dedup decides, so the
        // key resolves and the observation lands in the registry.
        let (_, resolved_key) = screen_payload(
            &mut rt,
            RuleIndex::from(0),
            &active,
            "t",
            &to_bytes(&payload),
        )
        .unwrap()
        .expect("first sighting should proceed");
        assert_eq!(resolved_key, Some(EventKey::from("abc")));

        // A Last-retention entry with a stale snapshot resolves to the
        // recorded observation at take() time.
        active.insert(
            1,
            ActiveEvent {
                rule_idx: RuleIndex::from(0),
                event_key: Some(EventKey::from("abc")),
                payload: json!({"stale": true}),
                actions: HashMap::new(),
                retain: RetainStrategy::Last,
            },
        );
        let taken = active.take(1).expect("entry should exist");
        assert_eq!(taken.payload, payload);
    }

    #[test]
    fn dedup_suppresses_repeat_payload() {
        let mut rt = runtime(Topic {
            pattern: "frigate/events".into(),
            title: "{{ after.camera }}".into(),
            body: "{{ after.severity }}".into(),
            image: None,
            actions: vec![],
            app_name: None,
            icon: None,
            event_key: Some("after.id".into()),
            renotify_on: Vec::new(),
            retain: None,
            ignore: Default::default(),
        });
        let payload =
            to_bytes(&json!({"after":{"id":"abc","camera":"Backyard","severity":"alert"}}));
        let active = ActiveEvents::default();

        // First sighting emits.
        let first = screen_payload(
            &mut rt,
            RuleIndex::from(0),
            &active,
            "frigate/events",
            &payload,
        );
        assert!(first.unwrap().is_some());

        // Identical repeat is suppressed before rendering.
        let repeat = screen_payload(
            &mut rt,
            RuleIndex::from(0),
            &active,
            "frigate/events",
            &payload,
        );
        assert!(repeat.unwrap().is_none());
    }

    #[test]
    fn suppressed_observation_is_still_recorded() {
        let mut rt = runtime(Topic {
            pattern: "frigate/events".into(),
            title: "{{ after.camera }}".into(),
            body: "{{ after.severity }}".into(),
            image: None,
            actions: vec![config::LabeledAction {
                label: "Open".into(),
                action: Action::Url(crate::render::UrlTemplate::new(
                    "https://example.com".into(),
                )),
            }],
            app_name: None,
            icon: None,
            event_key: Some("after.id".into()),
            renotify_on: Vec::new(),
            retain: None,
            ignore: Default::default(),
        });
        let active = ActiveEvents::default();

        // First sighting emits; the payload differs in a non-key field so
        // the suppressed repeat below is distinguishable in the registry.
        let first = to_bytes(&json!({"after":{"id":"abc","severity":"alert"}}));
        assert!(
            screen_payload(
                &mut rt,
                RuleIndex::from(0),
                &active,
                "frigate/events",
                &first
            )
            .unwrap()
            .is_some()
        );

        // Same event key: suppressed (no notification), but the observation
        // is still recorded so `Last` retention clicks render against it.
        let repeat = json!({"after":{"id":"abc","severity":"info"}});
        let repeat_bytes = to_bytes(&repeat);
        assert!(
            screen_payload(
                &mut rt,
                RuleIndex::from(0),
                &active,
                "frigate/events",
                &repeat_bytes
            )
            .unwrap()
            .is_none(),
            "repeat with unchanged renotify paths should be suppressed"
        );

        active.insert(
            1,
            ActiveEvent {
                rule_idx: RuleIndex::from(0),
                event_key: Some(EventKey::from("abc")),
                payload: json!({"stale": true}),
                actions: HashMap::new(),
                retain: RetainStrategy::Last,
            },
        );
        let taken = active.take(1).expect("entry should exist");
        assert_eq!(
            taken.payload, repeat,
            "suppressed observation should refresh latest_payloads"
        );
    }

    #[test]
    fn event_stores_are_per_topic_rule() {
        let make_topic = |pattern: &str| Topic {
            pattern: pattern.into(),
            title: "T".into(),
            body: "B".into(),
            image: None,
            actions: vec![],
            app_name: None,
            icon: None,
            event_key: Some("after.id".into()),
            renotify_on: Vec::new(),
            retain: None,
            ignore: Default::default(),
        };
        let mut runtimes: Vec<TopicRuntime> =
            vec![runtime(make_topic("cam/a")), runtime(make_topic("cam/b"))];
        // Same event key value under both rules; each rule's store must
        // decide independently.
        let payload = to_bytes(&json!({"after":{"id":"shared-id","camera":"Backyard"}}));
        let active = ActiveEvents::default();

        // First sighting under rule A emits.
        let (idx_a, rt) = select_rule(&mut runtimes, "cam/a").expect("cam/a matches");
        let first = screen_payload(rt, idx_a, &active, "cam/a", &payload);
        assert!(first.unwrap().is_some());

        // Repeat under rule A is suppressed by rule A's store.
        let (idx_a, rt) = select_rule(&mut runtimes, "cam/a").expect("cam/a matches");
        let repeat_a = screen_payload(rt, idx_a, &active, "cam/a", &payload);
        assert!(repeat_a.unwrap().is_none());

        // Same key value under rule B emits: rule B's store has not seen it.
        let (idx_b, rt) = select_rule(&mut runtimes, "cam/b").expect("cam/b matches");
        let first_b = screen_payload(rt, idx_b, &active, "cam/b", &payload);
        assert!(first_b.unwrap().is_some());

        // Repeat under rule B is suppressed by rule B's store.
        let (idx_b, rt) = select_rule(&mut runtimes, "cam/b").expect("cam/b matches");
        let repeat_b = screen_payload(rt, idx_b, &active, "cam/b", &payload);
        assert!(repeat_b.unwrap().is_none());
    }

    #[test]
    fn observations_are_namespaced_by_rule_index() {
        // Two rules whose event keys resolve to the same string: an
        // observation recorded through rule A must not substitute into
        // rule B's entry at take() time.
        let make_topic = |pattern: &str| Topic {
            pattern: pattern.into(),
            title: "T".into(),
            body: "B".into(),
            image: None,
            actions: vec![config::LabeledAction {
                label: "Open".into(),
                action: Action::Url(crate::render::UrlTemplate::new(
                    "https://example.com".into(),
                )),
            }],
            app_name: None,
            icon: None,
            event_key: Some("after.id".into()),
            renotify_on: Vec::new(),
            retain: None,
            ignore: Default::default(),
        };
        let mut runtimes = vec![runtime(make_topic("cam/a")), runtime(make_topic("cam/b"))];
        let payload = to_bytes(&json!({"after":{"id":"shared"}}));
        let active = ActiveEvents::default();

        // Rule A observes and commits the key.
        let (idx_a, rt) = select_rule(&mut runtimes, "cam/a").expect("cam/a matches");
        assert!(
            screen_payload(rt, idx_a, &active, "cam/a", &payload)
                .unwrap()
                .is_some()
        );

        // Rule B's entry (different rule index, same key string) keeps its
        // own snapshot: rule A's observation record is not consulted.
        active.insert(
            1,
            ActiveEvent {
                rule_idx: RuleIndex::from(1),
                event_key: Some(EventKey::from("shared")),
                payload: json!({"stale": true}),
                actions: HashMap::new(),
                retain: RetainStrategy::Last,
            },
        );
        let taken = active.take(1).expect("entry should exist");
        assert_eq!(
            taken.payload,
            json!({"stale": true}),
            "rule B's take() must not substitute rule A's observation"
        );
    }
}

mod rendering {
    use super::*;

    #[test]
    fn valid_payload_produces_prepared() {
        let rt = runtime(Topic {
            pattern: "cam/#".into(),
            title: "{{ name }}".into(),
            body: "detected {{ count }}".into(),
            image: None,
            actions: vec![],
            app_name: None,
            icon: None,
            event_key: None,
            renotify_on: Vec::new(),
            retain: None,
            ignore: Default::default(),
        });
        let payload = json!({"name": "front", "count": 3});
        let prepared = render_notification(
            &rt.finalized.rule,
            rt.finalized.resolved.icon.as_ref(),
            &test_env(),
            &payload,
        )
        .unwrap();
        assert_eq!(prepared.notification.title.as_str(), "front");
        assert_eq!(prepared.notification.body.as_str(), "detected 3");
        assert!(prepared.image_url.is_none());
    }

    #[test]
    fn icon_is_passed_through_verbatim() {
        // The notification icon comes from the runtime's
        // load-time-resolved icon,
        // copied verbatim — it is not rendered against the payload.
        let mut rt = runtime(Topic {
            pattern: "cam/#".into(),
            title: "{{ name }}".into(),
            body: "B".into(),
            image: None,
            actions: vec![],
            app_name: None,
            icon: None,
            event_key: None,
            renotify_on: Vec::new(),
            retain: None,
            ignore: Default::default(),
        });
        rt.finalized.resolved.icon = Some(Rendered::literal("video-camera"));
        let payload = json!({"name": "front"});
        let prepared = render_notification(
            &rt.finalized.rule,
            rt.finalized.resolved.icon.as_ref(),
            &test_env(),
            &payload,
        )
        .unwrap();
        assert_eq!(
            prepared.notification.icon.as_ref().map(Rendered::as_str),
            Some("video-camera")
        );
    }

    #[test]
    fn read_function_unavailable_in_message_environment() {
        // `read()` is scoped to the config-load environment; per-message
        // rendering with the message environment must not read the file
        // (calling an unregistered template function is a render error).
        let mut file = tempfile::NamedTempFile::new().expect("failed to create temp file");
        use std::io::Write;
        file.write_all(b"secret-from-file\n")
            .expect("failed to write temp file");

        let rt = runtime(Topic {
            pattern: "t".into(),
            title: format!("{{{{ read('{}') }}}}", file.path().display()).into(),
            body: "B".into(),
            image: None,
            actions: vec![],
            app_name: None,
            icon: None,
            event_key: None,
            renotify_on: Vec::new(),
            retain: None,
            ignore: Default::default(),
        });
        let payload = json!({});
        let result = render_notification(
            &rt.finalized.rule,
            rt.finalized.resolved.icon.as_ref(),
            &test_env(),
            &payload,
        );
        assert!(
            result.is_err(),
            "read() must not be callable in the message environment"
        );
    }

    #[test]
    fn actions_are_mapped_correctly() {
        let rt = runtime(Topic {
            pattern: "t".into(),
            title: "T".into(),
            body: "B".into(),
            image: None,
            actions: vec![config::LabeledAction {
                label: "Open".into(),
                action: Action::Url(crate::render::UrlTemplate::new(
                    "https://example.com/{{ id }}".into(),
                )),
            }],
            app_name: None,
            icon: None,
            event_key: None,
            renotify_on: Vec::new(),
            retain: None,
            ignore: Default::default(),
        });
        let payload = json!({"id": "42"});
        let prepared = render_notification(
            &rt.finalized.rule,
            rt.finalized.resolved.icon.as_ref(),
            &test_env(),
            &payload,
        )
        .unwrap();
        assert_eq!(
            prepared.notification.actions,
            vec!["action_0".to_string(), "Open".to_string()]
        );
        // The raw template is retained for click-time rendering.
        match &prepared.actions["action_0"] {
            Action::Url(url_action) => {
                assert_eq!(
                    url_action,
                    &crate::render::UrlTemplate::new("https://example.com/{{ id }}".into())
                )
            }
            other => panic!("expected Action::Url, got: {other:?}"),
        }
        assert!(prepared.event_key.is_none());
        assert_eq!(prepared.retain, RetainStrategy::Last);
    }

    #[test]
    fn broken_action_template_still_produces_prepared() {
        // Action payload templates are not evaluated at dispatch time; a
        // broken template only surfaces at click time.
        let rt = runtime(Topic {
            pattern: "t".into(),
            title: "T".into(),
            body: "B".into(),
            image: None,
            actions: vec![config::LabeledAction {
                label: "Open".into(),
                action: Action::Url(crate::render::UrlTemplate::new(
                    "https://example.com/{{ unclosed".into(),
                )),
            }],
            app_name: None,
            icon: None,
            event_key: None,
            renotify_on: Vec::new(),
            retain: None,
            ignore: Default::default(),
        });
        let payload = json!({});
        let prepared = render_notification(
            &rt.finalized.rule,
            rt.finalized.resolved.icon.as_ref(),
            &test_env(),
            &payload,
        )
        .expect("dispatch-time rendering should not fail on action templates");
        assert!(prepared.actions.contains_key("action_0"));
    }
}

mod rollback {
    use super::*;

    #[test]
    fn rollback_drain_forgets_key_on_the_arriving_rules_store() {
        let make_topic = |pattern: &str| Topic {
            pattern: pattern.into(),
            title: "T".into(),
            body: "B".into(),
            image: None,
            actions: vec![],
            app_name: None,
            icon: None,
            event_key: Some("after.id".into()),
            renotify_on: Vec::new(),
            retain: None,
            ignore: Default::default(),
        };
        let mut runtimes = vec![runtime(make_topic("cam/a")), runtime(make_topic("cam/b"))];
        let payload = to_bytes(&json!({"after":{"id":"shared-id"}}));
        let active = ActiveEvents::default();

        // Both rules commit the same event key value; each store sees it.
        let (idx_a, rt) = select_rule(&mut runtimes, "cam/a").expect("cam/a matches");
        assert!(
            screen_payload(rt, idx_a, &active, "cam/a", &payload)
                .unwrap()
                .is_some()
        );
        let (idx_b, rt) = select_rule(&mut runtimes, "cam/b").expect("cam/b matches");
        assert!(
            screen_payload(rt, idx_b, &active, "cam/b", &payload)
                .unwrap()
                .is_some()
        );

        // A failed dispatch on cam/a rolls back only cam/a's store, even
        // though rule B holds an entry for the same event key value.
        let (tx, mut rx) = tokio::sync::mpsc::channel(ROLLBACK_CHANNEL_CAPACITY);
        request_rollback(&tx, idx_a, Some(&EventKey::from("shared-id")));
        drop(tx);
        drain_rollbacks(&mut rx, &mut runtimes);

        let (idx_a, rt) = select_rule(&mut runtimes, "cam/a").expect("cam/a matches");
        assert!(
            screen_payload(rt, idx_a, &active, "cam/a", &payload)
                .unwrap()
                .is_some(),
            "cam/a should re-emit after rollback"
        );
        let (idx_b, rt) = select_rule(&mut runtimes, "cam/b").expect("cam/b matches");
        assert!(
            screen_payload(rt, idx_b, &active, "cam/b", &payload)
                .unwrap()
                .is_none(),
            "cam/b should stay suppressed"
        );
    }

    #[test]
    fn rollback_drain_drops_requests_for_out_of_range_indices() {
        let mut runtimes: Vec<TopicRuntime> = vec![runtime(Topic {
            pattern: "cam/a".into(),
            title: "T".into(),
            body: "B".into(),
            image: None,
            actions: vec![],
            app_name: None,
            icon: None,
            event_key: Some("after.id".into()),
            renotify_on: Vec::new(),
            retain: None,
            ignore: Default::default(),
        })];
        let (tx, mut rx) = tokio::sync::mpsc::channel(ROLLBACK_CHANNEL_CAPACITY);
        request_rollback(
            &tx,
            RuleIndex::from(usize::MAX),
            Some(&EventKey::from("shared-id")),
        );
        drop(tx);
        // Out-of-range index: warn + drop, no panic, store untouched.
        drain_rollbacks(&mut rx, &mut runtimes);
    }

    #[test]
    fn request_rollback_is_best_effort_when_channel_is_full() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        tx.try_send(RollbackRequest {
            rule_idx: RuleIndex::from(0),
            event_key: "other".into(),
        })
        .expect("first send should fit");
        // Channel full: warn + drop, no panic.
        request_rollback(&tx, RuleIndex::from(0), Some(&EventKey::from("shared-id")));
        // No resolved key (rule without event_key): no-op.
        request_rollback(&tx, RuleIndex::from(0), None);
    }

    #[test]
    fn render_failure_after_commit_rolls_back_dedup_state() {
        // Broken title template: dedup commits, then rendering fails, so no
        // notification is ever dispatched for the key.
        let mut rt = runtime(Topic {
            pattern: "cam/a".into(),
            title: "{{ unclosed".into(),
            body: "B".into(),
            image: None,
            actions: vec![config::LabeledAction {
                label: "Open".into(),
                action: Action::Url(crate::render::UrlTemplate::new(
                    "https://example.com".into(),
                )),
            }],
            app_name: None,
            icon: None,
            event_key: Some("after.id".into()),
            renotify_on: Vec::new(),
            retain: None,
            ignore: Default::default(),
        });
        let payload = to_bytes(&json!({"after":{"id":"abc"}}));
        let json_value: serde_json::Value = serde_json::from_slice(&payload).unwrap();
        let active = ActiveEvents::default();

        // The dedup commit happens before rendering.
        assert!(
            screen_payload(&mut rt, RuleIndex::from(0), &active, "cam/a", &payload)
                .unwrap()
                .is_some()
        );

        // Render failure requests rollback for the committed key.
        let (tx, mut rx) = tokio::sync::mpsc::channel(ROLLBACK_CHANNEL_CAPACITY);
        let result = render_or_rollback(
            &rt.finalized.rule,
            rt.finalized.resolved.icon.as_ref(),
            &test_env(),
            &json_value,
            RuleIndex::from(0),
            Some(&EventKey::from("abc")),
            &tx,
        );
        assert!(result.is_err(), "broken template should fail rendering");
        drop(tx);
        let mut runtimes = vec![rt];
        drain_rollbacks(&mut rx, &mut runtimes);
        let mut rt = runtimes.swap_remove(0);

        // The key re-emits after rollback instead of staying suppressed
        // forever.
        assert!(
            screen_payload(&mut rt, RuleIndex::from(0), &active, "cam/a", &payload)
                .unwrap()
                .is_some(),
            "key should re-emit after render-failure rollback"
        );
    }
}

mod credentials {
    use super::*;

    fn rendered(s: &str) -> Rendered {
        Rendered::literal(s)
    }

    #[test]
    fn credential_gap_both_present_is_none() {
        let user = rendered("alice");
        let pass = rendered("s3cret");
        // `None` lets `setup_mqtt` call `set_credentials` verbatim.
        assert_eq!(credential_gap(Some(&user), Some(&pass)), None);
    }

    #[test]
    fn credential_gap_neither_present_is_none() {
        // `None` lets `setup_mqtt` proceed without credentials.
        assert_eq!(credential_gap(None, None), None);
    }

    #[test]
    fn credential_gap_username_only_names_missing_password() {
        let user = rendered("alice");
        let gap = credential_gap(Some(&user), None).expect("lone username is a gap");
        assert_eq!(
            gap,
            "mqtt username is set but no password was given; set a password or remove the username"
        );
        assert!(!gap.contains("alice"), "error must not leak the username");
    }

    #[test]
    fn credential_gap_password_only_names_missing_username() {
        let pass = rendered("s3cret");
        let gap = credential_gap(None, Some(&pass)).expect("lone password is a gap");
        assert_eq!(
            gap,
            "mqtt password is set but no username was given; set a username or remove the password"
        );
        assert!(!gap.contains("s3cret"), "error must not leak the password");
    }

    #[test]
    fn credential_gap_both_present_with_empty_username_is_none() {
        let user = Rendered::EMPTY;
        let pass = rendered("s3cret");
        // Empty strings count as present: `set_credentials` is taken.
        assert_eq!(credential_gap(Some(&user), Some(&pass)), None);
    }

    #[test]
    fn credential_gap_both_present_with_empty_password_is_none() {
        let user = rendered("alice");
        let pass = Rendered::EMPTY;
        // Empty strings count as present: `set_credentials` is taken.
        assert_eq!(credential_gap(Some(&user), Some(&pass)), None);
    }

    #[test]
    fn credential_gap_both_present_with_both_empty_is_none() {
        // Empty strings count as present: `set_credentials` is taken.
        assert_eq!(
            credential_gap(Some(&Rendered::EMPTY), Some(&Rendered::EMPTY)),
            None
        );
    }

    #[test]
    fn credential_gap_lone_empty_username_is_still_a_gap() {
        assert!(credential_gap(Some(&Rendered::EMPTY), None).is_some());
    }

    #[test]
    fn credential_gap_lone_empty_password_is_still_a_gap() {
        assert!(credential_gap(None, Some(&Rendered::EMPTY)).is_some());
    }
}
