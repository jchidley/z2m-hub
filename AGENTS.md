# z2m-hub agent guide

`z2m-hub` is a Rust service that replaces Home Assistant for a LAN-only Zigbee + heat-pump setup.

## Working root and docs

Run Pi sessions and local commands from the repository root. Start at the [documentation index](lat.md/lat.md) and read the relevant pages. Before substantive code changes, consult [architecture](lat.md/architecture.md) and [constraints](lat.md/constraints.md). For protocol-test isolation, follow the loopback fixture pattern in [`src/main.rs`](src/main.rs) used by [Explicit heating actions only](lat.md/tests.md#explicit-heating-actions-only).

Update the relevant docs when behaviour, architecture, constraints, or tests change. Use relative Markdown links and verify changed paths and heading anchors; no separate docs app is required. [README.md](README.md) is the entry point for users and contributors.

## Commands

- Build check: `cargo check --locked`
- Local tests: `cargo test --locked`. For the separate disposable database suite, see [Real PostgreSQL integration](lat.md/tests.md#real-postgresql-integration).
- After test-spec edits, run `cargo test --locked every_leaf_test_spec_names_a_registered_test` to check the [test-name mappings](lat.md/tests.md).
- Build for Pi: `cargo build --release --target aarch64-unknown-linux-gnu`
- Deployment is separate from validation. Follow [Build and deploy path](lat.md/infrastructure.md#build-and-deploy-path); never restart during a DHW charge or when its status is uncertain.
- Logs: `ssh jack@pi5data 'sudo journalctl -u z2m-hub -f'`
- Status: `ssh jack@pi5data 'sudo systemctl status z2m-hub'`

## Key boundaries

- Do not modify Zigbee2MQTT config directly; use its API.
- Do not use `tokio::process` for runtime integrations.
- Keep the dashboard usable on a small phone over LAN.
- Cross-compile for `aarch64-unknown-linux-gnu` when building for `pi5data`.
