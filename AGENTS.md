# Before starting work

- Run `lat search` for the user's intent before reading code or docs.
- Read the relevant sections with `lat section`.
- Use `lat expand` if the prompt contains `[[refs]]`. If semantic search lacks a configured key, report that limitation and use `lat locate "Heading"` for direct lookup. Use `lat refs "file#Heading"` before renaming or moving a section.

# Post-task checklist

- Update `lat.md/` if behaviour, architecture, constraints, or tests changed.
- Start each graph section with a descriptive paragraph of at most 250 characters, excluding wiki links. Use `[[file#Heading]]` for sections and `[[src/file.rs#symbol]]` for Rust definitions. Qualify nested or ambiguous headings with the full section path.
- Run `lat check` before finishing. For test-spec edits, also run `cargo test --locked every_leaf_test_spec_names_a_registered_test`; the mapping format lives in [the test specs](lat.md/tests.md).

## What This Repo Is

`z2m-hub` is a Rust service that replaces Home Assistant for a LAN-only Zigbee + heat-pump setup.

## Read next

Use these `lat.md/` files as the canonical source of truth for current behaviour:

- `lat.md/lat.md` — graph entrypoint
- `lat.md/architecture.md` — runtime structure and shared-state model
- `lat.md/automations.md` — motion-light rules and manual override behaviour
- `lat.md/dhw.md` — DHW tracking model and invariants
- `lat.md/interfaces.md` — HTTP, Z2M, eBUS, PostgreSQL, heating proxy contracts
- `lat.md/infrastructure.md` — hosts, config ownership, deployment shape
- `lat.md/constraints.md` — hard operational boundaries

Use `README.md` for human-facing signposting.

## Commands

- Build check: `cargo check --locked`
- Local tests: `cargo test --locked`. For the separate disposable database suite, see [Real PostgreSQL integration](lat.md/tests.md#real-postgresql-integration).
- Build for Pi: `cargo build --release --target aarch64-unknown-linux-gnu`
- Deployment is separate from validation. Follow [Build and deploy path](lat.md/infrastructure.md#build-and-deploy-path); never restart during a DHW charge or when its status is uncertain.
- Logs: `ssh jack@pi5data 'sudo journalctl -u z2m-hub -f'`
- Status: `ssh jack@pi5data 'sudo systemctl status z2m-hub'`

## Key boundaries

- Do not modify Zigbee2MQTT config directly; use its API.
- Do not use `tokio::process` for runtime integrations.
- Keep the dashboard usable on a small phone over LAN.
- Cross-compile for `aarch64-unknown-linux-gnu` when building for `pi5data`.
- Treat `lat.md/` as canonical for current architecture and operating rules.
