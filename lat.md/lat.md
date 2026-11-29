# z2m-hub

z2m-hub is a single-binary LAN automation hub for Zigbee lighting, DHW tracking, and a mobile dashboard.

## Knowledge map

This graph is the source of truth for current architecture, domain rules, and live constraints.

- [[architecture]] explains the runtime shape and shared-state model.
- [[automations]] captures motion-light behaviour and override rules.
- [[dhw]] explains the remaining-hot-water model.
- [[dhw-capacity]] records measured usable litres at a 40°C outlet cutoff and the limits of that calibration.
- [[interfaces]] defines HTTP, WebSocket, eBUS, PostgreSQL, and heating proxy contracts.
- [[infrastructure]] records hosts, config ownership, and deployment shape.
- [[constraints]] captures hard boundaries that should guide code changes.
- [[plan]] owns open operational work and the latest aggregate production review. Its November 27 cutoff is not the date of the latest release check.
- [[reviews]] archives dated release checks and superseded production data reviews.
- [[tests]] records durable test specs and compiled test names for high-value invariants.
- [[tsdb-migration]] records closure of the legacy InfluxDB migration.

## Reading order

Start with architecture, then jump to the subsystem or interface that matches the task.

For most work, read [[architecture#Runtime structure]], then one of [[automations#Motion lighting automation]], [[dhw#DHW tracking model]], [[interfaces#External interfaces]], or [[tests]] when you are auditing or strengthening coverage.

The November 28 plan text still describes restart bounding as proposed and litre tracking as register-only. For what is implemented, use [[dhw#Restart recovery]] and [[dhw#Draw tracking]]; for what was observed in the release, use [[reviews#Metered draw release check: 2026-11-29]]. The no-meter-pair flow ceiling and recovery during a real silent Zigbee interruption remain unverified.

## Adjacent docs

Human-facing narrative stays outside this graph so each fact has one obvious home.

- `README.md` is the household dashboard and contributor entry point.
- `AGENTS.md` is for agent workflow, commands, and short operational gotchas.
