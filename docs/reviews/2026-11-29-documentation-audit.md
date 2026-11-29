# Documentation audit: what the household can rely on

**29 November 2026 · z2m-hub `8a00f72`.** The measured-draw fix has evidence behind it. The largest remaining problems are narrower: the phone can call a heating hand-back *verified* on an incomplete reply, and the hot-water model can retain a restart range after a temperature reading that should rule it out. Both were reproduced off-plant. Neither is an observed failure of tonight’s deployed controller.

This review covered all **15 first-party Markdown files**, including the agent guides, historical records and the working copy of the plan. The [claim-by-claim evidence](2026-11-29-documentation-evidence.md) and [test-specification ledger](2026-11-29-test-specs.md) give baseline line ranges, code paths, named tests and evidence limits. Ranges refer to the documents **before** the wording edits, comment removal and startup-guide consolidation. The findings and test counts below describe that audit, not a later release. Vendored upstream docs, third-party essays, legal interpretation of the licences and live host configuration are outside scope.

## Decisions that matter

### 1. Do not infer “hand-back verified” from an acknowledgement

**Claim:** [Test specification](../../lat.md/tests.md#unconfirmed-actions-report-failure): a malformed acknowledgement must not be displayed as a successful hand-back. **Observed:** in a local browser, HTTP 200 with only `{"ok":true}` produced **“Hand-back verified.”** No action identity, summary or readbacks were present.

[The phone](https://github.com/jchidley/z2m-hub/blob/8a00f72a801474065897962c1e36b706f8403021/src/main.rs#L1138-L1155) checks HTTP status and `ok`, then supplies the success text if the summary is missing. The Rust test [sends invalid JSON](https://github.com/jchidley/z2m-hub/blob/8a00f72a801474065897962c1e36b706f8403021/src/main.rs#L3572-L3589); it does not test *valid but incomplete* JSON or the displayed message. The matched controller normally supplies the action, summary and verified registers (`heatpump-analysis` at `081d16e`, `src/bin/pilot/lifecycle.rs:575–592`). This is a compatibility and reporting failure, not evidence of a failed restoration.

**Recommended decision:** reserve “verified” for a complete response from the correct controller operation. On an ambiguous response, show *unconfirmed* and read status; do not resend an actuator command. Add browser cases for a complete receipt, bare success, wrong action and a controller-reported failure. Settings readback is not proof of delivered heat or verified trial attribution.

### 2. Check every observed outlet temperature before keeping a restart range

**Claim:** [DHW restart recovery](../../lat.md/dhw.md#restart-recovery) says a range is no longer supported if temperatures stop supporting it. At restart the SQL path does check the whole bracket. **After restart the live path does not apply that rule to every row.**

In an isolated copy with a valid 147–157 L range at 45°C, I supplied a flat register, zero flow and a meter window with a **38°C intermediate row** followed by a **45°C final row**. The intermediate row itself failed the range’s temperature check, yet the final state was still **147–157 L**. [The intermediate-row loop](https://github.com/jchidley/z2m-hub/blob/8a00f72a801474065897962c1e36b706f8403021/src/main.rs#L1518-L1555) checks flow and register movement for a range; [the final row](https://github.com/jchidley/z2m-hub/blob/8a00f72a801474065897962c1e36b706f8403021/src/main.rs#L1598-L1605) also checks temperature. The November PostgreSQL fixture checks a bad endpoint and bad *restart* history, not this later poll sequence.

**Recommended decision:** enforce the documented rule on each observed meter row, or explicitly specify which excursions a range may survive and why. Test the live API’s range field, not just the phone text: the phone can legitimately keep an older dated reading even when the live range is NULL. This finding is about the bounded restart path, not the ordinary point estimate that accounted for the washing up.

### 3. Keep DHW ownership and the operator’s next action unambiguous

The baseline [DHW](../../lat.md/dhw.md#restart-recovery) and [interface](../../lat.md/interfaces.md#postgresql-read-and-write-contract) docs described an active scheduler reading litres to decide whether to charge. In the matched space-heating controller the old latest-litres decision helper is **test-only** (`adaptive-heating-mvp.rs:1308–1328`). Vaillant schedules DHW; the household Boost is a separate manual request. The VRC 700 controls the heat pump in both space-heating trial modes. The November 28 scheduler release record is useful **history**, not an instruction to reinstate it. The current-tense text has been corrected.

The [working plan](../../lat.md/plan.md) says at lines 75–79 that range-or-unknown handling is still *proposed*, and describes the preceding register-only algorithm at 87–91. The present source and the November/June PostgreSQL replays show otherwise. The **unvalidated maximum-flow fallback** and **real interruption/reconnect observation** genuinely remain open.

**Recommended decision:** reconcile the owner’s in-progress plan, keeping its November 27 aggregate cutoff separate from later release checks. Do not reimplement the range feature or restore the retired scheduler. The plan was left byte-for-byte unchanged.

### 4. Keep validation, deployment and credential changes separate

The baseline README Quick Start and `AGENTS.md` offered a copy-and-restart command without a DHW-idle check. A successful build, dashboard response or `auto` mode alone cannot establish that it is safe to restart. The November 29 deployment record illustrates why: the first pump read timed out even though the other signals looked normal. **No restart was attempted for this review.**

The README now starts at the dashboard. The [deployment section](../../lat.md/infrastructure.md#build-and-deploy-path) puts the compressor/pump/mode check before the restart and distinguishes a staged binary from the running one. The [credential section](../../lat.md/infrastructure.md#secret-management) now distinguishes loading an encrypted credential from changing the database password. No installed unit, role, credential or backup was inspected or changed. An external service-unit template or a successful unit test is not proof of the hub’s effective systemd configuration.

### 5. A light command can report success without ever reaching the bridge

The API is documented as *optimistic*. That means more than “the lamp has not confirmed yet.” [The handlers](https://github.com/jchidley/z2m-hub/blob/8a00f72a801474065897962c1e36b706f8403021/src/main.rs#L608-L678) discard the channel-send result and return the intended state. [The receiver](https://github.com/jchidley/z2m-hub/blob/8a00f72a801474065897962c1e36b706f8403021/src/main.rs#L1918-L2003) subscribes only after a connection is established; missed commands are not replayed. With no receiver, an ON can return success even though **nothing was queued for delivery**. The cache survives disconnects; missing or malformed state is treated as OFF. The tests with a subscribed receiver prove publication, not physical light output.

**Recommended decision:** decide whether best effort is acceptable on this household dashboard. If so, document that `ok` means intent only. If not, distinguish a disconnected bridge from a pending device confirmation and test the no-receiver case. The motion rule also uses *timer idle* as a proxy for lights off; no lux sample means 0 lx, not measured darkness. Those wording errors were corrected.

### 6. Do not mistake a green test or a model number for a physical guarantee

| What sounds established | What the evidence actually establishes |
|---|---|
| “The household draw test shows 220 L becoming 214 L on the phone.” | The test starts with a **220 L reference**, first exposes **218 L** after use during charge, then **214 L** during a bus dropout. It checks a write request, a mapped row and handler JSON, **not** an INSERT or a browser. Separately, the November 29 original-row replay recorded **202.197 L** and the phone displayed **202 L**. The checked-in SQL fixture reconstructs intervening polls; it is not the original export. |
| “Distinct rows prove distinct timestamps.” | The test permits equality after sorting by time. A disposable PostgreSQL probe writing two different quantities in one transaction produced **two rows, one timestamp**: `now()` is the transaction start time. The documentation now says this. Some read tests also accept the same zero fallback as a valid result; the distinctive DHW write/read round-trip is stronger. |
| “220 L to a 40°C outlet means a displayed zero is the instant the outlet reaches 40°C.” | The calibration and the running caps answer different questions. The April raw meter export reproduces **220 L register / 220.09 L integrated**; October **230 / 226.08 L**, with a 343 s heat-status gap. Applying the live relative-drop rule to those draws meets its zero condition **20 s before** April’s first sub-40°C sample and **70 s before** October’s. Conversely, in a synthetic 60 L/h draw at 38°C, thermal caps never armed: after 2 L of draw the balance was **218 L**, not zero. Neither example measures the remaining physical tank contents. |
| “The phone never preselects a person.” | True on first load; false for the next report in the same open page. After a successful mock submission, the person remained selected even though room, sensation and time reset. Unchanged retry after a lost receipt and a same-tab reload preserved the ID, original time and payload. **Decide whether to clear the person after success**, not on retry, to avoid attributing someone else’s report to the previous user. |

**Recommended decision:** keep the 220 L calibration and its warm-inlet caveat. Decide what low-flow cold delivery should mean before changing caps. For consequential promises, put the acceptance assertion at the boundary the household uses: rendered phone state for a hand-back or report; actual SQL read-back for persistence. A passing helper test or `@lat` link cannot substitute for either.

## Other operational limits worth knowing

- **Current versus historical water:** missing live litres means NULL in the API, not necessarily a blank dashboard. The phone can retain a dated point or range with no display expiry. The displayed age applies to the amount; the separate Top temperature query can use a row up to an hour old. During recovery the hub can write a numeric first checkpoint instead of an intermediate NULL. None of these should be described as a new charge.
- **Failure paths:** the tracker bounds eBUS I/O, but the direct Boost/status handlers read to socket EOF without an equivalent application deadline. A silent connection is not the same as the immediate errors the API tests inject. The Boost button does not report an explicit failure to the user. This warrants a failure-state and timeout test, not a live Boost to check it.
- **Evidence that is not deployable:** there is no checked-in hub service unit, browser acceptance suite or full seed-and-run database fixture in this revision. The ignored tests require more than a loopback address: the database must be disposable, seeded and correctly typed. The legacy `CLAUDE.md` also presents a second set of startup rules. Reconcile useful guidance with `AGENTS.md` before retiring it; a wholesale migration was outside this wording review.

## What was checked

- **Executed:** `cargo check --offline --locked`; the regular suite (**110 passed**); all **11** normally ignored tests on a disposable loopback TimescaleDB; three scratch Rust/SQL probes for the intermediate cold row, low-flow cutoff and transaction timestamps. The probes characterize current behavior, not desired test expectations.
- **Exercised in a local browser:** 320 px layout and circuit-temperature visibility; dated water, a range, zero and offline/reload at 360 px; comfort defaults, retry and receipts; the incomplete hand-back reply. Fixtures used the embedded page and local mock endpoints only. An older combined fixture stopped at a removed warning banner; the unaffected comfort scenarios were rerun separately rather than counted as an unmodified pass.
- **Historical cross-check:** recomputed the two calibration endpoints from retained meter exports; compared the November 29 recorded SQL/API replay and deployment results. One screen counted **351** starts; a rerun with a stricter storage-validity rule counted **352**, with the same sole qualifying April endpoint. The heat-circuit cross-check for October and the old spring journal totals were not independently re-created. No exact cold-mains capacity follows from these data.
- **Not performed:** production reads or writes, plant actions, physical lamp checks, account/credential operations, or a new adaptive start. No runtime code, configuration values or tests were changed. Small editorial fixes are in the working tree; the recommendations above are **not** deployed fixes.
