# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.0] - 2027-01-01

### Added

- MQTT to D-Bus desktop notification bridge: MQTT messages matching a configured topic pattern are rendered and dispatched as desktop notifications.
- Jinja-style template rendering for notification titles, bodies, image URLs, and action labels, using values from the MQTT JSON payload and configurable global settings.
- Notification actions: open a URL, spawn a command without a shell, or publish a payload to another MQTT topic.
- Thumbnails: fetch an image URL from a payload and include it in the notification.
- Deduplication and re-notify policies based on an event key, with payload retention policies for action rendering at click time.
- `allowed_hosts` allow-list for restricting hosts in URLs fetched for images and opened by actions.
- rustls and native-tls TLS backends for MQTT, including mutual TLS support.
- Home Manager module installing a systemd user service for the daemon.

[Unreleased]: https://github.com/irobot/mqtt2dbus/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/irobot/mqtt2dbus/releases/tag/v0.1.0
