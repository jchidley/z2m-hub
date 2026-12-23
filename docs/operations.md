# Operations

## Services and configuration

- `pi5data.chidley.home`: systemd service `z2m-hub`, TimescaleDB (PostgreSQL), ebusd and the local heating-mvp proxy target.
- `emonpi.chidley.home`: Zigbee coordinator and Zigbee2MQTT.
- `emondhw.chidley.home`: Multical heat-meter publisher.

The legacy InfluxDB path was retired; TimescaleDB remains active. See `docs/reference/tsdb-migration.md` in the sibling `energy-hub` repository for the shared shutdown record.

Use the [full dashboard hostname](http://pi5data.chidley.home:3030/); some phones omit the LAN search domain.

At startup the hub reads **`/etc/z2m-hub.toml`**, not the [checkout copy](../z2m-hub.toml). Missing or invalid config falls back to built-in defaults. Check the startup log for effective capacity and database target. TOML sets DHW parameters and PostgreSQL host, port, database and user (default `127.0.0.1:5432`; an explicit remote host and port take precedence). Protocol endpoints, dashboard port and lighting rules are compiled in. The pinned `vendor/zigbee2mqtt` submodule is for reference only; builds do not require it.

On pi5data the database and ebusd are Docker-published host ports. Use `[database].host = "127.0.0.1"` for the local database. This is a separate installed-config change: a binary update alone leaves an explicit LAN address in effect. The hub connects directly to ebusd on 127.0.0.1:8888 and heating-mvp on 127.0.0.1:3031, not through an HTTP proxy. It has no MQTT client. Zigbee2MQTT on emonpi and meter delivery from emondhw still depend on the LAN.

A database operation opens a fresh bounded session. Cancellation drops its socket; a failed checkpoint stays pending for the next tick. A reachable database does not imply fresh telemetry. Compare source times, not connection counts, and use fresh motion after a WebSocket reconnect to assess event delivery.

From the development machine:

```bash
ssh jack@pi5data 'sudo systemctl status z2m-hub'
ssh jack@pi5data 'sudo journalctl -u z2m-hub -f'
```

## Credentials

The only runtime secret is the PostgreSQL password. Never put it in TOML, source, command arguments or plaintext credential files.

On Linux services, provision with `systemd-creds encrypt` and configure `LoadCredentialEncrypted=pgpassword:/etc/z2m-hub/pgpassword.encrypted`. Do not use plaintext `LoadCredential=`. [DatabaseConfig](../src/config.rs) reads the decrypted `$CREDENTIALS_DIRECTORY/pgpassword`; the application cannot verify how the blob was provisioned. A missing, unreadable or blank credential falls back to `PGPASSWORD`, allowed only as one-shot injection from `ak` on a trusted development machine.

Replacing the blob does not rotate the database role password. Coordinate rotation with the database owner and other consumers. Apply the same restart guard as a binary release.

## Release

Building is not deployment. From the checkout root, with the Rust ARM64 target and `aarch64-linux-gnu-gcc` installed:

```bash
cargo build --locked --release --target aarch64-unknown-linux-gnu
```

For an **authorized** release:

1. Stage and verify `target/aarch64-unknown-linux-gnu/release/z2m-hub`. Preserve and verify the prior binary before replacing `/usr/local/bin/z2m-hub`. This does not install config, credentials or a systemd unit.
2. **Immediately before restart**, independently read compressor status, pump state and DHW mode. If charging, any read fails or signals disagree, **do not restart**. This also applies to rollback.
3. Verify the running executable against the staged checksum, service status, Zigbee connection, dashboard and live API. Do not issue actuator commands as smoke tests.
4. Replace the checkpoint below with the date, tested source including local changes, running hash, rollback location, checks and limitations.

## Last recorded release

2026-12-23 13:39:29 UTC, pi5data: clean source `ed818bc` (docs commit `29a833c` added after build; code-identical). Running ARM64 SHA-256 `66f455bf9c1d92492960e3e166ba05fa89a9ba0b5725287aea03f17e1bea53f7` (`MainPID=2629872`, `NRestarts=0`) and loopback `/etc/z2m-hub.toml` SHA-256 `052df63ad251bc6108b7b7991b7c3ef7fd91fcfbec5e9599fb6fc6e727220a96` (`[database].host = "127.0.0.1"`, only change from prior config).

Immediately before restart (`13:39:26 UTC`), forced eBUS reads agreed DHW was idle: `hmu RunDataStatuscode` = `Heating_Compressor_active`, `hmu Status01` = `29.0;25.5;-;-;-;on`, and `700 HwcSFMode` = `auto`. Post-deploy checks verified matching `/proc/2629872/exe`, `/usr/local/bin/z2m-hub`, and `/etc/z2m-hub.toml` hashes; startup logs `Loaded config from /etc/z2m-hub.toml`, `full_litres=220`, `Configured PostgreSQL target at 127.0.0.1:5432`, `Connected to Z2M` (`2.9.1`), and `HTTP server listening on port 3030`; HTTP 200 on `/`; `ok: true` on `/api/hot-water`, `/api/dhw/circuit`, `/api/lights`, and `/api/dhw/draws`; and live `landing_motion` (`34.0 lx`) / `hall_motion` handling. No actuator smoke tests were issued.

Limitations: `/api/hot-water` reported `remaining_litres: null` (`charge_state: "unknown"`, `hwc_storage: 43.0°C`, `last_recorded_estimate: 0.0 L` at `13:19:56 UTC`) and `/api/dhw/draws` reported `history_incomplete: true`, consistent with the fail-closed `13:13:32–13:20:52 UTC` `08.hmu.HW5103.csv` status-case window documented in [docs/review-2026-12-23.md](review-2026-12-23.md#ebus-boundary-audit). Physical lamp operation remains unverified remotely.

Verified rollback backups at `/var/backups/z2m-hub/20261223T120701Z-pre-f5dac31.LknaWK6t/`: `z2m-hub` (2 Dec binary, SHA-256 `7270270f77c4e710f08daf561762c7670c07b0de6e4a5a9e88fdaed16459eb78`) and `z2m-hub.toml` (SHA-256 `68ff136a265254cf6126c33192460dbb66a6a46f0772d71f2641b337d8a611c2`).
