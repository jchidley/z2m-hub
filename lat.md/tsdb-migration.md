# TSDB Migration

The hub cut over to PostgreSQL in `e911669`. The platform owner recorded retirement of the legacy InfluxDB services on 23 April 2026. TimescaleDB was not retired; no hub migration step remains open.

For the shared shutdown record, see `docs/reference/tsdb-migration.md` in the sibling `energy-hub` repository (reviewed at `714c8a5`). For current behaviour, see [[interfaces#PostgreSQL read and write contract]], [[dhw#Restart recovery]] and [[infrastructure#Secret management]]. Operational availability belongs in [[plan]], not in the closed migration.
