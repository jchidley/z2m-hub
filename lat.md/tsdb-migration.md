# TSDB Migration

The hub cut over to PostgreSQL in `e911669`. The platform owner recorded retirement of the legacy InfluxDB services on 23 April 2026. TimescaleDB was not retired; no hub migration step remains open.

For the shared shutdown record, see `docs/reference/tsdb-migration.md` in the sibling `energy-hub` repository (reviewed at `714c8a5`). For current behaviour, see [PostgreSQL read and write contract](interfaces.md#postgresql-read-and-write-contract), [Restart recovery](dhw.md#restart-recovery) and [Secret management](infrastructure.md#secret-management). Operational availability belongs in [Plan](plan.md), not in the closed migration.
