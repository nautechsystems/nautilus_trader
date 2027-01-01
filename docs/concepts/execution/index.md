# Execution

NautilusTrader coordinates order submission, risk checks, venue execution, reconciliation, and
position updates across multiple strategies and venues. This page explains the components and
message flows that support execution.

Use the execution guides according to the question you need to answer:

| Question                                             | Guide                                                              |
| ---------------------------------------------------- | ------------------------------------------------------------------ |
| Which components handle an order command?            | This page: [Execution flow](#execution-flow).                      |
| Which statuses and transitions can an order have?    | [Orders: order state flow](../orders/index.md#order-state-flow).   |
| Which policies govern venue-boundary execution?      | [Execution policies](policies.md).                                 |
| How do execution algorithms split and manage orders? | [Execution algorithms](algorithms.md).                             |
| How does live state recover and stay consistent?     | [Execution Reconciliation](reconciliation.md).                     |
| How does startup recover venue state?                | [Startup Reconciliation](reconciliation_startup.md).               |
| How do runtime checks resolve discrepancies?         | [Runtime Reconciliation](reconciliation_runtime.md).               |
| How do I configure a live node?                      | [Live node configuration](../../how_to/configure_live_trading.md). |
| How does a live node schedule and monitor execution? | [Live trading](../live.md).                                        |

The main execution components are:

- `Strategy`
- `ExecutionAlgorithm`
- `OrderEmulator`
- `RiskEngine`
- `ExecutionEngine`
- `ExecutionClient`

## Execution flow

A `Strategy` builds on data actor capabilities and adds methods for managing orders and execution:

- `submit_order(...)`
- `submit_order_list(...)`
- `modify_order(...)`
- `modify_orders(...)`
- `cancel_order(...)`
- `cancel_orders(...)`
- `cancel_all_orders(...)`
- `close_position(...)`
- `close_all_positions(...)`
- `query_account(...)`
- `query_order(...)`

These methods send point-to-point execution commands over the message bus. Order creation also
publishes events such as `OrderInitialized`.

Commands follow different routes:

- `submit_order(...)` routes orders with an emulation trigger to the `OrderEmulator`. Otherwise,
  `exec_algorithm_id` selects the `ExecutionAlgorithm`. Orders without either go to the `RiskEngine`.
- `submit_order_list(...)` requires a nonempty list of `INITIALIZED` orders for the same venue.
  If any order has an emulation trigger, the strategy routes the whole list to the `OrderEmulator`.
  Otherwise, the first order's `exec_algorithm_id` selects the `ExecutionAlgorithm`.
  If the first order has no algorithm ID, the list goes to the `RiskEngine`.
- `modify_order(...)` and `cancel_order(...)` route to the `OrderEmulator` for orders with an emulation
  trigger or `EMULATED` status. Otherwise, they route to the assigned algorithm only while the order is
  active locally and the engine has not dispatched it to an execution client. In all other cases,
  modifications go to the `RiskEngine` and cancellations go to the `ExecutionEngine`.
- `modify_orders(...)` sends a batch to the `RiskEngine`. `cancel_orders(...)` sends a batch to the
  `ExecutionEngine`. Both require a nonempty list for one instrument and exclude active local orders.
- `cancel_all_orders(...)` follows the [cancel-all routing rules](#cancel-all-routing).
- `query_account(...)` and `query_order(...)` go directly to the `ExecutionEngine`.

New orders typically enter one of these paths:

`Strategy` -> `OrderEmulator` or `ExecutionAlgorithm` or `RiskEngine`

The downstream flow is:

`OrderEmulator` -> `ExecutionAlgorithm` or `RiskEngine`

`ExecutionAlgorithm` -> `RiskEngine` -> `ExecutionEngine` -> `ExecutionClient`

```mermaid
flowchart LR
    strategy[Strategy]
    emulator[OrderEmulator]
    algo[ExecutionAlgorithm]
    risk[RiskEngine]
    engine[ExecutionEngine]
    client[ExecutionClient]

    strategy --> emulator
    strategy --> algo
    strategy --> risk
    strategy --> engine
    emulator -. OrderReleased .-> risk
    emulator --> algo
    emulator -->|SubmitOrder| risk
    emulator -->|CancelOrder| engine
    algo --> risk
    risk <--> engine
    engine <--> client
```

Execution paths branch by emulation and algorithm routing before reaching the execution engine and client.

## Order management system (OMS)

An **order management system (OMS)** type determines how orders map to positions for an instrument.
Strategies and venues, whether simulated or live, each use an OMS type defined by the `OmsType` enum.

The `OmsType` enum has three variants:

- `UNSPECIFIED`: The strategy uses the owning execution client's OMS type.
- `NETTING`: Positions combine into one position per instrument and strategy.
- `HEDGING`: Multiple positions per instrument and strategy can stay open.

When the strategy and venue OMS types differ, the `ExecutionEngine` assigns or overrides
`position_id` values on `OrderFilled` events. A **virtual position** exists in NautilusTrader but not
as a separate venue position.

| Strategy OMS | Venue OMS | Result                                                              |
| ------------ | --------- | ------------------------------------------------------------------- |
| `NETTING`    | `NETTING` | One position per instrument and strategy.                           |
| `HEDGING`    | `HEDGING` | Multiple positions per instrument and strategy.                     |
| `NETTING`    | `HEDGING` | One virtual position across the venue positions.                    |
| `HEDGING`    | `NETTING` | Multiple virtual positions against the venue's single net position. |

If a fill resolves to a cached position for a different instrument, the `ExecutionEngine` logs an error and
drops the fill. The order stays non-terminal so a subsequent valid fill can be applied.

For reductions of inherited inventory, see [Reducing external positions](reconciliation.md#reducing-external-positions).

### OMS configuration

When a strategy omits `oms_type` or uses `UNSPECIFIED`, the `ExecutionEngine` uses the owning
execution client's OMS type. An explicit `NETTING` or `HEDGING` strategy override takes precedence.

The engine identifies ownership according to the operation:

- **Submission validation**: uses the client selected by command routing.
- **Fill processing**: uses the cached order's client origin. When that origin is unavailable, it
  uses the one registered client that matches the fill's account and handles its instrument venue.
  This account lookup also covers spread-leg fills without a cached order.

For fills associated with an order, an existing cached position keeps its recorded OMS type.

If ownership is absent or ambiguous, fills use `NETTING` unless the strategy supplies an explicit
override. Venue and default command routes do not select the fill's OMS type. Configure a backtest
venue with the OMS type used by the venue being modeled.

Venue position modes may require adapter-specific configuration. For example, see
[Binance Futures hedge mode](../../integrations/binance.md#futures-hedge-mode).

### Position ID conventions

| Position                                        | ID format                                                   | Example                                |
| ----------------------------------------------- | ----------------------------------------------------------- | -------------------------------------- |
| Strategy `NETTING`                              | `<instrument_id>-<strategy_id>`                             | `ESZ21.XCME-Breakout-001`              |
| Legacy `EXTERNAL` `NETTING`                     | `<instrument_id>-EXTERNAL`                                  | `ESZ21.XCME-EXTERNAL`                  |
| Unclaimed `EXTERNAL` `NETTING`                  | `<account_id>:<instrument_id>-EXTERNAL`                     | `BROKERA-001:ESZ21.XCME-EXTERNAL`      |
| Generated `HEDGING`                             | `P-<YYYYMMDD>-<HHMMSS>-<trader_tag>-<strategy_tag>-<count>` | `P-20211201-093000-001-001-1`          |
| Virtual `HEDGING` position flip                 | Generated `HEDGING` ID with an `F` suffix                   | `P-20211201-093001-001-001-2F`         |
| Custom `HEDGING`                                | Caller-supplied ID                                          | `ESZ21-LONG-01`                        |
| Venue-assigned `HEDGING`                        | Venue-specific ID                                           | `ETHUSDT-PERP.BINANCE-LONG`            |
| Simulated venue `HEDGING`                       | `<venue>-<instrument_index>-<count>`                        | `XCME-1-1`                             |
| Simulated venue `HEDGING` with `use_random_ids` | UUIDv4                                                      | `3c215515-0572-4086-a441-de97b60aa41e` |

Strategy `NETTING` uses one position per instrument and strategy. When a fill needs a new unclaimed
`EXTERNAL` `NETTING` position, the engine uses the account-scoped format. The account prefix
identifies the execution account, and the `-EXTERNAL` suffix identifies unclaimed positions.

:::warning[Use distinct account IDs]
Assign a distinct `AccountId` to each execution account on the same node. If two accounts share an
ID, unclaimed `NETTING` fills for the same instrument can resolve to the same position. Check adapter
defaults when adding clients. For example, Bybit defaults to `BYBIT-001` when you omit `account_id`.
:::

In the account-scoped format, the engine percent-escapes `%`, `:`, and `.` within the account,
symbol, and venue, leaving the account separator and the symbol-venue dot visible. It escapes
`*` and `?` for use in message bus topics, and venue hyphens to avoid collisions with strategy IDs
that include a tag. It also escapes hyphens in account IDs that start with `P-`, the prefix reserved
for virtual positions.

The engine can reuse a legacy `EXTERNAL` `NETTING` position for the same account and instrument.
If a different position already uses the scoped ID, the cache only returns an eligible legacy ID.
Read the assigned ID from the cache or position events.

Generated `HEDGING` IDs use UTC timestamps. Simulated venues supply position IDs when `use_position_ids` is enabled.

:::warning[Hedge position IDs can collide across accounts]
Binance Futures, Bybit, and OKX can report hedge position IDs based on instrument and side. Two
accounts can report the same ID even if their account IDs differ. If the same hedge position ID can
occur in multiple accounts, run those accounts on separate nodes with separate caches.
:::

### Custom position IDs and NETTING

Custom position IDs are only valid under `HEDGING` OMS.

For `NETTING`, `submit_order` and `submit_order_list` accept `{instrument_id}-{strategy_id}`.
An `EXTERNAL` order can also supply the ID of an existing account-scoped `EXTERNAL` `NETTING`
position for the order's instrument and the selected execution client's account. The engine
denies a mismatched ID with an `OrderDenied` event.

`Strategy.close_position(position)` forwards `position.id`. For a strategy's own `NETTING` position,
this ID matches the required form. To label or partition positions with arbitrary IDs, configure
the strategy with `oms_type=HEDGING`.

For `submit_order_list`, the engine additionally denies any mixed-instrument list when a
`position_id` is supplied, regardless of OMS. A position belongs to a single instrument,
so the combination is rejected with an explicit `OrderDenied` reason. See
[Order lists](../orders/advanced.md#order-lists) for the broader set of mixed-instrument caveats.

### Position replay across NETTING cycles

Under `NETTING` the engine reuses one position ID across close and reopen cycles. Thus, a position's replay
log can accumulate each fill ever applied to that ID. The
`ExecutionEngineConfig.carry_replay_events_on_reopen` option controls whether that log survives a reopen:

| `carry_replay_events_on_reopen` | Behavior                                                       |
| ------------------------------- | -------------------------------------------------------------- |
| `False` (default)               | Keeps only current-cycle state, bounding the per-fill cost.    |
| `True`                          | Keeps earlier fills correctable while position state can grow. |

- **Live trading**: `LiveExecutionEngineConfig` always carries the replay log (`True`), so a venue
  [`OrderFillVoided`](../events/order_fill_voided.md) referencing an earlier cycle still resolves.
- **Backtesting**: the simulated venue never emits fill voids, so backtests take the bounded default.
- **Custom or external execution clients**: enable the option explicitly if the client can correct a
  fill from a prior cycle. Without the carried log, the engine finds no matching position fragment
  and rejects the correction.

A fill void updates the closed-cycle archive when it increases the voided quantity of a trade from an earlier
cycle or rolls the position back into an already archived cycle. The engine replaces the archive with the
corrected PnL of closed cycles before the current one, or removes it if no such cycles remain. The archive
and current position each contribute their own PnL once. Voiding a current-cycle fill leaves the archive intact
unless the rebuild rolls back into an earlier cycle. See [Position snapshotting](../positions.md#position-snapshotting).

## Risk engine

The `RiskEngine` is a component of each Nautilus system, including backtest, sandbox, and live environments.
It sits on the submit and modify path, and it also receives order events such as `OrderReleased` from the
`OrderEmulator`. Cancel and query commands route directly to other execution components and do not pass
through the `RiskEngine`.

Unless bypassed in `RiskEngineConfig`, the engine validates:

- Price and trigger-price precision for the instrument.
- Positive prices, unless the instrument allows negative prices (futures, options, futures
  spreads, option spreads, and spot commodities). Inverse futures and futures spreads require positive prices.
- Quantity precision and base-quantity minimum and maximum bounds.
- GTD orders have not already expired.
- `reduce_only` orders do not increase the referenced position.
- Engine-level `max_notional_per_order` limits and the instrument's `min_notional` and `max_notional` fields,
  compared by notional magnitude.
- Cash-account balance impact for non-margin accounts.
- Submit and modify rate limits.
- Trading-state restrictions (`ACTIVE`, `HALTED`, `REDUCING`).

If a submit-time risk check fails, the system generates an `OrderDenied` event with a
standardized [reason code](#order-denied-reasons). If a modify-time risk check fails, it
generates an `OrderModifyDenied` event.

Risk checks also enforce these funding and position limits:

- Approved submissions reserve quantity for later position-reducing checks before venue acknowledgement.
  OTO children approved while their parent has no fills reserve no closing quantity before acceptance.
- Negative-price sells on cash accounts require funding for the disposal cost, including when reducing a position.
- Betting order lists and batched modifications combine funding requirements across both order sides.

### Account selection

Balance, margin, and position checks use the account of the execution client that will run the
command, before `OrderSubmitted` assigns the order's account. The risk engine selects the account in this order:

1. An order that already has an account, such as an order being modified, uses that account.
1. A command for an external client (`external_clients`) uses the venue's account only when exactly
   one account is issued under the venue.
1. A command `client_id` that names a registered execution client uses that client's account.
1. Any other command uses the account of the client routed for the instrument's venue, then the
   default client's account. This includes a command whose `client_id` names neither a registered
   nor an external client, which the execution engine routes the same way.
1. A command with no venue route or default client uses the venue's account only when exactly one
   account is issued under the venue.

An order list selects one account from the command's `client_id` and instrument. When no account
resolves, or the selected client's account is not cached yet, the risk engine denies the order or
denies the modification with `VALIDATION_FAILED`. It never falls back to another account. Positions
and open orders count toward position-reducing checks only when they belong to the selected account.

### Whole-position conditional exits

Some execution clients support conditional exits whose venue determines the closing quantity from
the open position when the trigger fires. Nautilus orders still carry a placeholder quantity for
local validation. The `full_position_exit_venues` setting on `RiskEngineConfig` and
`LiveRiskEngineConfig` identifies venues whose execution clients enforce these semantics. It defaults to empty.

An order qualifies for the placeholder exemption only when all of these conditions hold:

- The order is submitted individually, not in an order list.
- Its venue is listed in `full_position_exit_venues`.
- It uses a supported futures or perpetual instrument.
- It is a `StopMarket` or `MarketIfTouched` order with a trigger price and `close_position=true`.
- It has a positive placeholder quantity and sets `reduce_only=true`.
- The command, order, and linked cached position use the same instrument and position ID.
- The linked position belongs to the [selected account](#account-selection).
- The linked position is open, the order side closes it, and the placeholder quantity does not
  exceed the position quantity.

For a qualifying exit, the risk engine treats checks as follows:

| Risk check                                                            | Treatment                                   |
| --------------------------------------------------------------------- | ------------------------------------------- |
| Quantity precision and positivity                                     | Enforced.                                   |
| Price and trigger-price precision and positivity                      | Enforced.                                   |
| GTD expiration, trading-state restrictions, and submission rate limit | Enforced.                                   |
| Position exposure, margin, and balance                                | Treated as position-reducing.               |
| Instrument minimum and maximum quantity                               | Skipped for the placeholder quantity.       |
| Instrument minimum and maximum notional                               | Skipped for the placeholder notional.       |
| Configured `max_notional_per_order`                                   | Skipped for the placeholder notional.       |
| Non-qualifying orders                                                 | All ordinary risk checks continue to apply. |

Only allowlist a venue when its downstream execution client enforces whole-position closing. See
[Binance Futures close-position orders](../../integrations/binance.md#close-position) for a supported configuration.

:::warning
The simulated exchange does not interpret `close_position` or replace the placeholder with the open position
quantity. Leave simulated backtest venues out of `full_position_exit_venues`. Model a backtest exit with an
explicit quantity and `reduce_only` instead.
:::

### Trading state

The states become progressively more restrictive:

| State      | Numeric value | Permitted commands                                                           |
| ---------- | ------------: | ---------------------------------------------------------------------------- |
| `ACTIVE`   |             1 | Submit, modify, cancel, and query commands operate normally.                 |
| `REDUCING` |             2 | Eligible individual reduce-only submissions, cancels, and queries.           |
| `HALTED`   |             3 | Cancels and queries only. New submissions and modifications are not allowed. |

In `REDUCING`, an individual `SubmitOrder` is eligible only when all of these conditions hold:

- The order sets `reduce_only=true`.
- The command and order identify the same instrument.
- The supplied position ID matches the order's cached open position on the [selected account](#account-selection).
- The order side opposes the position.
- The submitted quantity does not exceed the cached position quantity.

Order lists and modifications are denied.

The risk engine applies these rules before forwarding commands to execution. Released emulated orders follow the same
rules: a protective stop must set `reduce_only=true` and satisfy the conditions above to pass in
`REDUCING`. `HALTED` denies released orders, including protective stops. Modifications of held
emulated orders stay local to the emulator and bypass these risk-engine restrictions.

Configure and control trading state as follows:

- **Initial state**: Set `initial_trading_state` on `RiskEngineConfig` or `LiveRiskEngineConfig`
  (defaults to `ACTIVE`). Resetting the risk engine restores this configured state.
- **Bypass validation**: Setting `bypass=true` with a non-`ACTIVE` `initial_trading_state` fails
  configuration validation.
- **Live runtime control**: Request a trading state change through
  `LiveNodeHandle.set_trading_state(state)` and read the last applied state from
  `LiveNodeHandle.trading_state`. See [Access and shutdown](../live.md#access-and-shutdown) for
  when requests take effect.

:::warning[Bypassing trading-state checks]
When `RiskEngineConfig.bypass` is enabled, trading state is not enforced. Execution clients still follow
the [reduce-only send-or-reject contract](../adapters.md#reduce-only-execution-contract).
:::

See the
[`RiskEngineConfig` API reference](/docs/python-api-latest/config.html#nautilus_trader.config.RiskEngineConfig)
for configuration details.

## Execution algorithms

An `ExecutionAlgorithm` receives primary orders selected by `exec_algorithm_id` and can split them
into smaller spawned orders. The built-in Rust algorithms are available from both Rust and Python.
[TWAP](algorithms.md#twap-time-weighted-average-price) spreads slices over time.
[SPLIT](algorithms.md#split-quantity-capped-order-splitting) caps slice quantities and supports
optional pacing and retries for eligible denials.

See [Execution algorithms](algorithms.md) for configuration, custom algorithms, spawned orders, and cache queries.

## Cancel-all routing

`Strategy.cancel_all_orders(...)` supports strategy-scoped and broad cancellation:

| `strategy_only` | Strategy output                                         | Scope                                                          | Downstream routing                                  |
| --------------- | ------------------------------------------------------- | -------------------------------------------------------------- | --------------------------------------------------- |
| `True`          | One `CancelOrder` per matching order.                   | Matching orders associated with the calling strategy.          | Each order follows its normal cancel route.         |
| `False`         | One root `CancelAllOrders`, even without local matches. | Matching orders for one resolved execution client and account. | The execution engine creates the required children. |

Broad mode delegates before the strategy inspects its cache. The command thus reaches the resolved execution
client even when NautilusTrader has no matching local order. This allows a venue bulk-cancel endpoint to
remove an order that exists at the venue but is missing from the local cache. When the adapter provides such
an endpoint, the single command can also reduce cancel request volume.

For a local execution client, the `ExecutionEngine` resolves the root command to exactly one client in this order:

1. The explicit `client_id`, when it identifies a registered local client.
1. The client routed for the instrument's venue.
1. The default execution client.

The engine then creates fresh child commands for the selected client and its account:

- One `CancelAllOrders` for the execution client, covering matching venue orders.
- One `CancelAllOrders` for the `OrderEmulator`, covering matching emulated orders.
- One `CancelOrder` per eligible active-local execution-algorithm order.

```mermaid
flowchart LR
    invoke[Strategy.cancel_all_orders]
    scope{strategy_only?}
    exact[Exact CancelOrder per matching strategy order]
    root[One root CancelAllOrders]
    external{External client?}
    pass[Pass through unchanged]
    resolve[Resolve one explicit, venue, or default client and account]
    venue[One venue CancelAllOrders]
    emulator[One emulator CancelAllOrders]
    algo[Exact CancelOrder per eligible algorithm order]

    invoke --> scope
    scope -->|True| exact
    scope -->|False| root
    root --> external
    external -->|Yes| pass
    external -->|No| resolve
    resolve --> venue
    resolve --> emulator
    resolve --> algo
```

Broad mode selects one client before fan-out. It never broadcasts across all execution clients. Call
`cancel_all_orders(...)` once per client to cancel across several clients.

Each child has a new command ID, copies the root parameters, correlates to the root operation, and records the
root command as its cause. Instrument and optional side filters apply to each local route. The selected
execution account also bounds matching-engine cancellation, including orders in `SUBMITTED` and other
cancelable in-flight states.

Client ownership applies to local emulated and execution-algorithm orders:

- Orders already assigned to another client stay untouched.
- When the root omits `client_id`, matching unassigned orders are claimed by the client selected by
  the engine before local cancellation.
- When the root supplies `client_id`, unassigned orders stay untouched because the engine cannot infer that
  they belong to the explicit client.
- An emulated order matches its traded instrument, even when another instrument supplies its trigger.

An explicitly configured external execution client receives the original root command unchanged.
The external client owns any fan-out needed behind that boundary.

## Command outcomes

Execution commands distinguish definitive local failures, definitive venue results, and unknown live outcomes.
An unknown outcome stays in flight for stream updates, polling, queries, or reconciliation. Retry exhaustion
can later apply a synthetic terminal reconciliation event.

See [Execution policies](policies.md#command-outcomes) for the evidence classes,
delivery and retry limits, persistence boundary, and terminal reconciliation provenance. See
[Runtime reconciliation](reconciliation_runtime.md) for the continuous reconciliation procedure.

## Order denied reasons

A local denial (`OrderDenied`) carries a standardized `CATEGORY_CONDITION` reason code and may
include a diagnostic suffix. Only the leading code is canonical. Messages use these forms:

- `CODE` when the denial needs no diagnostic suffix.
- `CODE: value` for one typed value or a free-text diagnostic.
- `CODE: key=value, key=value` when multiple typed values need disambiguation.
- `CODE: value; free text` when one typed value precedes a free-text diagnostic.

The table covers local denials emitted by strategies, execution algorithms, execution clients,
and the risk and execution engines. These codes are the source of truth for locally denied orders.

`OrderRejected` reasons depend on their source:

- **Venue-confirmed rejections**: carry the venue-provided meaning. Adapters remove protocol wrappers
  and bound untrusted venue text before emission without replacing it with a standardized local denial code.
- **Synthetic reconciliation rejections**: use the reasons documented under
  [Terminal reconciliation provenance](policies.md#terminal-reconciliation-provenance).

Price and quantity checks can also emit these code-led reasons on `OrderModifyDenied`:

- `PRICE_PRECISION_EXCEEDS_MAXIMUM`
- `PRICE_NOT_POSITIVE`
- `QUANTITY_PRECISION_EXCEEDS_MAXIMUM`
- `QUANTITY_NOT_MULTIPLE_OF_INCREMENT`
- `QUANTITY_EXCEEDS_MAXIMUM`
- `QUANTITY_BELOW_MINIMUM`

For price reasons, `field` is `PRICE` or `TRIGGER_PRICE` and names the rejected command field. Other
modification denial reasons stay free-form. `OrderDeniedCode` does not classify them.

`OrderRejected.due_post_only` is `true` only when venue evidence proves that a post-only order would
cross or immediately match. Other venue rejections leave it `false`.

<!-- Generated from the `OrderDeniedReason` enum (crates/model). Regenerate with: cargo test -p nautilus-model regenerate_order_denied_reasons_doc -- --ignored -->
<!-- BEGIN GENERATED: order-denied-reasons -->

| Code                                             | Description                                                                           |
| ------------------------------------------------ | ------------------------------------------------------------------------------------- |
| `PRICE_PRECISION_EXCEEDS_MAXIMUM`                | The price precision exceeds the instrument maximum.                                   |
| `PRICE_NOT_POSITIVE`                             | The price is not positive.                                                            |
| `QUANTITY_PRECISION_EXCEEDS_MAXIMUM`             | The quantity precision exceeds the instrument maximum.                                |
| `QUANTITY_NOT_MULTIPLE_OF_INCREMENT`             | The quantity is not a multiple of the instrument size increment.                      |
| `QUANTITY_CONVERSION_FAILED`                     | The order quantity could not be converted for risk checks.                            |
| `QUANTITY_EXCEEDS_MAXIMUM`                       | The effective order quantity exceeds the instrument maximum.                          |
| `QUANTITY_BELOW_MINIMUM`                         | The effective order quantity is below the instrument minimum.                         |
| `INVALID_MAX_NOTIONAL_PER_ORDER`                 | The configured maximum notional per order is invalid.                                 |
| `MISSING_EXPIRE_TIME`                            | A GTD order is missing its expire time.                                               |
| `EXPIRE_TIME_IN_PAST`                            | The order's expire time is in the past.                                               |
| `MISSING_TRAILING_OFFSET_TYPE`                   | The order is missing a required trailing offset type.                                 |
| `UNSUPPORTED_TRAILING_OFFSET_TYPE`               | The order's trailing offset type is not supported.                                    |
| `MISSING_TRIGGER_TYPE`                           | The order is missing a required trigger type.                                         |
| `MISSING_TRAILING_OFFSET`                        | The order is missing a required trailing offset.                                      |
| `INSTRUMENT_NOT_FOUND`                           | The instrument was not found in the cache.                                            |
| `POSITION_NOT_FOUND`                             | The position for a reduce-only order was not found.                                   |
| `MARKET_PRICE_UNAVAILABLE`                       | No market price is available for the order risk check.                                |
| `TRAILING_STOP_CALCULATION_FAILED`               | The trailing stop trigger price could not be calculated.                              |
| `NOTIONAL_CALCULATION_FAILED`                    | The order notional value could not be calculated.                                     |
| `NOTIONAL_BELOW_MINIMUM`                         | The order notional is below the instrument minimum.                                   |
| `NOTIONAL_EXCEEDS_MAXIMUM`                       | The order notional exceeds the instrument maximum.                                    |
| `NOTIONAL_EXCEEDS_MAX_PER_ORDER`                 | The order notional exceeds the configured maximum per order.                          |
| `NOTIONAL_EXCEEDS_FREE_BALANCE`                  | The order notional exceeds the account free balance.                                  |
| `INITIAL_MARGIN_CALCULATION_FAILED`              | The order initial margin could not be calculated.                                     |
| `INITIAL_MARGIN_EXCEEDS_FREE_BALANCE`            | The order initial margin exceeds the account free balance.                            |
| `BETTING_BALANCE_LOCKED_CALCULATION_FAILED`      | The balance to lock for the betting order could not be calculated.                    |
| `CUMULATIVE_NOTIONAL_EXCEEDS_FREE_BALANCE`       | The cumulative order notional exceeds the account free balance.                       |
| `CUMULATIVE_INITIAL_MARGIN_CALCULATION_FAILED`   | The cumulative initial margin could not be calculated.                                |
| `CUMULATIVE_INITIAL_MARGIN_EXCEEDS_FREE_BALANCE` | The cumulative initial margin exceeds the account free balance.                       |
| `REDUCE_ONLY_WOULD_INCREASE_POSITION`            | A reduce-only order would increase the position.                                      |
| `ORDER_LIST_INCOMPLETE`                          | The order list is missing orders in the cache.                                        |
| `ORDER_LIST_DENIED`                              | The order was denied because its order list failed risk checks.                       |
| `TRADING_HALTED`                                 | Trading is halted; new submissions and modifications are denied.                      |
| `TRADING_STATE_REDUCING`                         | Trading is reducing; only eligible reduce-only submissions are permitted.             |
| `MARKET_EXIT_IN_PROGRESS`                        | Market exit permits only reduce-only orders and orders tagged `MARKET_EXIT`.          |
| `RATE_LIMIT_EXCEEDED`                            | The order submission rate limit was exceeded.                                         |
| `RATE_LIMIT_RETRY_EXHAUSTED`                     | The retry limit or deadline prevents another attempt after a rate limit denial.       |
| `STREAM_RECONCILING`                             | The execution stream is unavailable or recovering; retry after recovery.              |
| `NO_EXECUTION_CLIENT`                            | No execution client was found for the routed command.                                 |
| `CLIENT_VENUE_MISMATCH`                          | The execution client does not handle the order venue.                                 |
| `SUBMIT_FAILED`                                  | Submitting the order to the execution client failed.                                  |
| `INVALID_CLIENT_ORDER_ID`                        | The client order ID is invalid for the venue.                                         |
| `INVALID_POSITION_ID`                            | The supplied position ID is invalid for the order submission.                         |
| `UNSUPPORTED_ORDER_LIST`                         | The venue does not support the requested order list.                                  |
| `UNSUPPORTED_ORDER_TYPE`                         | The order type is not supported.                                                      |
| `UNSUPPORTED_QUOTE_QUANTITY`                     | The execution client or venue does not support quote quantity for the order.          |
| `UNSUPPORTED_POST_ONLY`                          | The execution client or venue does not support the requested post-only instruction.   |
| `UNSUPPORTED_REDUCE_ONLY`                        | The execution client or venue does not support the requested reduce-only instruction. |
| `UNSUPPORTED_TIME_IN_FORCE`                      | The order's time in force is not supported.                                           |
| `UNSUPPORTED_TP_SL`                              | The venue does not support the requested take-profit/stop-loss parameters.            |
| `VALIDATION_FAILED`                              | The order failed validation before submission.                                        |

<!-- END GENERATED: order-denied-reasons -->

## Own order books

When `manage_own_order_books` is enabled, the `ExecutionEngine` maintains a market-by-order
(MBO/L3) view of your working orders for each instrument. Strategies can subtract these orders from
the public book to estimate net available liquidity. See [Own order book](../order_book.md#own-order-book)
for lifecycle, queries, filtering, and auditing.

### Safe cancellation queries

When querying an own order book for cancellation candidates, exclude `PENDING_CANCEL` from the `status` filter.

:::warning
Including `PENDING_CANCEL` can issue duplicate cancel requests and repeatedly select orders that
already await confirmation.
:::

## Overfills

An **overfill** occurs when an order's cumulative filled quantity exceeds its original quantity. For
example, fills totaling 110 units overfill a 100-unit order by 10 units.

### How overfills occur

The engine observes an overfill when reported quantities exceed the order quantity. This can
represent a genuine venue result, duplicate delivery under different trade IDs, or inconsistent
venue reporting. Quantity alone does not identify the cause.

Live fills can arrive through two channels:

- Real-time fill events arriving through WebSocket.
- Periodic reconciliation polling the venue for fill history and position status.

Stable `trade_id` values let the engine deduplicate the same fill across both channels. If the
logical fill arrives with different IDs, the engine treats the reports as distinct. See
[Continuous reconciliation](../../how_to/configure_live_trading.md#continuous-reconciliation) for configuration details.

### System behavior

The `ExecutionEngine` checks for potential overfills before applying each fill event by comparing
the order's current `filled_qty` plus the incoming `last_qty` against the original `quantity`.

The `allow_overfills` configuration option (default: `False`) controls how overfills are handled:

| `allow_overfills` | Behavior                                                                              |
| ----------------- | ------------------------------------------------------------------------------------- |
| `False`           | Logs and rejects the fill. A standalone reconciliation fill may raise quantity first. |
| `True`            | Logs a warning, applies the fill, and tracks the excess in `overfill_qty`.            |

When `allow_overfills` is false and the execution client allows that overfill, the engine raises the order
quantity to the filled quantity plus that fill. It then applies the fill. An already filled order is not
raised. Adapter fill events, fills bundled with an order report, and live-manager projected fills do not use this raise.

When overfills are allowed, the order's `overfill_qty` field tracks the excess quantity.
The order transitions to `FILLED` status and `leaves_qty` is clamped to zero.

### Duplicate fill detection

The `Order` model enforces one quantity-bearing fill per `trade_id`. A repeated fill at the
latest recorded price for that trade is rejected as a duplicate. A repeated fill at a new price
restates the price that trade contributes to `avg_px` without changing quantity, status, or the original stored fill.

#### Core engine path

Before applying a fill, the `ExecutionEngine` calls `Order.is_duplicate_fill()`. It finds the latest
fill with the same `trade_id` and `order_side`. If `last_px` and `last_qty` also match, the engine
logs a warning and skips the fill. Otherwise, `Order.apply()` still checks for a duplicate by trade ID
and price.

The position's average changes only if the restated fill contributes to the open position's current
entry price. The client order ID, trade ID, side, and quantity must match a recorded fill. For inverse
positions with quantity adjustments, the engine accounts for those adjustments when determining how
much of the trade still contributes to the entry price.

#### Reconciliation path

The reconciliation path checks `trade_id` before generating an `OrderFilled` event. It drops a
report when that ID already exists on the order, regardless of its price or quantity.

Synthetic and inferred reconciliation fills use deterministic IDs. Replaying the same inputs after a restart
thus produces the same `trade_id` and is deduplicated.

### Declined fill notification

When the `ExecutionEngine` rejects an `OrderFilled` or `OrderFillVoided` instead of applying it, it publishes
the unchanged event on `events.order_fill_declined.{instrument_id}`. For example, it rejects duplicates,
overfills, or events for orders it cannot find. An adapter that tracks whether its fills and corrections were
applied can subscribe to this topic.

Each rejection site logs the reason. The published event does not carry it. The engine does not publish on
this topic for reconciliation projections, which update only the order.

### Configuration

For live trading, enable overfill tolerance in the `LiveExecutionEngineConfig`:

```python
from nautilus_trader.config import LiveExecutionEngineConfig

config = LiveExecutionEngineConfig(
    allow_overfills=True,
)
```

:::warning
Choose this setting from the venue's execution contract. The default `False` protects local state
but can leave a discrepancy after a legitimate venue overfill. `True` applies the excess quantity
and is not a substitute for duplicate-fill detection. Use
[execution reconciliation](reconciliation.md) to detect discrepancies.
:::

## Fill corrections

Some venues can later reduce or invalidate a fill. Nautilus records this as an
[`OrderFillVoided`](../events/order_fill_voided.md) event, never as an opposite-side fill. The event
identifies the original trade and carries the cumulative voided quantity and fee correction.

The execution engine rebuilds the affected order and positions and refreshes portfolio position and
PnL caches before publishing the correction to strategies and execution algorithms. Adapters that
support fill corrections request an authoritative account refresh after a void.

Adapters must publish the referenced fill before a reopened correction or a partial correction that
leaves the order executable. Without a local fill, a non-reopened correction makes the whole order
terminal, even when `voided_qty` is less than the order quantity. A later working status report does
not reopen `VOIDED`. See the complete [`OrderFillVoided` contract](../events/order_fill_voided.md#contract).

### How voided fills occur

A void is a venue action on a trade it already reported. The causes recur across asset classes:

- **Erroneous execution review**: the venue nullifies a print that is substantially inconsistent with the
  market at the time of execution. It also nullifies prints caused by an exchange system fault.
- **Settlement failure**: a matched trade fails to settle, so the fill never takes economic effect.
- **Event invalidation**: the event is abandoned or a competitor is withdrawn, so matched positions carry no exposure.
- **Post-trade restatement**: the venue restates the quantity or fees of a trade during clearing.

A venue price adjustment uses a new `OrderFilled` with the same `trade_id` at the new price. This restates the
trade's accounting without changing its matched quantity. The `OrderFillVoided` event itself corrects
quantity, not price.

A break reaches the client differently by venue. FIX venues signal one through
[`ExecType <150>`](https://www.onixs.biz/fix-dictionary/5.0.sp2/tagnum_150.html) values `H` (trade
cancel) and `G` (trade correct). Venues that notify out of band leave the break to surface through
[execution reconciliation](reconciliation.md).

### Venue references

Each venue publishes the conditions under which it acts:

| Venue            | Mechanism                                                | Reference                                                                                                                                        |
| ---------------- | -------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------ |
| Nasdaq           | Clearly erroneous transactions (Rule 11890).             | [Clearly erroneous transactions policy](https://www.nasdaqtrader.com/Trader.aspx?id=ClearlyErroneous).                                           |
| NYSE             | Clearly erroneous executions (Rule 7.10).                | [Clearly erroneous execution review](https://www.nyse.com/trade/cee).                                                                            |
| Cboe US equities | Clearly erroneous executions (BZX Rule 11.17).           | [Clearly erroneous execution form](https://www.cboe.com/us/equities/trading/cee_form/).                                                          |
| CME Group        | Trade cancellations and price adjustments (Rule 588).    | [CME rulebook chapter 5](https://www.cmegroup.com/rulebook/CME/I/5/5.pdf).                                                                       |
| Betfair          | Voided bets, reported as cumulative size voided (`sv`).  | [Void bets on the Stream API](https://support.developer.betfair.com/hc/en-us/articles/360000391492-How-are-void-bets-treated-by-the-Stream-API). |
| Polymarket       | `FAILED` trade status after an on-chain revert or reorg. | [User channel](https://docs.polymarket.com/developers/CLOB/websocket/user-channel).                                                              |

Nautilus adapters emit `OrderFillVoided` where the venue publishes the void on a stream the adapter consumes.
The supported adapters and sources are:

- [Betfair](../../integrations/betfair.md#voided-fills): the order change message `sv` field.
- [Polymarket](../../integrations/polymarket.md#trades): the user channel trade status.

## Related guides

- [Events](../events/): Order and position event types and dispatch.
- [Execution algorithms](algorithms.md): TWAP, SPLIT, custom algorithms, and spawned orders.
- [Execution policies](policies.md): Delivery, state, persistence, and recovery boundaries.
- [Execution Reconciliation](reconciliation.md): Shared report model, configuration, and invariants.
- [Startup Reconciliation](reconciliation_startup.md): Recovery before actors and strategies start.
- [Runtime Reconciliation](reconciliation_runtime.md): Polling, late evidence, and query limits.
- [Order book](../order_book.md): Public and own order book behavior.
- [Orders](../orders/): Order types and management.
- [Positions](../positions.md): Position tracking from executions.
- [Strategies](../strategies.md): Order submission from strategies.
