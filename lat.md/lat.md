# z2m-hub

z2m-hub is a single-binary LAN automation hub for Zigbee lighting, DHW tracking, and a mobile dashboard.

## Knowledge map

These technical docs are the source of truth for intended behaviour, architecture, and operational constraints.

- [Architecture](architecture.md) explains the runtime shape and shared-state model.
- [Automations](automations.md) captures motion-light behaviour and override rules.
- [DHW](dhw.md) explains the remaining-hot-water model.
- [Usable cylinder capacity](dhw-capacity.md) records measured usable litres at a 40°C outlet cutoff and the limits of that calibration.
- [Interfaces](interfaces.md) defines HTTP, WebSocket, eBUS, PostgreSQL, and heating proxy contracts.
- [Infrastructure](infrastructure.md) records hosts, config ownership, and deployment shape.
- [Constraints](constraints.md) captures hard boundaries that should guide code changes.
- [Plan](plan.md) owns open operational work and the latest aggregate production review.
- [Reviews](reviews.md) archives dated release checks and superseded production data reviews.
- [Tests](tests.md) records durable test specs and compiled test names for high-value invariants.
- [TSDB migration](tsdb-migration.md) records closure of the legacy InfluxDB migration.

## Reading order

Start with architecture, then jump to the subsystem or interface that matches the task.

For most work, read [Runtime structure](architecture.md#runtime-structure), then one of [Motion lighting automation](automations.md#motion-lighting-automation), [DHW tracking model](dhw.md#dhw-tracking-model), [External interfaces](interfaces.md#external-interfaces), or [Tests](tests.md) when you are auditing or strengthening coverage.

## Adjacent docs

- [README.md](../README.md) is the household dashboard and contributor entry point.
- [AGENTS.md](../AGENTS.md) is for agent workflow, commands, and operational boundaries.
