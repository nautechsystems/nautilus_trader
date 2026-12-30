# Startup Reconciliation

The live node reconciles retained state with venue reports before it starts actors and strategies.
It recovers orders and fills first, then checks included position reports. An unresolved included
position report blocks startup.

See the [reconciliation model](reconciliation.md#reconciliation-model) for shared report semantics
and [runtime reconciliation](reconciliation_runtime.md) for the checks that run after startup.

## Mass-status reconciliation

All adapter execution clients follow the same reconciliation procedure, calling three methods
to produce an execution mass status:

- `generate_order_status_reports`
- `generate_fill_reports`
- `generate_position_status_reports`

```mermaid
flowchart TD
    Start[Startup Reconciliation] --> Fetch[Fetch venue reports<br/>orders, fills, positions]
    Fetch --> Dedup[Deduplicate reports<br/>log warnings for duplicates]
    Dedup --> Orders[Order Reconciliation<br/>align order states, generate missing events]
    Orders --> Fills[Fill Reconciliation<br/>verify fills, generate missing OrderFilled events]
    Fills --> Pos[Position Reconciliation<br/>compare net positions per instrument]
    Pos --> Match{Positions<br/>match venue?}
    Match -->|Yes| Done[Reconciliation complete<br/>system ready for trading]
    Match -->|No| Gen[Generate missing orders<br/>Claiming strategy or EXTERNAL<br/>Tag RECONCILIATION]
    Gen --> Recovered{In-scope reports match<br/>within tolerances?}
    Recovered -->|Yes| Done
    Recovered -->|No| Abort[Startup fails<br/>actors and strategies do not start]
```

These reports represent external reality. The procedure processes them in the order shown so each
position check builds on reconciled order and fill state.

## Mass-status history contract

An `ExecutionMassStatus` can declare the provenance of its historical reports:

- `lookback_start=None` means that the adapter has not declared an explicit lower time bound.
- `lookback_start=Some(timestamp)` means that historical order and fill reports exclude venue
  activity before that timestamp.
- `reports_complete=true` means that each order, fill, and position source needed to interpret the bounded
  history completed and all required records were mapped successfully.

An adapter can still return authoritative active orders and position reports when a historical
source fails. It marks the mass status incomplete to record the missing history. Incompleteness
does not prevent recovery from an explicit position report.

**Older Feather and Parquet files**: Mass statuses written before these columns were added decode with
`lookback_start=None` and `reports_complete=false`. Startup reconciliation treats their window as undeclared, so
historical fills can still [update positions without a position report](#bounded-history-safety).

## Report deduplication

- Deduplicates order reports within the batch and logs warnings.
- Logs duplicate trade IDs as warnings for investigation.
- Counts a position report once in startup validation and continuous position checks when it matches an
  earlier report apart from `report_id` and `ts_init`. Logs a warning for each duplicate. Reports that differ
  in any other field, including `ts_last`, count separately.

## Order reconciliation

- Generates and applies events to move orders from cached state to current state.
- Generates external order events for unrecognized client order IDs or reports missing a client order ID.

## Fill reconciliation

- Infers `OrderFilled` events for missing trade reports unless the client requires authoritative fills.
- Verifies fill report data consistency with tolerance-based price and commission comparisons.
- Drops a fill group that has neither an order report nor a cached order. Logs one aggregated warning per mass
  status for the dropped groups. A group whose fills carry a `venue_position_id` is handled separately. The
  engine builds a filled order from it when `generate_missing_orders` is enabled, and skips it otherwise.

## Event ordering

Startup reconciliation applies the order and fill events it generates in time order:

- Fills apply in order of their event time: the venue execution time from `FillReport.ts_event`,
  or the report's `ts_last` for an inferred fill.
- Each venue order's other events, such as its acceptance, apply no later than the earliest fill that follows
  them for that venue order. Reported acceptance can follow an order's own fills if the venue reports a last
  update time or the adapter uses local time. The order is still accepted before its fills apply.
- Events of different venue orders keep their own times, including a replaced order that shares
  its client order ID with the order that replaced it.

Ordering changes only when events apply. Each event keeps its reported timestamp.

## Position reconciliation

- Matches the net position per account and instrument against venue position reports using
  the account's quantity tolerance.
- Generates external order events when order reconciliation leaves a position that differs from the venue.
- When `generate_missing_orders` is enabled (default: True), generates orders tagged
  `RECONCILIATION` to align discrepancies. The orders belong to the claiming strategy for the
  instrument, or to `EXTERNAL` if there is no active claim.
- Logs a warning when NETTING ownership is split across multiple strategies for the same account
  and instrument, since venue position reports are account-level net positions.

### Synthetic orders

Reconciliation generates synthetic MARKET order reports and fills with a known price:

- Opening from flat uses the reported `avg_px_open`.
- Increasing an existing position uses a calculated price targeting the reported entry average. For
  a non-premium inverse instrument with a comparable reported average, reconciliation warns and skips
  the fill if pricing it within the instrument's bounds leaves the average outside tolerance. It also
  skips the increase when cached legs oppose each other or the required quantity rounds at the
  instrument's size precision.
- Reducing an existing position uses the reported entry average, falling back to the cached average
  when the report omits it. A reduction does not change the remaining position's entry average.
- Closing to flat uses the cached entry average.
- Reversing direction closes the cached position, then opens the reported position at its entry average.

A report that marks its average changes some of these prices. See [reported entry averages](#reported-entry-averages).

The engine skips quantity differences that round to zero at instrument size precision. Startup
validation still checks the remaining difference against the account's quantity tolerance.

### Replayed fills

Reconciliation can open, adjust, or close a position from a venue position report. A late execution can
already be included in that report.

Reconciliation fills that predate a cached synthetic correction **update the order only**, within the
scope below. This avoids duplicate exposure or reopening a reconciled closure, including after startup.
Ordinary private fills and price restatement events retain normal position handling.

Coverage for the same instrument and account:

| Fill source                              | NETTING scope  | HEDGING scope        |
| ---------------------------------------- | -------------- | -------------------- |
| Runtime standalone report                | All strategies | All strategies       |
| Bundled or inferred from an order report | All strategies | Routed position only |

Continuous position checks also keep earlier fill reports off cached positions already covered by
synthetic corrections for the same instrument and account.

**Known gaps**:

- **Reconciliation window**: the synthetic correction fill carries the reconciliation time rather than the report
  time. Thus, a real fill that lands between the position report query and reconciliation also stays off the
  position. Continuous position checks align it only when they run with `generate_missing_orders` enabled.
- **Position cycles**: reopening a NETTING position archives the prior cycle; this check does not read
  archived snapshots. Closed-position purging also removes its correction history. Late reconciliation
  fills can then apply to a new cycle. Recover missing executions before reopening or purging the position.
- **Correction order purge**: the protection needs the synthetic correction order in the cache. When
  closed-order purging is enabled, a `purge_closed_orders_buffer_mins` shorter than the venue's
  replay delay can remove it first.
- **Inferred timestamps**: inferred fills use the order report's last-update time. If the venue supplies
  creation time instead of execution time, a fill executed after the snapshot can appear older and stay off
  the position. Position checks with `generate_missing_orders` enabled can correct the difference.

**Order-only effects** (see [order-only fill projection](reconciliation.md#order-only-fill-projection)):

- **NETTING** fills already included in a position snapshot carry no `position_id`. Event store replay
  applies each fill to the order only. Voiding it leaves the position correction in place.
- **NETTING** fills projected from bounded history without a covering snapshot can retain a
  `position_id`. Event store replay can open or increase a position. If the position lacks the trade,
  the engine rejects the void and the fill remains on the order.
- **HEDGING** fills keep the position ID so contingent orders can recover their parent position.
  Event store restore can count these fills again, and a void can fail if the position lacks the trade.
- **Locked balance**: an open order that the fill closes keeps its locked balance until the next
  order event for that instrument and account.
- **Position checks**: if the reconciled position closes before a continuous position check aligns it, later
  checks stop at the fill. They wait until `position_check_threshold_ms` has passed since it first failed to
  apply, then align the position synthetically.

#### Orders pending cancellation

At startup, a synthetic NETTING correction can include a fill missing from an order pending cancellation.
A synthetic opening can have an earlier timestamp than the trade. Even when the trade predates the
correction, inferring the fill at the time of a later cancellation can count it twice.

The manager records the missing quantity only when all of these conditions hold.

- The position contains the applied correction for the same account and instrument.
- For an OTO parent, the same strategy owns the parent and the corrected position.
- The `PENDING_CANCEL` report matches a cached, non-hedging order that has not closed. Its filled
  quantity exceeds the quantity the order records for trades executed through the report's `ts_last`.
  Orders reconstructed from fill reports do not qualify.
- The instrument has one distinct position report. Neither report specifies a `venue_position_id`.
- The order report's `ts_last` is at or before the position report's `ts_last`. Both timestamps
  must use the same time base for this comparison to be reliable.

The manager uses this record when later reports confirm the fills.

- A reported trade keeps its `ts_event`. It reduces the recorded quantity only if reconciliation
  applies the matching trade and its `ts_event` is at or before the `PENDING_CANCEL` report's `ts_last`.
- A streamed status can confirm the quantity even after a streamed cancellation. A polled partial or
  full fill can also confirm it. A fill inferred for the recorded quantity uses the `PENDING_CANCEL`
  report's `ts_last`.
- For a closed order, a `PARTIALLY_FILLED` or `FILLED` report can confirm a recorded quantity only
  if it accounts for the full difference and completes the order. Otherwise, reconciliation waits
  for trades so polling can recover later fills.
- For a polled confirmation, the execution client calculates commission for each inferred fill.
  The order records both portions. Only the incremental portion affects the position and portfolio.
- [Polled cancellations and expirations](reconciliation_runtime.md#targeted-order-and-fill-queries)
  wait for missing trades. Clients that require authoritative fills always wait for trades.
- The manager keeps any remainder until reconciliation accounts for it or the node restarts.
- For an OTO parent, the fill records the correction's event ID. The order manager uses it to find
  the remaining NETTING exposure when sizing reduce-only children. On restart, the order emulator
  checks that the open position still contains that correction before reactivating the child.

For example, the startup correction includes one unit at 99. A cancellation confirms two units at
an average of 99.50. Reconciliation records two fills on the order, each with its own trade and event IDs.
The first unit at 99 affects only the order. The second unit at 100 also updates the portfolio and position.
Receiving the cancellation again leaves exposure at two units.

The record covers only the quantity in the `PENDING_CANCEL` report. The position report can also
include a trade that occurred between the two reports. If only a later order status reveals that
trade, reconciliation can count it twice. A subsequent position check can correct the difference.

Two cases can still count the historical quantity twice. A subsequent position check can detect the excess.

- If different strategies own the OTO parent and the corrected position, splitting the fill across
  those positions could leave a reduce-only child too small. The manager leaves the parent on the
  standard reconciliation path.
- If [overfills](index.md#system-behavior) are enabled and the historical quantity alone would close
  the order, reconciliation infers a single fill for the full difference. The engine could not apply
  a second fill to the closed order.

### Startup position validation

After applying startup reports, the live node checks each **in-scope explicit position report,
including flat reports,** against the cache. An unresolved position stops startup **before actor or
strategy `on_start`**. The error identifies the account, instrument, venue quantity, and recovery failure.

| Position case                              | Cache identity          | Quantity requirement     |
| ------------------------------------------ | ----------------------- | ------------------------ |
| HEDGING with venue position IDs            | Exact venue position ID | Exact quantity           |
| NETTING with or without venue position IDs | Account and instrument  | Within account tolerance |
| Net reports without position IDs           | Account and instrument  | Within account tolerance |

When the venue reports both long and short positions, both side totals must also match. Equal net quantities
alone are insufficient. A residual difference outside the account tolerance stays unresolved even if it rounds
to zero at the instrument size precision. Differences within the tolerance stay acceptable, including tiny
residuals around zero.

For an open position with a reported `avg_px_open`, startup also checks the entry average using the
fill-adjustment relative tolerance of 0.01%. Average entry prices can fall between instrument price ticks. The
comparison does not round them to instrument price precision.

NETTING reports use quantity-weighted entry averages for each reported side. For non-premium inverse
instruments, the average uses a harmonic mean. If a side spans several reports, all contributing
reports must supply an average to establish that side's price target. A
report can skip this check or widen its tolerance, as described in [reported entry averages](#reported-entry-averages).

Matching quantity alone does not resolve a reported entry-price mismatch. When quantities already match,
position reconciliation does not generate a correction solely to change the entry average. The remaining price
mismatch fails startup. When it corrects quantity, startup still fails if the resulting average stays outside
tolerance. Synthetic recovery does not establish historical realized PnL.

### Reported entry averages

Two `PositionStatusReport` fields tell reconciliation how to read `avg_px_open`. Their defaults
keep the behavior described above.

- `avg_px_open_reconciliation`: `MATCH` (default) compares the average with the cached entry average and
  prices synthetic fills from it. `OPENING_ONLY` marks an average computed by a different method, such as the
  remaining FIFO lots. This average can differ from the cached entry average once a position has been reduced.
- `avg_px_open_precision`: the decimal places the venue kept when it rounds or truncates the
  average. When unset, comparisons add no allowance.

| Use of the average                | `OPENING_ONLY`                                         | `avg_px_open_precision` set                                              |
| --------------------------------- | ------------------------------------------------------ | ------------------------------------------------------------------------ |
| Startup entry-price check         | Skipped for the side. Quantity checks still apply.     | Passes within 0.01% plus one unit at the coarsest precision on the side. |
| Fill adjustment match             | Quantity only, so a price difference keeps real fills. | Uses the same price allowance. Quantity must still match exactly.        |
| Opening from flat or reversing    | Uses the reported average.                             | Uses the reported average.                                               |
| Increasing or reducing a position | Uses the cached average.                               | Uses the cached average when it already matches the report.              |

For `OPENING_ONLY`, opening from flat includes the synthetic opening fill that
[fill adjustment](#fill-adjustment) adds before a partial window. A precision-marked report prices that fill
at the window fills' average if two conditions hold. The window position must have the same side as the
report, and its average must already match the report. If either condition fails, the fill uses the default price.

One `OPENING_ONLY` report makes its whole side incomparable, because the side's weighted average
would mix methods. Pricing a change to an existing position at the cached average keeps its entry
average and books no synthetic trading PnL on a reduction. When no cached average exists, synthetic
fills fall back to the reported average.

### Recovery prerequisites and filters

Creating a position in an empty cache from a report without order or fill history requires
`avg_px_open`. The engine does not invent an entry price.

- **Missing-order generation**: disabling `generate_missing_orders` does not bypass startup validation.
- **Report scope**: position-report and instrument filters still apply. Excluded reports are not checked.
- **Reconciliation disabled**: disabling reconciliation skips the check entirely.

## Fill adjustment

The engine can analyze zero-crossings, remove closed lifecycles, and generate a synthetic fill when
the reported fills do not explain the current venue position.

The following conditions govern fill adjustment:

- A declared `lookback_start` does not skip the adjustment.
- Without a reported `avg_px_open`, the engine preserves the original orders and fills instead of
  inventing a price for synthetic fill adjustment.
- For non-premium inverse instruments with a comparable reported average, a synthetic opening or
  lifecycle replacement must use a quantity representable at the instrument's size precision and
  reach the reported average within tolerance after price bounding. Otherwise, the engine keeps the
  original orders and fills.
- When an inverse position closes to flat and reopens at the same timestamp, the engine keeps the
  original fills so the reopening stays in the replay.
- Before replacing the current lifecycle with a synthetic fill, the engine checks whether the full history
  replays to the reported position in startup order. If it does and every reported fill price is positive,
  the engine keeps the original orders and fills. This covers a position that flips without closing to flat,
  and one that closes to flat and reopens at the same timestamp.
- Setting `filter_position_reports` skips fill adjustment for both declared and undeclared windows.

Fill adjustment uses these terms:

- **Zero-crossing**: position quantity crosses through zero (FLAT), marking a lifecycle boundary.
- **Lifecycle**: a sequence of fills between zero-crossings representing one open-close cycle.
- **Synthetic fill**: a calculated fill report representing missing activity, priced to achieve the
  correct average position.
- **Tolerance**: fill adjustment uses a relative entry-price tolerance of 0.0001 (0.01%) to absorb
  minor calculation differences. Startup validation uses the same price tolerance and the account's
  separate quantity tolerance. A report that sets `avg_px_open_precision` adds one unit at that
  precision to the price tolerance.

When `generate_missing_orders` is disabled, the engine still processes raw venue order reports. It filters
completed lifecycles when the current lifecycle explains the venue position. But it does not add or replace
synthetic reports to align a fill window with the venue position. It also does not materialize an order for a
fill group that has no order report.

**Matching limits**: Fill adjustment nets every reported fill to decide whether the history explains the venue
position. Startup can apply a different set of fills or route them to separate positions when:

- `filtered_client_order_ids` excludes an order that has reported fills.
- An order report needs an inferred fill.
- Startup [drops or skips](#fill-reconciliation) a fill group that has neither an order report nor a cached order.
- A `HEDGING` strategy claims a position that the venue reports as a net position without an ID.

In these cases, the reported fills can match the venue position while the applied fills do not. The engine then
keeps the reported fills, and any remaining entry-price mismatch fails
[startup position validation](#startup-position-validation).

Adapters that apply a history cutoff should still declare it through the
[mass-status history contract](#mass-status-history-contract). The declaration records provenance.
It does not authorize leaving an explicit position report unmatched.

## Bounded history safety

An **explicit position report** is authoritative for the position, whether open or flat. Startup reconciliation
either aligns to that report within reconciliation tolerances or fails closed. It does not replay
the bounded window to decide whether the report is authoritative.

The engine applies the available orders and fills. By default, the manager generates any additional
orders and fills needed to match the report. Disabling `generate_missing_orders` does not allow a mismatch to stand.

Without an in-scope explicit position report, bounded fills update order state only, except for
[retained closing recovery](#retained-closing-recovery). They cannot open or flip exposure through that
exception. Raw reconciliation reports stay available.

For compatibility, a mass status without a declared `lookback_start` can still apply historical fills when no
position report exists. This exception does not treat a missing report as flat. Retained-fill deduplication
and projection of older lifecycles continue to apply in both paths.

Reports with an explicit `venue_position_id` follow the position-specific reconciliation path and
do not require NETTING lifecycle inference.

### Retained closing recovery

Explicit venue fills can reduce or close a retained position even when its opening trade predates the
lookback window. Each fill records its price and commission once. Recovery requires:

- A bounded, complete history with `filter_position_reports=False`, no explicit position report for the instrument,
  and no bulk position coverage for it.
- A cached order, including one created during reconciliation, whose normal routing resolves an open,
  unsettled position for the same account and instrument. HEDGING requires an existing order-to-position
  link or an explicit position ID.
- An explicit fill from the position's current lifecycle, on its closing side, no larger than its remaining
  quantity. Orders with active inferred fill history are excluded. Other historical projection exclusions apply.

Recovery applies fills independently in event order. It does not validate the instrument's entire history
as a batch: a skipped, unresolved, or inferred execution does not veto another order's valid closing fill.
A valid close can therefore apply while another execution stays order-only. Recovery cannot open or flip a
position, and it does not split a fill that exceeds the remaining quantity.

This automatic recovery covers straightforward offline closes. Histories containing additions to a position,
re-entry, fill corrections, missing executions, or mixed inferred and explicit fills may require manual
reconciliation of exposure and PnL. An order reaching `FILLED` does not establish that every execution updated
the position. Reconcile the retained state before resuming trading in those cases.

For instruments without bulk position coverage, startup logs a warning for bounded fills that stay order-only.
It names the account, the instrument, and the position the fills route to, where one resolves, with sample trade
IDs and their orders. It skips fills that retained-fill deduplication or older-lifecycle projection already
accounts for, and fills their cached order already holds, so a restart with the orders cached does not repeat it.
Without a persisted cache, it repeats on every start. It does not flag fill corrections or executions missing
from the reports.

## Failure handling

During startup, an execution client's mass-status request has three outcomes:

- **Available (`Ok(Some(...))`)**: Reconcile the supplied reports. An unresolved in-scope position
  report prevents actors and strategies from starting.
- **Unavailable (`Ok(None)`)**: Log a warning and continue startup. This compatibility policy does
  not establish that the venue is flat; no position target can be inferred from the missing report.
- **Failed (`Err(...)`) or timed out**: Abort startup and follow the startup cleanup path.

The node can start while the venue outcomes of submissions, cancellations, or modifications remain
unknown. Startup recovers what the available venue evidence establishes.

Report processing also follows these rules:

- An adapter can preserve successful report legs after an individual source failure. Explicitly
  bounded mass statuses must mark the result incomplete. Incompleteness does not veto an explicit
  position report. A bounded fill from incomplete history with no explicit position report does not change a position.
- Fill reports arriving before order status reports are deferred until order state is available.

### Commission failures

An adapter fill commission that cannot be calculated or represented fails the report request under
the [adapter contract](../../developer_guide/adapters.md#commission-failure-handling). The adapter does
not drop that fill or replace its commission with zero or a generic formula. Startup stops before
applying that client's mass status.

The manager asks the responsible execution client to calculate an inferred-fill commission. A failure defers
the inferred quantity and dependent terminal transition until a later reconciliation cycle succeeds. Valid
explicit fills from the same report set can still apply. For an external order, the manager resolves the
commission before adding the order to the cache or publishing its initial event. Thus, a failure defers the
entire external order. An unavailable responsible execution client has the same fail-closed result.

An inferred-fill commission failure while applying an otherwise successful mass status does not by itself stop
startup. Startup still fails if an in-scope explicit position report stays unresolved. Otherwise, the
unresolved work stays pending for a later reconciliation cycle.

If startup reconciliation fails for any other reason, the system logs an error and does not start.

## Scenarios

### Startup scenarios

| Scenario                               | Description                                                                            | System behavior                                                                                                 |
| -------------------------------------- | -------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------- |
| **Order state discrepancy**            | Local state differs from venue (for example, local `SUBMITTED`, venue `REJECTED`).     | Updates local order to match venue state, emits missing events.                                                 |
| **Missed fills**                       | Complete venue history contains a fill the engine missed.                              | Generates the missing `OrderFilled` event and applies its economics.                                            |
| **Multiple fills**                     | A complete, coherent report set contains several fills for an order.                   | Reconstructs the reported fill history in event order.                                                          |
| **Incomplete bounded history**         | A required order, fill, or position source failed or could not be mapped.              | Aligns an explicit position report, or leaves it unresolved. Fills with no report stay order-only.              |
| **Ambiguous bounded lifecycle**        | The bounded reports do not prove one coherent NETTING position transition.             | An explicit position report remains the target. Without one, only eligible retained closes can affect exposure. |
| **External orders**                    | Orders exist on venue but not in local cache.                                          | Creates unclaimed orders with strategy ID `EXTERNAL` and tag `VENUE`.                                           |
| **Missing client origin**              | A cached order in the mass status has no recorded execution-client origin.             | Logs one aggregated warning with a count and sample IDs. Reconciles against the reporting client.               |
| **Conflicting client origin**          | A cached order's origin differs from the client that supplied the report.              | Fails startup before applying the mass status. Gives the reporting client, conflict count, and sample origins.  |
| **Partially filled then canceled**     | Order partially filled then canceled by venue.                                         | Updates state to `CANCELED`, preserves fill history.                                                            |
| **Different fill data**                | Venue reports different fill price/commission than cached.                             | Preserves cached data, logs discrepancies.                                                                      |
| **Filtered orders**                    | Orders marked for filtering through config.                                            | Skips based on `filtered_client_order_ids` or instrument filters.                                               |
| **Unresolved instrument**              | A report references an in-scope instrument the adapter has not loaded.                 | Fails startup for open order and position reports. Warns and marks bounded history incomplete otherwise.        |
| **Fill commission failure**            | An adapter cannot represent a required fill commission while building reports.         | Fails mass-status generation and stops startup before applying that client's reports.                           |
| **Inferred-fill commission failure**   | The responsible execution client cannot calculate a required commission.               | Defers inferred work. An external order stays absent, while valid explicit fills can still apply.               |
| **Duplicate order reports**            | Multiple orders share the same identifier.                                             | Deduplicates with warning logged.                                                                               |
| **Position quantity mismatch (long)**  | Internal long position differs from venue (for example, 100 vs 150).                   | Generates BUY MARKET with calculated price when `generate_missing_orders=True`.                                 |
| **Position quantity mismatch (short)** | Internal short position differs from venue (for example, -100 vs -150).                | Generates SELL MARKET with calculated price when `generate_missing_orders=True`.                                |
| **Position reduction**                 | Venue position smaller than internal (for example, internal 150 long, venue 100 long). | Generates opposite-side MARKET order with calculated price.                                                     |
| **Position side flip**                 | Internal position opposite of venue (for example, internal 100 long, venue 50 short).  | Generates MARKET order to close internal and open external position.                                            |
| **Internal reconciliation orders**     | Orders generated to align position discrepancies.                                      | Tags `RECONCILIATION`. Uses a claim when configured, otherwise `EXTERNAL`.                                      |

### Fill adjustment scenarios

These scenarios apply whether or not the mass status declares a `lookback_start`:

| Scenario                                  | Description                                             | System behavior                                                                                                                                                                                |
| ----------------------------------------- | ------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Complete lifecycle**                    | All fills from opening to current state are captured.   | No adjustment.                                                                                                                                                                                 |
| **Incomplete single lifecycle**           | Reports miss opening fills, with no zero-crossings.     | May add a synthetic opening fill under the [fill adjustment rules](#fill-adjustment).                                                                                                          |
| **Multiple lifecycles, current matches**  | Zero-crossings separate earlier and current lifecycles. | Filters out old lifecycles and keeps the current one. An order whose fills span the crossing keeps its earlier fills, projected onto order state only, so its filled quantity is not inferred. |
| **Multiple lifecycles, current mismatch** | The current lifecycle differs from the venue position.  | May replace the lifecycle with a synthetic fill. On replacement, keeps orders for replay deduplication and their earlier fills as order-only. See [fill adjustment](#fill-adjustment).         |
| **Current mismatch, full replay matches** | Current lifecycle differs, but full history matches.    | Keeps the original orders and fills instead of replacing the lifecycle, if every fill price is positive.                                                                                       |
| **Flat position**                         | The venue reports flat regardless of fill history.      | Makes no adjustment.                                                                                                                                                                           |
| **No fills**                              | The report set contains no fills.                       | Returns the empty fill set.                                                                                                                                                                    |

### Bounded history scenarios

| Position report   | Historical reports                                        | System behavior                                                                                                                   |
| ----------------- | --------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------- |
| **Explicit open** | Complete, incomplete, or ambiguous bounded history.       | Applies available reports and attempts recovery to the reported quantity and entry average. Unresolved differences block startup. |
| **Explicit flat** | Complete, incomplete, or ambiguous bounded history.       | Applies available reports and closes residual exposure when generation is enabled. Unresolved quantity differences block startup. |
| **Missing**       | Bounded history, with or without a cached predecessor.    | Recovers order state; eligible explicit closes can reduce retained exposure under the retained closing recovery rules.            |
| **Filtered**      | Position-report or instrument filters exclude the report. | Position-report filtering makes bounded fills order-only. Instrument filtering excludes both orders and positions.                |
