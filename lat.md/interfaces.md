# Interfaces

This file defines the external protocols and endpoint contracts that z2m-hub depends on at runtime.

## External interfaces

z2m-hub is defined by a small set of LAN protocols: HTTP for the dashboard, WebSocket for Zigbee, raw TCP for eBUS, and PostgreSQL wire protocol for TimescaleDB.

## HTTP API

The embedded dashboard and any LAN clients use the axum routes registered by the server.

On the phone, the hot-water reading and manual Boost button come first, followed by the light switches, room comfort form, and space-heating controls. Boost status stays on the button; the hot-water card also shows top (outlet) and bottom (lower cylinder probe) temperatures, with circuit flow and return only when the pump reports DHW mode.

Key endpoints are:

- `GET /` for the embedded mobile dashboard
- `GET /api/hot-water` for the current DHW estimate
- `POST /api/dhw/boost` for a one-shot DHW charge request
- `GET /api/dhw/status` for a live ebusd and sensor snapshot
- `GET /api/lights` plus `POST /api/lights/{name}/{on|off|toggle}` for light state and commands
- `GET/POST /api/heating/...` for proxy calls to heating-mvp

The light toggle API is optimistic: it returns the intended new state before Zigbee2MQTT confirms the device state.

`GET /api/hot-water` returns a numeric `remaining_litres` (including a genuine zero) only for a known balance with a fresh usable meter. A brief loss of charge/storage telemetry blocks heat credit, not measured draw debits. A measured restart range has NULL `remaining_litres` and a display-only `remaining_litres_range: {min, max}`; without a supported range both are null. In both cases `charge_state` is `"unknown"` and `effective_t1`, `t1` and `crossover_achieved` are null. `multical_stale`, `storage_unavailable` and `charge_status_unavailable` independently describe the inputs; `hwc_storage` and the last observed Multical timestamp remain available when measured. The phone preserves a range rather than inventing a point.

The phone shows the latest quantity and the age of its source reading, e.g. **210 L · updated 2 min ago**. Current, range and display-only `last_known_estimate` readings use their meter sample time, not the HTTP poll time or `hot_reference_at`. The phone keeps the last displayed reading across a failed poll or reload and continues to age it. With neither a current nor recent in-memory estimate, the API can supply a display-only `last_recorded_estimate` from the latest numeric model checkpoint, dated by its original database write time (not a meter timestamp). Without any reading it shows **No estimate yet**. This display history never enters the estimator, ledger or boost controls.

The separate `GET /api/dhw/status` endpoint returns null for unavailable `t1_hot` or `cylinder_temp` and retains a boolean `charging` for the boost UI: only a valid positive yields `true`. Boost and heating controls are unchanged.

## Zigbee2MQTT WebSocket protocol

Zigbee device control uses the Zigbee2MQTT WebSocket API at `ws://emonpi:8080/api`.

The service exchanges JSON messages shaped like `{"topic": "<topic>", "payload": <object>}`. Zigbee2MQTT is expected to replay retained device state on connect, accept command topics as `<device>/set`, and keep bridge metadata on `bridge/...` topics.

After five minutes without an inbound device event or bridge state, info, health or health-check response, z2m-hub sends `bridge/request/health_check` with an empty object payload. Any such fresh application event within 30 seconds keeps the session; motion is not required. A connected socket, outbound command, malformed text or protocol Pong alone does not count.

On timeout the service drops the socket and uses the existing five-second reconnect delay. Handshakes and writes are also time-bounded. The check establishes event-stream activity, not the health of an individual sensor, occupancy delivery, or a lamp response.

## eBUS request contract

Heat-pump control uses one TCP connection per command to ebusd on `localhost:8888`.

The server writes `command + "\n"`, shuts down the write side, and reads until EOF. The code assumes ebusd remains line-based and request/response oriented. Commands used today include `read -f -c 700 HwcSFMode`, `read -f -c hmu Status01`, `read -f -c 700 HwcStorageTemp`, and `write -c 700 HwcSFMode load`.

For charge tracking the pump state is decisive; a load request alone is not delivered heat. A valid `Status01` has five finite temperatures (or `-` for individual unavailable temperatures) followed by a recognized pump state: `hwc`, `off`, `on`, or `overrun`.

## PostgreSQL read and write contract

TimescaleDB on `10.0.1.230:5432` is both the source of DHW telemetry and the persistence layer for the estimate.

For tracking, a typed read of the most recent `multical` row keeps register, T1 and flow on the same timestamp. A missing or malformed register is not zero. T1 uses the same plausible-water checks as the separate live status reader, which still uses the one-hour newest-row query. The generic numeric query helper retains its zero/empty fallback for its callers; the recovery path does not use that helper to decode saved litres.

Restart reads the latest `dhw` checkpoint and bounded history from `multical`, `ebusd_poll_text` and `ebusd_poll`. See [[dhw#Restart recovery]] for freshness and eligibility. Numeric `dhw` inserts retain the existing eight payload columns. The same hypertable receives a NULL `remaining_litres` and `charge_state = 'unknown'` on loss of trust. Latest-row consumers must read before testing for NULL; when the timestamps tie, a NULL marker wins. The heating scheduler skips volume-based decisions on NULL, without changing the temperature branches. A range is not a numeric row.

Writes use plain INSERT with an explicit server timestamp and are event-driven (charge end, draw volume advance, a draw cap that reduces litres, draw end, or point invalidation). An idle sample does not write. The runtime connects on demand and retries ordinary DB failures. No schema changes are required by this code; both consumers must understand NULL invalidations before deploying a producer that emits them.

## Heating MVP proxy

Heating mode changes are delegated to a separate service rather than implemented in this binary.

`HEATING_MVP_URL` points at `http://127.0.0.1:3031`. The phone reads `/status`. Its only heating commands are `POST /api/heating/action/{action}`: `preview` → `/mode/heating_preview`, `start-trial` → `/mode/heating_trial`, and `handback` → `/handback`. Starting requires a separate confirmation on the phone. The hub never translates a missing route to an old mode or kill command. These actions require a controller implementing those exact routes; an older controller is not trial-ready. Household comfort feedback is a separate observation POST to `/api/heating/feedback`, relayed to `/trial/feedback`; it is never a mode action. The always-visible Room comfort form records a selected person, room, temperature sensation (OK/too hot/too cold) and the local time felt (blank means now). Fresh reports default to Leather, OK and now, without selecting a person or automatically submitting. The controller records receipt time separately. The phone preserves the payload and ID when retrying an unconfirmed submission, including after reload. Hot-water reporting and the separate manual boost are unchanged.
