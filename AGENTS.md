# Working on z2m-hub

Before substantive changes, read [architecture and constraints](docs/architecture.md) and the relevant [domain contract](README.md#maintenance). Flag disagreements rather than rewriting requirements to match code. Check changed relative links and heading anchors.

## Local validation

**Do not use `cargo run` as a smoke test.** Defaults connect to household services. Keep tests off real devices and service databases.

- Build and test: `cargo check --locked` and `cargo test --locked`.
- Dashboard changes: also run `node tests/dhw-dashboard.mjs`. Keep the UI usable at 320 px without internet access.
- For a focused check after [test spec](tests/specs.md) edits: `cargo test --locked every_leaf_test_spec_names_a_registered_test`. The full suite includes it.
- For protocol tests, inject ephemeral loopback endpoints as in `serve_heating_fixture` in [src/http.rs](src/http.rs) and `spawn_ebusd_test_server` in [src/ebus.rs](src/ebus.rs). [Disposable TimescaleDB tests](tests/specs.md#real-postgresql-integration) run separately.

## Operational boundaries

- Use the Zigbee2MQTT API; never edit its config directly.
- Use native protocol clients, not `tokio::process`, for runtime integrations.
- Follow the [release procedure](docs/operations.md#release) to cross-compile for pi5data. Validation does not authorize deployment. **Never restart during a DHW charge or when charge status is uncertain.**
