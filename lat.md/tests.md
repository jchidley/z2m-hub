---
lat:
  require-code-mention: true
---
# Tests

This file records durable test specifications for the highest-value DHW and motion-lighting invariants in z2m-hub.

Referenced test headings should stay plain and stable so `@lat:` comments in Rust tests do not break on cosmetic punctuation changes.

Keep headings in simple words, avoid inline code spans or syntax fragments in heading text, and put literal protocol or threshold examples in the paragraph body instead.

## DHW no crossover

These specs cover the gap-based completion model that runs when a DHW charge ends before crossover.

### Partial credit uses the calibrated gap boundaries

For a witnessed warm charge ending without overlap with a draw, interpolate between unchanged prior litres (sharp gap) and the 177 L partial-credit ceiling (dissolved gap). Check both boundaries, midpoint, and a prior balance above the ceiling.

### Remaining stays within zero and full capacity

For sane configs and prior states, the no-crossover model must never produce negative litres or exceed the configured full capacity.

### Larger temperature gaps never increase remaining litres

With the same prior state and configuration, making the post-charge temperature gap larger must not increase the estimated remaining litres.

## DHW charge completion

The source-timestamped loop tests cover a hot crossover during a real DHW cycle, draws before completion, missing heat evidence, partial completion with a coincident meter step, and rejection of a cold relative crossover.

## DHW draw tracking

Test the litre balance before the first pulse, the pulse that catches up, and the next draw.

Cover nonuniform intervals, positive flow below the thermal threshold, duplicate and conflicting timestamps, missed flow, reset/invalid input, exact 25 s continuity, pre-draw temperature caps, 40°C sustained cutoff, and subtraction after a cap. The model must not increase litres or claim unobserved water use across a gap.

## DHW standby decay

These specs cover how post-charge standby cooling adjusts effective top temperature without inventing or deleting volume.

### No charge end time leaves state unchanged

When there is no recorded charge end time, standby decay must be a no-op so startup and uninitialised states are not mutated accidentally.

### Two hour decay cools top temperature and marks standby

Two hours of standby should reduce `effective_t1` according to the configured decay rate and transition a non-charging state into standby.

### Cooling below reduced temperature marks standby

Once standby cooling drops below the reduced-temperature threshold, the state must become standby even if the elapsed-time rule alone would already do so later.

### Short standby keeps full state

A recent charge that is still above the reduced-temperature threshold must preserve the full state rather than switching to standby early.

### Decay never overwrites active charging states

Neither the elapsed-time standby rule nor the reduced-temperature standby rule may overwrite active charging labels, because that would misreport a live charge as idle.

### Effective top temperature never rises during standby

Standby decay must be monotonic: later elapsed times may keep or lower `effective_t1`, but they must never increase it.

## Motion lighting automation

These specs cover the shared-timer hall and landing motion automation described in the automation docs.

### Dark motion turns on both motion lights and arms the timer

A dark occupancy event from either motion sensor must turn on both motion-linked lights, schedule the shared off timer, and cache the device payload for dashboard reads.

### Motion at the darkness threshold still triggers the lights

The darkness gate is inclusive at the configured threshold, so a sensor report exactly on the limit must still activate the motion lights.

### Motion during an active timer refreshes the deadline

When either motion sensor fires while the shared timer is already active, the automation must extend the off deadline instead of sending duplicate ON commands or leaving the old expiry in place.

### Bright motion only refreshes cached lux and does not switch lights

A bright occupancy event must update cached illuminance while the timer is idle but avoid turning the motion lights on.

### Occupancy false refreshes cached lux without switching lights

A motion-sensor report with `occupancy = false` may still refresh cached illuminance while the timer is idle, but it must not arm the shared timer or switch the motion lights on.

### Illuminance-only reports refresh lux without switching lights

A motion-sensor payload that carries only illuminance must update the cached lux sample while the timer is idle, but it must not be treated as motion or arm the shared timer.

### Non boolean occupancy refreshes lux without switching lights

If a motion-sensor payload carries an illuminance value but its `occupancy` field is not a JSON boolean, z2m-hub must still refresh the idle lux cache but must not treat that malformed occupancy value as motion or arm the timer.

### Active timer motion keeps the pre light lux sample

While the shared timer is active, new motion reports must not overwrite the cached illuminance sample because that lux is contaminated by the automation's own light output.

### Manual off cancels the timer and suppresses retriggering

When a motion-linked light reports `OFF` during an active timer, the automation must clear the timer and suppress fresh motion triggers for one timeout window.

### Early OFF after automation ON is ignored and retried

An `OFF` report that arrives immediately after the automation sends an `ON` command is treated as stale or failed Zigbee feedback, so the timer stays armed, suppression is not set, and the affected light receives an ON retry.

### Motion light off while timer is idle does not suppress automation

A motion-linked light reporting `OFF` with no active timer must not arm manual-override suppression, because idle OFF confirmations are not evidence that the automation is currently being cancelled.

### Non motion light off does not suppress automation

A dashboard-only light such as `top_landing` must not cancel the motion timer or create suppression when it reports `OFF`, because it is outside the motion-light automation set.

### Motion light ON does not suppress automation

A motion-linked light state report of `ON` must not cancel the shared timer or create suppression, because only an explicit `OFF` is treated as a manual override.

### Active suppression blocks dark motion retriggering

While suppression is still active, dark occupancy events must not turn the motion lights back on.

### Expired suppression is cleared before a fresh dark motion trigger

Once the suppression deadline has passed, the next dark occupancy event must clear the stale suppression marker and behave like a normal trigger again.

### Timer expiry at the exact deadline turns both lights off once

When `Instant::now()` reaches `lights_off_at` exactly, the timer loop must treat that equality as expiry, clear the timer, and publish one OFF command for each motion light.

### Idle timer loop publishes nothing

When no shared off deadline is armed, timer-loop ticks must not publish OFF commands or invent suppression state.

### Timer expiry off does not create manual suppression

When the shared timer expires, the timer loop must clear `lights_off_at` before publishing OFF commands so the later Zigbee OFF confirmations are not mistaken for a user manual override and do not arm suppression.

## Zigbee stream recovery

A connected WebSocket needs fresh application events, but a quiet house does not need motion to keep the session alive.

### Quiet and stalled connected peers

A fresh device event postpones the idle probe. A bridge reply keeps a quiet session connected. Without a fresh event the controller reconnects, even if Pongs still arrive, then processes motion and sends commands on the new socket.

## HTTP API

These specs cover the lightweight handler logic that translates cached state into dashboard responses and optimistic Zigbee commands.

### Light toggle uses cached ON state to send OFF

When the cached Zigbee state says a light is already on, the toggle handler must publish an OFF command and return OFF in the optimistic response.

### Light toggle assumes OFF when cache is missing

When no retained Zigbee state exists for a known light, the toggle handler must treat it as off and optimistically send ON.

### Light toggle treats malformed cached state as OFF

When a known light has cached payload data but no string `state` field equal to `ON`, the toggle handler must fail safe by treating that cache entry as off and sending ON.

### Unknown light commands fail without publishing Zigbee traffic

Handlers for light control must reject names outside the configured light list and avoid sending any Zigbee command when they do.

### Light on and off publish the requested state for known lights

For a configured light name, the explicit on and off handlers must publish exactly one Zigbee command to `{light}/set` and return the same optimistic state in the HTTP response.

### Lights state reports missing cache entries as off

The dashboard lights-state endpoint must include every configured light and mark ones without cached state as off rather than omitting them or treating them as on.

### Lights state treats malformed cached state as off

If a cached light payload is present but the `state` field is missing or not the string `ON`, the dashboard lights-state response must still report that light as off.

### Hot water endpoint returns the current DHW snapshot

The hot-water endpoint must mirror the in-memory DHW snapshot fields needed by the dashboard, including litres, temperatures, charge state, and crossover flag.

### Hot water endpoint marks Multical-backed values unknown when telemetry is stale

If the DHW model has marked its Multical-backed inputs stale, the hot-water endpoint must expose that state instead of pretending the litres view is live.

It must return `null` for Multical-derived fields such as remaining litres and top temperature, expose `multical_stale = true`, preserve still-live eBUS-backed `hwc_storage`, and carry the latest known Multical timestamp for the UI stale notice.

### DHW status combines ebusd and database readings into one snapshot

The live DHW-status endpoint must merge ebusd mode/status reads with the latest PostgreSQL `dhw_t1` reading into one dashboard JSON snapshot.

The happy-path contract should be proven without needing a live database by injecting a fake PostgreSQL seam that returns a cool but valid `dhw_t1` value.

### DHW status falls back to safe defaults when upstream reads fail

If ebusd commands or the PostgreSQL `dhw_t1` query fail or return malformed values, the live DHW-status endpoint must still return `{ "ok": true }` rather than failing the whole request.

Unavailable hot outlet and cylinder temperatures must be null, not zero.

### DHW boost returns ok true only for done

The one-shot DHW boost endpoint must return `{ "ok": true }` only when ebusd replies with `done` to `write -c 700 HwcSFMode load`.

### DHW boost unexpected replies include ok false and the reply text

If ebusd accepts the boost command but returns an unexpected reply string, the endpoint must return `{ "ok": false, "error": ... }` carrying that reply so the dashboard gets a stable failure shape.

### DHW boost transport failures include ok false and error text

If the ebusd TCP request itself fails, the endpoint must still return `{ "ok": false, "error": ... }` with non-empty transport error text rather than panicking or claiming success.

### DHW status malformed numeric replies default only the affected fields

If ebusd returns malformed numeric text for `HwcTempDesired` or `HwcStorageTemp`, the live DHW-status endpoint must return `0.0` for an invalid target and `null` for unavailable storage.

It must preserve other successfully read fields such as `sfmode`, parsed `return_temp`, charging state, and PostgreSQL `t1_hot`.

### Retained slashless Zigbee topics are cached for dashboard decisions

When Zigbee2MQTT delivers a non-bridge topic without a slash, z2m-hub must cache that payload in `z2m_state` so later dashboard reads and toggle decisions can use it immediately.

### Bridge and nested Zigbee topics are not cached as device state

Bridge topics and slash-containing topics such as command acknowledgements must not be inserted into the retained device-state cache because they are not dashboard device snapshots.

### Retained slashless Zigbee topics overwrite older cached state

When Zigbee2MQTT later replays or updates the same slashless device topic, z2m-hub must replace the cached payload so dashboard reads and toggle decisions use the latest state rather than stale retained data.

### Malformed Zigbee JSON leaves cached state unchanged

If a Zigbee2MQTT WebSocket frame is not valid `Z2mMessage` JSON, z2m-hub must ignore it completely rather than clearing or overwriting retained device state or mutating automation state.

## PostgreSQL interface

These specs cover the fail-safe PostgreSQL read/write contract outside the live database integration tests.

### Query fallback returns zero defaults on transport failure

When the PostgreSQL transport has died after connect, `query_pg_f64` must return `(0.0, "")` rather than propagating an error or panicking. This preserves the safety-critical fallback contract used by the DHW model and dashboard handlers.

### Reconnecting reader returns zero defaults when connect fails

When `ReconnectingPg` cannot establish a PostgreSQL session at all, its read path must still return `(0.0, "")` so boot and dashboard reads fail safe before any connection exists.

### Reconnecting writer ignores connect failures before a session exists

When `ReconnectingPg` cannot establish a PostgreSQL session at all, its write path must log the connect error and return normally so the DHW loop keeps running.

### Write row maps all dhw columns from state

The pure row-mapping helper feeding `write_dhw_to_pg` must project every persisted `dhw` column from `DhwState` with the expected PostgreSQL types and values, including `model_version = 4`.

This keeps the persistence contract PostgreSQL-first by testing the actual insert payload shape.

### Bottom zone hot threshold at thirty degrees

`bottom_zone_hot` must be `true` when `current_hwc > 30.0` and `false` at or below 30.0, preserving the write-path business rule used for the PostgreSQL boolean column.

### Charge state strings match dhw schema values

Every `DhwChargeState` variant (`full`, `partial`, `standby`, `charging_below`, `charging_uniform`) must map to the exact string written into the PostgreSQL `charge_state` column.

### Write failure does not stop the caller

When the PostgreSQL connection has failed, the write function must log the error and return normally so the DHW tracking loop continues.

### Write to unreachable server does not stop the caller

When the PostgreSQL server is unreachable (dead connection), the write function must log the transport error and return normally so the DHW tracking loop continues.

## DHW autoload

These specs cover the pure bounds logic that decides whether a database-recommended capacity value should upgrade the runtime full_litres.

### Autoload applies max of config and recommended when in sane range

When the recommended value is within `[full_litres_min, full_litres_max]`, the result must be `max(current, recommended)` so capacity can only increase.

### Autoload rejects values outside sane bounds

When the recommended value is above `full_litres_max` or below `full_litres_min`, the function must return `None` so the caller ignores it.

### Autoload accepts values at exact boundaries

Recommended values exactly equal to `full_litres_min` or `full_litres_max` must be accepted, not rejected.

### Autoload never decreases current capacity

For any in-range recommended value, the autoload result must be greater than or equal to the current value, ensuring capacity can only increase at startup.

## DHW loop orchestration

Exercise source timestamps through charge tracking, persistence and the phone API.

### Household draw acceptance

A qualifying witnessed charge yields 220 L. Six litres of flow before the first register step must give 214 L, including a draw during charging and a period of missing heat inputs.

A duplicate sample and a subsequent 10 L register step must leave 214 L; check the draw-end checkpoint and the live API. A flat idle tick requests no write. A request-only boost cannot refill the tank.

### Hot lower-probe recovery

Recover the first corroborated hot reference from dated history, not the last hot reading or the process restart.

Count all observed draws from that point, including flow before a register step. Standby cooling and brief missing lower readings need not erase a working water meter. Reject insufficient anchor evidence, meter discontinuities and long unobserved heat intervals; respect thermal caps.

### Meter and temperature discontinuities invalidate the estimate

Missing, aged or invalid meter samples, backward/reset registers, and a source-time gap invalidate the old point. A missing heat read breaks charge continuity immediately; a prolonged heat outage also invalidates the balance.

### An invalidation survives a failed write

A failed revocation remains pending even without telemetry. Once saved, do not write repeated idle NULL markers.

## Heating proxy

These specs cover the thin JSON relay contract between z2m-hub and the separate heating-mvp service.

### Heating proxy passes success JSON through unchanged

When the upstream heating service returns valid JSON, z2m-hub must relay that JSON body unchanged rather than rewrapping it.

### Heating mode style errors include ok false

For preview, trial start, and hand-back actions, local JSON or transport errors must be wrapped as `{ "ok": false, "error": ... }` so the dashboard gets a stable failure shape.

### Heating status style errors omit ok false

For the heating status read path, local JSON or transport errors must be wrapped as `{ "error": ... }` without adding an optimistic `ok` field.

### Heating status calls upstream status with GET

The heating status wrapper must call the upstream `/status` endpoint with HTTP GET and relay the returned JSON unchanged.

### Heating status invalid JSON keeps status error shape

If the upstream status endpoint replies with malformed JSON, z2m-hub must return an `{ "error": ... }` object without adding `ok: false`, preserving the read-path error shape.

### Explicit heating actions only

Preview, trial start and hand-back POST to their dedicated upstream routes. No free-form mode names or legacy combined-control commands may cross the action boundary.

### Unconfirmed actions report failure

A missing endpoint, malformed acknowledgement or transport error must not be displayed as a successful hand-back. Do not retry against the legacy toggle.

## Config loading

These specs cover the startup fallback contract for `/etc/z2m-hub.toml` and the DHW defaults it feeds into runtime state.

### Missing config file falls back to built in defaults

When the TOML file is absent, config loading must return the built-in DHW defaults rather than failing startup.

### Partial config uses serde defaults for sane bounds

When the TOML file sets only the required DHW fields, omitted sane-bound fields must still pick up their serde default values.

### Invalid config falls back to built in defaults

When the TOML file exists but cannot be parsed into the expected schema, config loading must fall back to the built-in defaults.

## Password resolution

These specs verify PostgreSQL password resolution in `DatabaseConfig`.

For Pi/Linux services, production uses systemd encrypted credentials; dev/test may use one-shot `PGPASSWORD` injection from `ak` on the trusted dev/test machine. Secrets are never stored in TOML.

### Systemd credential is used when available

When `$CREDENTIALS_DIRECTORY/pgpassword` exists, its content must be used as the password. This is the production path via `systemd-creds encrypt`.

### Systemd credential takes precedence over PGPASSWORD

When both the systemd credential file and `PGPASSWORD` exist, the credential file must win so production secrets are not silently shadowed by a shell environment.

### Connection string includes resolved password

When a password is resolved from either supported source, `to_connection_string()` must include it as a `password=` parameter.

### Blank systemd credential falls back to PGPASSWORD

When the credential file is present but trims to empty content, password resolution must ignore it and fall back to `PGPASSWORD` rather than returning an unusable blank password.

### Missing systemd credential file falls back to PGPASSWORD

When `$CREDENTIALS_DIRECTORY` is set but `pgpassword` is absent or unreadable there, password resolution must still fall back to `PGPASSWORD` rather than acting like a blank production credential was supplied.

### Connection string omits password when none resolved

When no credential directory is set and no `PGPASSWORD` env var exists, `to_connection_string()` must not include a `password=` parameter.

The test must clear any ambient `PGPASSWORD` first so a developer shell or CI environment cannot create a false failure.

## PostgreSQL interface

These specs cover the fail-safe query/read contract outside the live database integration tests.

### Query fallback returns zero defaults on transport failure

When the PostgreSQL transport has died after connect, `query_pg_f64` must return `(0.0, "")` rather than propagating an error or panicking. This preserves the safety-critical fallback contract used by the DHW model and dashboard handlers.

## eBUS interface

These specs cover the small parsing rules z2m-hub applies to ebusd text responses before combining them with sensor data.

### Status01 hwc suffix marks charging

A valid six-field Status01 response ending in `;hwc` must be recognised as active DHW charging even when the sfmode string is not `load`.

### Boost request is not delivered heat

The DHW status snapshot must still report charging when `HwcSFMode` is `load` even if the Status01 pump-state suffix is something else.

### Unavailable circuit temperatures are not zero

Missing or invalid flow and return readings are null independently. The phone shows the circuit line only when Status01 confirms the pump is in DHW mode, not for a load request alone.

### Storage helper rejects unusable readings

The direct `HwcStorageTemp` helper must accept numeric replies strictly between 0°C and 100°C, excluding subnormal-scale float32 values and return no temperature on a failed read or malformed reply.

### Charging helper reads physical pump mode

Only valid pump state `hwc` reports DHW charging to the estimator. Valid non-DHW pump states report idle, even with an outstanding boost request. Malformed telemetry is unknown.

### eBUS command sends one newline-terminated request and trims the reply

`ebusd_command` must send exactly `command + "\n"` on the TCP stream and trim trailing newline or surrounding whitespace from the reply before returning it to callers.

### eBUS command closes the write side before waiting for the reply

`ebusd_command` must half-close the TCP socket after sending the request so ebusd can detect end-of-request and reply on the same connection without waiting for more bytes.

## Real PostgreSQL integration

Run these ignored tests against a disposable TimescaleDB on loopback, never against the service database.

Set `Z2M_TEST_PG_URL` to the fixture connection URL (explicit host `127.0.0.1`); run `cargo test --locked -- --ignored`. Seed `multical`, `dhw`, and `dhw_capacity` with recent synthetic rows. The tests do not load the service config or credentials.

All write-path live-PG tests must run inside a transaction and roll it back before finishing. They exist to verify typing and timestamp behaviour against the real schema, not to leave marker rows in the production `dhw` hypertable.

### NULL invalidation uses the existing hypertable

Write a NULL marker after a numeric row in a transaction on the seeded TimescaleDB hypertable. The scheduler's latest-row ordering must select the marker, not the number.

### Newest meter row distinguishes missing volume from zero

An older numeric register does not stand in for a newest NULL. A measured zero with valid temperature and flow remains valid; a failed register conversion makes the read unavailable.

### Dated restart gap replays

November 28 yields a 147–157 L range. June 19 yields unknown until a newly tracked charge completes after crossover.

The November fixture tests missing history, measured advance, reset, reheat, cooling and NULL invalidation separately. The June fixture verifies the 100 L advance does not become a point and the new charge writes 220 L.

### Latest hot outlet temperature must be usable

Read the newest row of a transaction-local Multical table with a PostgreSQL `real` hot outlet column.

A NULL above an older valid temperature must have no measurement timestamp. Reject zero, negative, denormal, nonfinite and boiling temperatures; preserve a cool valid reading and its timestamp.

### Row decoding returns f64 and timestamp string

A `query_pg_f64` call against real `multical` must return a plausible temperature and a non-empty RFC3339 timestamp string.

This proves the PG transport produces the `(f64, String)` tuple shape expected by its callers.

### INSERT includes explicit time column

After `write_dhw_to_pg`, the transaction-local `dhw` row must have a `time` value within the last few seconds, proving the `now()` timestamp is written explicitly rather than relying on server-side defaults.

### INSERT column types match dhw table schema

After `write_dhw_to_pg`, all nine columns of the transaction-local `dhw` row must decode to their expected Rust types (TIMESTAMPTZ, FLOAT8, INTEGER, TEXT, BOOLEAN) with values matching the input `DhwState`.

### Consecutive writes produce distinct rows

Two `write_dhw_to_pg` calls with different state must each produce distinct rows in the transaction view of `dhw`.

This proves `now()` is sufficiently unique for the single-writer service model, and both rows must be readable with correct values before rollback.

### End-to-end read and write against seeded tables

All three tables (`multical`, `dhw`, `dhw_capacity`) must be readable via `query_pg_f64`, and a transaction-local `write_dhw_to_pg` followed by a read-back must round-trip the `remaining_litres` value exactly without persisting the test row.
