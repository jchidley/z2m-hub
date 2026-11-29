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

A successful light command returns the intended state, not a delivery receipt. When the WebSocket is disconnected the broadcast channel can have no receiver. The hub still reports success and does not queue the command for reconnection. A subsequent state read uses the last device report; absent or unrecognised state reads as OFF.

`GET /api/hot-water` returns a numeric `remaining_litres` (including a genuine zero) only for a known balance with a fresh usable meter. A brief loss of charge/storage telemetry blocks heat credit, not measured draw debits. A measured restart range has NULL `remaining_litres` and a display-only `remaining_litres_range: {min, max}`; without a supported range both are null. In both cases `charge_state` is `"unknown"` and `effective_t1`, `t1` and `crossover_achieved` are null. `multical_stale`, `storage_unavailable` and `charge_status_unavailable` independently describe the inputs; `hwc_storage` and the last observed Multical timestamp remain available when measured. The phone preserves a range rather than inventing a point.

The phone shows the latest quantity and the age of its source reading, e.g. **210 L · updated 2 min ago**. Current, range and display-only `last_known_estimate` readings use their meter sample time, not the HTTP poll time or `hot_reference_at`. The phone keeps the last displayed reading across a failed poll or reload and continues to age it. With neither a current nor recent in-memory estimate, the API can supply a display-only `last_recorded_estimate` from the latest numeric model checkpoint, dated by its original database write time (not a meter timestamp). Without any reading it shows **No estimate yet**. This display history never enters the estimator, ledger or boost controls.

The separate `GET /api/dhw/status` endpoint returns null for unavailable `t1_hot` or `cylinder_temp` and uses `charging` for the Boost button: it is true for either a `load` request or a pump report of `hwc`. Only the latter sets `dhw_circuit_active` and makes circuit temperatures eligible for display. A request alone is not heat delivery.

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

For tracking, the hub reads an ordered 50-second window of `multical` rows. Register, outlet temperature and flow come from the same row. The newest row must pass freshness and validity checks; an older valid row does not replace it. A missing or malformed register is not zero. T1 uses the same plausible-water checks as the separate live status reader, which still uses the one-hour newest-row query. The generic numeric query helper retains its zero/empty fallback for its callers; the recovery path does not use that helper to decode saved litres.

Restart reads the latest `dhw` checkpoint and bounded history from `multical`, `ebusd_poll_text` and `ebusd_poll`. See [[dhw#Restart recovery]] for freshness and eligibility. Numeric `dhw` inserts retain the existing eight payload columns. The same hypertable receives a NULL `remaining_litres` and `charge_state = 'unknown'` on loss of trust. Latest-row consumers must read before testing for NULL; when the timestamps tie, a NULL marker wins. This is a data contract, not an active charge trigger. Vaillant owns DHW; the trial controller changes only space-heating inputs. A range is not a numeric row.

Writes use plain INSERT with an explicit server timestamp and are event-driven (charge end, draw volume advance, a draw cap that reduces litres, draw end, or point invalidation). An unchanged idle sample does not by itself trigger a write. Startup, recovery or a pending retry can still write on an idle poll. The runtime connects on demand and retries ordinary DB failures. The producer uses the existing nullable schema. Any consumer using this table for decisions must honour NULL invalidations; the phone’s dated display fallback is not a current quantity.

## Heating MVP proxy

Heating mode changes are delegated to a separate service rather than implemented in this binary.

`HEATING_MVP_URL` is the hub constant for `http://127.0.0.1:3031`. The phone reads `GET /api/heating/status`; the hub reads `GET /status` upstream.

| Phone action | Hub POST | Upstream POST |
|---|---|---|
| Preview, without heating writes | `/api/heating/action/preview` | `/mode/heating_preview` |
| Start a supervised adaptive period | `/api/heating/action/start-trial` | `/mode/heating_trial` |
| Hand back to baseline settings | `/api/heating/action/handback` | `/handback` |

The start confirmation is in the phone UI, not a server-side interlock. The hub does not retry against an old mode or kill route. HTTP success alone does not verify settings or heat delivery.

**Known hand-back defect:** the phone can display “Hand-back verified” for a successful response containing only `{"ok":true}`. That reply has no settings readbacks. Treat it as unconfirmed, not a reason to resend the command or score the period. The requirement remains [[tests#Heating proxy#Unconfirmed actions report failure]].

Room comfort is a separate observation: `POST /api/heating/feedback` relays to `/trial/feedback`. On first load the form defaults to Leather, OK and now, with no person selected and no automatic submission. The controller records receipt time separately from when the room felt that way. After a successful report the same open page retains the previous person; check the name before submitting another report.

After an unconfirmed submission, an unchanged retry reuses the original payload, time and ID. Reload recovery requires working session storage in the same tab. Editing the report creates a new observation. The manual hot-water Boost is separate from all these actions.
