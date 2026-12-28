# Runtime Reconciliation

The live node uses fresh order, fill, and position evidence to resolve discrepancies with the
cache. See the [reconciliation model](reconciliation.md#reconciliation-model) for shared report semantics.

## Runtime checks

After [startup reconciliation](reconciliation_startup.md), the live node:

- Monitors in-flight orders for delays exceeding a configured threshold.
- Reconciles open orders with the venue at configured intervals.
- Checks position status with the venue at configured intervals.
- Audits internal *own* order books against the venue's public books.

The `reconciliation_startup_delay_secs` parameter adds a further delay *after* startup
reconciliation completes, giving the system time to stabilize. [Runtime scenarios](#runtime-scenarios)
show the outcomes of these checks.

## Reports for an instrument not yet cached

An adapter can publish an instrument and report a fill of it at once, and the live node can take the
report first. The execution engine holds such a report and reconciles it when the instrument is
published:

- It holds fill reports, and order status reports with or without fills. A status report of a cached
  order with no fills applies at once.
- Reports for one instrument apply in the order they arrived. Order events are not held.
- A report waits at most 5 seconds. At that point it applies if the instrument is cached without
  having been published, as after an instrument request, and is dropped with a warning otherwise.
- The engine holds at most 1,000 reports and drops the oldest beyond that.
- Stopping or resetting the engine drops held reports.

Backtests do not hold reports.

## In-flight checks

After exhausting the configured retries, the in-flight checker resolves timed-out orders as follows,
unless the order has never been accepted and submission retention applies:

- `SUBMITTED`: rejects the order with reason `INFLIGHT_TIMEOUT`.
- `PENDING_CANCEL` or `PENDING_UPDATE` under `ResolveLocally`: resolves the order to `CANCELED` with reason
  `INFLIGHT_TIMEOUT`, or closes it as `FILLED` via a reconciliation `OrderUpdated` when `filled_qty` already
  covers the confirmed quantity.
- `PENDING_CANCEL` or `PENDING_UPDATE` under `RetainUnresolved`: rejects the pending command with reason
  `INFLIGHT_TIMEOUT` and restores the order's status from before the command, or the `TRIGGERED` or
  `PARTIALLY_FILLED` status it reached while the command was pending. The order stays open for later
  venue evidence.

For orders that have never been accepted, `SubmissionRecoveryPolicy::RetainUnresolved` requires
retention, as does Polymarket regardless of the configured policy. Retention stops automatic
per-order recovery queries while allowing later venue evidence to resolve the order. See
[Submission recovery](#submission-recovery) for the retention rules.

:::warning[Restored orders rely on later venue evidence]
Under `RetainUnresolved`, no order closes on a timeout alone. If a venue cancel event is lost, or a
fully filled order defers closure for a timed-out upsize whose outcome is lost, the restored order
needs a later event or report to close it (continuous open-order checks via
`open_check_interval_secs` provide that fallback). When periodic open-order checks are enabled,
either mode can obtain that report; open-only checks use a targeted query, subject to the adapter's
report semantics and the configured lookback. Use full-history checks when an adapter supplies
closed orders only through bulk
history. See [Open-only mode](#open-only-mode).
:::

[Terminal reconciliation provenance](policies.md#terminal-reconciliation-provenance) distinguishes
local policy resolutions from venue-reported outcomes.

## Submission recovery

`submission_recovery_policy` defaults to `RetainUnresolved`, which enables:

- Submission identity tracking.
- Exhaustion diagnostics.
- Preservation of the submission's recovery budget until acknowledgement.

Exhausted unacknowledged submissions stay unresolved, with further automatic per-order recovery queries
stopped. Select `ResolveLocally` to close them through the local resolution rules instead. Clients can also
require retention when `ResolveLocally` is selected. Polymarket enables this protection automatically.

The policy also selects how [in-flight checks](#in-flight-checks) resolve a pending cancel or update on an
accepted order.

Retained submissions also affect the [node shutdown result](../live.md#submission-recovery-at-shutdown).
Rust `LiveNode::stop` and `run`, and hosted runs, report unresolved client order IDs after teardown
when submission recovery is incomplete at the `delay_post_stop` boundary. This includes Polymarket
without an explicit opt-in. Exhaustion diagnostics and successful teardown do not establish a venue
outcome or position flatness.

### Exhaustion diagnostic

With tracking enabled, a native `LiveNode` publishes `SubmissionRecoveryExhausted` on
`reconciliation.SubmissionRecoveryExhausted` when an unacknowledged submission reaches an existing
recovery limit. It publishes the diagnostic after processing reconciliation events, once per tracked submission.

The diagnostic carries the original submission identity, recovery source, check count, and event
timestamp. It is not an order event and does not establish a venue outcome.

### Recovery budget

A cancel or modify dispatched before acknowledgement shares the submission's remaining recovery
budget. Duplicate registration and missing-order bookkeeping cannot restart that budget.
Acknowledgement retires it without transferring recovery to an overlapping command.

A command dispatched after acknowledgement starts its own in-flight check at dispatch, even if its pending
event has not arrived. It uses the existing command cleanup rules. For example, a `PARTIALLY_FILLED` order
status report stops a pending cancel's timeout under both policies. That cleanup rule does not apply to
standalone fill reports. It also does not apply to `TRIGGERED` order status reports once a `STOP_LIMIT`,
`TRAILING_STOP_LIMIT`, or `LIMIT_IF_TOUCHED` order is `PENDING_CANCEL`.

Without submission tracking (`ResolveLocally` and no client-required retention), command dispatch
starts a fresh recovery budget, and native fill or `Triggered` events do not retire the pending command's timeout.

### Acknowledgement

A matching `Submitted` report with a venue order ID retires the original submission's recovery. Incoming
reports and bulk or targeted query responses use the same confirmation checks. An applied `OrderUpdated` with
venue identity also confirms the submission. Local updates without venue identity do not.

The registry preserves submission identity across later activity:

- **Confirmed submission**: report-only confirmation is remembered, including for cached orders not
  yet registered for recovery, so duplicate submission registration cannot restart the timeout.
  Missing-order bookkeeping does not register an acknowledged submission again.
- **Exhausted submission**: its identity stays in the registry until venue evidence resolves it. Duplicate
  registration and cancel or modify dispatch cannot restart its automatic recovery.

Later commands do not produce submission-exhaustion diagnostics.

### Registration

- **Live node**: `LiveNode` registers submission identity before dispatch and client-required retention automatically.
- **Direct `ExecutionManager` callers**: use `register_submission` for submissions. `register_inflight`
  only starts command recovery and does not infer submission identity from the cache. Direct manager
  hosts must select `RetainUnresolved` or run `check_open_orders` with their clients before relying on
  client-required retention in inflight checks.

### Recovery limits

The existing limits and coverage checks still apply:

- **In-flight checks**: `inflight_check_retries` counts checks. A limit of `N` permits `N - 1`
  intermediate order queries before exhaustion.
- **Full-history missing-order checks**: use `open_check_missing_retries` and require completed, matching client
  coverage plus a successful targeted query with no order found before reporting exhaustion. Failed
  or deferred targeted queries do not produce that diagnostic.

## Order consistency checks

### Bulk order reports

An open-order check queries all execution clients before running their deferred report processing.
Each client stays busy until that work finishes or its reports are discarded; other report requests to
that client fail as already running.

The timeout starts when the check starts and uses `timeout_reconciliation`
(`timeout_reconciliation_secs` in Python). The node accepts the batch only before the deadline.
A batch ready exactly at the deadline is discarded.

Once the batch is accepted, deferred adapter processing runs synchronously and can cross the collection
deadline.
Discarding a batch or targeted response skips deferred adapter work; it cannot undo state changes an adapter
makes during collection.

### Targeted order and fill queries

Targeted follow-up queries use one timeout budget starting when their task starts. For each order, the node
tries available responsible clients in order and stops at the first matching status. It queries any required
companion fills before starting the next order's status query. Each status query keeps its client busy until
deferred processing or disposal. A companion fill query releases that client before the next order's query.

The node accepts each status or fill response only before the original deadline, then runs deferred processing.
A response ready exactly at the deadline is discarded. The node retains accepted results after a fill
timeout, fill error, or cancellation. A canceled or expired status with unaccounted fills stays deferred
until those fills arrive. Clients requiring authoritative fills defer any status with unaccounted fills.
A timed out or canceled task does not resolve orders as missing. Fatal callback failure
stops further dispatch and discards the retained results.

An order absent from bulk reports keeps its cached status and owner if that client excludes the
instrument from targeted status queries. The miss counts toward neither
`open_check_missing_retries` nor `max_single_order_queries_per_cycle`.

### Report application and shutdown

After the open-order batch or targeted follow-up queries finish, the node dispatches the execution events
already queued before applying the results. Later arrivals are dispatched after the results.
When `delay_post_stop` expires, the node discards any unapplied open-order results. It applies retained
targeted results that include an order report only when it has dispatched the preceding execution events.

### Order status outcomes

The table below applies when cache state differs from venue state. A missing open-order report does not by
itself prove a pending modify or cancel outcome. Thus, these checks leave those states unresolved until
another check can determine the venue state.

:::info[Full-history checks]
Full-history mode (`open_check_open_only=False`) requests both open and closed orders within the
configured lookback. In either mode, the check skips missing orders whose last update predates the
lookback window (60 minutes by default). It warns once and skips the targeted query for those orders.
For eligible orders, the local *Not found* resolutions below require an eligible bulk omission
that reaches the configured `open_check_missing_retries` threshold. Each responsible client must
then complete its targeted lookup successfully without returning a report.
Incomplete query coverage defers resolution. A network error can lose the submission itself. A
negative lookup leaves the venue outcome unknown. The default [open-only
mode](#open-only-mode) leaves a missing order unresolved after a negative targeted query. In full-history mode,
an unacknowledged `SUBMITTED` order also stays unresolved when the policy or its client requires retention.
:::

| Cache status       | Venue status | Resolution   | Rationale                                                               |
| ------------------ | ------------ | ------------ | ----------------------------------------------------------------------- |
| `SUBMITTED`        | *Not found*  | `REJECTED`   | Local rejection after missing reports, subject to submission retention. |
| `ACCEPTED`         | *Not found*  | `REJECTED`   | Local rejection after missing reports. The venue outcome is unknown.    |
| `ACCEPTED`         | `CANCELED`   | `CANCELED`   | Venue canceled the order (user action or venue-initiated).              |
| `ACCEPTED`         | `EXPIRED`    | `EXPIRED`    | Venue reported expiry, for example at the GTD deadline.                 |
| `ACCEPTED`         | `REJECTED`   | `REJECTED`   | Venue rejected after initial acceptance (rare but possible).            |
| `TRIGGERED`        | *Not found*  | *Unresolved* | Logs a warning and leaves the order open. The venue outcome is unknown. |
| `PENDING_UPDATE`   | *Not found*  | *Unresolved* | Modification outcome stays unknown.                                     |
| `PENDING_CANCEL`   | *Not found*  | *Unresolved* | Cancellation outcome stays unknown.                                     |
| `PARTIALLY_FILLED` | `CANCELED`   | `CANCELED`   | Order canceled at venue with fills preserved.                           |
| `PARTIALLY_FILLED` | *Not found*  | `CANCELED`   | Local cancellation after missing reports. Recorded fills remain.        |

### Open-only mode

Venue "open orders" endpoints exclude recently filled or canceled orders, so bulk absence alone cannot
distinguish missing orders from recently closed ones. After `open_check_missing_retries` eligible missing
checks with complete client coverage, the engine issues a targeted `GenerateOrderStatusReport` query.
In-flight statuses and orders registered for in-flight recovery are excluded from missing-order queries.
The in-flight checker handles registered commands. After a timeout restores an order's prior status, it
becomes eligible for missing-order queries. Persisted in-flight orders without a registered command are also
excluded; they still need a returned report, venue event, or full-history reconciliation.

Recent local activity and query recency defer the query. Orders whose last update predates
`open_check_lookback_mins` are skipped. With the default 60-minute window, an order with no update for an
hour remains unqueried through this path.

A returned report reconciles status and fills normally. If the targeted query returns no report or fails,
the engine keeps the order open; it generates no `NOT_FOUND_AT_VENUE` rejection or synthetic cancel from
that result. Adapter report semantics still apply, including any adapter-local status inference.

Sending a missing-order query resets the retry counter, including when collection later times out.
Persistent absence can therefore trigger another query after `open_check_missing_retries` eligible checks.
[Single-order query throttling](#single-order-query-throttling) applies to logical status requests.
An adapter can make several HTTP requests to produce one report.

Some adapters time-filter bulk open-order reports. For example, Bybit filters by the venue's last-update
time. After a local timeout restore, a still-open order can remain absent from bulk reports while targeted
queries repeatedly find it open. Each positive report clears the missing-order counter, but this can repeat
until the cached last update falls outside the lookback window.

### Recent order protection

The engine skips reconciliation for orders whose last event falls within the
`open_check_threshold_ms` window. This prevents false positives from race conditions where the
venue is still processing.

### Targeted query safeguard

Before applying a terminal "not found" resolution, the engine issues a single-order query to the
venue. This catches false negatives from bulk query limitations or timing delays.

### Completed orders

`FILLED` orders that are "not found" at the venue are silently ignored. Venues commonly drop
completed orders from their query results.

## Position checks

See [Replayed fills](reconciliation_startup.md#replayed-fills) for how runtime checks handle fills
that a prior synthetic position correction already covers.

### Report acceptance

Position snapshots and their authoritative fill queries use separate `timeout_reconciliation` deadlines.
Each stage collects all results before accepting them, and accepts only while `now < deadline`. Each
client stays busy until all its retained report processing finishes or its results are discarded.

Accepted stages run deferred processing and pass reports to reconciliation synchronously, even if processing
crosses the deadline. Expiry or cancellation skips deferred processing; it cannot undo state changes
an adapter makes during collection.

During shutdown, the node discards unused position snapshots without running deferred processing, applies accepted
fill stages, and retains ownership of collection workers until they drain.

### Retries

Position checks use separate retry counters per instrument and account. A successful position
match clears the counter, while repeated unresolved discrepancies stop active reconciliation for
that pair until the discrepancy clears.

### Missing position reports

For each instrument and account, the runtime check uses the account's execution clients, falling back
to clients that handle the venue when none match the account. It treats a missing position report as
flat only when it finds responsible clients and all of them complete the bulk request with coverage
for that instrument. Otherwise, it skips reconciliation based on the missing report for that cycle.

`provides_bulk_position_coverage` defaults to `true`. Adapters must return `false` for instruments
whose bulk endpoint can omit open positions.

## Retry coordination

The in-flight loop counts per-order retries against `inflight_check_retries` and mirrors that count into
missing-order tracking. The open-order loop uses `open_check_missing_retries`. In open-only mode, missing-order
queries skip in-flight orders and registered in-flight checks, so they neither consume nor reset the in-flight
budget. Timeout exhaustion clears the tracking before later checks query a restored order.

Full-history checks can query missing in-flight orders. Each loop applies its own limit; neither setting
automatically overrides the other. A returned targeted report reconciles normally and clears missing-order
tracking. If missing-order resolution leaves a pending cancel or update unresolved, it resets the in-flight
count before checking again after the configured threshold.

When `RetainUnresolved` or the registered client requires retention, a tracked submission that has not been
acknowledged keeps its original in-flight budget instead of resetting it. Repeated missing-order checks cannot
postpone exhaustion of that budget. Exhaustion keeps the unresolved submission without a synthetic terminal event.

## Single-order query throttling

The engine uses `max_single_order_queries_per_cycle` to limit single-order queries and defers orders
that exceed the remaining budget. With a positive limit and no other queries planned for the cycle,
it can schedule an order's entire group of responsible clients even if that group exceeds the
limit. This lets those orders make progress, and the engine defers other orders to a later cycle.
`single_order_query_delay_ms` spaces out consecutive queries to avoid rate limits.

Targeted tasks apply the delay between available-client status attempts across all orders in the task.
Unavailable clients consume no delay. A companion fill request follows its matching status without an extra
pacing delay; the next status attempt uses the configured delay and the remaining timeout budget.

## Runtime scenarios

| Scenario                            | Description                                               | System behavior                                                                      |
| ----------------------------------- | --------------------------------------------------------- | ------------------------------------------------------------------------------------ |
| **In-flight submit timeout**        | `SUBMITTED` stays unconfirmed beyond retry exhaustion.    | `ResolveLocally` rejects with `INFLIGHT_TIMEOUT`.                                    |
| **In-flight cancel/update timeout** | `PENDING_CANCEL` or `PENDING_UPDATE` exceeds the retries. | `ResolveLocally` cancels with `INFLIGHT_TIMEOUT` (or closes as `FILLED` if covered). |
| **Open orders check discrepancy**   | Periodic poll detects a venue state change.               | Confirms status and applies transitions.                                             |
| **Position check discrepancy**      | Periodic poll detects a position mismatch.                | Generates reconciliation events when eligible.                                       |
| **Commission construction failure** | A required fill commission cannot be represented.         | Defers the affected work to a later cycle.                                           |
| **Own books audit mismatch**        | Own order books diverge from venue public books.          | Audits and logs inconsistencies.                                                     |

The in-flight timeout rows do not apply to an unacknowledged order when the policy or its client requires
submission retention. That order stays unresolved. Under `RetainUnresolved`, a cancel or update timeout on
an accepted order rejects the pending command and keeps the order open. See [In-flight checks](#in-flight-checks).
