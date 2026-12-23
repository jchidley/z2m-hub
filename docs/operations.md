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

## Staged release

2026-12-23 UTC: clean source `f5dac31`, ARM64 SHA-256 `7cffc28985b7ecbbcfd1ec105866f6b99bb3eea0e7f75eb245a5a3a77d2bb212`, verified at `/var/tmp/z2m-hub-f5dac31.77pJG03K/z2m-hub` on pi5data. Verified the backup at `/var/backups/z2m-hub/20261223T120701Z-pre-f5dac31.LknaWK6t/z2m-hub` against the running executable below. **Not installed**: at 12:11:19 UTC forced reads of `hmu RunDataStatuscode`, `hmu Status01` and `700 HwcSFMode` reported `Warm_Water_Compressor_active`, pump `hwc` and mode `load`. No restart scheduled.

Follow-up checks: at 12:21:21 UTC the running executable and staged/backup checksums were unchanged, and the installed `/etc/z2m-hub.toml` explicitly set `host = "10.0.1.230"`. A read-only HTTP check at 12:30:39 UTC still showed active charging (`hwc_storage` 42.0°C, `sfmode=load`, `dhw_circuit_active=true`). Local `main` now includes commits beyond staged `f5dac31`; rebuild and restage when ready. Changing `/etc/z2m-hub.toml` from `10.0.1.230` to `127.0.0.1` is a separate approved host-config change required alongside a post-charge release.

## Last recorded release

2026-12-02 15:46:05 UTC, pi5data: lighting changes tested locally on `17c8523` before commit. Running ARM64 SHA-256 `7270270f77c4e710f08daf561762c7670c07b0de6e4a5a9e88fdaed16459eb78`. The charge guard passed; the hub reconnected and served the dashboard and light state. A 42 lx skip confirmed the 35 lx gate, not physical switching. This is not a current host check.

Verified prior binary at release: `/var/backups/z2m-hub/20261202T154604Z-hall-landing.UswVDlCa/z2m-hub`.
