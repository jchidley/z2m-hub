# Architecture

This file describes the runtime shape, shared state, and ownership boundaries of the z2m-hub process.

## Runtime structure

z2m-hub runs as one Rust process that serves HTTP while maintaining Zigbee and DHW control loops.

### Single binary service

The application is one Rust binary that owns routing, UI, automations, and all protocol clients.

`main()` launches four concurrent responsibilities with `tokio::select!`:

- HTTP server on port 3030
- Zigbee2MQTT WebSocket connection management
- motion-light timer loop
- DHW tracking loop

This keeps deployment simple: one binary, one config file, and no local sidecar processes beyond the external systems it talks to.

### Shared state model

The runtime shares mutable state across loops through a small number of mutex-protected state objects.

Key shared state is:

- [`AutomationState`](../src/lighting.rs) for the shared motion deadline, each relay’s manual override and command feedback, and cached ambient illuminance
- `DhwState` for remaining litres, charge tracking, and cached temperatures
- `z2m_state` as a topic → payload cache for retained device state
- `broadcast::Sender<Z2mMessage>` as the command bus from APIs and automations to the WebSocket writer

The DHW loop now keeps more of its state transitions in small pure helpers such as charge completion and draw tracking, so the async polling shell stays thin while the high-value litre/temperature rules are unit-testable in isolation.

Some interface glue also uses small pure helpers for deterministic parsing and response shaping, such as heating-proxy JSON wrapping, so the LAN client shells remain thin and auditable without introducing subprocesses or duplicate policy logic.

The DHW loop reads a short Multical window and two physical eBUS observations. `src/dhw_draw.rs` owns the measured balance shared by live tracking and dated restart replay in `src/dhw_hot.rs`; `src/dhw_gap.rs` separates strict saved-checkpoint bounds from register recovery using a source-timestamped live or independently verified archived charge anchor. [`apply_dhw_sample`](../src/main.rs) handles charge transitions; [`write_dhw_to_pg`](../src/main.rs) persists the resulting point or NULL. The phone's cached display is never a model input.

The design assumes low enough contention that coarse mutexes are acceptable.

### Routing and UI ownership

HTTP routes and the mobile UI are served directly from the same process that owns automation state.

The root page is an embedded HTML string and the API surface includes hot-water state, DHW boost, lighting control, and a heating proxy. The single-page dashboard needs no separate frontend build or static asset pipeline. The draw history endpoint reads the existing meter and compressor archives independently of the remaining-litre model and cannot change heating settings or the estimator.

### Zigbee command path

Light commands use a broadcast channel and, while connected, a single WebSocket writer. The writer sends its own bridge health probes.

HTTP handlers and automation logic both publish `Z2mMessage` values onto the same channel. The WebSocket loop serialises those messages to Zigbee2MQTT, which keeps device control and automation output on one consistent path.

### State cache ownership

Retained and live Zigbee device payloads are cached centrally so the dashboard can make immediate decisions.

The service caches nonempty device topics without a slash in `z2m_state`. A partial light report preserves the latest usable ON/OFF value; a contradictory report inside the command guard does not replace it. The light APIs read this cache rather than reporting an outbound command as confirmed.

## Heating integration boundary

Heating controls are proxied rather than reimplemented inside z2m-hub.

z2m-hub owns the dashboard surface for heating controls, but the heating policy engine lives in a separate local service. See [Heating MVP proxy](interfaces.md#heating-mvp-proxy).
