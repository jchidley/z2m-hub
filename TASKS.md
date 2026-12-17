# Open work

## Engineering

- [ ] Preserve the [lower-probe cap](docs/dhw.md#draws) across intermediate meter rows. Reproduce the loss before the last row and add a multi-row regression at the cap boundary.
- [ ] Decide how cold delivery below the active-flow threshold should affect the estimate. Test the chosen rule before changing thermal caps.
- [ ] Correlate PostgreSQL connection failures with database, host and ingestion logs. Start with Multical gaps on 2026-06-19 (01:27–19:37 UTC), 08-02 (8h38m) and 10-18 (7h59m). Failed attempts are not distinct outages; idle DHW writes are not a heartbeat.

## Household verification

- [ ] Verify [lighting](docs/lighting.md) at the **physical lamps**. Trigger from each sensor and extend from the other. Check wall and dashboard overrides: OFF must not strand the sibling; ON must time out. Confirm top landing stays independent.
- [ ] Assess the 35 lx trial: compare unexplained ON transitions after skips with early OFFs after newly eligible 16–35 lx starts. Separate dashboard actions from inferred wall changes.
- [ ] Verify that the hub reconnects and processes fresh motion after a real silent WebSocket interruption. Database activity alone does not demonstrate delivery.
- [ ] Observe a natural full-charge crossover and completion at the 220 L setting. Check invalid storage and missing outlet readings when they occur, including persistence and display. Do not force a charge or inject faults on the live system.
- [ ] Obtain a [cold-inlet comparison](docs/calibration.md#before-changing-the-setting) before revisiting usable capacity.

Next review starts (UTC): aggregate 2026-11-27 08:10; focused lighting 2026-12-02 15:39. Update each cutoff only for the scope actually reviewed.
