# Tests

This file records durable test specifications for the highest-value DHW and motion-lighting invariants in z2m-hub.

Each leaf section lists its compiled Rust test names on a `Tests:` line, in backticks separated by commas. Find names with `cargo test --locked -- --list`. The default suite checks that each name exists, including ignored database tests; this does not prove every assertion in the specification.

For the embedded hot-water presentation regression, run `node tests/dhw-dashboard.mjs` from the repository root. It exercises the actual JavaScript with mocked responses, including dated ranges and zero, independent probes, London-local draw times, stale history and unconfirmed hand-back.

The regular suite must not contact household actuators. eBUS and heating HTTP fixtures bind ephemeral loopback ports and pass those endpoints to the code under test. Connection-refusal tests reserve a loopback port without listening; they never assume a service port is free.

## DHW no crossover

These specs cover the gap-based completion model that runs when a DHW charge ends before crossover.

### Partial credit uses the calibrated gap boundaries

For a witnessed warm charge ending without overlap with a draw, interpolate between unchanged prior litres (sharp gap) and the 177 L partial-credit ceiling (dissolved gap). Check both boundaries, midpoint, and a prior balance above the ceiling.

Tests: `tests::partial_credit_interpolates_but_never_claims_calibrated_full`

### Remaining stays within zero and full capacity

For sane configs and prior states, the no-crossover model must never produce negative litres or exceed the configured full capacity.

Tests: `tests::prop::no_crossover_remaining_bounded`

### Larger temperature gaps never increase remaining litres

With the same prior state and configuration, making the post-charge temperature gap larger must not increase the estimated remaining litres.

Tests: `tests::prop::no_crossover_monotonic_in_gap`

## DHW charge completion

The source-timestamped loop tests cover a hot crossover during a real DHW cycle, draws before completion, missing heat evidence, partial completion with a coincident meter step, and rejection of a cold relative crossover.

Tests: `tests::partial_end_with_meter_step_and_cool_crossover_cannot_invent_a_refill`

## DHW draw tracking

Test the litre balance before the first pulse, the pulse that catches up, and the next draw.

Cover nonuniform intervals, positive flow below the thermal threshold, duplicate and conflicting timestamps, missed flow, reset/invalid input, exact 25 s continuity, pre-draw temperature caps, 40°C sustained cutoff, and subtraction after a cap. The model must not increase litres or claim unobserved water use across a gap.

Tests: `dhw_draw::tests::six_litre_draw_and_delayed_pulse_are_one_draw`

## Dashboard draw history

Reconstruct bounded complete draws at actual sample cadence, including small draws. Reject unknown or open edges and do not split a draw across the observed heat hand-off. Preserve a likely shower before that hand-off without adding it to the post-heat total. Require steady flow plus a sustained warm inlet rise for the shower label, not an initial dip.

Tests: `dhw_history::tests::heat_boundary_requires_a_close_explicit_non_dhw_handoff`, `dhw_history::tests::integrates_complete_draws_at_actual_spacing_including_low_flow`, `dhw_history::tests::rejects_broken_draws_but_retains_later_bounded_draws`, `dhw_history::tests::marks_unknown_coverage_even_without_a_positive_sample`, `dhw_history::tests::identifies_a_likely_shower_before_heat_without_adding_it_to_recent_volume`, `dhw_history::tests::a_draw_spanning_the_handoff_is_not_counted_as_post_heat`, `dhw_history::tests::abstains_without_steady_flow_and_sustained_warm_recovery`, `dhw_history::tests::serializes_nullable_history_fields_and_draw_timestamp`

## DHW standby decay

These specs cover how post-charge standby cooling adjusts effective top temperature without inventing or deleting volume.

### No charge end time leaves state unchanged

When there is no recorded charge end time, standby decay must be a no-op so startup and uninitialised states are not mutated accidentally.

Tests: `tests::standby_decay_no_charge_end_time_is_noop`

### Two hour decay cools top temperature and marks standby

Two hours of standby should reduce `effective_t1` according to the configured decay rate and transition a non-charging state into standby.

Tests: `tests::standby_decay_at_exact_two_hours_marks_standby`

### Cooling below reduced temperature marks standby

Once standby cooling drops below the reduced-temperature threshold, the state must become standby even if the elapsed-time rule alone would already do so later.

Tests: `tests::standby_decay_below_reduced_t1_sets_standby`

### Short standby keeps full state

A recent charge that is still above the reduced-temperature threshold must preserve the full state rather than switching to standby early.

Tests: `tests::standby_decay_under_2h_preserves_full_state`

### Decay never overwrites active charging states

Neither the elapsed-time standby rule nor the reduced-temperature standby rule may overwrite active charging labels, because that would misreport a live charge as idle.

Tests: `tests::standby_decay_does_not_override_charging_state_after_two_hours`

### Effective top temperature never rises during standby

Standby decay must be monotonic: later elapsed times may keep or lower `effective_t1`, but they must never increase it.

Tests: `tests::prop::standby_decay_t1_never_increases`

## Motion lighting automation

These specs cover the shared-timer hall and landing motion automation described in the automation docs.

### Dark motion turns on both motion lights and arms the timer

A dark occupancy event from either motion sensor must turn on both motion-linked lights, schedule the shared off timer, and cache the device payload for dashboard reads.

Tests: `tests::dark_motion_turns_on_both_motion_lights_and_arms_timer`

### Motion at the darkness threshold still triggers the lights

The darkness gate is inclusive at the configured threshold, so a sensor report exactly on the limit must still activate the motion lights.

Tests: `tests::motion_at_darkness_threshold_still_triggers_lights`

### Motion during an active timer refreshes the deadline

When either motion sensor fires while the shared timer is already active, the automation must extend the off deadline instead of sending duplicate ON commands or leaving the old expiry in place.

Tests: `tests::active_timer_motion_refreshes_the_deadline_without_duplicate_on_commands`

### Bright motion only refreshes cached lux and does not switch lights

A bright occupancy event must update cached illuminance while the timer is idle but avoid turning the motion lights on.

Tests: `tests::bright_motion_only_refreshes_cached_lux_and_does_not_switch_lights`

### Occupancy false refreshes cached lux without switching lights

A motion-sensor report with `occupancy = false` may still refresh cached illuminance while the timer is idle, but it must not arm the shared timer or switch the motion lights on.

Tests: `tests::occupancy_false_refreshes_cached_lux_without_switching_lights`

### Illuminance-only reports refresh lux without switching lights

A motion-sensor payload that carries only illuminance must update the cached lux sample while the timer is idle, but it must not be treated as motion or arm the shared timer.

Tests: `tests::illuminance_only_reports_refresh_lux_without_switching_lights`

### Non boolean occupancy refreshes lux without switching lights

If a motion-sensor payload carries an illuminance value but its `occupancy` field is not a JSON boolean, z2m-hub must still refresh the idle lux cache but must not treat that malformed occupancy value as motion or arm the timer.

Tests: `tests::non_boolean_occupancy_refreshes_lux_without_switching_lights`

### Active timer motion keeps the pre light lux sample

While the shared timer is active, new motion reports must not overwrite the cached illuminance sample because that lux is contaminated by the automation's own light output.

Tests: `tests::active_timer_motion_keeps_the_pre_light_lux_sample`

### Manual off cancels the timer and suppresses retriggering

When a motion-linked light reports `OFF` during an active timer, the automation must clear the timer and suppress fresh motion triggers for one timeout window.

Tests: `tests::manual_off_cancels_timer_and_suppresses_retriggering`

### Early OFF after automation ON is ignored and retried

An `OFF` report that arrives immediately after the automation sends an `ON` command is treated as stale or failed Zigbee feedback, so the timer stays armed, suppression is not set, and the affected light receives an ON retry.

Tests: `tests::early_off_after_automation_on_is_ignored_and_retried`

### Motion light off while timer is idle does not suppress automation

A motion-linked light reporting `OFF` with no active timer must not arm manual-override suppression, because idle OFF confirmations are not evidence that the automation is currently being cancelled.

Tests: `tests::motion_light_off_while_timer_is_idle_does_not_suppress_automation`

### Non motion light off does not suppress automation

A dashboard-only light such as `top_landing` must not cancel the motion timer or create suppression when it reports `OFF`, because it is outside the motion-light automation set.

Tests: `tests::non_motion_light_off_does_not_suppress_automation`

### Motion light ON does not suppress automation

A motion-linked light state report of `ON` must not cancel the shared timer or create suppression, because only an explicit `OFF` is treated as a manual override.

Tests: `tests::motion_light_on_does_not_suppress_automation`

### Active suppression blocks dark motion retriggering

While suppression is still active, dark occupancy events must not turn the motion lights back on.

Tests: `tests::active_suppression_blocks_dark_motion_retriggering`

### Expired suppression is cleared before a fresh dark motion trigger

Once the suppression deadline has passed, the next dark occupancy event must clear the stale suppression marker and behave like a normal trigger again.

Tests: `tests::expired_suppression_is_cleared_before_fresh_dark_motion_trigger`

### Timer expiry at the exact deadline turns both lights off once

When `Instant::now()` reaches `lights_off_at` exactly, the timer loop must treat that equality as expiry, clear the timer, and publish one OFF command for each motion light.

Tests: `tests::timer_expiry_at_the_exact_deadline_turns_both_lights_off_once`

### Idle timer loop publishes nothing

When no shared off deadline is armed, timer-loop ticks must not publish OFF commands or invent suppression state.

Tests: `tests::idle_timer_loop_publishes_nothing`

### Timer expiry off does not create manual suppression

When the shared timer expires, the timer loop must clear `lights_off_at` before publishing OFF commands so the later Zigbee OFF confirmations are not mistaken for a user manual override and do not arm suppression.

Tests: `tests::timer_expiry_off_does_not_create_manual_suppression`

## Zigbee stream recovery

A connected WebSocket needs fresh application events, but a quiet house does not need motion to keep the session alive.

### Quiet and stalled connected peers

A fresh device event postpones the idle probe. A bridge reply keeps a quiet session connected. Without a fresh event the controller reconnects, even if Pongs still arrive, then processes motion and sends commands on the new socket.

Tests: `tests::quiet_z2m_session_probes_and_reconnects_only_without_fresh_events`

## HTTP API

These specs cover the lightweight handler logic that translates cached state into dashboard responses and optimistic Zigbee commands.

### Light toggle uses cached ON state to send OFF

When the cached Zigbee state says a light is already on, the toggle handler must publish an OFF command and return OFF in the optimistic response.

Tests: `tests::light_toggle_uses_cached_on_state_to_send_off`

### Light toggle assumes OFF when cache is missing

When no retained Zigbee state exists for a known light, the toggle handler must treat it as off and optimistically send ON.

Tests: `tests::light_toggle_assumes_off_when_cache_is_missing`

### Light toggle treats malformed cached state as OFF

When a known light has cached payload data but no string `state` field equal to `ON`, the toggle handler must fail safe by treating that cache entry as off and sending ON.

Tests: `tests::light_toggle_treats_malformed_cached_state_as_off`

### Unknown light commands fail without publishing Zigbee traffic

Handlers for light control must reject names outside the configured light list and avoid sending any Zigbee command when they do.

Tests: `tests::unknown_light_commands_fail_without_publishing`

### Light on and off publish the requested state for known lights

For a configured light name, the explicit on and off handlers must publish exactly one Zigbee command to `{light}/set` and return the same optimistic state in the HTTP response.

Tests: `tests::light_on_and_off_publish_requested_state_for_known_lights`

### Lights state reports missing cache entries as off

The dashboard lights-state endpoint must include every configured light and mark ones without cached state as off rather than omitting them or treating them as on.

Tests: `tests::lights_state_reports_missing_cache_entries_as_off`

### Lights state treats malformed cached state as off

If a cached light payload is present but the `state` field is missing or not the string `ON`, the dashboard lights-state response must still report that light as off.

Tests: `tests::lights_state_treats_malformed_cached_state_as_off`

### Hot water endpoint returns the current DHW snapshot

The hot-water endpoint must mirror the in-memory DHW snapshot fields needed by the dashboard, including litres, temperatures, charge state, and crossover flag.

Tests: `tests::hot_water_endpoint_returns_the_current_dhw_snapshot`

### Hot water endpoint marks Multical-backed values unknown when telemetry is stale

If the DHW model has marked its Multical-backed inputs stale, the hot-water endpoint must expose that state instead of pretending the litres view is live.

It must return `null` for Multical-derived fields such as remaining litres and top temperature, expose `multical_stale = true`, preserve still-live eBUS-backed `hwc_storage`, and carry the latest known Multical timestamp for the UI stale notice.

Tests: `tests::hot_water_endpoint_marks_multical_values_unknown_when_telemetry_is_stale`

### DHW status combines ebusd and database readings into one snapshot

The live DHW-status endpoint must merge ebusd mode/status reads with the latest PostgreSQL `dhw_t1` reading into one dashboard JSON snapshot.

The happy-path contract should be proven without needing a live database by injecting a fake PostgreSQL seam that returns a cool but valid `dhw_t1` value.

Tests: `tests::dhw_status_combines_ebusd_and_db_readings_into_one_snapshot`

### DHW status falls back to safe defaults when upstream reads fail

If ebusd commands or the PostgreSQL `dhw_t1` query fail or return malformed values, the live DHW-status endpoint must still return `{ "ok": true }` rather than failing the whole request.

Unavailable hot outlet and cylinder temperatures must be null, not zero.

Tests: `tests::dhw_status_falls_back_to_safe_defaults_when_upstream_reads_fail`

### DHW boost returns ok true only for done

The one-shot DHW boost endpoint must return `{ "ok": true }` only when ebusd replies with `done` to `write -c 700 HwcSFMode load`.

Tests: `tests::dhw_boost_returns_ok_true_only_for_done`

### DHW boost unexpected replies include ok false and the reply text

If ebusd accepts the boost command but returns an unexpected reply string, the endpoint must return `{ "ok": false, "error": ... }` carrying that reply so the dashboard gets a stable failure shape.

Tests: `tests::dhw_boost_unexpected_replies_include_ok_false_and_reply_text`

### DHW boost transport failures include ok false and error text

If the ebusd TCP request itself fails, the endpoint must still return `{ "ok": false, "error": ... }` with non-empty transport error text rather than panicking or claiming success.

Tests: `tests::dhw_boost_transport_failures_include_ok_false_and_error_text`

### DHW status malformed numeric replies default only the affected fields

If ebusd returns malformed numeric text for `HwcTempDesired` or `HwcStorageTemp`, the live DHW-status endpoint must return `0.0` for an invalid target and `null` for unavailable storage.

It must preserve other successfully read fields such as `sfmode`, parsed `return_temp`, charging state, and PostgreSQL `t1_hot`.

Tests: `tests::dhw_status_malformed_numeric_replies_default_only_the_affected_fields`

### Retained slashless Zigbee topics are cached for dashboard decisions

When Zigbee2MQTT delivers a non-bridge topic without a slash, z2m-hub must cache that payload in `z2m_state` so later dashboard reads and toggle decisions can use it immediately.

Tests: `tests::slashless_non_bridge_topics_are_cached_for_dashboard_decisions`

### Bridge and nested Zigbee topics are not cached as device state

Bridge topics and slash-containing topics such as command acknowledgements must not be inserted into the retained device-state cache because they are not dashboard device snapshots.

Tests: `tests::bridge_and_nested_topics_are_not_cached_as_device_state`

### Retained slashless Zigbee topics overwrite older cached state

When Zigbee2MQTT later replays or updates the same slashless device topic, z2m-hub must replace the cached payload so dashboard reads and toggle decisions use the latest state rather than stale retained data.

Tests: `tests::slashless_non_bridge_topics_overwrite_older_cached_state`

### Malformed Zigbee JSON leaves cached state unchanged

If a Zigbee2MQTT WebSocket frame is not valid `Z2mMessage` JSON, z2m-hub must ignore it completely rather than clearing or overwriting retained device state or mutating automation state.

Tests: `tests::malformed_zigbee_json_leaves_cached_state_unchanged`

## PostgreSQL interface

These specs cover the fail-safe PostgreSQL read/write contract outside the live database integration tests.

### Query fallback returns zero defaults on transport failure

When the PostgreSQL transport has died after connect, `query_pg_f64` must return `(0.0, "")` rather than propagating an error or panicking. This preserves the safety-critical fallback contract used by the DHW model and dashboard handlers.

Tests: `tests::query_fallback_returns_zero_defaults_on_transport_failure`

### Reconnecting reader returns zero defaults when connect fails

When `ReconnectingPg` cannot establish a PostgreSQL session at all, its read path must still return `(0.0, "")` so boot and dashboard reads fail safe before any connection exists.

Tests: `tests::reconnecting_reader_returns_zero_defaults_when_connect_fails`

### Reconnecting writer ignores connect failures before a session exists

When `ReconnectingPg` cannot establish a PostgreSQL session at all, its write path must log the connect error and return normally so the DHW loop keeps running.

Tests: `tests::reconnecting_writer_ignores_connect_failures_before_a_session_exists`

### Write row maps all dhw columns from state

The pure row-mapping helper feeding `write_dhw_to_pg` must project every persisted `dhw` column from `DhwState` with the expected PostgreSQL types and values, including `model_version = 4`.

This keeps the persistence contract PostgreSQL-first by testing the actual insert payload shape.

Tests: `tests::dhw_write_row_maps_all_dhw_columns_from_state`

### Bottom zone hot threshold at thirty degrees

With a usable lower reading, `bottom_zone_hot` is true above 30°C and false at or below 30°C. The numeric writer uses NULL if that reading is unavailable.

Tests: `tests::bottom_zone_hot_threshold_at_thirty_degrees`

### Charge state strings match dhw schema values

Every `DhwChargeState` variant (`full`, `partial`, `standby`, `charging_below`, `charging_uniform`) must map to the exact string written into the PostgreSQL `charge_state` column.

Tests: `tests::dhw_write_row_encodes_all_charge_states_correctly`

### Write failure does not stop the caller

When the PostgreSQL connection has failed, the write function must log the error and return normally so the DHW tracking loop continues.

Tests: `tests::write_failure_does_not_stop_the_caller`

### Write to unreachable server does not stop the caller

When the PostgreSQL server is unreachable (dead connection), the write function must log the transport error and return normally so the DHW tracking loop continues.

Tests: `tests::write_to_unreachable_server_does_not_stop_the_caller`

## DHW autoload

These specs cover the pure bounds logic that decides whether a database-recommended capacity value should upgrade the runtime full_litres.

### Autoload applies max of config and recommended when in sane range

When the recommended value is within `[full_litres_min, full_litres_max]`, the result must be `max(current, recommended)` so capacity can only increase.

Tests: `tests::autoload_applies_max_when_in_sane_range`

### Autoload rejects values outside sane bounds

When the recommended value is above `full_litres_max` or below `full_litres_min`, the function must return `None` so the caller ignores it.

Tests: `tests::autoload_rejects_outside_sane_bounds`

### Autoload accepts values at exact boundaries

Recommended values exactly equal to `full_litres_min` or `full_litres_max` must be accepted, not rejected.

Tests: `tests::autoload_accepts_at_exact_boundaries`

### Autoload never decreases current capacity

For any in-range recommended value, the autoload result must be greater than or equal to the current value, ensuring capacity can only increase at startup.

Tests: `tests::prop::autoload_never_decreases_current`

## DHW loop orchestration

Exercise source timestamps through charge tracking, persistence and the phone API.

### Household draw acceptance

A qualifying witnessed charge yields 220 L. Six litres of flow before the first register step must give 214 L, including a draw during charging and a period of missing heat inputs.

A duplicate sample and a subsequent 10 L register step must leave 214 L; check the draw-end checkpoint and the live API. A flat idle tick requests no write. A request-only boost cannot refill the tank.

Tests: `tests::small_draw_during_charge_and_bus_dropout_reaches_the_phone_once`

### Hot lower-probe recovery

Recover the first corroborated hot reference from dated history, not the last hot reading or the process restart.

Count all observed draws from that point, including flow before a register step. Standby cooling and brief missing lower readings need not erase a working water meter. Reject insufficient anchor evidence, meter discontinuities and long unobserved heat intervals; respect thermal caps.

Tests: `dhw_hot::tests::replay_debits_before_confirmation_and_during_lower_gap_without_a_new_reference`

### Meter and temperature discontinuities invalidate the estimate

Missing, aged or invalid meter samples, backward/reset registers, and a source-time gap invalidate the old point. A missing heat read breaks charge continuity immediately; a prolonged heat outage also invalidates the balance.

Tests: `tests::invalid_or_discontinuous_inputs_never_resume_the_old_point`

### An invalidation survives a failed write

A failed revocation remains pending even without telemetry. Once saved, do not write repeated idle NULL markers.

Tests: `tests::failed_invalidation_is_retried_even_without_telemetry`

## Heating proxy

These specs cover the thin JSON relay contract between z2m-hub and the separate heating-mvp service.

### Heating proxy passes success JSON through unchanged

When the upstream heating service returns valid JSON, z2m-hub must relay that JSON body unchanged rather than rewrapping it.

Tests: `tests::heating_proxy_passes_success_json_through_unchanged`

### Heating mode style errors include ok false

For preview, trial start, and hand-back actions, local JSON or transport errors must be wrapped as `{ "ok": false, "error": ... }` so the dashboard gets a stable failure shape.

Tests: `tests::heating_proxy_mode_errors_include_ok_false`

### Heating status style errors omit ok false

For the heating status read path, local JSON or transport errors must be wrapped as `{ "error": ... }` without adding an optimistic `ok` field.

Tests: `tests::heating_proxy_status_errors_omit_ok_false`

### Heating status calls upstream status with GET

The heating status wrapper must call the upstream `/status` endpoint with HTTP GET and relay the returned JSON unchanged.

Tests: `tests::heating_status_calls_upstream_status_with_get`

### Heating status invalid JSON keeps status error shape

If the upstream status endpoint replies with malformed JSON, z2m-hub must return an `{ "error": ... }` object without adding `ok: false`, preserving the read-path error shape.

Tests: `tests::heating_status_invalid_json_keeps_status_error_shape`

### Explicit heating actions only

Preview, trial start and hand-back POST to their dedicated upstream routes. No free-form mode names or legacy combined-control commands may cross the action boundary.

Tests: `tests::heating_actions_call_only_trial_endpoints`

### Unconfirmed actions report failure

The Rust relay must report invalid JSON as a failure without retrying. The embedded dashboard regression (`node tests/dhw-dashboard.mjs`) checks that a bare success, wrong action, incomplete read-backs or controller-reported failure cannot produce **Hand-back verified**. After ambiguity the phone polls status, not another actuator POST. A verified receipt allows the start control again.

Tests: `tests::heating_handback_invalid_json_is_not_success`

## Config loading

These specs cover the startup fallback contract for `/etc/z2m-hub.toml` and the DHW defaults it feeds into runtime state.

### Missing config file falls back to built in defaults

When the TOML file is absent, config loading must return the built-in DHW defaults and PostgreSQL DNS hostname rather than failing startup.

Tests: `tests::missing_config_file_falls_back_to_built_in_defaults`

### Partial config uses serde defaults for sane bounds

When the TOML file sets only the required DHW fields, use the serde defaults for the sane bounds and the default PostgreSQL DNS hostname.

Tests: `tests::partial_config_uses_serde_defaults_for_sane_bounds`

### Invalid config falls back to built in defaults

When the TOML file exists but cannot be parsed into the expected schema, config loading must fall back to the built-in defaults.

Tests: `tests::invalid_config_falls_back_to_built_in_defaults`

## Password resolution

These specs verify PostgreSQL password resolution in `DatabaseConfig`.

For Pi/Linux services, production uses systemd encrypted credentials; dev/test may use one-shot `PGPASSWORD` injection from `ak` on the trusted dev/test machine. Secrets are never stored in TOML.

### Systemd credential is used when available

When `$CREDENTIALS_DIRECTORY/pgpassword` exists, its content must be used as the password. This is the production path via `systemd-creds encrypt`.

Tests: `tests::systemd_credential_is_used_when_available`

### Systemd credential takes precedence over PGPASSWORD

When both the systemd credential file and `PGPASSWORD` exist, the credential file must win so production secrets are not silently shadowed by a shell environment.

Tests: `tests::systemd_credential_takes_precedence_over_pgpassword`

### Connection string includes resolved password

When a password is resolved from either supported source, `to_connection_string()` must include it as a `password=` parameter.

Tests: `tests::connection_string_includes_resolved_password`

### Blank systemd credential falls back to PGPASSWORD

When the credential file is present but trims to empty content, password resolution must ignore it and fall back to `PGPASSWORD` rather than returning an unusable blank password.

Tests: `tests::blank_systemd_credential_falls_back_to_pgpassword`

### Missing systemd credential file falls back to PGPASSWORD

When `$CREDENTIALS_DIRECTORY` is set but `pgpassword` is absent or unreadable there, password resolution must still fall back to `PGPASSWORD` rather than acting like a blank production credential was supplied.

Tests: `tests::missing_systemd_credential_file_falls_back_to_pgpassword`

### Connection string omits password when none resolved

When no credential directory is set and no `PGPASSWORD` env var exists, `to_connection_string()` must not include a `password=` parameter.

The test must clear any ambient `PGPASSWORD` first so a developer shell or CI environment cannot create a false failure.

Tests: `tests::connection_string_omits_password_when_none_resolved`

## eBUS interface

These specs cover the small parsing rules z2m-hub applies to ebusd text responses before combining them with sensor data.

### Status01 hwc suffix marks charging

A valid six-field Status01 response ending in `;hwc` must be recognised as active DHW charging even when the sfmode string is not `load`.

Tests: `tests::status01_hwc_suffix_marks_charging`

### Boost request is not delivered heat

The DHW status snapshot must still report charging when `HwcSFMode` is `load` even if the Status01 pump-state suffix is something else.

Tests: `tests::pump_off_does_not_indicate_a_charge`

### Tank temperatures and heating-circuit readings are independent

The two tank endpoints return each probe’s own source timestamp without connecting to eBUS. The dashboard’s circuit endpoint sends only the two commands needed for Boost and DHW circuit status. The dashboard JavaScript test also covers a stalled circuit or bottom request, old or missing probe readings, relative age at minute, hour and day boundaries, and showing a probe-specific age only when that probe reaches two minutes.

Tests: `tests::tank_temperature_http_reads_each_probe_without_ebus`, `tests::dhw_circuit_reads_only_charge_mode_and_circuit_status`

### Unavailable circuit temperatures are not zero

Missing or invalid flow and return readings are null independently. The phone shows the circuit line only when Status01 confirms the pump is in DHW mode, not for a load request alone.

Tests: `tests::unavailable_circuit_temperatures_are_not_zero`

### Storage helper rejects unusable readings

The direct `HwcStorageTemp` helper must accept numeric replies strictly between 0°C and 100°C, excluding subnormal-scale float32 values and return no temperature on a failed read or malformed reply.

Tests: `tests::storage_helper_rejects_unusable_readings`

### Charging helper reads physical pump mode

Only valid pump state `hwc` reports DHW charging to the estimator. Valid non-DHW pump states report idle, even with an outstanding boost request. Malformed telemetry is unknown.

Tests: `tests::charging_helper_reads_physical_pump_mode`

### eBUS command sends one newline-terminated request and trims the reply

`ebusd_command` must send exactly `command + "\n"` on the TCP stream and trim trailing newline or surrounding whitespace from the reply before returning it to callers.

Tests: `tests::ebusd_command_sends_one_newline_terminated_request_and_trims_the_reply`

### eBUS command closes the write side before waiting for the reply

`ebusd_command` must half-close the TCP socket after sending the request so ebusd can detect end-of-request and reply on the same connection without waiting for more bytes.

Tests: `tests::ebusd_command_closes_the_write_side_before_waiting_for_the_reply`

## Live DHW gap recovery

Register-based recovery keeps an estimate separate from a continuously observed point and never turns history from the phone into model input.

### A single cumulative delta bounds the missing flow

An overnight telemetry gap and a subsequent shower reduce the dated estimate using a single register delta and one 10 L quantization allowance. Applying a temperature cap must still account for later use.

Tests: `dhw_gap::tests::gap_bounds_overnight_and_shower_from_the_single_register_delta`

### Conflicting heat or meter evidence rules out gap recovery

Reject missing or changed heat-yield evidence, observed reheat, a materially warming lower probe, a conflicting anchor, a register reversal and an intervening cold outlet reading.

Tests: `dhw_gap::tests::gap_refuses_reheat_unproven_history_and_contradictory_meter_rows`

## Real PostgreSQL integration

Run these ignored tests against a disposable TimescaleDB on loopback, never against the service database.

Set `Z2M_TEST_PG_URL` to the fixture connection URL (explicit host `127.0.0.1`); run `cargo test --locked -- --ignored`. Seed `multical`, `dhw`, and `dhw_capacity` with recent synthetic rows. The tests do not load the service config or credentials.

All write-path live-PG tests must run inside a transaction and roll it back before finishing. They exist to verify typing and timestamp behaviour against the real schema, not to leave marker rows in the production `dhw` hypertable.

### Draw archive decodes PostgreSQL flow and inlet temperature

Replay a shower preceding a compressor hand-off and a smaller complete draw afterward with transaction-local tables matching sampled integer flow and real T2. The after-heat window includes only the small draw, but the shower remains independently available.

Tests: `tests::pg_draw_history_uses_source_times_and_keeps_preheat_shower`

### NULL invalidation uses the existing hypertable

Write a NULL marker after a numeric row in a transaction on the seeded TimescaleDB hypertable. A latest-row query must select the marker, not the number. This fixture executes SQL, not a scheduler.

Tests: `tests::pg_invalidation_marker_is_authoritative_on_hypertable`

### Newest meter row distinguishes missing volume from zero

An older numeric register does not stand in for a newest NULL. A measured zero with valid temperature and flow remains valid; a failed register conversion makes the read unavailable.

Tests: `tests::pg_meter_null_zero_and_conversion_failure`

### Live gap recovery reports a range and independent charge dates

Replay the overnight/shower pattern through real SQL and the API view, including slow yield polling and one invalid lower value. The result is a range, not a point, and disappears when stale; changed yield or live DHW heating makes it unavailable. Independent heating and verified-full dates remain distinct.

Tests: `tests::pg_gap_reconciles_an_overnight_shower_without_a_live_point`

### Restart folds the cumulative register forward from a verified archived charge

An old NULL checkpoint, missing intermediate flow, and meter and status gaps prevent a point but not a register-based range. A later pulse reduces the range once despite a brief live eBUS miss. Fresh archived heat observations also support a range when live eBUS misses; stale archive evidence or active live DHW does not. A 40-second-old register is still usable as a range, not as a point. Stale endpoints, a draw or a hole in the full-charge proof, incomplete later heating, changed heat yield or observed register reversal cannot support the range.

Tests: `tests::pg_restart_rebuilds_range_from_full_charge_and_cumulative_meter`

### Dated restart gap replays

November 28 yields a 147–157 L range. June 19 yields unknown until a newly tracked charge completes after crossover.

The November fixture tests missing history, measured advance, reset, reheat, cooling and NULL invalidation separately. An intervening cold sample also clears the live restart range even if the outlet warms again by the final row. The June fixture verifies the 100 L advance does not become a point and the new charge writes 220 L.

Tests: `tests::pg_november_restart_supports_a_range_but_never_a_point`, `tests::pg_june_restart_stays_unknown_until_a_new_verified_full_charge`

### Tank display skips invalid samples and keeps each probe’s time

The top and bottom SQL queries find the newest usable observation no more than one hour old, including when newer rows are NULL, nonfinite, bogus, future-dated or for another field. A missing bottom reading does not remove the top reading.

Tests: `tests::pg_tank_probes_return_latest_usable_source_timestamps_independently`

### Latest hot outlet temperature must be usable

Read the newest row of a transaction-local Multical table with a PostgreSQL `real` hot outlet column.

A NULL above an older valid temperature must have no measurement timestamp. Reject zero, negative, denormal, nonfinite and boiling temperatures; preserve a cool valid reading and its timestamp.

Tests: `tests::pg_latest_hot_outlet_temperature_must_be_usable`

### Row decoding returns f64 and timestamp string

A `query_pg_f64` call against real `multical` must return a plausible temperature and a non-empty RFC3339 timestamp string.

This proves the PG transport produces the `(f64, String)` tuple shape expected by its callers.

Tests: `tests::pg_row_decoding_returns_f64_and_timestamp`

### INSERT includes explicit time column

After `write_dhw_to_pg`, the transaction-local `dhw` row must have a `time` value within the last few seconds, proving the `now()` timestamp is written explicitly rather than relying on server-side defaults.

Tests: `tests::pg_insert_includes_explicit_time_column`

### INSERT column types match dhw table schema

After `write_dhw_to_pg`, all nine columns of the transaction-local `dhw` row must decode to their expected Rust types (TIMESTAMPTZ, FLOAT8, INTEGER, TEXT, BOOLEAN) with values matching the input `DhwState`.

Tests: `tests::pg_insert_column_types_match_schema`

### Consecutive writes produce distinct rows

Two `write_dhw_to_pg` calls with different state must each produce distinct rows in the transaction view of `dhw`.

Both matching rows must be readable before rollback. PostgreSQL `now()` is the transaction start time, so two distinct rows in this test can have the same timestamp.

Tests: `tests::pg_consecutive_writes_produce_distinct_rows`

### End-to-end read and write against seeded tables

All three tables (`multical`, `dhw`, `dhw_capacity`) must be readable via `query_pg_f64`, and a transaction-local `write_dhw_to_pg` followed by a read-back must round-trip the `remaining_litres` value exactly without persisting the test row.

Tests: `tests::pg_end_to_end_seeded_integration`
