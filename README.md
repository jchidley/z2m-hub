# z2m-hub

A single Rust service for this household’s Zigbee lights, Vaillant heat pump and mobile dashboard. It assumes a trusted LAN, specific devices and a local meter archive. It is not a general-purpose home automation server.

## Quick start

On the household LAN, open **[the dashboard](http://pi5data.chidley.home:3030/)**. The hot-water card appears first. Opening the page reads status without requesting a charge or starting a heating trial.

- **Hot water:** The amount is an estimate of usable litres. Check its date: the phone keeps the last good reading during outages. **Boost** requests a charge; it does not confirm heat delivery.
- **Lights:** Dark motion operates hall and landing together. A manual change overrides just that light for five minutes. Top landing is independent.
- **Room comfort:** Record how a room felt. This does not set the thermostat.
- **Space heating:** Only start an adaptive period while home to supervise. Before leaving, tap **Return to Vaillant control** and wait for **Hand-back verified**. No wall-panel change is needed. If unconfirmed, check [controller settings and the receipt](docs/interfaces.md#space-heating) before trying again. Vaillant retains hot-water scheduling.

## Local checks

With Rust and Cargo installed, run these in Bash from the repository root. **Do not start the service for a local check:** its defaults target household services.

```bash
cargo check --locked
cargo test --locked
```

Expect a successful build check and no failed tests. The [database suite](tests/specs.md#real-postgresql-integration) is intentionally skipped. With Node.js installed, run `node tests/dhw-dashboard.mjs` for the mocked dashboard regression.

## Maintenance

- [Architecture and constraints](docs/architecture.md) · [API and protocols](docs/interfaces.md)
- [Lighting](docs/lighting.md) · [Hot-water model](docs/dhw.md) · [Capacity calibration](docs/calibration.md)
- [Configuration and releases](docs/operations.md) · [Open work](TASKS.md)
- [Test specifications](tests/specs.md) · [Agent instructions](AGENTS.md)

## About this code

Almost all of this code is AI/LLM-generated.

## License

This project is dual-licensed under the terms of both the MIT license and the
Apache License (Version 2.0).

See [LICENSE-APACHE](LICENSE-APACHE) and [LICENSE-MIT](LICENSE-MIT) for details.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in this project by you, as defined in the Apache-2.0 license,
shall be dual licensed as above, without any additional terms or conditions.
