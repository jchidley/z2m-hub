# Constraints

This file captures the operational boundaries that should shape code changes and deployment choices.

## Operational constraints

A few constraints are structural enough that code changes should treat them as boundaries rather than convenience choices.

## LAN-only protocols

All runtime integrations are intentionally plain LAN protocols with no TLS layer.

The service uses `ws://` for Zigbee2MQTT, `http://` for heating-mvp, PostgreSQL wire protocol for TimescaleDB, and raw TCP for ebusd. This avoids OpenSSL and certificate complexity in a private LAN deployment and keeps ARM cross-compilation simpler.

## No subprocess integration

Runtime integrations must not shell out to local commands for core control paths.

The project previously moved away from subprocess-based ebusd access because `tokio::process` pulled in a GLIBC requirement newer than the target Pi host. Use direct TCP or HTTP integrations instead of spawning local helpers from the Rust service.

## Single-binary deployment

The server, UI, automations, and protocol clients are expected to remain deployable as one binary.

The dashboard is embedded directly and the main process owns every route and background loop. This constraint is about operational simplicity rather than purity.

## Small-screen dashboard target

The dashboard must remain usable on a 320px-wide phone without any internet dependency.

The UI is tuned for an iPhone SE-sized viewport and polls the local API for state. Avoid design changes that assume wide layouts, external assets, or cloud services.

## No secrets in config files

Credentials must never be stored in TOML config files, command-line arguments, or checked-in source.

For Pi/Linux services, the supported long-lived secret path is systemd encrypted credentials via `systemd-creds encrypt` and `LoadCredentialEncrypted=`. For trusted dev/test-machine use only, one-shot environment injection from `ak` is allowed. `LoadCredential=` from plaintext files is not allowed. This prevents accidental commits, world-readable files on disk, and secrets leaking into process listings. See [Secret management](infrastructure.md#secret-management) for the implementation.

## Timestamp semantics

Most timestamps in this service are coarse event markers rather than exact physical sample times.

- Multical source readings are roughly two seconds apart. The November database replays use ten-second rows; the hub polls on a ten-second interval. A `dhw` write records a model event, recovery or retry, not a periodic heartbeat.
- Host clock sync, polling jitter, network delay, and write-time stamping dominate any microsecond-looking digits, so sub-second precision should not be treated as physical truth by default.
- Do not add a sub-second contract here unless a new feature genuinely depends on timing alignment and documents what the timestamp means.
- The shared platform rationale, plus the electricity-monitoring exception for sub-second cross-board lag work, lives in the sibling `energy-hub` repository, `docs/reference/infrastructure.md` (“Timestamp semantics and required precision”).

## Restart recovery assumptions

The service accepts in-memory state loss on restart only because each subsystem has a recovery path.

Zigbee device state is rebuilt from retained WebSocket messages, and DHW recovery consults PostgreSQL before reporting a range or unknown. Motion and manual-light timers survive a WebSocket reconnect but not a process restart. The hub does not replay missed light commands after an outage. The PostgreSQL seam must also fail safe while the database is down: z2m-hub should still boot, DHW litres should become unknown, and later calls should retry once TimescaleDB is reachable again. New features should define an equally clear recovery story.
