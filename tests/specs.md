# Test specifications

Run `cargo test --locked` from the repository root. Keep regular tests off household services: use ephemeral loopback servers and reserve a non-listening port for connection refusal. Run `node tests/dhw-dashboard.mjs` separately for the embedded JavaScript with mocked responses.

## Test index

Each leaf heading maps to registered Rust tests on its `Tests:` line. Use `cargo test --locked -- --list` to find names. The [mapping check](../src/main.rs) includes ignored tests and checks names in both directions, not assertion coverage.

Tests: `tests::every_leaf_test_spec_names_a_registered_test`

## DHW no crossover

### Partial credit uses the calibrated gap boundaries

For a witnessed warm charge ending without overlap with a draw, interpolate between unchanged prior litres (sharp gap) and the 177 L partial-credit ceiling (dissolved gap). Check both boundaries, midpoint, and a prior balance above the ceiling.

Tests: `dhw::tests::partial_credit_interpolates_but_never_claims_calibrated_full`

### Remaining stays within zero and full capacity for valid inputs

Tests: `dhw::tests::prop::no_crossover_remaining_bounded`

### Increasing only the temperature gap cannot increase remaining litres

Tests: `dhw::tests::prop::no_crossover_monotonic_in_gap`

## DHW charge completion

The source-timestamped loop tests cover a hot crossover during a real DHW cycle, draws before completion, missing heat evidence, partial completion with a coincident meter step, and rejection of a cold relative crossover.

Tests: `dhw::tests::partial_end_with_meter_step_and_cool_crossover_cannot_invent_a_refill`, `dhw::tests::draw_in_a_known_partial_charge_survives_until_idle_completion`

## DHW draw tracking

Test the litre balance before the first pulse, the pulse that catches up, and the next draw.

Cover nonuniform intervals, positive flow below the thermal threshold, duplicate and conflicting timestamps, missed flow, reset/invalid input, exact 25 s continuity, pre-draw temperature caps, 40°C sustained cutoff, and subtraction after a cap. The model must not increase litres or claim unobserved water use across a gap.

### Meter reconciliation

Tests: `dhw_draw::tests::six_litre_draw_and_delayed_pulse_are_one_draw`, `dhw::tests::prop::measured_draw_cannot_raise_a_balance`, `dhw_draw::tests::flow_cannot_run_ahead_by_more_than_one_step`, `dhw_draw::tests::low_flow_and_external_cap_do_not_wait_for_register`, `dhw_draw::tests::missed_flow_is_bounded_by_one_register_step_from_anchor`, `dhw_draw::tests::prop::balance_is_monotone_non_increasing_and_non_negative_across_valid_sequences`, `dhw_draw::tests::prop::balance_net_draw_stays_within_one_step_of_register_advance_without_thermal_caps`

### Temperature caps and invalid samples

Tests: `dhw_draw::tests::first_draw_uses_pre_draw_lower_at_flat_register_then_debits_from_cap`, `dhw_draw::tests::outlet_caps_use_pre_draw_hot_outlet_and_strict_drop_thresholds`, `dhw_draw::tests::rejects_bad_rows_without_consuming_time_volume_or_thermal_reference`, `dhw_draw::tests::sustained_outlet_cutoff_is_absolute_and_strict`, `dhw_draw::tests::zero_is_not_missing_and_invalid_anchors_are_rejected`

### Live and archived balance agree

Partition the same ordered draws into overlapping poll windows with steady lower temperature. Compare the live phone view and checkpoint against independent replay of the entire prefix at each poll.

Tests: `dhw::tests::prop::poll_partition_matches_replay_and_checkpoint`

## Dashboard draw history

Reconstruct bounded complete draws at actual sample cadence, including small draws. Reject unknown or open edges and do not split a draw across the observed heat hand-off. Preserve a likely shower before that hand-off without adding it to the post-heat total. Require steady flow plus a sustained warm inlet rise for the shower label, not an initial dip.

Tests: `dhw_history::tests::heat_boundary_requires_a_close_explicit_non_dhw_handoff`, `dhw_history::tests::integrates_complete_draws_at_actual_spacing_including_low_flow`, `dhw_history::tests::rejects_broken_draws_but_retains_later_bounded_draws`, `dhw_history::tests::marks_unknown_coverage_even_without_a_positive_sample`, `dhw_history::tests::identifies_a_likely_shower_before_heat_without_adding_it_to_recent_volume`, `dhw_history::tests::a_draw_spanning_the_handoff_is_not_counted_as_post_heat`, `dhw_history::tests::abstains_without_steady_flow_and_sustained_warm_recovery`, `dhw_history::tests::serializes_nullable_history_fields_and_draw_timestamp`

## DHW standby decay

Cooling affects effective top temperature, not litres.

### No charge end time leaves state unchanged

Tests: `dhw::tests::standby_decay_no_charge_end_time_is_noop`

### Two hours cools the top at the configured rate and marks standby

Tests: `dhw::tests::standby_decay_at_exact_two_hours_marks_standby`

### Cooling below the reduced temperature triggers standby even before two hours

Tests: `dhw::tests::standby_decay_below_reduced_t1_sets_standby`

### A recent full charge above the reduced threshold stays full

Tests: `dhw::tests::standby_decay_under_2h_preserves_full_state`

### Neither standby rule overwrites active charging states

Tests: `dhw::tests::standby_decay_does_not_override_charging_state_after_two_hours`, `dhw::tests::standby_decay_below_reduced_t1_does_not_override_active_charging_state`

### Effective top temperature never rises during standby

Apply the elapsed age of a recovered reference once. Vary the wall clock independently of monotonic elapsed time across successive idle ticks.

Tests: `dhw::tests::prop::standby_decay_t1_never_increases`, `dhw::tests::recovered_charge_includes_archive_age_before_monotonic_decay`

## Motion lighting automation

Inject reports, inspect outbound commands and dashboard state, and advance Tokio’s paused clock for [timeouts](../docs/lighting.md).

### Either dark motion sensor triggers both lights

Either sensor can start the pair at the inclusive 35 lx threshold. A recorded miss at 34 lx now starts both lights. No usable reading, a bright reading, or non-boolean occupancy must not start it. Lux-only reports can supply the measurement for a subsequent motion report from that sensor. If a relay is already ON at startup, a fresh dark reading can still establish darkness; a reading above the cut-off cannot.

Tests: `z2m::tests::either_dark_sensor_turns_on_both_lights_including_at_threshold`, `z2m::tests::idle_motion_needs_boolean_occupancy_and_a_dark_reading_from_that_sensor`, `z2m::tests::previously_skipped_34_lux_motion_starts_both_lights`, `z2m::tests::fresh_dark_motion_can_start_the_pair_with_one_lamp_already_on_at_boot`, `lighting::tests::prop::bright_or_missing_lux_from_idle_never_turns_on_lights`

### Motion keeps both lights on without flicker

An occupied report from the other sensor extends the shared deadline even when the lit area reads bright. The hub must not send another ON to a confirmed lamp or an early OFF at the old deadline. The timer turns the pair off once, and OFF acknowledgements do not start manual overrides.

Tests: `z2m::tests::motion_from_the_other_sensor_extends_the_shared_timeout_without_flicker`, `z2m::tests::actual_timer_loop_sends_both_offs_once_at_the_exact_deadline`, `lighting::tests::prop::reconnects_and_delayed_feedback_preserve_independent_deadlines`

### Manual off preserves the other light and its timer

An unexpected wall OFF preserves the sibling's auto-off and starts a five-minute OFF override only on the switched light. Duplicate OFF reports do not extend it. At expiry the switched lamp only rejoins if the shared motion window is still active.

Tests: `z2m::tests::wall_off_does_not_strand_the_other_light_or_restart_without_motion`, `z2m::tests::a_manual_off_rejoins_only_if_the_shared_motion_window_is_still_active`, `lighting::tests::prop::manual_off_never_strands_sibling_and_timers_turn_off_within_delay`

### Manual on has its own timeout

A wall ON without active motion times out after five minutes even if state is repeated. An explicit dashboard ON starts the same override even if the light was already on under automation. Light from a manually switched lamp must not replace the cached ambient reading.

Tests: `z2m::tests::a_wall_on_times_out_and_duplicate_reports_do_not_extend_it`, `z2m::tests::dashboard_on_gets_its_own_timeout_even_if_automation_already_turned_it_on`, `z2m::tests::manual_lamp_light_does_not_replace_the_dark_ambient_sample`

### Command feedback cannot overwrite a recent action

A genuine dashboard OFF takes precedence immediately, even inside the automatic ON guard. An early OFF report after automatic ON can request only one retry and must not undo a confirmed ON on the dashboard. A changed OFF outside the guard can start a manual override.

Tests: `z2m::tests::dashboard_off_takes_precedence_during_the_automatic_on_guard`, `z2m::tests::early_off_is_retried_once_and_does_not_replace_a_confirmed_on`

### Retained and partial reports do not invent a manual action

First relay reports establish state without starting a manual timeout; partial reports cannot clear a usable ON/OFF. The dashboard-only top landing has no motion or manual timeout. On reconnect, a subsequent motion report can repair a missed ON without resending it to the confirmed sibling.

Tests: `z2m::tests::initial_and_partial_light_reports_do_not_create_manual_actions_or_lose_state`, `z2m::tests::reconnect_snapshots_do_not_invent_manual_actions_and_motion_repairs_a_missed_on`

## Zigbee stream recovery

### Quiet and stalled connected peers

A fresh device event postpones the idle probe. A bridge reply keeps a quiet session connected. Without a fresh event the controller reconnects, even if Pongs still arrive, then processes motion and sends commands on the new socket.

Tests: `z2m::tests::quiet_z2m_session_probes_and_reconnects_only_without_fresh_events`

## HTTP API

### Toggle on a cached ON publishes and returns OFF

Tests: `http::tests::light_toggle_uses_cached_on_state_to_send_off`

### Toggle without cached state assumes OFF and sends ON

Tests: `http::tests::light_toggle_assumes_off_when_cache_is_missing`

### Toggle with malformed cached state assumes OFF and sends ON

Tests: `http::tests::light_toggle_treats_malformed_cached_state_as_off`

### Unknown light commands fail without publishing Zigbee traffic

Tests: `http::tests::unknown_light_commands_fail_without_publishing`

### Explicit on and off publish once to `{light}/set` and return the intended state

Tests: `http::tests::light_on_and_off_publish_requested_state_for_known_lights`

### List every configured light and report missing states as off

Tests: `http::tests::lights_state_reports_missing_cache_entries_as_off`

### Report missing or malformed state fields as off

Tests: `http::tests::lights_state_treats_malformed_cached_state_as_off`

### Hot water mirrors litres, temperatures, charge state and crossover

Tests: `http::tests::hot_water_endpoint_returns_the_current_dhw_snapshot`

### Stale meter data

Return null litres and top temperature with `multical_stale = true`. Preserve live `hwc_storage` and the last meter timestamp.

Tests: `http::tests::hot_water_endpoint_marks_multical_values_unknown_when_telemetry_is_stale`, `http::tests::fresh_phone_after_restart_sees_dated_checkpoint_not_live_litres`, `http::tests::unknown_shows_dated_phone_history_but_never_as_live_litres`

### Combined DHW status

Merge eBUS mode and status with cool but valid `dhw_t1` from an injected PostgreSQL reader.

Tests: `http::tests::dhw_status_combines_ebusd_and_db_readings_into_one_snapshot`

### Failed upstream reads

DHW status retains `ok: true` with null unavailable outlet and cylinder temperatures, not zero.

Tests: `http::tests::dhw_status_falls_back_to_safe_defaults_when_upstream_reads_fail`

### Boost returns `ok: true` only for `done` after `write -c 700 HwcSFMode load`

Tests: `http::tests::dhw_boost_returns_ok_true_only_for_done`

### Unexpected Boost replies return `ok: false` with the reply as error text

Tests: `http::tests::dhw_boost_unexpected_replies_include_ok_false_and_reply_text`

### Boost transport failures return `ok: false` with a nonempty error

Tests: `http::tests::dhw_boost_transport_failures_include_ok_false_and_error_text`

### Malformed target and storage readings

Default target to 0.0 and storage to null independently. Preserve valid `sfmode`, `return_temp`, charging and `t1_hot`. Reject stale (over 25 s), future-dated or invalid `t1_hot` timestamps, non-finite/subnormal/out-of-range targets, and corrupt `Status01` replies.

Tests: `http::tests::dhw_status_malformed_numeric_replies_default_only_the_affected_fields`, `http::tests::dhw_status_rejects_stale_or_future_outlet_and_corrupt_target`

### Cache slashless non-bridge topics for dashboard reads and toggles

Tests: `z2m::tests::slashless_non_bridge_topics_are_cached_for_dashboard_decisions`

### Exclude bridge and nested Zigbee topics from device state

Tests: `z2m::tests::bridge_and_nested_topics_are_not_cached_as_device_state`

### New device reports replace older cached payloads

Preserve usable relay state across partial updates and the command guard.

Tests: `z2m::tests::slashless_non_bridge_topics_overwrite_older_cached_state`

### Malformed Zigbee JSON leaves cache and automation state unchanged

Tests: `z2m::tests::malformed_zigbee_json_leaves_cached_state_unchanged`

## PostgreSQL interface

### `query_pg_f64` returns `(0.0, "")` on transport failure

Tests: `pg::tests::query_fallback_returns_zero_defaults_on_transport_failure`

### `ReconnectingPg` reads return `(0.0, "")` on connect failure

Tests: `pg::tests::reconnecting_reader_returns_zero_defaults_when_connect_fails`

### Cancellation and recovery

A dropped startup and a cancelled stalled query leave no socket behind. The same client configuration can complete the next independent operation.

Tests: `pg::tests::cancelled_query_closes_socket_and_next_operation_reconnects`

### Reconnecting writes log connection failures and return without stopping the loop

Tests: `pg::tests::reconnecting_writer_ignores_connect_failures_before_a_session_exists`

### Write row maps all DHW columns

Check PostgreSQL types and values projected from `DhwState`, including `model_version = 4`.

Tests: `pg::tests::dhw_write_row_maps_all_dhw_columns_from_state`

### `bottom_zone_hot` requires storage above 30°C and is NULL without a reading

Tests: `pg::tests::bottom_zone_hot_threshold_at_thirty_degrees`

### Charge state strings

Persist `full`, `partial`, `standby`, `charging_below` and `charging_uniform` exactly.

Tests: `pg::tests::dhw_write_row_encodes_all_charge_states_correctly`

### Log write failures without stopping the caller

Tests: `pg::tests::write_failure_does_not_stop_the_caller`

### Log dead transport errors without stopping the writer’s caller

Tests: `pg::tests::write_to_unreachable_server_does_not_stop_the_caller`

## DHW autoload

### In-range recommendations select `max(current, recommended)`

Tests: `dhw::tests::autoload_applies_max_when_in_sane_range`

### Out-of-range recommendations return `None`

Tests: `dhw::tests::autoload_rejects_outside_sane_bounds`

### Accept exact `full_litres_min` and `full_litres_max`

Tests: `dhw::tests::autoload_accepts_at_exact_boundaries`

### Autoload never decreases current capacity

Tests: `dhw::tests::prop::autoload_never_decreases_current`

## DHW loop orchestration

### Household draw acceptance

A qualifying witnessed charge yields 220 L. Six litres of flow before the first register step must give 214 L, including a draw during charging and a period of missing heat inputs.

A duplicate sample and a subsequent 10 L register step must leave 214 L; check the draw-end checkpoint and the live API. A flat idle tick requests no write. A request-only boost cannot refill the tank.

Tests: `dhw::tests::small_draw_during_charge_and_bus_dropout_reaches_the_phone_once`

### Hot lower-probe recovery

Recover the first corroborated hot reference from dated history, not the last hot reading or the process restart.

Count all observed draws from that point, including flow before a register step. Standby cooling and brief missing lower readings need not erase a working water meter. Reject insufficient anchor evidence, meter discontinuities and long unobserved heat intervals; respect thermal caps.

Tests: `dhw_hot::tests::replay_debits_before_confirmation_and_during_lower_gap_without_a_new_reference`, `dhw_hot::tests::a_hot_crossing_during_the_latest_episode_is_recovered_only_after_it_ends`, `dhw_hot::tests::checkpoint_quantization_is_not_a_cap_but_an_independent_discrepancy_can_be`, `dhw_hot::tests::dated_temperature_caps_survive_a_rebound_and_debit_subsequent_draws`, `dhw_hot::tests::meter_must_continuously_bracket_the_anchor_and_match_the_endpoint`, `dhw_hot::tests::no_minted_reference_from_delayed_heat_spikes_undated_gaps_or_an_old_hot_plateau`, `dhw_hot::tests::status_allows_brief_holes_but_rejects_long_gaps_and_unfinished_charges`

### Meter and temperature discontinuities invalidate the estimate

Missing, aged or invalid meter samples, backward/reset registers, and a source-time gap invalidate the old point. A missing heat read breaks charge continuity immediately; a prolonged heat outage also invalidates the balance. Corrupt storage and `Status01` replies do not cap or credit and recover cleanly once valid inputs return.

Tests: `dhw::tests::invalid_or_discontinuous_inputs_never_resume_the_old_point`, `dhw::tests::missing_heat_never_refills_or_carries_a_point_across_a_long_gap`, `dhw::tests::corrupt_storage_and_status_do_not_cap_or_credit_and_recover_cleanly`

### An invalidation survives a failed write

A failed revocation remains pending even without telemetry. Once saved, do not write repeated idle NULL markers.

Tests: `dhw::tests::failed_invalidation_is_retried_even_without_telemetry`

## Heating proxy

### Comfort feedback forwards only the dated observation

Tests: `http::tests::comfort_feedback_only_forwards_the_timestamped_observation`

### Relay successful upstream JSON unchanged

Tests: `http::tests::heating_proxy_passes_success_json_through_unchanged`

### Action transport and JSON errors return `{"ok":false,"error":…}`

Tests: `http::tests::heating_proxy_mode_errors_include_ok_false`

### Status errors return `{"error":…}` without `ok`

Tests: `http::tests::heating_proxy_status_errors_omit_ok_false`, `http::tests::heating_status_transport_failures_omit_ok_false`

### Status uses upstream `GET /status` and returns the JSON unchanged

Tests: `http::tests::heating_status_calls_upstream_status_with_get`

### Invalid status JSON keeps the status error shape

Tests: `http::tests::heating_status_invalid_json_keeps_status_error_shape`

### Explicit heating actions only

Preview, trial start and hand-back POST to their dedicated upstream routes. No free-form mode names or legacy combined-control commands may cross the action boundary.

Tests: `http::tests::heating_actions_call_only_trial_endpoints`

### Unconfirmed actions report failure

The Rust relay must report invalid JSON as a failure without retrying. The embedded dashboard regression (`node tests/dhw-dashboard.mjs`) checks that a bare success, wrong action, incomplete read-backs or controller-reported failure cannot produce **Hand-back verified**. After ambiguity the phone polls status, not another actuator POST. A verified receipt allows the start control again.

Tests: `http::tests::heating_handback_invalid_json_is_not_success`

## Config loading

### Missing TOML uses built-in DHW defaults and loopback PostgreSQL

Tests: `config::tests::missing_config_file_falls_back_to_built_in_defaults`

### Explicit remote database targets override the loopback default

Tests: `config::tests::local_example_and_explicit_remote_database_targets`

### Required DHW fields alone use default bounds and loopback PostgreSQL

Tests: `config::tests::partial_config_uses_serde_defaults_for_sane_bounds`

### Malformed TOML falls back to built-in defaults

Tests: `config::tests::invalid_config_falls_back_to_built_in_defaults`

## Password resolution

See [credential policy](../docs/operations.md#credentials).

### Read `$CREDENTIALS_DIRECTORY/pgpassword` when available

Tests: `config::tests::systemd_credential_is_used_when_available`

### Systemd credential takes precedence over `PGPASSWORD`

Tests: `config::tests::systemd_credential_takes_precedence_over_pgpassword`

### Include the resolved `password=` in the connection string

Tests: `config::tests::connection_string_includes_resolved_password`

### Blank systemd credential falls back to `PGPASSWORD`

Tests: `config::tests::blank_systemd_credential_falls_back_to_pgpassword`

### Missing or unreadable credential falls back to `PGPASSWORD`

Tests: `config::tests::missing_systemd_credential_file_falls_back_to_pgpassword`

### Without either source omit `password=` from the connection string

Clear ambient `PGPASSWORD` in the fixture.

Tests: `config::tests::connection_string_omits_password_when_none_resolved`

## eBUS interface

### A valid six-field `Status01` ending in `;hwc` reports charging even without `load`

Tests: `ebus::tests::status01_hwc_suffix_marks_charging`

### `load` alone marks the Boost UI as charging, not the physical estimator

Tests: `ebus::tests::pump_off_does_not_indicate_a_charge`

### Tank temperatures and heating-circuit readings are independent

The two tank endpoints return each probe’s own source timestamp without connecting to eBUS. The dashboard’s circuit endpoint sends only the two commands needed for Boost and DHW circuit status. The dashboard JavaScript test also covers a stalled circuit or bottom request, old or missing probe readings, relative age at minute, hour and day boundaries, and showing a probe-specific age only when that probe reaches two minutes.

Tests: `http::tests::tank_temperature_http_reads_each_probe_without_ebus`, `http::tests::dhw_circuit_reads_only_charge_mode_and_circuit_status`

### Unavailable circuit temperatures are not zero

Missing or invalid flow and return readings are null independently. The phone shows the circuit line only when Status01 confirms the pump is in DHW mode, not for a load request alone.

Tests: `ebus::tests::unavailable_circuit_temperatures_are_not_zero`

### Storage helper rejects unusable readings

Only accept numeric `HwcStorageTemp` and `HwcTempDesired` strictly between 0 and 100°C, excluding float32 subnormal-scale values. Reject failed or malformed reads.

Tests: `ebus::tests::storage_helper_rejects_unusable_readings`, `ebus::tests::captured_corrupt_storage_and_status01_values_are_rejected_while_zero_outdoor_is_preserved`

### Charging helper reads physical pump mode

Only valid pump state `hwc` reports DHW charging to the estimator. Valid non-DHW pump states report idle, even with an outstanding boost request. Malformed telemetry is unknown.

Tests: `ebus::tests::charging_helper_reads_physical_pump_mode`

### Send one newline-terminated command and trim surrounding reply whitespace

Tests: `ebus::tests::ebusd_command_sends_one_newline_terminated_request_and_trims_the_reply`

### Half-close the TCP write side before waiting for the ebusd reply

Tests: `ebus::tests::ebusd_command_closes_the_write_side_before_waiting_for_the_reply`

## Live DHW gap recovery

### A single cumulative delta bounds the missing flow

An overnight telemetry gap and a subsequent shower reduce the dated estimate using a single register delta and one 10 L quantization allowance. Applying a temperature cap must still account for later use.

Tests: `dhw_gap::tests::gap_bounds_overnight_and_shower_from_the_single_register_delta`, `dhw_gap::tests::prop::gap_estimate_bounds_stay_ordered_and_non_increasing_on_draws`, `dhw_gap::tests::thermal_cap_keeps_minimum_at_zero_across_later_register_advances`

### Refresh preserves live thermal evidence

Interleave registered draws, outages and archive reconstruction that misses a brief live cap. Compare both bounds to the original capped register budget.

Tests: `dhw::tests::refresh_preserves_live_caps_across_draws_and_outages`

### Interleaved live and archived lower readings

Reject archived rises over 1°C after a live-only minimum even when the current probe is absent and the archive subsequently cools. Earlier warm readings and rises of exactly 1°C remain valid.

Tests: `dhw_gap::tests::refresh_checks_archived_rise_after_live_minimum`

### Conflicting heat or meter evidence rules out gap recovery

Reject missing or changed heat-yield evidence, observed reheat, a materially warming lower probe, a conflicting anchor, a register reversal and an intervening cold outlet reading. Reject nonzero float32-subnormal `YieldHwc` baselines while preserving genuine zero yield.

Tests: `dhw_gap::tests::gap_refuses_reheat_unproven_history_and_contradictory_meter_rows`, `dhw_gap::tests::gap_rejects_subnormal_yield_and_preserves_genuine_zero_yield`

### Each missing live reading uses its own archive deadline

Switch pump and lower readings independently between available and unavailable, including the exact 150-second boundary.

Tests: `dhw::tests::gap_visibility_tracks_each_live_to_archive_transition`

### Register cursor after recovery

Replay cold intermediate readings, including missing flow, even when recovery used a sample too old for a point. Stop on contradiction before later warm rows.

Tests: `dhw::tests::recovered_gap_replays_every_intermediate_row`

### Pre-draw lower temperature between polls

Idle meter-only rows before a draw preserve the lower baseline. Apply the cap strictly beyond the threshold, then debit from it.

Tests: `dhw::tests::intermediate_idle_rows_preserve_pre_draw_lower`

### December draw and thermal debit

Replay the [6 December draw](fixtures/dhw-2026-12-06.csv) against all 95 checkpoints and a control without the live lower probe. The first active-charge checkpoint caps at 148 L after the measured debit. The difference stays constant through the remaining register pulses.

Tests: `dhw::tests::december_draw_reconciles_register_and_one_lower_cap`

## Real PostgreSQL integration

Use a **disposable TimescaleDB on loopback**, never the service database. Seed `multical`, `dhw` and `dhw_capacity` with recent synthetic rows first. Set `Z2M_TEST_PG_URL` to the fixture URL with the single explicit host `127.0.0.1`, then run `cargo test --locked -- --ignored`. Do not load service credentials. Wrap every write test in a transaction and roll it back.

### Draw archive decodes PostgreSQL flow and inlet temperature

Replay a shower preceding a compressor hand-off and a smaller complete draw afterward with transaction-local tables matching sampled integer flow and real T2. The after-heat window includes only the small draw, but the shower remains independently available.

Tests: `dhw::pg_tests::pg_draw_history_uses_source_times_and_keeps_preheat_shower`

### NULL invalidation uses the existing hypertable

Write a NULL marker after a numeric row in a transaction on the seeded TimescaleDB hypertable. A latest-row query must select the marker, not the number. This fixture executes SQL, not a scheduler.

Tests: `dhw::pg_tests::pg_invalidation_marker_is_authoritative_on_hypertable`

### Newest meter row distinguishes missing volume from zero

An older numeric register does not stand in for a newest NULL. A measured zero with valid temperature and flow remains valid; a failed register conversion makes the read unavailable.

Tests: `dhw::pg_tests::pg_meter_null_zero_and_conversion_failure`

### Live gap recovery reports a range and independent charge dates

Replay the overnight/shower pattern through real SQL and the API view, including slow yield polling and one invalid lower value. The result is a range, not a point, and disappears when stale; changed yield or live DHW heating makes it unavailable. Independent heating and verified-full dates remain distinct.

Tests: `dhw::pg_tests::pg_gap_reconciles_an_overnight_shower_without_a_live_point`

### Restart folds the cumulative register forward from a verified archived charge

An old NULL checkpoint, missing intermediate flow, and meter and status gaps prevent a point but not a register-based range. A later pulse reduces the range once despite a brief live eBUS miss. Fresh archived heat observations also support a range when live eBUS misses; stale archive evidence or active live DHW does not. A 40-second-old register is still usable as a range, not as a point. Stale endpoints, a draw or a hole in the full-charge proof, incomplete later heating, changed heat yield or observed register reversal cannot support the range.

Tests: `dhw::pg_tests::pg_restart_rebuilds_range_from_full_charge_and_cumulative_meter`

### Dated restart gap replays

November 28 yields a 147–157 L range. June 19 yields unknown until a newly tracked charge completes after crossover.

The November fixture tests missing history, measured advance, reset, reheat, cooling and NULL invalidation separately. An intervening cold sample also clears the live restart range even if the outlet warms again by the final row. The June fixture verifies the 100 L advance does not become a point and the new charge writes 220 L.

Tests: `dhw::pg_tests::pg_november_restart_supports_a_range_but_never_a_point`, `dhw::pg_tests::pg_june_restart_stays_unknown_until_a_new_verified_full_charge`, `dhw_hot::tests::pg_november_29_wash_up_replays_from_the_first_hot_read`

### Tank display skips invalid samples and keeps each probe’s time

The top and bottom SQL queries find the newest usable observation no more than one hour old, including when newer rows are NULL, nonfinite, bogus, future-dated or for another field. A missing bottom reading does not remove the top reading.

Tests: `dhw::pg_tests::pg_tank_probes_return_latest_usable_source_timestamps_independently`

### Latest hot outlet temperature must be usable

Read the newest row of a transaction-local Multical table with a PostgreSQL `real` hot outlet column.

A NULL above an older valid temperature must have no measurement timestamp. Reject zero, negative, denormal, nonfinite, boiling, stale (over 25 s) and future-dated temperatures; preserve a cool valid fresh reading and its timestamp.

Tests: `dhw::pg_tests::pg_latest_hot_outlet_temperature_must_be_usable`

### Decode a real meter row

Expect a plausible `f64` temperature and RFC 3339 time. The test only checks the timestamp for positive values; zero can also signal the helper’s fallback.

Tests: `dhw::pg_tests::pg_row_decoding_returns_f64_and_timestamp`

### INSERT includes explicit time column

The writer must supply `now()`. The test checks recency, which alone cannot distinguish an explicit timestamp from a server default.

Tests: `dhw::pg_tests::pg_insert_includes_explicit_time_column`

### Decode all nine `dhw` columns

Check TIMESTAMPTZ, FLOAT8, INTEGER, TEXT and BOOLEAN values against the supplied state.

Tests: `dhw::pg_tests::pg_insert_column_types_match_schema`

### Consecutive writes produce distinct rows

Read both rows before rollback. PostgreSQL `now()` uses transaction start, so timestamps may coincide.

Tests: `dhw::pg_tests::pg_consecutive_writes_produce_distinct_rows`

### Seeded round trip

Read `multical`, `dhw` and `dhw_capacity`, then round-trip `remaining_litres` exactly within a transaction. Non-negative fallback values alone do not prove the seed reads succeeded.

Tests: `dhw::pg_tests::pg_end_to_end_seeded_integration`
