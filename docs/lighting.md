# Hall and landing lighting

[AutomationState](../src/lighting.rs) controls `hall` and `landing` together. `top_landing` is dashboard-controlled and has no timer.

## Motion

- Start both lights when either `hall_motion` or `landing_motion` reports occupancy and its current or last usable ambient reading is **35 lx or less**. An absent or invalid reading alone cannot establish darkness.
- Illuminance without occupancy can update the ambient reading but cannot trigger the pair. While either relay is on or the timer is active, do not replace the pre-light reading. Fresh dark motion can still start the pair if one lamp is already on at startup.
- Occupancy from either sensor extends the shared **five-minute** timer, even in bright light. Clearing occupancy does not end it. On expiry, switch off automatically held lights unless manually held on.

**Why 35 lx?** In the 27 Nov–2 Dec 2026 journal and relay archive, five apparent missed starts had a skip at 25–34 lx before an unexplained ON with both lamps previously off. This supports a [trial](../TASKS.md#household-verification), not proof of who acted or a reason to raise the threshold further. Ten-second archive buckets cannot establish exact event order.

## Manual switches

A wall switch or dashboard command overrides **only the selected light** for the same five minutes. Another manual action on that light starts a new five-minute window. Motion can extend the shared timer, not a manual override.

- **Manual OFF:** the selected lamp stays off. The other lamp keeps its shared timer and doesn't get stranded on. When the manual window ends, the selected lamp rejoins an ongoing motion window; if that window has ended, it stays off until another valid trigger.
- **Manual ON:** the selected lamp stays on for the manual window even if the other lamp's motion timer ends first. It returns to normal automation at expiry: it stays on if the motion window is still active, otherwise it switches off.

## Relay feedback and interruptions

The WebSocket gives us relay state, not who pressed a switch. The hub treats a changed wall-relay report as manual when it doesn't match a command the hub sent. Initial/reconnect snapshots, repeated states, and matching acknowledgements do not start or renew a manual window. Reports that conflict with a recent hub command are ignored for two seconds; an early OFF after automatic ON can trigger one ON retry for that relay. A wall action inside that guard can be indistinguishable from stale feedback. A later occupied report can retry an unconfirmed ON on a relay still reporting OFF, but not on one with a manual override.

The journal records the sensor, lux used and cut-off for motion starts and skips. An override is labelled `dashboard` or `unmatched_relay_change`; the latter is only a wall-switch candidate. Compare these with outgoing commands and relay history before counting an intervention as an automation miss.

Timers and overrides survive a WebSocket reconnect, which establishes a fresh relay baseline without replaying missed commands. A process restart loses the timers. [Stream activity](interfaces.md#zigbee2mqtt) does not establish that a lamp actually switched.
