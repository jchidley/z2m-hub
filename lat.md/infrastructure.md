# Infrastructure

This file records the deployment topology, config ownership, and live host relationships around z2m-hub.

## Deployment and configuration

z2m-hub runs on the LAN as a Raspberry Pi service and depends on neighbouring hosts for Zigbee, telemetry, and heating data.

## Hosts and roles

The deployed system uses these LAN hostnames. The router provides local DNS and DHCP under the `chidley.home` domain.

- `pi5data.chidley.home` runs z2m-hub (systemd service), plus Docker containers: TimescaleDB (`timescale/timescaledb:latest-pg17`), Grafana, Mosquitto, and ebusd
- `emonpi.chidley.home` runs Zigbee2MQTT and the Zigbee coordinator
- `emondhw.chidley.home` publishes Multical DHW heat-meter data

PostgreSQL/TimescaleDB is the hub’s database. The April shutdown retired the legacy InfluxDB path, not TimescaleDB; see [TSDB migration](tsdb-migration.md).

Open [the dashboard](http://pi5data.chidley.home:3030/) on the household LAN. Use the full hostname because some Android clients do not append the LAN search domain reliably.

## Config ownership

Runtime configuration is intentionally small and split between code constants and one TOML file.

`/etc/z2m-hub.toml` is loaded at startup with built-in defaults as fallback. That file carries DHW model parameters and a `[database]` section for the PostgreSQL connection (host, port, dbname, user). The PostgreSQL host defaults to `pi5data.chidley.home` on port 5432; explicit settings in the installed TOML override these defaults. The Zigbee and heating-service URLs, eBUS address, dashboard port, light lists and motion thresholds are code constants.

## Secret management

Secrets follow device class and trust boundary.

Pi/Linux services hold stronger runtime secrets and must use systemd encrypted credentials via `systemd-creds encrypt` + `LoadCredentialEncrypted=`. Do not store secrets in TOML, pass them on command lines, check them into the repo, or use `LoadCredential=` from plaintext files.

On the trusted development machine, use the approved credential helper only inside the consuming command. Starting the hub is not an isolated test: its defaults point at household services. The database tests use a separate disposable loopback fixture.

MCUs should prefer a gateway pattern via MQTT or a Pi-owned API and should not hold database or cloud secrets unless unavoidable. Any device that must access PostgreSQL, MQTT, or another backend directly gets its own least-privilege credential. Assume MCU secrets may be extractable, so use per-device rotation and revocation.

Many field devices already publish to Pi-side services over MQTT, so stronger secrets should stay on the Pi side.

For z2m-hub specifically, the PostgreSQL password is the only runtime secret the service needs.

Password resolution order in [`DatabaseConfig`](../src/main.rs):

1. **systemd credential** — `$CREDENTIALS_DIRECTORY/pgpassword`, decrypted at runtime by systemd from the encrypted blob at `/etc/z2m-hub/pgpassword.encrypted`. This is the production path.
2. **`PGPASSWORD` environment variable** — fallback for trusted development use.

No plaintext password fields exist in the config struct.

For production, provision an encrypted systemd credential and configure `LoadCredentialEncrypted=pgpassword:/etc/z2m-hub/pgpassword.encrypted`. The Rust service reads the file systemd makes available at startup; it does not provision the credential or verify how it was encrypted.

Replacing the blob redistributes a credential; it does not change the PostgreSQL role password. Coordinate rotation with the database owner and other consumers. Apply the same DHW-idle check to a credential-related restart as to a binary release.

## Device roles

Only a subset of Zigbee devices are semantically significant to this service.

Important named devices are:

- motion sensors: `landing_motion`, `hall_motion`
- motion-linked lights: `landing`, `hall`
- dashboard-only light: `top_landing`
- other slashless device reports, such as room temperature readings, are cached but have no lighting rule

The hub caches slashless device topics, both retained and live. Only the named lights and motion sensors participate in the lighting rules; other device messages can still establish that the connection is active.

## Build and deploy path

The project is cross-compiled on x86_64 and deployed as a single ARM64 binary.

Build from the checkout root with `cargo build --release --target aarch64-unknown-linux-gnu`. The installed binary is `/usr/local/bin/z2m-hub`; replacing it does not install TOML, credentials or a service unit.

For an authorized release, stage and verify the ARM64 binary and preserve the prior binary first. **Immediately before restart**, independently read the compressor status, pump state and DHW mode. If DHW is charging, a read fails, or the signals disagree, leave the running service alone. After restart, verify the running binary, service and dashboard. See [Metered draw release check: 2026-11-29](reviews.md#metered-draw-release-check-2026-11-29) for a dated example.

## Reference submodule

The Zigbee2MQTT source tree is vendored as a reference, not as a build dependency.

`vendor/zigbee2mqtt` is a reference submodule pinned by Git commit. Its source is available after submodule initialization; building the hub does not require it.
