# Open work

## Engineering

- [ ] Update `/etc/z2m-hub.toml` on `pi5data` from `host = "10.0.1.230"` to `host = "127.0.0.1"` (separate approved host-config change, coordinated with a post-charge release restart). See [services and configuration](docs/operations.md#services-and-configuration) and [staged release](docs/operations.md#staged-release).
- [ ] Investigate why pi5data loses its Wi-Fi SSID and sometimes takes hours to reconnect. See the [host, database and ingestion correlation](docs/review-2026-12-23.md#connectivity).
- [ ] Check for cold low-flow delivery while a positive estimate is visible. The [December review](docs/review-2026-12-23.md#hot-water) found no supporting case for changing thermal caps.

## Household verification

- [ ] Verify [lighting](docs/lighting.md) at the **physical lamps**. Trigger from each sensor and extend from the other. Check wall and dashboard overrides: OFF must not strand the sibling; ON must time out. Confirm top landing stays independent.
- [ ] Compare live pump hand-off, compressor history and the phone through a natural 220 L crossover. [Archived full checkpoints](docs/review-2026-12-23.md#hot-water) preceded compressor hand-off. Check invalid storage and missing outlet readings when they occur, including persistence and display. Do not force a charge or inject faults on the live system.
- [ ] Obtain a [cold-inlet comparison](docs/calibration.md#before-changing-the-setting) before revisiting usable capacity.

[Review through 2026-12-23 12:05 UTC](docs/review-2026-12-23.md) covers aggregate data, the 35 lx trial and two silent-stream recoveries. Both next reviews start at that cutoff. Update each cutoff only for the scope actually reviewed.
