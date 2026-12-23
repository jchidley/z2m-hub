# API and protocols

[Routes](../src/http.rs) and [embedded dashboard](../src/dashboard.html) are served over HTTP on the household LAN. `GET /` shows the hot-water card, lights, last likely shower and Boost, room comfort, draws and a contextual space-heating control.

## Hot water

`GET /api/hot-water` returns a numeric `remaining_litres` (including a genuine zero) only for a known balance with a fresh usable meter. A brief loss of charge/storage telemetry blocks heat credit, not measured draw debits. A measured restart range has NULL `remaining_litres` and a display-only `remaining_litres_range: {min, max}`; without a supported range both are null. In both cases `charge_state` is `"unknown"` and `effective_t1`, `t1` and `crossover_achieved` are null. `multical_stale`, `storage_unavailable` and `charge_status_unavailable` independently describe the inputs; `hwc_storage` and the last observed Multical timestamp remain available when measured. The phone preserves a range rather than inventing a point.

Show the newest good point or range with its original London-local date and time and the age of last observed heating. Preserve the amount and timestamp across missed, failed or out-of-order updates and reloads. Show **No estimate yet** only without a reading. Display-only `last_known_estimate` carries `litres` or `range: {min, max}` and `sample_at`; `last_recorded_estimate` provides a persisted point with its write time when no in-process reading exists. Neither feeds the [estimator](dhw.md).

`last_dhw_heating_at` is the last observed DHW compressor-active sample (look back up to seven days when loading history), not proof of when a run finished or whether it was full. `last_verified_full_at` is set by verified live completion or independent verification of an archived charge, even if the subsequent telemetry cannot support a current quantity. It may be unavailable after restart when no charge can be verified. Both are RFC 3339 times or null. The top and bottom temperatures remain separate from the volume estimate.

- `GET /api/dhw/draws`: `{ok:true, heat_at, draws, observed_litres, history_incomplete, last_likely_shower}`. Each draw contains `{started_at, litres, likely_shower}`. Times are RFC 3339; `heat_at` is the observed non-DHW hand-off or null. When the window is unknown, the draw list is empty; an independently observed shower can still be returned. On read failure the endpoint returns HTTP 503 and the phone keeps its last good history during the current session. See [Dashboard draw history](dhw.md#dashboard-draw-history).
- `GET /api/dhw/tank/top` and `/api/dhw/tank/bottom`: `{celsius, sample_at}` or null when no usable sample is found in the last hour. Top uses Multical outlet T1; bottom uses recorded eBUS `HwcStorageTemp`. These endpoints do not send eBUS commands. The phone polls each separately every ten seconds and keeps each probe’s last good reading and original timestamp if a request fails or has no newer reading. Round each display to whole degrees and show its age from two minutes.
- `POST /api/dhw/boost` requests a one-shot charge. Only an eBUS reply of `done` confirms the request.
- The dashboard polls `GET /api/dhw/circuit` separately. Its `charging` flag drives Boost and is true for either a `load` request or a pump report of `hwc`. Only the latter sets `dhw_circuit_active` and makes circuit temperatures eligible for display. A request alone is not heat delivery.
- `GET /api/dhw/status` includes target and tank readings. Unavailable `t1_hot` and `cylinder_temp` are null.

## Lights

`GET /api/lights` reads reported states. `POST /api/lights/{name}/{on|off|toggle}` controls a configured light. A successful light command returns the intended state, not a delivery receipt. A hall or landing command accepted by the command bus starts a five-minute override for that light; `top_landing` has no automatic timeout. With no WebSocket receiver, the hub still reports the intended state but starts no override and does not queue the command. A subsequent state read uses the latest usable device report, not the intended state. If none has been received, it reads as OFF. See [manual switches](lighting.md#manual-switches).

## Space heating

`HEATING_MVP_URL` is the hub constant for `http://127.0.0.1:3031`. The phone reads `GET /api/heating/status`; the hub reads `GET /status` upstream.

| Action | Hub POST | Upstream POST |
|---|---|---|
| Preview, without heating writes | `/api/heating/action/preview` | `/mode/heating_preview` |
| Start a supervised adaptive period | `/api/heating/action/start-trial` | `/mode/heating_trial` |
| Hand back to baseline settings | `/api/heating/action/handback` | `/handback` |

The start confirmation is in the phone UI, not a server-side interlock. Use only the listed actions; never retry a failed command against another route. HTTP success alone does not verify settings or heat delivery.

The phone has one contextual button: **Start adaptive period** for a supervised space-heating trial, or **Return to Vaillant control** to hand back. Preview is an API action, not a phone button. Neither a timer nor a comfort report ends the period; hand back before leaving the trial unsupervised. Do not switch the wall panel to Night or turn on Vaillant’s adaptive-curve feature to start.

After a return, look for **Hand-back verified**. The controller checks the physical settings; the phone checks its receipt for a hand-back action, disabled mode, cleared recovery flags and all three heating-register confirmations. A bare `{"ok":true}` or a subsequent `disabled` status is not that receipt. On **Action unconfirmed**, inspect controller status, physical read-backs and the trial ledger before another action. The phone polls status; it does not automatically resend the command. See [Unconfirmed actions report failure](../tests/specs.md#unconfirmed-actions-report-failure).

Room comfort is a separate observation: `POST /api/heating/feedback` relays to `/trial/feedback`. On first load the form defaults to Leather, OK and now, with no person selected and no automatic submission. The controller records receipt time separately from when the room felt that way. After a successful report the same open page retains the previous person; check the name before submitting another report.

After an unconfirmed submission, an unchanged retry reuses the original payload, time and ID. Reload recovery requires working session storage in the same tab. Editing the report creates a new observation. The manual hot-water Boost is separate from all these actions.

## Zigbee2MQTT

Zigbee device control uses the Zigbee2MQTT WebSocket API at `ws://emonpi:8080/api`.

The service exchanges JSON messages shaped like `{"topic": "<topic>", "payload": <object>}`. Zigbee2MQTT is expected to replay retained device state on connect, accept command topics as `<device>/set`, and keep bridge metadata on `bridge/...` topics.

Cache nonempty slashless device topics only. Preserve usable light state across partial reports and ignore contradictions during the [command guard](lighting.md#relay-feedback-and-interruptions).

After five minutes without an inbound device event or bridge state, info, health or health-check response, z2m-hub sends `bridge/request/health_check` with an empty object payload. Any such fresh application event within 30 seconds keeps the session; motion is not required. A connected socket, outbound command, malformed text or protocol Pong alone does not count.

On timeout the service drops the socket and uses the existing five-second reconnect delay. Handshakes and writes are also time-bounded. The check establishes event-stream activity, not the health of an individual sensor, occupancy delivery, or a lamp response.

## eBUS

Heat-pump control uses one TCP connection per command to ebusd on `127.0.0.1:8888`.

The server writes `command + "\n"`, shuts down the write side, and reads until EOF. The code assumes ebusd remains line-based and request/response oriented. Commands used today include `read -f -c 700 HwcSFMode`, `read -f -c hmu Status01`, `read -f -c 700 HwcStorageTemp`, and `write -c 700 HwcSFMode load`.

For charge tracking the pump state is decisive; a load request alone is not delivered heat. A valid `Status01` has five plausible temperatures between −50°C and `<100°C` excluding nonzero float32 subnormal-scale values while preserving genuine `0°C` and sub-zero outdoor temperatures (or `-` for individual unavailable temperatures), followed by a recognized pump state: `hwc`, `off`, `on`, or `overrun`. `HwcTempDesired` uses the same water-temperature bounds as `HwcStorageTemp` (strictly between 0 and 100°C, excluding float32 subnormal-scale values).

## PostgreSQL

TimescaleDB stores telemetry and checkpoints. See [configuration](operations.md#services-and-configuration) and [meter validity](dhw.md#measurements). The live status reader checks the newest T1 row within 25 seconds and not future-dated; the separate tank display searches up to one hour back for the latest usable sample. The generic numeric helper’s zero/empty fallback must not decode saved litres.

[Recovery](dhw.md#recovery) reads the latest `dhw` row and bounded `multical`, `ebusd_poll_text` and `ebusd_poll` history. Consumers making decisions from `dhw` must read the latest row **before** checking for NULL. On timestamp ties a NULL marker wins. A NULL `remaining_litres` means unknown, not the previous numeric estimate. A failed write may leave a stale number visible. The [phone’s dated fallback](#hot-water) is display only.

- Model 4 inserts use explicit server time. Numeric rows carry eight payload columns; unavailable storage and its derived hot flag are NULL. Range or unknown writes NULL `remaining_litres` with `charge_state = 'unknown'`.
- Write on charge completion, changed draw balance, register advance, effective thermal cap, draw end or invalidation. Startup, recovery and pending retries can write while idle; an unchanged idle sample alone cannot.
- Connect on demand and retry failed checkpoints. A checkpoint is not a command to heat water.
