# Execution Reconciliation

Execution reconciliation aligns the venue's order and position state with the system's event-sourced state.

- [Startup reconciliation](reconciliation_startup.md) covers recovery before actors and strategies start.
- [Runtime reconciliation](reconciliation_runtime.md) covers polling, late evidence, and query limits.

Unresolved live command outcomes are one source of state divergence. For how Nautilus classifies
local failures, definitive results, and unknown outcomes, see [Command outcomes](policies.md#command-outcomes).

For the complete node lifecycle, see [Live trading](../live.md). For the available settings and
recommended values, see
[Configure a live trading node](../../how_to/configure_live_trading.md#executionengine-configuration).

## Reconciliation model

Live execution reconciles local state against venue reports. Backtesting controls both order
execution and the resulting state, so it does not need venue reconciliation.

Two scenarios:

- **Cached state exists**: report data generates missing events to align the state.
- **No cached state**: all orders and positions at the venue are generated from scratch.

:::info[Position reports at startup]
**The node blocks startup if the local position differs from an explicit position report
by more than the reconciliation tolerances.**

Authoritative position reports:

- An explicit open report, including quantity and direction.
- An explicit flat report.

Not evidence of a flat position:

- A missing report.
- A null quantity.
- A venue that does not publish positions.

The fill window does not decide whether the report is authoritative. See
[Missing position reports](reconciliation_runtime.md#missing-position-reports) for the runtime rule.

By default, `generate_missing_orders` is enabled. The manager generates the
orders and fills needed to align local state to the report. Disabling generation
does not allow an unresolved report through startup.

This guarantee covers reports included by the position-report and instrument
filters, with reconciliation enabled. Unresolved reports prevent actors and strategies from starting.
:::

:::tip
Persist all execution events to the cache database. This reduces reliance on venue history
and gives reconciliation the retained order and position state needed to interpret short history windows.
:::

### Component responsibilities

Live trading and backtesting use the same engine to apply order events.

```text
Streamed order and fill reports
          |
          v
   ExecutionManager     Tracks live reconciliation state
          |
          v
   ReportReconciler     Turns reports into order events
          |
          v
   ExecutionEngine <--- SimulatedExchange (backtest events)
          |
          v
   Order and position updates
```

- `LiveNode` owns the `ExecutionManager` and schedules report requests.
- `ExecutionManager` compares reports with the cache, registers external orders, and tracks activity,
  retries, and fill identities. It also tracks
  [fills missing from orders pending cancellation](reconciliation_startup.md#orders-pending-cancellation).
- `ReportReconciler` turns streamed reports into events. It applies reported trades before inferring
  any remaining quantity.
- `ExecutionEngine` routes commands and report requests to clients, validates events, updates the cache,
  and publishes the results. The kernel owns the engine and cache.

### Report and event dispatch

Ordinary live order events and backtest events go to the same engine without passing through `ReportReconciler`.
While startup records remain, the manager passes streamed reports and reconciliation fills directly to
`ReportReconciler`, which borrows the records for that dispatch.

```mermaid
flowchart TD
    Client[ExecutionClient] -->|Reports and order events| Node[LiveNode]
    Node -->|Startup, streaming, and polling| Manager[ExecutionManager]
    Manager -->|Default dispatch| Bus[Message bus]
    Bus -->|Order events| Engine[ExecutionEngine]
    Bus -->|Reports| Reports[ReportReconciler]
    Manager -->|Reconciliation events and reports with startup records| Reports
    Manager -->|Historical fill projections| Engine
    Reports -->|Order events| Engine
    Exchange[SimulatedExchange] -->|Backtest events| Engine
    Engine -->|Order and position updates| Cache[Cache]
```

The live client facade shares one adapter instance between the node and engine. Pending report requests can
keep client borrows while the event loop handles other work. Instrument updates are deferred until those
borrows are released, then flushed on request completion or cancellation.

Within `nautilus-live`, the source modules divide these responsibilities as follows:

| Module                        | Responsibility                                                           |
| ----------------------------- | ------------------------------------------------------------------------ |
| `node/mod.rs`                 | Node lifecycle, event loop, and event dispatch.                          |
| `node/reconciliation.rs`      | Recurring report tasks, deadlines, cancellation, and result handling.    |
| `execution/manager.rs`        | Reconciliation state, decisions, and individual reconciliation checks.   |
| `execution/reconciliation.rs` | Shared types, state-independent decisions, and targeted report requests. |

`ExecutionManager` and `ReportReconciler` share the event generation and pricing functions in
`nautilus_execution::reconciliation`.

Reconciliation follows different paths at startup and during continuous checks:

- **Startup**: the manager publishes raw reports, applies order and fill events, verifies historical
  fill application, and then evaluates positions against the updated cache.
- **Continuous position checks**: the node coordinates authoritative fill queries and dispatch before asking
  the manager to generate synthetic events. Activity revisions detect local changes during requests or
  callbacks. Applying authoritative fills defers synthetic reconciliation until a fresh position report.

A fill that fails preparation or that the engine does not apply also defers synthetic reconciliation. This
deferral lasts only until `position_check_threshold_ms` has passed since its first failure. Later checks skip
that fill and reconcile the position synthetically. Each check stops at the first such fill for an instrument
and account, so each refused fill delays the fallback by at least one check. If a skipped fill later applies
through another path (such as the execution stream), it can add to the synthetic correction. The next position
check reconciles the difference.

Without the `node` feature, use the same `ExecutionManager` for startup and subsequent updates.
Direct engine calls and the default message bus handlers bypass the manager's startup records.
This can count a fill twice when a cancellation arrives.

- At startup, call `try_reconcile_execution_mass_status` and stop startup if it returns an error.
  `reconcile_execution_mass_status` logs an origin conflict and returns an empty result.
- Pass streamed reports to `reconcile_execution_report`.
- Pass order events, including those from polling, to `process_order_event`.

The manager can poll clients directly. Standalone position polling returns synthetic discrepancy events.
The node adds the authoritative-fill recovery sequence.

### Execution-client origins

An **execution-client origin** is a write-once binding between an order and the client responsible for its execution.

An origin is recorded:

- From an explicit client on submission, or from the final client selected after routing and venue
  validation and before transport.
- When non-synthetic external orders are materialized during startup reconciliation, from the
  reporting mass-status client.
- When external orders are materialized from runtime venue reports and the report's account
  matches exactly one registered client that handles the instrument venue.

An origin may be absent for:

- Cache data written before resolved origins were persisted.
- Orders restored after an origin write failed or the process exited before it committed.
- External orders whose runtime report does not identify exactly one registered client by account and instrument venue.
- Synthetic reconciliation orders.

The built-in cache backends attempt to enqueue a resolved origin for persistence before transport.
Enqueue failures are logged without blocking transport. These writes are asynchronous, so enqueue order
does not guarantee that the origin is durable before the order reaches the client.

At startup, the node compares each client's order and fill reports with cached origins. It looks up
cached orders by the client order ID and venue order ID in each report.
The node validates origins before applying reconciliation filters or skipping pending-cancel reports
for other accounts. A venue order ID collision across accounts can stop startup.

- **Missing origin**: logs an aggregated warning and stays compatible with existing cache data.
- **Conflicting origin**: stops node startup before applying the client's mass status. The error gives
  the conflict count, the reporting client ID, and sample client order IDs with their cached client IDs.

Check cached order ownership and execution client configuration before you restart. If you renamed
an execution client, restore the cached client ID shown after `->` in the error.

See the origin rows in [Startup scenarios](reconciliation_startup.md#startup-scenarios).

This is separate from [external order claims](#external-order-creation), which attribute
venue-sourced orders to a *strategy*. The execution-client origin records which *client* an order belongs to.

### Reconciliation reports

Live adapters can send five `ExecutionReport` variants. The `MassStatus` variant carries a batch of
reports in an `ExecutionMassStatus`. The table shows how reconciliation normally handles missing orders.
Explicitly bounded history can instead use
[order-only fill projection](#order-only-fill-projection).

| Report                 | Purpose                  | Missing-order action                                 |
| ---------------------- | ------------------------ | ---------------------------------------------------- |
| `OrderStatusReport`    | Order state update.      | Creates an order and infers any reported fill.       |
| `FillReport`           | Standalone fill.         | Creates a market order, then applies fill metadata.  |
| `OrderWithFills`       | Order state plus fills.  | Creates an order, applies fills, and infers residue. |
| `PositionStatusReport` | Venue position snapshot. | Logs the report. Positions stay fill-derived.        |
| `ExecutionMassStatus`  | Batch of venue reports.  | Pairs orders and fills, then handles unpaired fills. |

When a `FillReport` has no cached order, the execution engine creates a market order tagged `FILL_REPORT`.
Each distinct trade can increase its quantity, including after an earlier fill closes the order.
Status reports do not generate inferred fills for these orders or cap their quantity against later distinct trades.
Replaying an unchanged fill leaves order and position totals unchanged.
Orders without this marker retain their existing overfill checks.
Older versions that reject additional fills on filled orders cannot replay these order histories.

Clients that require authoritative fills, such as OKX, do not infer executions from order status.
Missing fills and dependent status transitions wait for venue fill reports or private fill events.
An uncached runtime order status creates and accepts the order while its executions remain pending.

#### When to use each variant

Adapters choose the variant that matches the venue event:

- Use `OrderStatusReport` for order lifecycle updates when fill details arrive on a separate stream.
- Use `FillReport` for a venue-initiated closure that has a fill but no user-level order.
  Hyperliquid liquidations follow this pattern.
- Use `OrderWithFills` when one venue event contains both an order status and its fills. Binance
  Futures uses this for exchange-generated ADL, liquidation, and settlement orders.

Streamed `OrderWithFills` reports can infer fill voids from a lower cumulative filled quantity only
when their status is `VOIDED`. Use mass status for authoritative snapshot corrections.

### Snapshot freshness and fill corrections

A snapshot must not undo a fill that occurs after the state it describes. Receiving a snapshot after a stream
event does not make the snapshot newer: REST requests and stream delivery can overlap during recovery. For
example, a request can observe zero filled quantity. A stream can then deliver a fill of five units, and the
older response can arrive last. Interpreting that response as a correction would wrongly void the five units.

Snapshot corrections require a distinction between:

- **A snapshot that predates a fill**: its lower filled quantity does not establish that the fill was voided.
- **A snapshot that covers the fill and reports a reduction**: the reduction can represent a
  genuine correction, derived from retained fill history.
- **An explicit venue fill-void event**: process it under the
  [OrderFillVoided contract](../events/order_fill_voided.md), including its identity, quantity,
  and ordering checks. It does not depend on inferring a correction from a snapshot total.

Timestamp meaning matters when establishing coverage:

- The Derive adapter reports an order-update timestamp.
- Betfair's `matchedDate` describes the last match, not the time of a snapshot or correction.

Response arrival time, equal timestamps, or timestamps from different clocks do not by themselves
prove that a snapshot includes a fill.

Rejecting a genuine correction as stale can leave local filled quantity and exposure overstated
until later reconciliation resolves the discrepancy. Conversely, a stale snapshot carrying a
misleadingly newer timestamp can still cause a false void if freshness checks trust that timestamp.

The execution engine applies mass-status filled-quantity decreases to retained fills even when the
snapshot contains no companion trades.

**Overlapping fill activity**: collection starts at `ExecutionMassStatus.ts_init`. The engine automatically
skips an order snapshot when a cached fill or fill void has a local initialization timestamp at or after that
boundary. This skips all changes from that order report, including status, quantity, and price updates.

The engine still publishes the raw report and processes companion trades through normal
deduplication. It does not queue the skipped snapshot. A later snapshot can apply a genuine
correction once collection starts after the cached fill activity. The skip requires no
configuration and does not suppress explicit fill-void events.

This protection applies to runtime mass-status handling in `ExecutionEngine`. Startup reconciliation
uses `ExecutionManager`, which does not apply this timestamp boundary.

For runtime protection, adapters must capture the mass-status timestamp before collecting reports, using the
same local clock as fill events. This boundary protects against overlapping local activity. It cannot detect
venue state that is already stale when collection starts.

### Order-only fill projection

During startup reconciliation, a bounded historical fill normally updates only order state when its
instrument has no in-scope explicit position report. Omission is not a flat report. Explicit closing fills
can reduce a retained position under the [retained closing recovery](reconciliation_startup.md#retained-closing-recovery) rules.

An explicit position report, open or flat, is the quantity target. Reconciliation applies the available fills,
generates the difference when configured, or leaves the position unresolved.

This projection applies only to reconciliation recovery. Raw reports stay available. Setting
`filter_position_reports` makes bounded historical fills order-only, even when the mass status contains
position reports. See [Bounded history safety](reconciliation_startup.md#bounded-history-safety) for the undeclared-window exception
and retained-fill rules.

### External order creation

When a report references an order that is absent from the cache, the engine creates an **external
order**. This covers venue-initiated ADL, liquidation, or settlement, orders placed by another
process, and orders not yet observed locally.

**Missing limit prices.** When creating an external limit order from a report that omits the price,
reconciliation sets the limit price to `0` and adds the `RECONCILIATION_PRICE_UNKNOWN` tag if all three conditions hold.

- The reported status is canceled, rejected, or expired.
- The reported filled quantity is zero.
- No accompanying fill has a nonzero quantity.

Later reconciliation reports leave the tagged placeholder in place. While the tag is present,
the order skips slippage calculations, and reconciliation excludes the placeholder from inferred
fill prices. Reconciliation also excludes a reported limit price of zero because it may echo the
cached placeholder. A reported average fill price, including zero, remains valid fill evidence.

If the order is already cached, a report that omits the price leaves the cached limit price in place.

The naming distinguishes configuration intent from live ownership state:

- `external_order_instrument_ids` is the serializable strategy configuration intent. It names the
  instruments whose external orders should be assigned to the strategy when it is registered.
- An **external order claim** is an active cache entry that maps one `InstrumentId` to one `StrategyId`.
  The code uses `external_order_claims` for the collection of these live entries.

Live strategy registration materializes the configured instrument IDs with `register_external_order_claims`.
This operation is additive and strict. It rejects a repeated instrument or any instrument that already has a
claim, including a claim for the same strategy.

The strategy method `set_external_order_instrument_ids(...)` delegates to the cache operation
`set_external_order_claims`. This operation treats its input as the strategy's complete desired active set. It
can keep or release that strategy's existing claims and acquire unclaimed instruments, but it cannot take a
claim from another strategy.

Validation covers the complete input before changing the cache, so a conflict leaves each existing claim unchanged.

The `ExecutionManager` and `ExecutionEngine` read the same canonical claim map from the cache when
they process external reports. They assign an external order to:

- The strategy identified by the active claim for the report's instrument.
- The `EXTERNAL` strategy as a default fallback.

An active-claim update is thus visible to both components without a coordination message. The claim present
when an external order is created determines the assignment. Existing cached orders keep their assigned
`StrategyId`. Changing a claim does not reassign them.

To transfer an instrument between strategies, the current owner must release it before the new owner claims
it. The handoff across strategies is not atomic. A report processed between the release and acquisition has no
active claim and is assigned to `EXTERNAL`.

Cache resets preserve active claims so registered routing stays configured, while retiring a strategy clears its claims.

The external order uses the report's `client_order_id` when present and otherwise derives one from
the `venue_order_id`. The engine adds the order to the cache, registers its venue order ID, and
emits the applicable `OrderAccepted`, `OrderFilled`, `OrderCanceled`, or `OrderExpired` events.
Positions then update through the normal event pipeline.

See [Claiming external orders](../strategies.md#claiming-external-orders) for strategy configuration
and runtime updates.

### Reducing external positions

A strategy can use reduce-only fills to reduce inherited `EXTERNAL` inventory under NETTING.

#### Position selection

Existing cached position links stay authoritative. Without a cached link, a reduce-only fill uses the
strategy's own open position when available. If that position is absent or closed, the engine looks for
positions that meet all of these conditions:

- Belong to `EXTERNAL` and use NETTING.
- Are open on the opposite side of the fill.
- Match the fill's instrument and account.

The engine selects a fallback only when **exactly one** position matches. The fill quantity must
not exceed that position's quantity, though the order's remaining quantity can be larger.
If no safe fallback exists, an otherwise valid fill updates the order but neither opens nor updates a position.

#### Ownership and events

After a successful reduction, the engine links the order to the external position so subsequent fills use the
same target. The position keeps `EXTERNAL` ownership:

- `OrderFilled` keeps the reducing strategy's ID and identifies the external position.
- `PositionChanged` and `PositionClosed` use the `EXTERNAL` strategy's event topic.

#### Linked reduction checks

When applying position economics, each linked reduction must match the external position's account
and reduce its open quantity without flipping or reopening it. If a fill violates these checks,
the engine rejects it **before changing the order or position**.

[Order-only fill projection](#order-only-fill-projection) bypasses these reduction checks because
it repairs order history without changing the position.

## Reconciliation configuration

Unless `reconciliation` is set to false, the live node runs startup reconciliation for each execution client.
The `reconciliation_lookback_mins` parameter controls how far back it requests history through the execution
engine. Startup enablement and polling intervals belong to the node's `LiveExecutionEngineConfig`. The manager
receives the thresholds, retry limits, filters, and lookbacks used to make reconciliation decisions.

:::tip
Leave `reconciliation_lookback_mins` unset to use the adapter's documented default. Many adapters
request the maximum execution history the venue provides, while others use a bounded default to
match venue retention and request limits. See the integration guide for the selected venue.
:::

:::warning
A bounded history window can begin after the fill that opened a position. Some venues also filter
or drop older execution data. That does not change the position-report rule above: an explicit
report is still the quantity target.
:::

For all live trading options, see the `LiveExecutionEngineConfig`
[API reference](/docs/python-api-latest/config.html#nautilus_trader.config.LiveExecutionEngineConfig).

### Order ownership and tags

Each strategy can configure `external_order_instrument_ids` as its intent to claim venue-sourced
external orders and materialized reconciliation activity for specific instruments. Live strategy
registration materializes that intent as active claims, which the strategy can replace at runtime.
This lets a strategy resume managing open orders and positions when no cached state exists.

An external order's strategy ID and origin tag depend on its source and on whether a strategy
claims its instrument. Claimed orders and fills use the claiming strategy ID, so the strategy can
continue managing the recovered state.

| Order source                  | Unclaimed                        | Claimed                                 |
| ----------------------------- | -------------------------------- | --------------------------------------- |
| Venue order                   | `EXTERNAL`, tag `VENUE`          | Claiming strategy, no origin tag        |
| Position reconciliation order | `EXTERNAL`, tag `RECONCILIATION` | Claiming strategy, tag `RECONCILIATION` |

:::tip
To detect unclaimed external orders in your strategy, check `order.strategy_id.value == "EXTERNAL"`.
Ownership does not exclude these orders from position tracking or portfolio calculations. Historical
fills still follow the [bounded history safety](reconciliation_startup.md#bounded-history-safety) rules when applicable.
:::

### Instrument availability

Adapters parse reconciliation reports using the instrument, so each instrument a report references must
already be loaded. Adapters do not fetch missing instruments from the venue during reconciliation.

`InstrumentProviderConfig.load_ids` controls which instruments the adapter loads.
The execution manager filters reports by `reconciliation_instrument_ids`. At startup, the node
also passes the list to execution clients. [Lighter](../../integrations/lighter.md#startup-position-checks)
applies it during report collection.

Reports for instruments outside an explicit `load_ids` scope are expected and dropped at debug level. Thus, a
node scoped to one instrument stays quiet about the rest of the venue. An in-scope instrument that does not
resolve means something is wrong, whether it was named in `load_ids` or covered by `load_all=True`. The
outcome depends on what the report describes:

- An open order or position report fails reconciliation, so the system does not start. A live
  position that cannot be priced is never silently dropped.
- A closed or historical record logs a warning instead of aborting startup. When the adapter
  declares a bounded history, the record also marks the report set incomplete, applying the
  [bounded history safety](reconciliation_startup.md#bounded-history-safety) rules. Expiries routinely retire instruments
  that older fills still reference.

## Common reconciliation issues

:::tip
For persistent issues, inspect the venue reports and cached ownership before dropping state or flattening an account.
:::

### Missing trade reports

Some venues filter out older trades. Increase `reconciliation_lookback_mins` or persist all events
locally. Explicitly bounded adapters mark incomplete history so unsupported fills do not change
positions or portfolio economics.

### Position mismatches

External orders that predate the lookback window cause position drift. Increase the window, restore
retained state, or let an authoritative position report reconcile the current quantity. Flatten the
account only as a deliberate operational recovery step.

:::warning[Missing opening fills can block startup]
If startup reconstructs a net position in a linear instrument from fills that omit the opening and
include both an increase and a partial reduction, reconciliation can match the reported quantity
while leaving the average entry price outside tolerance. If the report requires an entry-price
match, [startup validation](reconciliation_startup.md#startup-position-validation) stops the node before actors and strategies start.

Restore retained execution state that includes the opening fills if available. If you are rebuilding
without a cached position and the venue can return the missing fills, increase `reconciliation_lookback_mins`.
:::

### Split NETTING ownership

Multiple strategies can hold cached positions for the same account and instrument, but venues
report a single account-level net position. Prefer one claiming strategy per NETTING
account/instrument pair when resuming external state.

### Duplicate order IDs

Reconciliation deduplicates them and logs warnings. Frequent duplicates may indicate venue data integrity issues.

### Unresolved instruments

A report references an instrument the adapter never loaded. Add it to `load_ids` or set
`load_all=True`. Reports outside an explicit `load_ids` scope are dropped by design and need no action.

### Precision differences

Reconciliation tolerances absorb small quantity and entry-price differences. Large discrepancies
may indicate missing orders.

### Out-of-order reports

Fill reports arriving before order status reports are deferred until order state is available.

Startup reconciliation requests fresh position snapshots. Periodic checks discard results when
local position activity makes an in-flight request stale. When a fresh snapshot completes a
pending EXTERNAL NETTING correction, the fill keeps the original synthetic order ID. If the
position later closes, replaying the snapshot used for the retry can generate another correction
and reopen the position.

## Reconciliation invariants

The reconciliation path preserves these invariants for the reports and positions it processes:

1. **Order state**: authoritative reports recover the exact order status and filled quantity even
   when historical fills apply only to order state.
1. **Explicit position report**: an explicit open or flat report is the quantity target. Reconciliation
   aligns to it, generating orders and fills when configured, or leaves it unresolved.
1. **Missing position report at startup**: an omission leaves the venue quantity unknown.
   Bounded fills update order state only unless they qualify for
   [retained closing recovery](reconciliation_startup.md#retained-closing-recovery), which can
   only reduce existing exposure.
1. **Missing position report at runtime**: an omission means flat only after the responsible
   clients provide [complete coverage](reconciliation_runtime.md#missing-position-reports).
1. **Position quantity**: reconciled positions match authoritative venue reports within the applicable
   quantity tolerance.
1. **Entry price**: reported entry averages match within tolerance before startup proceeds, except averages a
   report marks `OPENING_ONLY`. Synthetic fills use reported or calculated prices. They do not reconstruct
   missing historical PnL.
1. **ID determinism**: synthetic IDs are deterministic for the same inputs. A cached order
   suppresses a replay that generates the same synthetic order ID. The inferred trade ID for a
   position correction can change when reconciliation runs at a different time. See
   [out-of-order reports](#out-of-order-reports) for the stale position snapshot case.

## Related guides

- [Live trading](../live.md) - Node lifecycle, configuration, metrics, and shutdown.
- [Configure a live trading node](../../how_to/configure_live_trading.md) - Node and engine configuration.
- [Adapters](../adapters.md) - Venue connectivity.
- [Execution](index.md) - Command outcomes and execution flow.
- [Execution policies](policies.md) - Command evidence, persistence, and recovery boundaries.

## Section links

### Mass-status history contract

See [Mass-status history contract](reconciliation_startup.md#mass-status-history-contract) in the startup guide.

### Fill reconciliation

See [Fill reconciliation](reconciliation_startup.md#fill-reconciliation) in the startup guide.

### Replayed fills

See [Replayed fills](reconciliation_startup.md#replayed-fills) for replay safeguards during and after startup.

### Startup position validation

See [Startup position validation](reconciliation_startup.md#startup-position-validation) in the startup guide.

### Reported entry averages

See [Reported entry averages](reconciliation_startup.md#reported-entry-averages) in the startup guide.

### Bounded history safety

See [Bounded history safety](reconciliation_startup.md#bounded-history-safety) in the startup guide.

### Retained closing recovery

See [Retained closing recovery](reconciliation_startup.md#retained-closing-recovery) in the startup guide.

### Failure handling

See [Failure handling](reconciliation_startup.md#failure-handling) in the startup guide.

### Runtime checks

See [Runtime checks](reconciliation_runtime.md#runtime-checks) in the runtime guide.

### In-flight checks

See [In-flight checks](reconciliation_runtime.md#in-flight-checks) in the runtime guide.

### Submission recovery

See [Submission recovery](reconciliation_runtime.md#submission-recovery) in the runtime guide.

### Order consistency checks

See [Order consistency checks](reconciliation_runtime.md#order-consistency-checks) in the runtime guide.

### Missing position reports

See [Missing position reports](reconciliation_runtime.md#missing-position-reports) in the runtime guide.
