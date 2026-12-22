# Architecture and constraints

[main()](../src/main.rs) runs four concurrent tasks with `tokio::select!`: the HTTP server on port 3030, Zigbee2MQTT connection management, the motion timer and the domestic hot water (DHW) loop.

## Ownership

| Component | Responsibility |
|---|---|
| [main.rs](../src/main.rs) | Startup wiring and task supervision |
| [config.rs](../src/config.rs) | TOML loading, defaults and database credential resolution |
| [ebus.rs](../src/ebus.rs) | `WaterTemp`, `ChargeStatus`, eBUS TCP client and reply parsing |
| [pg.rs](../src/pg.rs) | `PgAccess`, `ReconnectingPg`, SQL helpers, tank probes and `write_dhw_to_pg` |
| [http.rs](../src/http.rs) | Routes, embedded [dashboard.html](../src/dashboard.html) and heating proxy |
| [z2m.rs](../src/z2m.rs) | Zigbee2MQTT WebSocket loop, topic cache, motion timer and command publishing |
| [lighting.rs](../src/lighting.rs) | `AutomationState`: shared motion deadline, per-relay overrides, command feedback and ambient light |
| [dhw.rs](../src/dhw.rs) | Private estimator state, charge transitions, checkpoint and dashboard projections |
| [dhw/tracking.rs](../src/dhw/tracking.rs) | Polling, recovery queries and checkpoint retries |
| [dhw_types.rs](../src/dhw_types.rs) | Shared DHW constants, `MeterSample`, `ValidMeterSample`, `RegisteredMeterSample` and status predicates |
| [dhw_draw.rs](../src/dhw_draw.rs) | One measured draw balance shared by live tracking and replay |
| [dhw_hot.rs](../src/dhw_hot.rs) | Verify archived hot references and replay continuous draws |
| [dhw_gap.rs](../src/dhw_gap.rs) | Meter validity, saved-checkpoint bounds and cumulative-register recovery |
| [dhw_history.rs](../src/dhw_history.rs) | Read-only draw history and likely showers, independent of the estimator |
| [dhw/pg_tests.rs](../src/dhw/pg_tests.rs) | Ignored disposable TimescaleDB integration tests |

HTTP and background tasks share mutex-protected automation state, `DhwState` and the `z2m_state` topic cache. HTTP handlers and automations publish `Z2mMessage` commands through a broadcast channel. One WebSocket writer sends commands and bridge probes. Only device reports update confirmed state.

## Constraints

- **One ARM64 binary.** Embed the dashboard; no separate frontend build, internet assets or sidecars. Support a 320 px phone.
- **Trusted LAN only.** The [protocols](interfaces.md) use plain HTTP, WebSocket, PostgreSQL and TCP. Do not expose them to the internet. Use native clients: spawning helpers previously required a newer glibc than the Pi provides.
- **Control boundaries.** The hub proxies space-heating actions; heating-mvp owns policy and Vaillant owns DHW scheduling. The phone’s cached amounts and draw history never drive the estimator or heating.
- **Recovery is per subsystem.** [Lighting](lighting.md) rebuilds state from retained reports; timers survive reconnects, not restarts. Boot without PostgreSQL, retry on demand and report unknown [hot water](dhw.md) without trustworthy evidence. Define recovery for any new state.
- **Use source times.** Meter samples arrive roughly every two seconds, archived readings typically every ten. A DHW write dates a model event or retry, not a physical sample. Do not infer sub-second alignment from timestamp precision.
- **No embedded secrets.** Follow [credential handling](operations.md#credentials). Keep production and [test fixtures](../tests/specs.md) separate.
