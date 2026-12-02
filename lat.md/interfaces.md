# Interfaces

This file defines the external protocols and endpoint contracts that z2m-hub depends on at runtime.

## External interfaces

z2m-hub is defined by a small set of LAN protocols: HTTP for the dashboard, WebSocket for Zigbee, raw TCP for eBUS, and PostgreSQL wire protocol for TimescaleDB.

## HTTP API

The embedded dashboard and any LAN clients use the axum routes registered by the server.

The phone shows the remaining hot-water estimate, then the three light switches, the last likely shower beside Boost, the room comfort form, recorded draws, and one contextual space-heating control. The paired tank temperatures round to whole degrees; each probe updates independently of the other probe and circuit. Boost status stays on its button, and circuit flow and return appear only when the pump reports DHW mode.

Key endpoints are:

- `GET /` for the embedded mobile dashboard
- `GET /api/hot-water` for the current DHW estimate
- `GET /api/dhw/draws` for recorded draws and the last likely shower
- `POST /api/dhw/boost` for a one-shot DHW charge request
- `GET /api/dhw/tank/top` and `GET /api/dhw/tank/bottom` for independently dated tank-probe readings
- `GET /api/dhw/circuit` for Boost and DHW circuit status
- `GET /api/dhw/status` for the existing combined live ebusd and sensor snapshot
- `GET /api/lights` plus `POST /api/lights/{name}/{on|off|toggle}` for light state and commands
- `GET/POST /api/heating/...` for proxy calls to heating-mvp

A successful light command returns the intended state, not a delivery receipt. A hall or landing command accepted by the command bus starts a five-minute override for that light; `top_landing` has no automatic timeout. With no WebSocket receiver, the hub still reports the intended state but starts no override and does not queue the command. A subsequent state read uses the latest usable device report, not the intended state. If none has been received, it reads as OFF. See [manual switches](automations.md#manual-switches).

`GET /api/hot-water` returns a numeric `remaining_litres` (including a genuine zero) only for a known balance with a fresh usable meter. A brief loss of charge/storage telemetry blocks heat credit, not measured draw debits. A measured restart range has NULL `remaining_litres` and a display-only `remaining_litres_range: {min, max}`; without a supported range both are null. In both cases `charge_state` is `"unknown"` and `effective_t1`, `t1` and `crossover_achieved` are null. `multical_stale`, `storage_unavailable` and `charge_status_unavailable` independently describe the inputs; `hwc_storage` and the last observed Multical timestamp remain available when measured. The phone preserves a range rather than inventing a point.

The phone gives the latest good point or range the most prominent type. Top and bottom sit together below it, followed by the estimate’s original London-local update time and date and the relative age of last observed DHW heating. A probe’s own age appears only once its reading is at least two minutes old; the estimate timestamp is not a shared sample timestamp. Verified full remains separately available in the API. Missed, invalid, delayed or failed updates do not erase the amount or refresh its timestamp. The browser retains the newest dated estimate across reloads; **No estimate yet** applies only when there is no reading. Display-only `last_known_estimate` is a `litres` point or a `range: {min, max}` with the original `sample_at`; `last_recorded_estimate` is the persisted point with its original write time when no in-process reading exists. None of this display history enters the estimator, ledger or boost controls.

`last_dhw_heating_at` is the last observed DHW compressor-active sample (look back up to seven days when loading history), not proof of when a run finished or whether it was full. `last_verified_full_at` is set by verified live completion or independent verification of an archived charge, even if the subsequent telemetry cannot support a current quantity. It may be unavailable after restart when no charge can be verified. Both are RFC 3339 times or null. The top and bottom temperatures remain separate from the volume estimate.

The draws endpoint returns `{ok:true, heat_at, draws, observed_litres, history_incomplete, last_likely_shower}`. Each draw contains `{started_at, litres, likely_shower}`. Times are RFC 3339; `heat_at` is the observed non-DHW hand-off or null. When the window is unknown, the draw list is empty; an independently observed shower can still be returned. On read failure the endpoint returns HTTP 503 and the phone keeps its last good history during the current session. See [Dashboard draw history](dhw.md#dashboard-draw-history).

The tank endpoints return `{celsius, sample_at}` or null when no usable sample is found in the last hour. Top uses Multical outlet T1; bottom uses recorded eBUS `HwcStorageTemp`. These endpoints do not send eBUS commands. The phone polls each separately every ten seconds and keeps each probe’s last good reading and original timestamp if a request fails or has no newer reading.

The dashboard polls `GET /api/dhw/circuit` separately. Its `charging` flag drives Boost and is true for either a `load` request or a pump report of `hwc`. Only the latter sets `dhw_circuit_active` and makes circuit temperatures eligible for display. A request alone is not heat delivery. The existing `GET /api/dhw/status` response still also includes target and tank readings; its unavailable `t1_hot` or `cylinder_temp` are null.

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

TimescaleDB is both the source of DHW telemetry and the persistence layer for the estimate. See [Config ownership](infrastructure.md#config-ownership) for the connection defaults and overrides.

For tracking, the hub reads an ordered 75-second window of `multical` rows. Register, outlet temperature and flow come from the same row. The newest row must pass freshness and validity checks; an older valid row does not replace it. A missing or malformed register is not zero. T1 uses the same plausible-water checks as the separate live status reader, which still uses the one-hour newest-row query. The generic numeric query helper retains its zero/empty fallback for its callers; the recovery path does not use that helper to decode saved litres.

Restart reads the latest `dhw` checkpoint and bounded history from `multical`, `ebusd_poll_text` and `ebusd_poll`. See [Restart recovery](dhw.md#restart-recovery) for freshness and eligibility. Numeric `dhw` inserts retain the existing eight payload columns. The same hypertable receives a NULL `remaining_litres` and `charge_state = 'unknown'` on loss of trust. Latest-row consumers must read before testing for NULL; when the timestamps tie, a NULL marker wins. This is a data contract, not an active charge trigger. Vaillant owns DHW; the trial controller changes only space-heating inputs. A range is not a numeric row.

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

The phone has one contextual button: **Start adaptive period** for a supervised space-heating trial, or **Return to Vaillant control** to hand back. Preview is an API action, not a phone button. Neither a timer nor a comfort report ends the period; hand back before leaving the trial unsupervised. Do not switch the wall panel to Night or turn on Vaillant’s adaptive-curve feature to start.

After a return, look for **Hand-back verified**. The controller checks the physical settings; the phone checks its receipt for a hand-back action, disabled mode, cleared recovery flags and all three heating-register confirmations. A bare `{"ok":true}` or a subsequent `disabled` status is not that receipt. On **Action unconfirmed**, inspect controller status, physical read-backs and the trial ledger before another action. The phone polls status; it does not automatically resend the command. See [Unconfirmed actions report failure](tests.md#unconfirmed-actions-report-failure).

Room comfort is a separate observation: `POST /api/heating/feedback` relays to `/trial/feedback`. On first load the form defaults to Leather, OK and now, with no person selected and no automatic submission. The controller records receipt time separately from when the room felt that way. After a successful report the same open page retains the previous person; check the name before submitting another report.

After an unconfirmed submission, an unchanged retry reuses the original payload, time and ID. Reload recovery requires working session storage in the same tab. Editing the report creates a new observation. The manual hot-water Boost is separate from all these actions.
