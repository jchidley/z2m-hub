# Automations

## Motion lighting automation

`hall_motion` or `landing_motion` switches on **both hall and landing** if the triggering sensor reports **35 lx or less**, or if its last usable ambient reading was at or below that threshold. This trial threshold covers the missed-motion candidates with the clearest timing in the [relay and motion review](reviews.md#hall-and-landing-switch-review-2026-12-02). A missing or invalid lux reading does not establish darkness. Illuminance-only reports can update the ambient reading but cannot trigger the lights. Readings taken while either relay is on or the pair's timer is active do not replace the pre-light reading. A fresh dark reading can still establish darkness if one lamp is already on at startup.

The pair has one **five-minute** timer. An occupied report from either sensor refreshes it, regardless of the light output then reaching either sensor. Clearing occupancy does not turn anything off early. At expiry the hub turns off the lights it was keeping on, except for any still under a manual ON override.

### Manual switches

A wall switch or dashboard command overrides **only the selected light** for the same five minutes. Another manual action on that light starts a new five-minute window. Motion can extend the shared timer, not a manual override.

- **Manual OFF:** the selected lamp stays off. The other lamp keeps its shared timer and doesn't get stranded on. When the manual window ends, the selected lamp rejoins an ongoing motion window; if that window has ended, it stays off until another valid trigger.
- **Manual ON:** the selected lamp stays on for the manual window even if the other lamp's motion timer ends first. It returns to normal automation at expiry: it stays on if the motion window is still active, otherwise it switches off.

The dashboard also controls `top_landing`, which stays independent of hall and landing motion and timeouts.

### Relay feedback and interruptions

The WebSocket gives us relay state, not who pressed a switch. The hub treats a changed wall-relay report as manual when it doesn't match a command the hub sent. Initial/reconnect snapshots, repeated states, and matching acknowledgements do not start or renew a manual window. Reports that conflict with a recent hub command are ignored for two seconds; an early OFF after automatic ON can trigger one ON retry for that relay. A wall action inside that guard can be indistinguishable from stale feedback. A later occupied report can retry an unconfirmed ON on a relay still reporting OFF, but not on one with a manual override.

The journal records the sensor, lux used and cut-off for motion starts and skips. An override is labelled `dashboard` or `unmatched_relay_change`; the latter is only a wall-switch candidate. Compare these with outgoing commands and relay history before counting an intervention as an automation miss.

Timers and overrides are in memory. WebSocket reconnects keep the deadlines and establish a fresh relay baseline; they don't replay commands missed while disconnected. A process restart loses the timers. Delivery and actual lamp response still depend on Zigbee2MQTT and the relays. See [Zigbee2MQTT WebSocket protocol](interfaces.md#zigbee2mqtt-websocket-protocol).
