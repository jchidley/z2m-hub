# z2m-hub

Rust server for home automation. Connects to Zigbee2MQTT via WebSocket and a Vaillant heat pump via eBUS. Serves a mobile dashboard for controlling lights and hot water.

## Quick Start

On the household LAN, open **[the dashboard](http://pi5data.chidley.home:3030/)** in a browser. The hot-water card appears first. Opening the page reads status; it does not start a heating trial or request a charge.

For a local build check, run `cargo check --locked` from the repository root in Bash with Rust and Cargo installed. Building for the Pi also requires the `aarch64-unknown-linux-gnu` Rust target and a compatible GNU linker. Deployment is a separate operation; see [Build and deploy path](lat.md/infrastructure.md#build-and-deploy-path).

## What It Does

- **Motion → lights**: Two Aqara motion sensors trigger hall and landing lights when dark enough.
- **Hot water gauge**: A physics-based DHW model estimates remaining usable hot water.
- **DHW boost**: One tap requests a charge cycle from the heat pump via eBUS.
- **Light toggles**: The dashboard controls hall, landing, and top landing switches.
- **Room comfort**: Household members can record how a room felt; this is feedback, not a thermostat setting.
- **Space heating**: While home to supervise, use **Start adaptive period**. To stop, use **Return to Vaillant control** on this dashboard and wait for **Hand-back verified**. No wall-panel change is needed. If an action is unconfirmed, check the controller and its settings before trying again. Hot-water scheduling stays with Vaillant. See [heating controls and verification](lat.md/interfaces.md#heating-mvp-proxy).

## Documentation

- [Documentation index](lat.md/lat.md) — canonical architecture, domain rules, interfaces, infrastructure, and constraints
- [`AGENTS.md`](AGENTS.md) — agent workflow, commands, and repo-specific execution rules

For Symphony-style agent runs, use an isolated issue workspace instead of the main checkout.

Use [the plan](lat.md/plan.md) for the operational queue and latest aggregate review. The technical docs define the intended behaviour; code shows what this revision implements. If they disagree, record the discrepancy rather than silently changing the requirement.

## About This Code

Almost all of this code is AI/LLM-generated. It's best used as a source of
inspiration for your own AI/LLM efforts rather than as a traditional library.

## License

This project is dual-licensed under the terms of both the MIT license and the
Apache License (Version 2.0).

See [LICENSE-APACHE](LICENSE-APACHE) and [LICENSE-MIT](LICENSE-MIT) for details.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in this project by you, as defined in the Apache-2.0 license,
shall be dual licensed as above, without any additional terms or conditions.
