# Binance

Binance was founded in 2017. It is one of the largest cryptocurrency exchanges by daily trading volume and
open interest in crypto assets and derivatives.

NautilusTrader provides Binance integration for live market data and execution. The adapter is
implemented in Rust and exposed to Python through the same public configurations, factories, and
data types.

Supported products:

- **Binance Spot** (including Binance US)
- **Binance USDT-Margined Futures** (crypto and TradFi perpetuals; current and next weekly,
  monthly, and quarterly delivery contracts)
- **Binance Coin-Margined Futures** (perpetuals and current or next quarterly delivery contracts)

## Examples

- [Python examples](https://github.com/nautechsystems/nautilus_trader/tree/develop/examples/live/binance/)
- [Rust spot examples](https://github.com/nautechsystems/nautilus_trader/tree/develop/crates/adapters/binance/examples/spot/)
- [Rust futures examples](https://github.com/nautechsystems/nautilus_trader/tree/develop/crates/adapters/binance/examples/futures/)

## Overview

The adapter exposes these public components:

- `BinanceDataClientConfig` and `BinanceExecutionClientConfig`: Live client configuration.
- `BinanceInstrumentProviderConfig`: Instrument selection, filtering, and warning policy.
- `BinanceDataClientFactory` and `BinanceExecutionClientFactory`: Trading node client factories.
- `load_binance_instruments`: Standalone configured instrument discovery.
- `load_binance_order_book_deltas`: Rust-backed Binance depth CSV loading for order book wrangling.
- `BINANCE`, `BINANCE_CLIENT_ID`, `BINANCE_VENUE`, and the client-order-ID decoders: Public
  identifiers and decoding utilities.

:::note
Most users need only the configs and factories, wired into a live trading node as shown under
[Live node configuration](#live-node-configuration). The remaining components serve standalone
loading and offline decoding.
:::

Low-level HTTP and WebSocket clients, their caches, and product-specific instrument provider
objects are not exposed through the Python API. Use the live configs and factories, or the
standalone instrument loader, instead of depending on those internals.

For standalone discovery, pass the same data-client and provider configuration used by a live
client:

```python
import asyncio

from nautilus_trader.adapters.binance import BinanceDataClientConfig
from nautilus_trader.adapters.binance import BinanceInstrumentProviderConfig
from nautilus_trader.adapters.binance import BinanceProductType
from nautilus_trader.adapters.binance import load_binance_instruments

config = BinanceDataClientConfig(
    product_type=BinanceProductType.USD_M,
    instrument_provider=BinanceInstrumentProviderConfig(
        load_all=False,
        load_ids=["BTCUSDT-PERP.BINANCE"],
    ),
)
instruments = asyncio.run(load_binance_instruments(config))
```

The loader uses public REST for Spot, USD-M, and COIN-M. It honors the configured environment,
Binance US routing, HTTP endpoint, proxy, and [instrument provider settings](#instrument-loading).

For Binance depth CSV data, call the stateless loader directly:

```python
from nautilus_trader.adapters.binance import load_binance_order_book_deltas

df = load_binance_order_book_deltas(path, nrows=1_000_000)
```

The loader preserves the source values and column order. File-open failures and invalid numeric or
side values raise `RuntimeError`.

### Product support

| Product Type                            | Supported | Notes                                              |
| --------------------------------------- | --------- | -------------------------------------------------- |
| Spot Markets (incl. Binance US)         | ✓         |                                                    |
| Margin Accounts (Cross & Isolated)      | -         | *Not implemented.*                                 |
| USDT-Margined Futures (PERP & Delivery) | ✓         | Weekly, monthly, and quarterly delivery contracts. |
| Coin-Margined Futures (PERP & Delivery) | ✓         | Quarterly delivery contracts.                      |

:::note
Margin account features such as borrow, repay, and isolated margin management are not implemented.
:::

:::info
Each Binance client instance handles one product type. The configs use a singular `product_type` field, and
the live factories create one data or execution client from one config. To run Spot and Futures in the same
node, configure separate clients with distinct IDs, such as `BINANCE_SPOT` and `BINANCE_FUTURES`. Then, when a
strategy subscribes or submits orders, pass the matching `client_id`. When using both execution clients,
configure an explicit `BINANCE` venue route or a default client as described in
[Execution client routing](../concepts/live.md#execution-client-routing). See the current Python examples for
complete client setup.
:::

## Data types

The integration includes several custom data types:

- `BinanceSpotTicker`: Spot 24-hour ticker data including prices, volumes, and trade statistics.
- `BinanceFuturesTicker`: Futures 24-hour ticker data including price and statistics.
- `BinanceBar`: Bar data with additional volume metrics for historical and real-time use.
- `BinanceFuturesMarkPriceUpdate`: Futures mark data including the estimated settlement price.
- `BinanceFuturesLiquidation`: Futures liquidation events from the `forceOrder` stream.
- `BinanceFuturesOpenInterest`: Current Futures open interest snapshot (request only).
- `BinanceFuturesOpenInterestHist`: Futures open interest history for a period (request only).

Spot accepts `BinanceBar` custom data requests. Futures also accepts both
[open interest types](#futures-open-interest). Both clients refuse requests for other custom data types.

See the Binance [API Reference](/docs/python-api-latest/adapters/binance.html) for full definitions.

`BinanceBar`, `BinanceFuturesTicker`, `BinanceFuturesOpenInterest`, and
`BinanceFuturesLiquidation` support Arrow/Parquet catalog persistence under
`data/custom/{TypeName}/{identifier}`. Rust builds need the `nautilus-binance` `arrow` feature
flag for this persistence. Convert catalogs that still use the legacy Python-written
`data/custom_<snake_case>` layout (for example `data/custom_binance_bar`) with
[nautilus catalog migrate-parquet](../how_to/migrate_parquet_catalog.md).

## Symbology

Native Binance symbols are used where possible for spot and futures contracts.
Because NautilusTrader supports multi-venue trading, it must distinguish between
`BTCUSDT` the spot pair and `BTCUSDT` the perpetual futures contract (Binance
uses the same symbol for both).

Nautilus appends `-PERP` to USD-M perpetual symbols. For example, the Binance
USD-M `BTCUSDT` perpetual becomes `BTCUSDT-PERP`. USD-M `TRADIFI_PERPETUAL`
listings use the same suffix, so `XAUUSDT` becomes `XAUUSDT-PERP`.

The adapter maps `TRADIFI_PERPETUAL` listings to
`PerpetualContract` and derives their asset class from Binance's `underlyingType`:

| Binance `underlyingType`                                     | Nautilus asset class |
| ------------------------------------------------------------ | -------------------- |
| `EQUITY`, `CN_EQUITY`, `KR_EQUITY`, `HK_EQUITY`, `PREMARKET` | Equity               |
| `COMMODITY`                                                  | Commodity            |
| `FX`                                                         | FX                   |

Listings with other or missing values are skipped with a warning.

The adapter preserves Binance's native `_PERP` suffix for COIN-M
perpetuals, so `BTCUSD_PERP` remains unchanged.

Delivery symbols keep Binance's `_YYMMDD` suffix. For example,
`BTCUSDT_270326` and `BTCUSD_270326` remain unchanged within Nautilus. USD-M
supports the documented `CURRENT_MONTH`, `NEXT_MONTH`, `CURRENT_QUARTER`, and
`NEXT_QUARTER` contract types, plus the weekly `CURRENT_WEEK` and `NEXT_WEEK`
types that Binance's common definitions do not list. COIN-M supports
`CURRENT_QUARTER` and `NEXT_QUARTER`. Contract availability varies by
environment and listing cycle.

USD-M delivery instruments are linear and settle in the margin asset. COIN-M
delivery instruments are inverse, settle in the margin asset (the base
currency), and use Binance's `contractSize` as the instrument multiplier. Both
use `onboardDate` and `deliveryDate` for activation and expiration. See
Binance's official
[USD-M common definitions](https://developers.binance.com/en/docs/products/derivatives-trading-usds-futures/common-definition)
and [COIN-M common definitions](https://developers.binance.com/en/docs/products/derivatives-trading-coin-futures/common-definition).

The Rust Futures data tester accepts a delivery instrument without source edits:

```bash
BINANCE_FUTURES_INSTRUMENT_ID=BTCUSDT_270326.BINANCE \
  cargo run -p nautilus-binance --example binance-futures-data-tester --features examples
```

## Spot price precision

Binance sends Spot prices at the quote asset precision, which can be finer than the tick size. When
Binance increases a tick size, orders already in the book keep their finer prices. Spot instruments
therefore use the quote asset precision for `price_precision` and the tick size for
`price_increment`. For example, BTCUSDT has a `price_precision` of 8 and a `price_increment` of
`0.01000000`. Instruments with a whole-number tick size, such as BTCJPY, keep a `price_precision`
of 0, so their finer prices are still rounded to the tick.

Order books, quotes, trades, and bars can therefore contain prices between two ticks. `make_price`
rounds to the decimals of the tick size. The execution client denies new orders and modifications
when a price or trigger price is not a multiple of `price_increment`.

## Spot notional constraints

Spot instruments loaded through SBE or JSON populate the dedicated `min_notional` and
`max_notional` fields from `MIN_NOTIONAL` and `NOTIONAL` filters. When both filters are present,
the parser uses the strictest bounds. These fields hold quote-currency `Money` values at the
currency's precision.

The risk engine checks these instrument fields using its price estimates. Instrument `info` is
metadata for downstream actors and strategies and does not affect risk decisions. Binance applies
its market-order flags and reference-price rules when validating orders at the venue.

PostgreSQL preserves instrument metadata when restoring instruments. After upgrading an existing
database, run `nautilus database init --schema "$PWD/schema/sql"` from the repository root to add
metadata storage. Previously discarded metadata requires reloading instrument definitions.

## Order capability

The following tables detail order types, execution instructions, and
time-in-force options across the supported Binance products.

### Order types

| Order Type             | Spot | USDT Futures | Coin Futures | Notes                                   |
| ---------------------- | ---- | ------------ | ------------ | --------------------------------------- |
| `MARKET`               | ✓    | ✓            | ✓            | Quote quantity support: Spot only.      |
| `LIMIT`                | ✓    | ✓            | ✓            |                                         |
| `STOP_MARKET`          | ✓    | ✓            | ✓            | Spot sends Binance `STOP_LOSS`.         |
| `STOP_LIMIT`           | ✓    | ✓            | ✓            | Spot sends Binance `STOP_LOSS_LIMIT`.   |
| `MARKET_IF_TOUCHED`    | ✓    | ✓            | ✓            | Spot sends Binance `TAKE_PROFIT`.       |
| `LIMIT_IF_TOUCHED`     | ✓    | ✓            | ✓            | Spot sends Binance `TAKE_PROFIT_LIMIT`. |
| `TRAILING_STOP_MARKET` | -    | ✓            | ✓            | Futures only.                           |

Binance Spot publishes a supported order-type set per symbol in `exchangeInfo`. The adapter does not filter on
this set. Thus, the venue rejects a conditional Spot order with an unsupported type for that symbol. The
adapter does not reject it locally.

### Execution instructions

| Instruction   | Spot | USDT Futures | Coin Futures | Notes                                                     |
| ------------- | ---- | ------------ | ------------ | --------------------------------------------------------- |
| `post_only`   | ✓    | ✓            | ✓            | See restrictions below.                                   |
| `reduce_only` | -    | ✓            | ✓            | Futures only; translated to `positionSide` in Hedge Mode. |

In One-way Mode, the adapter sends Binance's `reduceOnly` field. Binance does not accept that
field in Hedge Mode, so the adapter instead selects the closing `positionSide`. This keeps the
order on the identified leg and prevents it from opening the opposite leg. See Binance's
[New Order API](https://developers.binance.com/docs/derivatives/usds-margined-futures/trade/rest-api/New-Order)
for the wire restrictions.

On USD-M Futures in One-way Mode, the adapter sends `reduceOnly=true` when amending a reduce-only
`LIMIT` order over REST or WebSocket. The flag leaves the order's reduce-only setting intact and
skips the minimum-notional check when the original order is reduce-only. If the amendment sends
`reduceOnly=true` for an original order with `reduceOnly=false`, Binance returns `-5047` and the adapter emits
`OrderModifyRejected`. See the [USD-M Futures changelog](https://developers.binance.com/en/docs/products/derivatives-trading-usds-futures/change-log#2026-09-15).

#### Post-only restrictions

Only *limit* order types support `post_only`.

| Order Type   | Spot | USDT Futures | Coin Futures | Notes                                               |
| ------------ | ---- | ------------ | ------------ | --------------------------------------------------- |
| `LIMIT`      | ✓    | ✓            | ✓            | Uses `LIMIT_MAKER` for Spot, `GTX` TIF for Futures. |
| `STOP_LIMIT` | -    | ✓            | ✓            | Futures only.                                       |

### Time in force

| Time in force | Spot | USDT Futures | Coin Futures | Notes                                     |
| ------------- | ---- | ------------ | ------------ | ----------------------------------------- |
| `GTC`         | ✓    | ✓            | ✓            | Good Till Canceled.                       |
| `GTD`         | ✓*   | ✓            | ✓*           | *Non-default local mapping through `GTC`. |
| `FOK`         | ✓    | ✓            | ✓            | Fill or Kill.                             |
| `IOC`         | ✓    | ✓            | ✓            | Immediate or Cancel.                      |

#### GTD policy

[Binance Spot time-in-force values](https://github.com/binance/binance-spot-api-docs/blob/master/enums.md) are
`GTC`, `IOC`, and `FOK`. Spot has no native `GTD` or `goodTillDate`.

USD-M supports native `GTD` for `LIMIT` and the limit forms of `STOP` and `TAKE_PROFIT`. The adapter routes
regular orders through HTTP or WebSocket trading, independent batches through HTTP `batchOrders`, and
conditional algo orders through HTTP `algoOrder`. The Binance WebSocket algo schema includes `goodTillDate`
but omits `GTD` from its `timeInForce` enum. Thus, the adapter does not route GTD algo orders through that
endpoint.

COIN-M has no native `GTD` value or `goodTillDate` parameter in its documented order APIs. See the official
[USD-M trade API](https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/rest-api/trade)
and
[COIN-M common definitions](https://developers.binance.com/en/docs/products/derivatives-trading-coin-futures/common-definition).

USD-M `goodTillDate` is an epoch timestamp in milliseconds, but Binance ignores any sub-second
part. Nautilus rejects an expiry that is not on a whole-second boundary rather than silently
rounding it. The expiry must be strictly greater than the current time plus 600 seconds and
strictly less than `253402300799000`. Native GTD also rejects market and post-only orders and any
order without an expiry.

`use_gtd=True` is the default. It uses native USD-M GTD and rejects native GTD on Spot and COIN-M.
Set `use_gtd=False` only when the submitting strategy has `manage_gtd_expiry=True`. The adapter
then warns and sends `GTC`, while Nautilus cancels the order at its local expiry.

### Advanced order features

| Feature            | Spot | USDT Futures | Coin Futures | Notes                                       |
| ------------------ | ---- | ------------ | ------------ | ------------------------------------------- |
| Order Modification | ✓    | ✓            | ✓            | Price and quantity for `LIMIT` orders only. |
| OCO Orders         | ✓    | -            | -            | Spot OCO submitted via `orderList/oco`.     |
| Bracket Orders     | -    | -            | -            | *Planned*. Currently denied at submission.  |
| Iceberg Orders     | ✓    | -            | -            | Spot `icebergQty`, if `display_qty` < size. |

The adapter denies in-place trigger price changes locally and emits `OrderModifyDenied`.
To change the trigger price, cancel the conditional order and wait for confirmation
before submitting its replacement.

For Futures `LIMIT` amendments on the private WebSocket stream, the adapter sets `OrderUpdated.ts_event`
to the transaction time in the message's top-level `T` field. This lets reconciliation compare an amendment
with a REST snapshot even when Binance publishes the WebSocket update later.

Spot price and quantity changes cancel the active venue order before submitting a replacement.
The replacement quantity is the requested total minus confirmed fills across all venue orders
for the logical order, including fills during cancellation. A price-only change keeps the
existing total quantity. After a confirmed cancel, the order closes as canceled if the remaining
quantity is zero or the replacement is definitively rejected.

Canceling or modifying a Spot OCO leg cancels the whole list. A modify submits any remaining
quantity for the selected leg as a standalone order.

### Batch operations

| Operation    | Spot | USDT Futures | Coin Futures | Notes                                   |
| ------------ | ---- | ------------ | ------------ | --------------------------------------- |
| Batch Submit | ✓    | ✓            | ✓            | Spot OCO or Futures `batchOrders`.      |
| Batch Modify | -    | -            | -            | Not implemented.                        |
| Batch Cancel | -*   | ✓            | ✓            | *Spot falls back to individual cancels. |

For individual and batch Futures cancels, the adapter checks the target venue order ID against the cache.
If an individual cancel targets a triggered conditional order's child, the adapter checks both the
supplied ID and the child order ID.
If another order owns either ID, the adapter emits `OrderCancelDenied` without sending the cancel to Binance.
It still sends the other valid cancels in the batch.

#### Cancel all orders behavior

By default, `Strategy.cancel_all_orders()` sends individual cancels for orders associated with that
strategy. When `strategy_only=False` is used, the strategy sends a broad `CancelAllOrders` command
to the adapter. The adapter includes orders in both open and inflight (SUBMITTED) states so that it
also cancels orders not yet acknowledged by Binance.

**Multi-strategy safety**: When multiple strategies trade the same instrument,
the adapter compares orders associated with the requesting strategy against all orders
for that instrument. If all orders are associated with the strategy, a single cancel-all API
call is used. Otherwise, per-strategy cancels are sent (batch for regular
orders, individual for algo orders) to avoid affecting other strategies.

**Side filter**: A `CancelAllOrders` command with `order_side` set cancels only open orders on that side for
the instrument. Spot sends one cancel per matching order, while Futures batches regular orders and cancels
algo orders individually. A side-filtered request selects from open orders only, so an inflight (`SUBMITTED`)
order not yet acknowledged by Binance survives one. Use an unfiltered cancel-all to include it.

**Futures algo orders**: Conditional order types (`STOP_MARKET`, `STOP_LIMIT`,
`TAKE_PROFIT`, `TAKE_PROFIT_MARKET`, `TRAILING_STOP_MARKET`) require a
different cancel endpoint. The adapter routes these through the correct
endpoint automatically. Once an algo order triggers and becomes a regular
order, it uses the standard cancel endpoint.

**Endpoints used**:

| Product      | Regular Orders                  | Algo Orders (batch)              | Algo Orders (individual)    |
| ------------ | ------------------------------- | -------------------------------- | --------------------------- |
| Spot         | `DELETE /api/v3/openOrders`     | N/A                              | N/A                         |
| USDT Futures | `DELETE /fapi/v1/allOpenOrders` | `DELETE /fapi/v1/algoOpenOrders` | `DELETE /fapi/v1/algoOrder` |
| Coin Futures | `DELETE /dapi/v1/allOpenOrders` | `DELETE /dapi/v1/algoOpenOrders` | `DELETE /dapi/v1/algoOrder` |

#### Submit, modify, and cancel retry policy

The execution clients send each submit, modify, or cancel command once. The first request may have reached the
matching engine. Thus, they do not blindly retry after a timeout, network failure, or Binance unknown-status
response. Retrying could create a duplicate order or apply a second amendment.

- Local submit validation emits `OrderDenied` before submission. Local modify validation emits
  `OrderModifyDenied`. A definitive venue rejection emits the matching rejection event.
- An ambiguous transport result remains inflight and is resolved by the private stream or REST
  reconciliation. The adapter does not emit a false rejection while the venue outcome is unknown.
- If the cancel result of a Spot modify is ambiguous, the adapter queries the original order.
  A confirmed cancel closes the order without a replacement. If placement is ambiguous, the
  adapter looks up the replacement by client order ID. The modification remains pending while
  venue evidence is inconclusive.
- A Futures algo cancel may fall back from the pre-trigger algo endpoint to the regular-order endpoint. This
  changes endpoint after the order triggers. It does not resend the same cancel to the same endpoint.
- Strategy code must not resubmit a command while its result is ambiguous. Wait for reconciliation
  or query the order by its client order ID.

The Futures execution client checks its cancellation attempts and owned orders still pending cancellation
at disconnect. It returns an error if any affected order lacks terminal confirmation.
These orders may remain open at Binance. Query each by its client order ID before retrying cancellation.

`BinanceDataClientConfig` and `BinanceExecutionClientConfig` expose `max_retries`,
`retry_delay_initial_ms`, and `retry_delay_max_ms` for HTTP GET requests. Transient read failures
retry with bounded exponential backoff and fresh authentication fields. A venue `Retry-After`
header sets the minimum delay, which can exceed `retry_delay_max_ms`. The fixed total retry budget
is 180 seconds. When a retry's advertised delay exceeds the remaining budget, the request returns
the venue error without waiting. Shared cooldown waits also count against the fixed 30-second read
attempt timeout and the total budget. A read can time out before transmission instead of
returning a venue error.

These settings do not retry order commands because resending an ambiguous command could duplicate
an order or amendment.

### Position management

| Feature          | Spot | USDT Futures | Coin Futures | Notes                                   |
| ---------------- | ---- | ------------ | ------------ | --------------------------------------- |
| Query positions  | -    | ✓            | ✓            | Real-time position updates.             |
| Position mode    | -    | ✓            | ✓            | One-Way vs Hedge mode (position IDs).   |
| Leverage control | -    | ✓            | ✓            | Dynamic leverage adjustment per symbol. |
| Margin mode      | -    | ✓            | ✓            | Cross vs Isolated margin per symbol.    |

Binance Futures logs out-of-scope position symbols at debug and drops them before parsing. For the
remaining rows, position report generation warns when an amount cannot be parsed. After flat
positions are removed, unresolved instruments and other conversion failures also warn. If any
position fails, `generate_position_status_reports` returns an error with the failure count instead
of an incomplete report set. See
[instrument availability](../concepts/execution/reconciliation.md#instrument-availability).

#### Futures margin calculations

USD-M and COIN-M Futures instruments use an initial margin factor of `1`. With the default
`LeveragedMarginModel`, local initial margin equals notional divided by the cached account leverage.

Margin accounts start at 1x leverage and require the full notional until their cached leverage changes.
Setting `futures_leverages` requests venue leverage but does not update the cached account leverage.

Local maintenance margin equals notional divided by cached account leverage, multiplied by the
`margin_maint` factor of `0.1`. This calculation does not model Binance's bracket-specific maintenance ratios
for [USD-M](https://developers.binance.com/docs/derivatives/usds-margined-futures/account/rest-api/Notional-and-Leverage-Brackets)
or [COIN-M](https://developers.binance.com/docs/derivatives/coin-margined-futures/account/rest-api/Notional-Bracket-for-Pair).

### Risk events

| Feature              | Spot | USDT Futures | Coin Futures | Notes                              |
| -------------------- | ---- | ------------ | ------------ | ---------------------------------- |
| Liquidation handling | -    | ✓            | ✓            | Exchange-forced position closures. |
| ADL handling         | -    | ✓            | ✓            | Auto-Deleveraging events.          |

Binance Futures can trigger exchange-generated orders in response to risk events:

- **Liquidations**: When insufficient margin exists to maintain a position, Binance forcibly closes
  it at the bankruptcy price. These orders have client IDs starting with `autoclose-`.
- **ADL (Auto-Deleveraging)**: When the insurance fund is depleted, Binance closes profitable
  positions to cover losses. These orders use client ID prefix `adl_autoclose`.
- **Settlements (USD-M)**: Funding and margin settlement orders use client IDs starting with
  `settlement_autoclose-`.
- **Deliveries (COIN-M)**: Expiring delivery contracts auto-close with client IDs starting with
  `delivery_autoclose-`.
- **Insurance fund**: Takeover by the insurance fund uses status `NEW_INSURANCE` (deprecated on the
  public changelog but still observed on the wire).

The adapter checks the four client order ID prefixes above before checking the execution type.
`NEW_INSURANCE` alone does not identify an exchange-generated order. For a matching fill, the adapter
logs a warning with the order details and uses the venue's maker flag to determine the fill's liquidity side.

Upstream references:

- [USDT-M `ORDER_TRADE_UPDATE`](https://developers.binance.com/docs/derivatives/usds-margined-futures/user-data-streams/Event-Order-Update)
- [COIN-M `ORDER_TRADE_UPDATE`](https://developers.binance.com/docs/derivatives/coin-margined-futures/user-data-streams/Event-Order-Update)

The execution engine creates external orders from runtime status reports when
the order is not already in cache. This covers first-seen exchange-generated
orders (the typical case for a live liquidation or ADL event). The engine
assigns the order through the instrument's active external order claim,
configured initially with `external_order_instrument_ids`, or to the `EXTERNAL`
strategy by default.

:::note
The adapter skips duplicate trade IDs for the same symbol. It sends no report if the last fill quantity
is zero or cannot be parsed as a decimal. Otherwise, it sends the `OrderStatusReport` and `FillReport` together in
an `OrderWithFills` report when both parse.
If only one report parses, the adapter sends it alone.
The engine applies each fill with its `trade_id` and `commission`. If the reported filled
quantity still exceeds the local total, the engine waits for the remaining trades
instead of inferring a fill from `avg_px`.
:::

#### Commission estimation

When both the commission asset (`N`) and amount (`n`) are absent from an exchange-generated fill,
the fallback depends on the contract.

- **USD-M.** The adapter estimates the fee in the quote currency as `default_taker_fee * qty * price`.
  Set `default_taker_fee` on `BinanceExecutionClientConfig` to match your fee tier. It defaults to 0.0004 (0.04%).
- **COIN-M.** The adapter reports zero USDT because the linear formula does not account for contract size.

### Order querying

| Feature              | Spot | USDT Futures | Coin Futures | Notes                          |
| -------------------- | ---- | ------------ | ------------ | ------------------------------ |
| Query open orders    | ✓    | ✓            | ✓            | List all active orders.        |
| Query order history  | ✓    | ✓            | ✓            | Historical order data.         |
| Order status updates | ✓    | ✓            | ✓            | Real-time order state changes. |
| Trade history        | ✓    | ✓            | ✓            | Execution and fill reports.    |

#### Missed fills on order queries

On Spot, USD-M, and COIN-M, `QueryOrder` checks for missing trades when Binance reports a larger filled
quantity than the local order records. Reconciliation waits for venue trades to book missing fills with
their trade IDs and commissions.

- **Spot** retries the trade lookup as needed to account for the reported filled quantity. If the order
  is missing from the cache, the adapter can count fills it already tracks for a replacement order.
- **Futures** adds the quantities of trades whose IDs are missing from the cache to the cached filled
  quantity. The total must match the reported filled quantity. Only open orders of types other than
  `LIMIT` allow a higher total, up to the reported order quantity. If the total falls outside these limits,
  `QueryOrder` emits neither status nor fills.

For a Futures `LIMIT` order with a pending cancel and no pending amendment, `QueryOrder` defers recovery
if Binance reports a larger open order and the filled quantity reaches or exceeds the cached order
quantity. A later query can recover the trades once the cancel resolves or Binance reports a terminal status.

#### Futures order status reports

When a conditional order reports fills, the adapter requires a distinct matching-engine child order ID.
For those fills, it also requires the child's quantity if the order is reduce-only, closes a hedge-mode
position, or lacks a position side.

- **Single-order status** returns only an order report. When the Algo Service supplies a child ID,
  `generate_order_status_report` looks up the child. The request fails if required details are missing
  or the filled quantity exceeds the order quantity.
- **Open orders** come from the regular and conditional open-order lists. With `open_only` enabled,
  `generate_order_status_reports` matches the lists by symbol and child ID. It combines the parent's
  client order ID with the child's status and quantity without a separate child-order request.

If a matching child fails validation or an active order lacks required child details, the open-order check
or startup mass status request fails. With `open_only` enabled, the adapter skips closed conditional orders
that lack required child details.

#### Futures position checks

Set `LiveExecutionEngineConfig.position_check_interval_secs` to a positive value to enable periodic
[position checks](../concepts/execution/reconciliation_runtime.md#position-checks). They are off by default.
When the live node detects a position discrepancy, it can request trades before the private stream
acknowledges an order.

The adapter looks up missing venue order IDs by client order ID. For triggered conditional orders,
it requires the matching engine's child order ID. For reduce-only orders, it also checks the quantity
because Binance can reduce the size before execution.

- **Order update required.** Before deferring fills, the adapter can acknowledge a `SUBMITTED` order
  or update the venue order ID or quantity.
- **Trade attribution unresolved.** If a trade could belong to an unresolved order, the adapter sends
  no order updates.

In both cases, the fill request returns an error. The live node discards the batch for that instrument
and account. A later check can retry if the discrepancy persists.

#### Futures recovery with Rust report tasks

The live node links fill requests to position checks automatically. Rust callers can request recovery directly.

1. Create a `generate_position_status_reports_task` without instrument or time filters. Use a fresh command ID
   for each check. Await `collection`, then call `finish` on the core thread. The last successful `finish`
   of an unfiltered position task on that client sets the current ID. It remains current until another
   check replaces it or the session ends.
1. On the same client, create a `generate_fill_reports_task` with an `instrument_id`, a `correlation_id`
   matching the current ID, and no `venue_order_id`. Several instruments can share the ID. If the ID
   is already stale at task creation, the task reads history only.
1. Await `collection`, then call `finish` on the core thread. If the ID became stale after task creation,
   `finish` returns an error without emitting order updates or returning fills.

Other fill tasks read history only. Direct calls to `generate_position_status_reports`
leave the recorded ID unchanged, and `generate_fill_reports` reads history even with a matching ID.

#### Startup recovery

Mass status combines open orders with available closed-order history for orders created within the
reconciliation lookback window. Orders created before that window can be missed even if they fill within it.
Historical USD-M conditional orders retain their original client order IDs and order types when their parent
orders appear in the queried history.

For instruments without open orders or saved state, select them through `load_ids` with `load_all=False`,
the provider's `symbols` filter, or `external_order_instrument_ids`. Broad `bases`, `quotes`, and
`contract_types` filters alone do not add instruments to the startup history requests.

History requests run sequentially per instrument. Long lookbacks, many instruments, or heavy order activity
can exceed the node's default 30-second `timeout_reconciliation`. Use a bounded `reconciliation_lookback_mins`
and increase that timeout when needed. With no lookback, Spot scans all available order history; Futures
applies the 88-day window described below.

On Spot, an order-history failure drops that instrument's historical orders and marks the snapshot
incomplete. Open orders, fills, and other instruments' historical orders remain available.
A failed fill-history request fails mass status.

Spot startup history updates order facts only, including when `reconciliation_lookback_mins` is unset.
Position recovery requires saved owned orders and positions in the configured cache backing store.
Wallet balances do not establish ownership of individual positions. Startup history does not create missing
Spot positions or advance stale saved positions.

On USD-M and COIN-M Futures, the adapter can link a closed conditional order from the open-order list
to a child in the instrument's order history even if the parent predates the lookback window.

The start of Futures mass-status collection sets the upper bound for historical order updates and fill times.

- **Incomplete snapshot.** After successful active-order and position reads, the adapter keeps open orders,
  positions, and recovered history. It sets `reports_complete` to `false` if a required history read fails,
  a historical record cannot be parsed or resolved, or historical links are missing or conflicting.
  Each historical fill needs a matching order report or linked cached order. The adapter omits orders
  and fills with conflicting links.
- **Failed request.** Mass status fails if the adapter finds conflicting links for an active order or
  cannot parse or construct the commission for a required fill.

#### Futures history retention

Binance omits canceled or expired Futures orders with no fills once their creation time is more than three
days old. It also omits orders created more than 90 days ago. Binance can omit these orders without an
error, so `reports_complete` can be `true` when they are missing.

Binance retains USD-M and COIN-M account trades for the past three months. Binance does not define whether
this means calendar months or a fixed duration. Thus, the adapter uses the most recent 88 days as its complete
Futures fill-history window.

For a loaded instrument, `generate_fill_reports` rejects an explicit start before that window. The
boundary uses the command's `ts_init`, capped so it can trail the current client time by no more than
12 hours. An end time also requires a start time.

`generate_fill_reports` returns no fills when the request omits `instrument_id` or names an instrument
outside the client's venue, product, or configured instrument selection. It fails for an in-scope
instrument without a loaded definition.

For mass status, an unset `reconciliation_lookback_mins` or a value longer than the complete window applies
that window. The returned `ExecutionMassStatus` sets `lookback_start` to the applied boundary and
`reports_complete` to `false`. See the
[mass-status history contract](../concepts/execution/reconciliation.md#mass-status-history-contract). Binance
Spot is unaffected. See the Binance
[Futures change log](https://developers.binance.com/en/docs/products/derivatives-trading-usds-futures/change-log).

### Contingent orders

| Feature            | Spot | USDT Futures | Coin Futures | Notes                                        |
| ------------------ | ---- | ------------ | ------------ | -------------------------------------------- |
| Order lists        | ✓    | ✓            | ✓            | Spot OCO lists; Futures independent batches. |
| OCO orders         | ✓    | -            | -            | Spot only, via `orderList/oco`.              |
| Bracket orders     | -    | -            | -            | *Planned*. Currently denied at submission.   |
| Conditional orders | ✓    | ✓            | ✓            | Stop and market-if-touched orders.           |

For Binance Global Spot, SBE list-status events supply a missing `OrderAccepted` with the venue order ID
for tracked children when a list starts executing. A list rejection with a venue reason supplies
`OrderRejected` for children that have not been accepted or filled. Child execution reports drive fills,
cancellations, expirations, and other terminal states.

### Order parameters

Customize individual orders by supplying a `params` dictionary when calling
`Strategy.submit_order` (Python) or passing `Params` via `submit_order_with` (Rust). The Binance
execution clients recognize:

| Parameter        | Type   | Products          | Purpose                                          | Restrictions                                                                              |
| ---------------- | ------ | ----------------- | ------------------------------------------------ | ----------------------------------------------------------------------------------------- |
| `price_match`    | `str`  | USDT/COIN Futures | Delegate price selection to Binance.             | `LIMIT` only; not with `post_only`.                                                       |
| `close_position` | `bool` | USDT/COIN Futures | Close the whole position when the trigger fires. | `StopMarket` and `MarketIfTouched` only; requires `reduce_only=true`; not in order lists. |
| `rpi`            | `bool` | USDT Futures      | Submit a Retail Price Improvement order.         | `LIMIT` only; requires `post_only=true`; individual orders only.                          |

See [Price match](#price-match), [RPI](#rpi), and [Close position](#close-position) for the full
behavior.

### Price match

Binance Futures supports BBO (Best Bid/Offer) price matching via the
`priceMatch` parameter, which delegates price selection to the exchange. Limit
orders dynamically join the order book at optimal prices without specifying an
exact price level.

With `price_match`, submit a limit order with a reference price for local risk checks. Binance determines the
working price from the market state and price match mode.

#### Valid price match values

| Value         | Behavior                                                       |
| ------------- | -------------------------------------------------------------- |
| `OPPONENT`    | Join the best price on the opposing side of the book.          |
| `OPPONENT_5`  | Join the opposing side price but allow up to a 5-tick offset.  |
| `OPPONENT_10` | Join the opposing side price but allow up to a 10-tick offset. |
| `OPPONENT_20` | Join the opposing side price but allow up to a 20-tick offset. |
| `QUEUE`       | Join the best price on the same side (stay maker).             |
| `QUEUE_5`     | Join the same-side queue but offset up to 5 ticks.             |
| `QUEUE_10`    | Join the same-side queue but offset up to 10 ticks.            |
| `QUEUE_20`    | Join the same-side queue but offset up to 20 ticks.            |

:::info
For more details, see the [official documentation](https://developers.binance.com/docs/derivatives/usds-margined-futures/trade/rest-api).
:::

#### Event sequence

When an order is submitted with `price_match`:

1. Nautilus sends the order with the `priceMatch` parameter and omits the limit price from the API
   request.
2. Binance accepts the order and determines the actual working price.
3. Nautilus generates an `OrderAccepted` event.
4. If the Binance-accepted price differs from the reference price, Nautilus generates an
   `OrderUpdated` event with the actual working price.
5. The order price in the Nautilus cache now matches the Binance-accepted price.

#### Example

```python
order = strategy.order_factory.limit(
    instrument_id=InstrumentId.from_str("BTCUSDT-PERP.BINANCE"),
    order_side=OrderSide.BUY,
    quantity=Quantity.from_int(1),
    price=Price.from_str("65000"),  # Reference price for local risk checks
)

strategy.submit_order(
    order,
    params={"price_match": "QUEUE"},
)
```

:::note
If Binance accepts the order at a different price (e.g. 64,995.50), you
receive an `OrderAccepted` event followed by an `OrderUpdated` event with
the new price.
:::

### RPI

Binance RPI (Retail Price Improvement) uses `timeInForce=RPI`. It is post-only and only matches eligible
retail orders from the Binance App or Web.

Nautilus exposes it through the Binance-specific `rpi` parameter. Use it only with a USD-M LIMIT order whose
`post_only=true`. It is supported only for individual `SubmitOrder` commands. `SubmitOrderList` is denied.
Without `rpi`, regular post-only orders continue to use `GTX`. See Binance's
[USD-M Futures API definitions](https://developers.binance.com/docs/derivatives/usds-margined-futures/common-definition)
for venue details.

RPI is available only for symbols whose `permissionSets` contains `RPI` in the `GET /fapi/v1/exchangeInfo`
response. Check symbol eligibility before submitting an RPI order. See Binance's
[RPI guide](https://www.binance.com/en/support/faq/detail/92c83c53173947c4a44f9a7277c3b9ce).

The Rust example assumes `order` is a post-only LIMIT order for an eligible symbol. For Python,
set `instrument_id` to an eligible instrument and choose `quantity` (`Quantity`) and `price` (`Price`)
that meet its trading rules.

```rust tab="Rust"
use nautilus_core::params::Params;

let params = Params::new([("rpi".to_string(), true.into())].into());
self.submit_order_with(order).params(params).call()?;
```

```python tab="Python"
order = strategy.order_factory.limit(
    instrument_id=instrument_id,
    order_side=OrderSide.BUY,
    quantity=quantity,
    price=price,
    post_only=True,
)

strategy.submit_order(order, params={"rpi": True})
```

### Close position

Binance Futures conditional orders support `closePosition`, which closes the entire position
when the trigger fires. Binance resolves the quantity server-side from the current position
size at trigger time. See the official
[USD-M Algo Service API](https://developers.binance.com/docs/derivatives/usds-margined-futures/trade/rest-api/New-Algo-Order)
and [COIN-M Algo Service API](https://developers.binance.com/docs/derivatives/coin-margined-futures/trade/rest-api/New-Algo-Order).

Unlike `reduce_only`, `closePosition` adapts to position size changes, and Binance
auto-cancels the order when the position is closed by other means.

Set `reduce_only=true` on the Nautilus `StopMarket` or `MarketIfTouched` order, then pass
`close_position=true` in its `params`. The reduce-only flag records the order's closing intent and
is required for the order to pass while the trading state is `REDUCING`. The adapter translates
this combination into Binance's close-all instruction and rejects `close_position` in order lists.

Allow Binance whole-position exits in the risk engine configuration:

```python
from nautilus_trader.adapters.binance import BINANCE_VENUE
from nautilus_trader.config import LiveRiskEngineConfig

risk_engine = LiveRiskEngineConfig(
    full_position_exit_venues=[BINANCE_VENUE],
)
```

The allowlist defaults to empty. Without this entry, the placeholder quantity receives the same
minimum quantity, maximum quantity, and notional checks as an ordinary order. Pass the open
position ID when submitting the order so the risk engine can verify that the exit reduces it.

```rust tab="Rust"
let params = Params::new([("close_position".to_string(), true.into())].into());
self.submit_order_with(order)
    .position_id(position.id)
    .params(params)
    .call()?;
```

```python tab="Python"
strategy.submit_order(
    order,
    position_id=position.id,
    params={"close_position": True},
)
```

:::info
The Nautilus order must set `reduce_only=true`, but Binance does not permit its `reduceOnly` field
with `closePosition=true`. The adapter therefore sends `closePosition=true` while omitting
`quantity` and `reduceOnly` from the Binance request. In Hedge Mode, it also sends the closing
`positionSide`.

For an allowlisted venue, the risk engine still validates quantity precision and positivity,
the trigger price, the order shape and side, and the linked open position. It does not apply
minimum or maximum quantity and notional bounds to the placeholder quantity.
:::

:::warning
Only add a venue when its configured execution client enforces whole-position closing semantics.
An execution client that does not interpret `close_position` may submit only the placeholder
quantity through its standard reduce-only path instead of closing the whole position.
:::

### Trailing stops

For trailing stop market orders on Binance:

- Use `activation_price` (optional) to specify when the trailing mechanism activates.
- When omitted, Binance uses the current market price at submission time.
- Use `trailing_offset` for the callback rate, with `TrailingOffsetType.BASIS_POINTS`. The adapter
  rejects any other offset type, and rejects a callback rate outside Binance's 0.1% to 10% range.

:::warning
Do not use `trigger_price` for trailing stop orders: it will fail with an
error. Use `activation_price` instead.
:::

## Link & Trade

The adapter prefixes supported client order IDs with the NautilusTrader integration ID for
Binance's [Link and Trade](https://www.binance.com/en/support/faq/detail/a78a065d0c4846aaa1af474d8e712ab9)
program. No user configuration is required.

The adapter compresses outgoing `ClientOrderId` values to fit Binance's 36-character limit and
decodes incoming events before they reach strategies. Supported formats include numeric factory
IDs, UUIDs, and hyphenated factory IDs with a short alphanumeric trader or strategy tag, such as
`O-20260922-160119-V2-000-8`.

The short-tag format supports one or two ASCII letters or digits in one tag. The other tag must
be a numeric value in `[0, 1023]`, padded to at least three digits. Its count supports `[0, 4194303]`
without leading zeros, and timestamps span `[2020-01-01 00:00:00, 2156-02-07 06:28:15]` UTC.
Enabling `use_uuid_client_order_ids` is optional.

Custom IDs of at most 24 bytes need no compression. For longer unsupported IDs, the adapter logs
a warning and sends the original ID without a prefix.
Binance's length and character restrictions still apply.

### Existing orders after an upgrade

Existing numeric, UUID, and raw-prefixed encodings remain unchanged. The decoder also accepts
historical unprefixed IDs. When an existing-order operation has a short-tag ID but no venue order
ID, the adapter queries both its encoded form and the historical unprefixed form. If these identify
separate orders, it rejects the operation as ambiguous.

Modifications and cancellations use the recovered venue order ID. Spot replacements reuse the
existing wire client order ID, including for orders submitted
with a historical unprefixed ID. These lookups also apply when the mutation uses WebSocket transport.

### Decoding client order IDs

When querying Binance directly (REST API, web UI, or your own HTTP code), the
`clientOrderId` field contains the encoded form. Two utility functions recover
the original Nautilus `ClientOrderId`:

```python
from nautilus_trader.adapters.binance import (
    decode_binance_futures_client_order_id,
    decode_binance_spot_client_order_id,
)

# Encoded ID from a Binance REST response or the web UI
encoded = "x-TD67BGP9-T0000000000000"
original = decode_binance_spot_client_order_id(encoded)
# Returns "O-20200101-000000-000-000-0"

# Futures equivalent
encoded_futures = "x-aHRE4BCj-T0000000000000"
original_futures = decode_binance_futures_client_order_id(encoded_futures)
# Returns "O-20200101-000000-000-000-0"
```

Strings without the integration prefix pass through unchanged, so these are safe
to call on any `clientOrderId` value.

:::note
The adapter decodes automatically wherever it returns Nautilus types such as `OrderStatusReport`.
Manual decoding is only needed when working outside the adapter: direct REST queries, the Binance
web UI, or raw venue payloads.
:::

## Order books

Order books can be maintained at full or partial depths. The diff-depth stream and its update
rate differ by product and Spot transport:

| Product / transport | Diff-depth stream                          | Update rate               |
| ------------------- | ------------------------------------------ | ------------------------- |
| Spot SBE            | `<symbol>@depth`                           | 10ms                      |
| Spot JSON           | `<symbol>@depth` or `<symbol>@depth@100ms` | 100ms (default) or 1000ms |
| Futures             | `<symbol>@depth@0ms`                       | 0ms (default)             |

Book subscriptions emit snapshots, whether seeded from REST or received as partial-depth frames,
with these flags:

- Every snapshot delta carries `F_SNAPSHOT`, and the final delta carries `F_SNAPSHOT | F_LAST`.
- A snapshot without levels is a lone `Clear` that empties the book.

Native `OrderBookDepth` subscriptions require `L2_MBP` and support up to 20 levels per side, with
10 levels by default. They use the 20-level partial-book stream and limit each published snapshot
to the requested depth. Native depth and delta subscriptions share that stream when both request
20-level source data; unsubscribing either consumer leaves the other active. A conflicting delta
depth or update speed requires unsubscribing before changing the stream.
Native depth also publishes companion snapshot deltas. It cannot share an instrument with an
`L1_MBP` delta subscription.

### Futures L2 subscriptions

The `L2_MBP` subscription depth selects the stream:

| Depth                       | Stream                         | Book source               |
| --------------------------- | ------------------------------ | ------------------------- |
| 5, 10, or 20                | `<symbol>@depth<levels>@100ms` | Snapshot in each message  |
| None, 50, 100, 500, or 1000 | `<symbol>@depth@0ms`           | REST snapshot, then diffs |
| Any other                   | None                           | Rejected                  |

- **Partial depth**: Binance provides partial-depth streams only at 5, 10, and 20 levels. Each message
  snapshots both sides with a `Clear` delta followed by the snapshot levels. Thus, it removes absent prices
  and keeps at most the requested number of levels per side. These subscriptions never request a REST
  snapshot, including after reconnects.
- **Diff depth**: The depth limits the initial, reconnect, and recovery REST snapshots, not the maintained
  book. Omitting it selects a 1000-level snapshot. Later updates can add levels beyond that depth.

The `OrderBook.bids(depth=...)` and `OrderBook.asks(depth=...)` accessors limit their returned
results without removing stored levels. Unsubscribe before changing an instrument's subscription
depth.

### Spot L2 subscriptions

Spot partial-depth subscriptions deliver self-contained top-N snapshots. The supported depths
depend on the [Spot market data mode](#spot-market-data-mode):

| Depth                                   | JSON                     | SBE                |
| --------------------------------------- | ------------------------ | ------------------ |
| 5 or 10                                 | `<symbol>@depth<levels>` | Rejected; use JSON |
| 20                                      | `<symbol>@depth20`       | `<symbol>@depth20` |
| None (diff depth)                       | `<symbol>@depth`         | `<symbol>@depth`   |
| Any other, including 50, 100, 500, 1000 | Rejected                 | Rejected           |

JSON streams add `@100ms` to these stream names by default. Use `params={"update_speed": 1000}`
to select 1000ms updates without the suffix (see [Spot market data mode](#spot-market-data-mode)).

- Rejected depths fail before subscription. In JSON mode the error lists the valid depths.
- Diff-depth subscriptions are seeded by a 5000-level REST snapshot.
- Unsubscribe before changing an instrument's subscription depth or update speed. Conflicting subscriptions
  are rejected until you unsubscribe.

### L1 top-of-book subscriptions

`L1_MBP` subscriptions require depth 1 and use the Spot `bestBidAsk` or `bookTicker`
stream and the Futures `bookTicker` stream. Each update emits the normal `QuoteTick`
and a two-sided `OrderBookDeltas` batch with `F_MBP` flags so a managed L1 book receives
the same top-of-book state.

Quote and L1 subscriptions share the venue stream through reference counting. The client
rejects concurrent L1 and L2 subscriptions for the same instrument.

### Snapshot requests

An explicit order-book snapshot request fetches a single book over REST. The adapter rejects
explicit depths outside the following limits.

- Global Spot accepts depths in [1, 7500] per side on Live, Testnet, and Demo.
- Binance US Spot accepts depths in [1, 5000] per side.
- Futures accepts depths 5, 10, 20, 50, 100, 500, or 1000.

Binance uses a limit of 100 levels per side if you omit the Spot depth.
Binance returns fewer levels when the book has fewer prices.

See the venue's [Global Spot depth limits and weights](https://developers.binance.com/en/docs/catalog/core-trading-spot-trading/api/rest-api/market#order-book)
and [Binance US depth limits and weights](https://docs.binance.us/#get-order-book-depth).

### Snapshot synchronization and recovery

Futures diff-depth subscriptions and Spot `L2_MBP` subscriptions without an explicit depth keep the diff-depth
stream subscribed. They seed the book from a REST snapshot through the
[shared book recovery machinery](../developer_guide/adapters.md#order-book-recovery-ownership).

#### Synchronization

Synchronization starts at the first diff after a subscription or data WebSocket reconnect:

1. Diffs are buffered and a REST snapshot is requested.
1. Buffered diffs covered by the snapshot's `lastUpdateId` are dropped.
1. The remaining diffs must continue from the snapshot. Otherwise another snapshot is requested.
1. The snapshot is sent to the `DataEngine`, followed by the remaining buffered diffs. A buffered
   diff received before the snapshot takes the snapshot's `ts_init`, so replayed diffs never sort
   before the snapshot. A Spot REST snapshot uses the first replayed diff's event time.
   If no diff is replayed, the snapshot uses the latest buffered diff's event time when it
   precedes local receipt time.
1. Each later diff is validated against the previous one before it is sent.

Each diff must continue from the snapshot or the previous diff:

| Product | First diff after the snapshot | Later diffs           |
| ------- | ----------------------------- | --------------------- |
| Spot    | `U <= lastUpdateId + 1`       | `U <= previous u + 1` |
| Futures | `U <= lastUpdateId <= u`      | `pu == previous u`    |

A diff that breaks these rules is a sequence gap: book output stops, diffs are buffered, and a
fresh snapshot is requested without resubscribing. A diff that fails to parse surfaces as a gap on
the next diff.

#### Recovery limits

- **Snapshot timeout**: `book_snapshot_timeout_secs` (default **10 seconds**) bounds each snapshot
  request. Set it to `0` to leave requests to the HTTP client timeout.
- **Retry budget**: Each recovery makes **up to eight snapshot attempts within 180 seconds**, with exponential
  backoff and jitter. It then retries at an interval that doubles from one minute to fifteen minutes. A
  permanent request failure moves straight to that interval.
- **Reconnects**: A reconnect restarts synchronization from the new stream and keeps a running recovery with
  its remaining budget. A recovery waiting between attempts after its budget retries at once. That recovery's
  next snapshot can seed the book before the new stream delivers a diff. The first diff must then continue
  from the snapshot.
- **Persistent failures**: Recovery continues until a snapshot bridges the buffered diffs or the
  book is unsubscribed. Other books continue independently.

#### Snapshot pacing

Within each data client, explicit snapshot requests and order book recovery share a snapshot budget.
Both count toward the [general REST quota](#adapter-pacing). During a burst of resyncs, such as after
a reconnect, the client waits for enough snapshot weight before sending each request.

| Product | Snapshot budget  | Burst (half the budget) | Default recovery snapshot cost |
| ------- | ---------------- | ----------------------- | ------------------------------ |
| Spot    | 3,000 per minute | 1,500                   | 250 (5000 levels)              |
| Futures | 1,200 per minute | 600                     | 20 (1000 levels)               |

Futures recovery cost scales with the configured diff-depth subscription depth.

- Waiting for the first snapshot-pacer reservation does not consume recovery attempts or the 180-second budget.
  After that reservation, REST quota and cooldown waits count against the snapshot timeout.
- A Global Spot request for [5001, 7500] levels costs 500 per attempt.
- Each HTTP attempt, including retries, spends snapshot weight immediately before transmission.
  Queued reservations do not accumulate send credit during a cooldown. An unsent attempt releases its
  reservation on cancellation, timeout, or failure.
- HTTP retries wait for weight inside the read attempt timeout and, during book recovery, the snapshot
  timeout. A retry can time out while waiting for weight.

Direct calls to `BinanceSpotHttpClient::request_book_snapshot` use only the general REST quota.

### Live recovery validation

The `binance-book-stress` harness is a development tool for changes to book synchronization and recovery. It
connects to the selected product's market data and submits no orders. It checks emitted books against the book
stream contract and two independent oracles:

- The venue's `<symbol>@depth20@100ms` stream at matching update IDs.
- A reference book rebuilt from raw diffs and forwarded REST snapshots.

The harness drops diffs to force gaps, fails, delays, and rejects REST snapshots, cuts and freezes
connections, requests reconnects, and churns subscriptions. Its REST proxy refuses snapshot requests
before venue request weight nears its limit, and a run fails if the venue throttles it.

From the repository root, run:

```bash
CARGO_BUILD_JOBS=16 bash scripts/strip-adapter-env.bash \
  cargo test -p nautilus-binance --features examples --test binance-book-stress -- --product futures
```

`--product` selects the venue:

| Product          | Venue                                                                       |
| ---------------- | --------------------------------------------------------------------------- |
| `spot` (default) | Spot mainnet JSON streams.                                                  |
| `spot-sbe`       | Spot mainnet SBE streams; reads `BINANCE_API_KEY` and `BINANCE_API_SECRET`. |
| `futures`        | USD-M testnet.                                                              |
| `coinm`          | COIN-M testnet.                                                             |

Run `spot-sbe` without `strip-adapter-env.bash`, which unsets the API key it needs.

`--scenario` selects the run:

- `churn` (default): rotates gap, reconnect, subscription churn, cut, and freeze faults.
- `boundaries`: probes snapshot deadlines, retry exhaustion into the retry ceiling, and a
  permanent rejection.
- `resubscribe`: races an unsubscribe with an immediate resubscribe once per round.
- `quiet`: watches thinly traded books, one round per minute.
- `crowd`: subscribes liquid books and reconnects once per round so snapshot pacing engages.

`--timeout` sets the snapshot timeout in seconds, where `0` disables snapshot deadlines, and
`--rounds` sets the number of rounds (14 by default). `--books` sets how many books `quiet` and
`crowd` select by 24-hour trade count (4 by default).

The harness requires access to the selected product's REST API and WebSocket market data streams.
Automated book lifecycle tests use local mock servers. See
[Stress harnesses](../developer_guide/spec_data_testing.md#stress-harnesses) for the shared flags
and output format.

## Quote timestamps

The `ts_event` field on `QuoteTick` differs between transports. Spot SBE uses the
microsecond event timestamp. Spot public JSON `bookTicker` messages can omit an event
timestamp, in which case the adapter uses `ts_init`. Futures uses the transaction time.

## Bars and historical market data

Spot supports one-second klines for subscriptions and historical requests. Real-time
Spot kline subscriptions require `spot_market_data_mode=Json` because Binance does not
publish kline or ticker streams over Spot SBE. Binance Futures rejects second-level
klines because the Futures API does not offer them.

Closed venue klines emit a core `Bar` and a `BinanceBar` custom-data event. `BinanceBar` retains quote volume,
trade count, taker-buy base volume, and taker-buy quote volume. Historical core bar requests return `Bar`.
Request `BinanceBar` custom data with `bar_type` metadata to retain the extended fields in historical
responses.

Real-time trade subscriptions use the individual `<symbol>@trade` stream on Spot and the
`<symbol>@aggTrade` stream on Futures.

Set `use_usdm_raw_trades=True` on a USD-M data client to subscribe to the raw `<symbol>@trade`
stream on the `/public` route instead. Binance does not list this stream in its USD-M
documentation, so aggregate trades remain the default. Binance publishes raw trades at their trade
time, while it batches aggregate trades every 100 ms, so an aggregate trade can arrive up to about
150 ms later. Each raw trade emits one `TradeTick` with the venue trade ID. An aggregate trade
combines fills at one price and taker side into one `TradeTick` with the aggregate trade ID, so
tick counts and trade IDs differ between the two settings. The adapter skips insurance fund, ADL,
and zero-quantity `NA` messages, which the aggregate stream does not include. Spot and COIN-M
clients reject the option.

Historical trade requests accept a limit of up to 1000 records. Requests without time bounds use the
recent-trades endpoint. Supplying either bound selects aggregate trades. The `use_usdm_raw_trades`
option applies only to subscriptions.

Spot passes the supplied bounds to `/api/v3/aggTrades`. On Futures, each supplied bound can be at most
48 hours old. When both Futures bounds are supplied, the range must be shorter than one hour.

Historical trades use the venue event time for both `ts_event` and `ts_init`. The response has its own
`ts_init` from the adapter clock.

Each accepted request completes once with its original request ID. Success returns a trade batch, which
is empty if no trades match. An error or cancellation completes the request with a failure.

Historical core `Bar` and custom `BinanceBar` requests require externally aggregated `LAST` time bars
and use the corresponding venue kline endpoint. Internally aggregated bars are built by the `DataEngine`
from raw trade, quote, or source-bar responses through the `bar_types` request parameter. The Binance
data client does not aggregate them.

Historical `Bar` and `BinanceBar` rows keep the venue's inclusive kline close time as `ts_event`.
The row's `ts_init` marks the exact close boundary, one microsecond after `ts_event` for SBE REST
and one millisecond after `ts_event` for JSON REST. The Global Spot data client uses SBE for historical
klines in either WebSocket mode. Binance US Spot and Binance Futures use JSON.

A row is eligible when its `ts_init` is at or before the adapter clock and within any supplied inclusive
request bounds. The response has its own `ts_init` from the adapter clock.

The maximum request `limit` is 1000 on Spot and 1500 on USD-M and COIN-M Futures. The client refuses
requests that exceed the limit or arrive during shutdown. Each accepted request completes once with its
original request ID. A successful response contains only closed klines and is empty if none match.
Fetch errors, decode errors, and cancellation complete the request with a failure. If row conversion
fails partway through a batch, the failure includes the usable closed klines converted before the error.

## Binance specific data

Bars, mark prices, index prices, and funding rates are subscribed to in the normal way. The custom
data types below expose additional venue-specific fields that the core data types do not carry.

Binance Futures mark-price payloads preserve the venue `P` estimated settlement price in
`BinanceFuturesMarkPriceUpdate`. Nautilus also emits standard mark-price, index-price, and
funding-rate updates from the same stream. The optional USD-M `ap` moving-average field is
parsed at the transport boundary but is not exposed as domain or custom data.

### `BinanceSpotTicker`

Spot 24-hour ticker custom data requires public JSON market-data mode and an
`instrument_id` metadata value:

```python
from nautilus_trader.adapters.binance import BinanceSpotTicker
from nautilus_trader.model import ClientId
from nautilus_trader.model import DataType

self.subscribe_data(
    data_type=DataType(
        BinanceSpotTicker.__name__,
        metadata={"instrument_id": "BTCUSDT.BINANCE"},
    ),
    client_id=ClientId.from_str("BINANCE"),
)
```

The adapter subscribes to the instrument `@ticker` stream. SBE mode rejects this
subscription because Binance Spot SBE does not provide the stream.

### `BinanceFuturesTicker`

Subscribe to 24-hour ticker statistics for a specific Futures instrument:

```python
from nautilus_trader.adapters.binance import BinanceFuturesTicker
from nautilus_trader.model import ClientId
from nautilus_trader.model import DataType

client_id = ClientId.from_str("BINANCE")

self.subscribe_data(
    data_type=DataType(
        BinanceFuturesTicker.__name__,
        metadata={"instrument_id": "BTCUSDT-PERP.BINANCE"},
    ),
    client_id=client_id,
)
```

The adapter subscribes to the instrument `@ticker` stream and emits `BinanceFuturesTicker` custom data with
`metadata={"instrument_id": "<instrument_id>"}`. Ticker custom data requires `instrument_id`. All-market
ticker subscriptions are not supported.

### `BinanceFuturesMarkPriceUpdate`

Subscribe to `BinanceFuturesMarkPriceUpdate` (including funding rate info)
from your actor or strategy:

```python
from nautilus_trader.adapters.binance import BinanceFuturesMarkPriceUpdate
from nautilus_trader.model import DataType
from nautilus_trader.model import ClientId

# In your `on_start` method
self.subscribe_data(
    data_type=DataType(
        BinanceFuturesMarkPriceUpdate.__name__,
        metadata={"instrument_id": str(self.instrument.id)},
    ),
    client_id=ClientId("BINANCE"),
)
```

Received `BinanceFuturesMarkPriceUpdate` objects are passed to your `on_data`
method wrapped in `CustomData`. Unwrap the payload with `data.data` and check its
type, as this method handles all custom/generic data.

```python
from nautilus_trader.adapters.binance import BinanceFuturesMarkPriceUpdate
from nautilus_trader.model import CustomData


def on_data(self, data: CustomData) -> None:
    # Unwrap the payload, then check its type
    payload = data.data
    if isinstance(payload, BinanceFuturesMarkPriceUpdate):
        self.log.info(
            f"{payload.instrument_id} mark_price={payload.mark_price} "
            f"funding_rate={payload.funding_rate}",
        )
```

### `BinanceFuturesLiquidation`

Subscribe to liquidation updates for either:

- a specific instrument (`<symbol>@forceOrder`), or
- all symbols (`!forceOrder@arr`) by omitting `instrument_id`.

```python
from nautilus_trader.adapters.binance import BinanceFuturesLiquidation
from nautilus_trader.model import ClientId
from nautilus_trader.model import DataType

client_id = ClientId.from_str("BINANCE")

# Instrument-specific
self.subscribe_data(
    data_type=DataType(
        BinanceFuturesLiquidation.__name__,
        metadata={"instrument_id": "BTCUSDT-PERP.BINANCE"},
    ),
    client_id=client_id,
)

# All-market (no instrument_id metadata)
self.subscribe_data(
    data_type=DataType(BinanceFuturesLiquidation.__name__),
    client_id=client_id,
)
```

For instrument-specific subscriptions, `CustomData.data_type` includes
`metadata={"instrument_id": "<instrument_id>"}`. For all-market subscriptions,
the data type has no metadata.

When both modes are subscribed concurrently, all-market takes precedence. The
adapter suspends per-symbol liquidation streams while all-market is active, and
restores active per-symbol streams after all-market is unsubscribed.

### Futures open interest

Open interest is request-only. Both types require
`instrument_id` metadata, and `BinanceFuturesOpenInterestHist` also requires a Binance `period` string such as
`"5m"`:

```python
from nautilus_trader.adapters.binance import BinanceFuturesOpenInterest
from nautilus_trader.adapters.binance import BinanceFuturesOpenInterestHist
from nautilus_trader.model import ClientId
from nautilus_trader.model import DataType

client_id = ClientId.from_str("BINANCE")

# Current open interest snapshot
self.request_data(
    data_type=DataType(
        BinanceFuturesOpenInterest.__name__,
        metadata={"instrument_id": "BTCUSDT-PERP.BINANCE"},
    ),
    client_id=client_id,
)

# Historical open interest series
self.request_data(
    data_type=DataType(
        BinanceFuturesOpenInterestHist.__name__,
        metadata={"instrument_id": "BTCUSDT-PERP.BINANCE", "period": "5m"},
    ),
    client_id=client_id,
)
```

`BinanceFuturesOpenInterestHist` returns a batch of points, each carrying the summed open interest
and its notional value for one bucket. COIN-M history is keyed by pair and contract type, which
the adapter derives from the symbol for perpetuals and from the cached instrument definition for
delivery contracts.

Historical requests accept an optional `limit` of up to 500 rows. The client refuses larger limits.

Each accepted open interest request completes once with its original request ID. A historical request
succeeds with an empty batch if no rows match. Fetch errors, conversion errors, and shutdown
cancellation complete the request with a failure. If any historical points convert successfully,
a conversion failure includes them in a partial batch.

## Funding rates

The adapter emits `FundingRateUpdate` as a first-class data type through
`subscribe_funding_rates`. The data comes from the
[Mark Price Stream](https://developers.binance.com/docs/derivatives/usds-margined-futures/websocket-market-streams/Mark-Price-Stream)
WebSocket endpoint, which provides the current funding rate and next funding
time alongside mark and index prices. All three subscriptions
(`subscribe_mark_prices`, `subscribe_index_prices`, `subscribe_funding_rates`)
share a single `@markPrice@1s` stream with ref-counted subscription management.

The adapter also exposes the Mark Price Stream payload through
[`BinanceFuturesMarkPriceUpdate`](#binancefuturesmarkpriceupdate) custom data subscriptions.

Use `request_funding_rates` for historical funding rates. The endpoint is `GET /fapi/v1/fundingRate`
for USD-M and `GET /dapi/v1/fundingRate` for COIN-M. Both accept inclusive millisecond bounds.
See [USD-M funding rate history](https://developers.binance.com/docs/derivatives/usds-margined-futures/market-data/rest-api/Get-Funding-Rate-History)
and [COIN-M funding rate history](https://developers.binance.com/docs/derivatives/coin-margined-futures/market-data/rest-api/Get-Funding-Rate-History-of-Perpetual-Futures).

Each history row maps to a `FundingRateUpdate` with `ts_event` and `ts_init` set to the funding time.
The response uses the adapter clock for its own `ts_init`. The row's `next_funding_ns` is `None`
because the endpoint does not provide it.

The adapter rejects a `limit` above 1,000 before sending the request. Each accepted request
completes once with its original request ID.

- A successful query returns matching rows or an empty collection.
- A fetch error or shutdown cancellation completes the request as failed.
- If a row fails to decode or convert, the request fails and includes any successfully converted rows
  as a partial response.

For Binance, `FundingRateUpdate.interval` is `None`. The Mark Price Stream and funding rate history endpoint
do not include a funding interval field. Binance exposes `fundingIntervalHours` through the
[Get Funding Rate Info](https://developers.binance.com/docs/derivatives/usds-margined-futures/market-data/rest-api/Get-Funding-Rate-Info)
REST endpoint, but the adapter does not consume it.

## Instrument status polling

The data clients periodically poll Binance `exchangeInfo` to detect changes in
instrument trading status. When a symbol transitions between states (e.g.
Trading to Halt, or Trading to Delivering for a futures contract approaching
expiry), the adapter emits an `InstrumentStatus` event.

The polling interval defaults to 3,600 seconds (60 minutes) and is configurable
via `instrument_status_poll_secs` in the data client config. Set to `0` to
disable polling entirely.

On connect, the adapter caches statuses from exchange info without emitting events. On the first
status subscription the data engine sends for an instrument, the client emits its cached status
if available, even with polling disabled.
Later polls and instrument cache refreshes emit status changes. If a tracked symbol disappears from exchange
info after delisting or contract expiry, the adapter emits `NotAvailableForTrading`.

Status polling does not reload instrument definitions. The separate `update_instruments_interval_mins` task
loads the configured instruments and their statuses from one `exchangeInfo` response. It atomically replaces
the data client and WebSocket lookup maps, retaining cached definitions for symbols that still appear in
the response but have stopped trading. Then it updates the status snapshot and sends the refreshed
definitions to the data engine and execution client.

The default full refresh interval is 60 minutes. Set it to `0` to disable it. Disconnect cancels the task,
and reconnect starts one replacement task with a new cancellation token.

In data and execution configs, replace `instrument_refresh_interval_secs` with
`update_instruments_interval_mins`. Divide values that are multiples of 60 by 60. For other values,
choose a whole-minute interval. Keep `0` to disable refresh.

Instrument cache refreshes and status polls serialize their requests and snapshot updates so overlapping responses
cannot overwrite newer statuses or duplicate `InstrumentStatus` events. Each task keeps its own polling interval.
The adapter also orders subscription replay with these updates so a replay cannot publish an older cached status
after a newer one.

### Status mapping

#### Spot

| Binance status   | MarketStatusAction     |
| ---------------- | ---------------------- |
| Trading          | Trading                |
| EndOfDay         | Close                  |
| Halt             | Halt                   |
| Break            | Pause                  |
| CancelOnly       | Halt                   |
| NonRepresentable | NotAvailableForTrading |

Binance US polls the public JSON exchange info instead, which maps `TRADING` to `Trading`, `BREAK`
to `Pause`, and every other value to `NotAvailableForTrading`.

#### Futures (USD-M)

| Binance status    | MarketStatusAction |
| ----------------- | ------------------ |
| Trading           | Trading            |
| PendingTrading    | PreOpen            |
| PreTrading        | PreOpen            |
| PostTrading       | PostClose          |
| EndOfDay          | Close              |
| Halt              | Halt               |
| AuctionMatch      | Cross              |
| Break             | Pause              |
| PreDelivering     | PreClose           |
| Delivering        | Close              |
| Delivered         | Close              |
| PreSettle         | PreClose           |
| Settling          | Close              |
| Close             | Close              |
| TradingHalt       | Halt               |
| TradingCancelOnly | Halt               |

#### Futures (COIN-M)

| Binance status    | MarketStatusAction     |
| ----------------- | ---------------------- |
| Trading           | Trading                |
| PendingTrading    | PreOpen                |
| PreDelivering     | PreClose               |
| Delivering        | Close                  |
| Delivered         | Close                  |
| PreSettle         | PreClose               |
| Settling          | Close                  |
| Close             | Close                  |
| PreDelisting      | PreClose               |
| Delisting         | Suspend                |
| Down              | NotAvailableForTrading |
| TradingHalt       | Halt                   |
| TradingCancelOnly | Halt                   |

For USD-M and COIN-M, a `TRADING` perpetual with a positive `deliveryDate` before
2100-12-25 08:00 UTC emits `PreClose` with `is_trading = true`. Binance uses this delivery date
to announce a scheduled delisting while the contract still trades. A `TRADING` perpetual with
the placeholder date or a later value maps to `Trading`. Unknown or undocumented Futures
status values map to `NotAvailableForTrading`.

:::note
Only instruments that are in a tradable state at connect time are tracked.
Symbols that start in a non-trading state (e.g. halted at connect) do not
appear in the instruments cache, so status transitions for them are not
monitored.
:::

## Rate limiting

Binance uses an interval-based rate limiting system where request weight is
tracked per fixed time window (every minute, resetting at :00 seconds). Each
API endpoint has an assigned weight cost, and total weight usage is tracked
per IP address.

### Venue weight limits

Binance's own per-IP weight allowance, which the endpoint costs below draw from:

| Product          | Weight limit | Interval |
| ---------------- | ------------ | -------- |
| Spot/Margin      | 6,000        | 1 minute |
| Futures (shared) | 2,400        | 1 minute |
| Portfolio Margin | 6,000        | 1 minute |

USD-M and COIN-M share the Futures weight and order budgets.

### Endpoint weight costs

Binance charges these weights per request:

| Endpoint                  | Weight              | Notes                                                      |
| ------------------------- | ------------------- | ---------------------------------------------------------- |
| `/api/v3/order`           | 1                   | Spot order placement.                                      |
| `/api/v3/allOrders`       | 20                  | Spot historical orders (expensive).                        |
| `/api/v3/klines`          | 2                   | Fixed cost for supported limits.                           |
| `/api/v3/depth`           | 5, 25, 50, 250, 500 | Scales with `limit`. Binance US uses the first four tiers. |
| `/fapi/v1/order`          | 0                   | Futures order placement.                                   |
| `/fapi/v1/algoOrder`      | 0                   | Uses order-count limits.                                   |
| `/fapi/v1/allOrders`      | 5                   | Futures historical orders.                                 |
| `/fapi/v1/commissionRate` | 20                  | Futures commission rate query.                             |
| `/fapi/v1/klines`         | 1, 2, 5, 10         | Scales with `limit`; default costs 5.                      |
| `/fapi/v1/depth`          | 2, 5, 10, 20        | Scales with `limit`; 20 at 1000.                           |

USD-M Futures `POST /fapi/v1/order`, `POST /fapi/v1/algoOrder`, and `PUT /fapi/v1/order`
consume 1 from both `X-MBX-ORDER-COUNT-10S` and `X-MBX-ORDER-COUNT-1M`, without IP request weight.
COIN-M `POST /dapi/v1/order` and `POST /dapi/v1/algoOrder` also consume no IP request weight.
These requests can proceed when the local request-weight bucket is empty, subject to order-count
quota and shared REST cooldowns.

### WebSocket API limits

Binance charges connection weight to the per-IP `REQUEST_WEIGHT` budget for its request/response
WebSocket APIs, which handle order entry and user data operations. Market data streams have separate
limits.

| Product          | Connection weight       | IP request-weight budget                                  |
| ---------------- | ----------------------- | --------------------------------------------------------- |
| [Global Spot]    | 2 per connection        | Shared across WebSocket API connections from the same IP. |
| [USD-M Futures]  | 5 per handshake attempt | Shared across `ws-fapi` and `ws-fapi-mm`.                 |
| [COIN-M Futures] | 5 per handshake attempt | Shared with the REST API.                                 |

USD-M Futures has a separate REST request-weight budget. Binance also counts single and batch
order placement, modification, and cancellation over REST against the WebSocket API weight
budget, including requests with zero REST weight. REST and the WebSocket API share the per-UID
`ORDERS` limit.

Binance limits ping and pong frames to five per second on the USD-M and COIN-M Futures WebSocket
APIs. The [Spot WebSocket API keepalive rules] require a pong with the server ping's payload within
one minute.

[Global Spot]: https://developers.binance.com/en/docs/products/spot/web-socket-api#ip-limits
[Spot WebSocket API keepalive rules]: https://developers.binance.com/en/docs/products/spot/web-socket-api#general-api-information
[USD-M Futures]: https://developers.binance.com/en/docs/products/derivatives-trading-usds-futures/websocket-api-general-info#websocket-api-rate-limits
[COIN-M Futures]: https://developers.binance.com/en/docs/products/derivatives-trading-coin-futures/websocket-api-general-info#websocket-api-rate-limits

### Adapter pacing

The adapter applies continuous token bucket pacing and caps REST usage within each UTC minute.
Each supported HTTP endpoint consumes its published request weight before transmission. Retries
and history pages acquire their full weight for every attempt. Placements and applicable
modifications draw from the order-count buckets below.

| Product          | Request weight | Order operations                               |
| ---------------- | -------------- | ---------------------------------------------- |
| Spot             | 6,000/minute   | 10/second, 100,000-order burst at 1/day refill |
| Futures (shared) | 2,400/minute   | 300/10 seconds, 1,200/minute                   |
| Portfolio Margin | 6,000/minute   | 1,200/minute                                   |

The adapter caps each minute quota in the table. Binance tracks Spot unfilled orders over 10 seconds
and one day. The fixed minute cap covers Spot request weight only.

If a request exceeds the remaining budget, ordinary reads wait for the next UTC minute within
their timeout, subject to pacing and cooldowns. REST mutations fail locally as `RateLimitBlocked`.
Preparatory order-identity reads fail fast and do not retry.

The order-count buckets cover submit (including Spot replacement placement), OCO submit, batch
submit, algo submit, and USD-M modify and batch modify. Cancellations and COIN-M modifications
use the request bucket alone.
Non-order authenticated requests, such as leverage and margin-type changes and listen-key keepalives,
also use the request bucket alone. Portfolio Margin raw REST callers select whether to use order
quota. An OCO placement uses two units when order counting applies.
Futures data and execution clients share the request bucket for matching configurations.

The minute quotas use the host clock to identify the UTC minute. Keep the host clock synchronized
and monitor the venue's `X-MBX-USED-WEIGHT-*` and `X-MBX-ORDER-COUNT-*` headers.

Large history requests may still need manual pacing. Order book snapshot requests also wait on a
separate weight-aware budget. See [Snapshot pacing](#snapshot-pacing).

### USD-M funding and open-interest quotas

Binance sets two quotas per IP for
[funding history](https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/rest-api/market-data#get-funding-rate-history)
(`/fapi/v1/fundingRate`).

- **500 requests per 5 minutes** shared with `/fapi/v1/fundingInfo` when you omit `limit`
  (default 100) or set it to at most 200.
- **100 requests per 5 minutes** in a separate quota when you set `limit` above 200 (maximum 1,000).

The adapter counts each attempt it admits for a USD-M funding endpoint, including retries,
toward the applicable quota in a rolling 5-minute window. Replacing all matching clients in the
same process does not reset the window. A request can time out while waiting for capacity.

Binance limits USD-M
[open-interest history](https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/rest-api/market-data#open-interest-statistics)
(`/futures/data/openInterestHist`) to 1,000 requests per 5 minutes per IP. The adapter's separate
pacing bucket allows a burst of 1,000 requests and refills one request every 300 ms.

Standard USD-M GETs to these three endpoints cost **zero local IP request weight**. For raw
USD-M GETs, use the paths as shown and pass query parameters separately.

- An inline query or a dot segment, as in `/fapi/v1/fundingRate?limit=201` or `/fapi/v1/./fundingInfo`,
  costs one unit of local IP request weight. The funding quota still applies.
- An inline query or a dot segment on `/futures/data/openInterestHist` costs one unit and bypasses
  the separate open-interest pacing bucket.

### Shared REST backoff

HTTP 429 and 418 responses with a usable `Retry-After` header extend a shared REST cooldown for the
failed quota. Reads, including book recovery snapshots, wait before signing and sending. REST mutations
fail locally as `RateLimitBlocked` before transmission when an applicable cooldown or local quota blocks them.
Later responses cannot shorten the cooldown. Requests already in flight can still complete.

- IP cooldowns, minute weight counts, and USD-M funding quotas apply across clients in the same
  process with the same environment, endpoint scope, and configured proxy. Spot, Futures, and
  Portfolio Margin have separate scopes. USD-M and COIN-M share one Futures scope.
- Both products use the same Testnet host. A GET to an explicit USD-M funding path (`/fapi/v1/`)
  through a raw COIN-M client counts toward the USD-M funding quota and costs one unit of shared
  Futures IP request weight. COIN-M funding paths (`/dapi/v1/`) use neither USD-M funding quota.
- Order-count cooldowns and minute order counts apply to placements and modifications that use
  order quota with the same API key, product family, environment, and endpoint scope, including
  through different proxies. A 429 with error `-1015` and a usable `Retry-After` header triggers an
  order-count cooldown. Market-data and cancellation requests remain subject to IP cooldowns and
  request-weight limits.

Separate processes, different custom URLs, and different proxy settings need external coordination
when they reach the same IP quota. Multiple API keys for one account also need external coordination.
These cooldowns and counters cover adapter REST traffic. Coordinate WebSocket traffic that shares
the venue quota.

Submit, modify, and cancel commands blocked by a shared cooldown or local quota are classified as `NotSent`.
The execution client emits the corresponding rejection event for single orders and tracked batch children.
If the local REST cooldown or quota blocks Spot replacement placement after a confirmed cancel,
the order closes as canceled.
Cancel-all failures are logged without per-order rejection events. Check order status after a failed
cancel-all. Blocked commands are not queued for later transmission or retried automatically.
Strategy code decides whether to issue a new command when quota is available.

A 418 without a parseable `Retry-After`, or a delay beyond the supported clock range on either status,
blocks the affected scope until process restart and logs an error. All requests in the affected scope,
including reads, fail locally before transmission. Verify that the venue no longer blocks those requests
before restarting.
A 429 with a missing or unparsable header keeps the normal read retry backoff; the adapter does not
infer a shared expiry.

:::warning
Binance returns HTTP 429 when you exceed the allowed weight. Repeated
violations trigger temporary IP bans (escalating from 2 minutes to 3 days
for repeat offenders).
:::

:::info
Query `/api/v3/exchangeInfo` (Spot), `/fapi/v1/exchangeInfo` (USD-M), or `/dapi/v1/exchangeInfo`
(COIN-M) for the venue's reported limits. See the Binance API documentation for details.

- [Spot API limits](https://developers.binance.com/en/docs/products/spot/rest-api#limits)
- [USD-M Futures API limits](https://developers.binance.com/en/docs/products/derivatives-trading-usds-futures/general-info#limits)
- [Shared USD-M and COIN-M rate limits](https://developers.binance.com/en/docs/products/derivatives-trading-coin-futures/Important-CM-UM-Integration-Notice#a3-um-and-cm-share-the-same-rate-limit-pools)
- [Portfolio Margin API limits](https://developers.binance.com/en/docs/products/derivatives-trading-portfolio-margin/general-info#limits)

:::

## Configuration

### Data client

| Option                             | Default   | Description                                                                    |
| ---------------------------------- | --------- | ------------------------------------------------------------------------------ |
| `product_type`                     | `Spot`    | One of `Spot`, `UsdM`, or `CoinM`.                                             |
| `environment`                      | `Live`    | One of `Live`, `Testnet`, or `Demo`.                                           |
| `base_url_http`                    | `None`    | Optional HTTP endpoint override.                                               |
| `base_url_ws`                      | `None`    | Optional market WebSocket endpoint override.                                   |
| `api_key` / `api_secret`           | `None`    | Spot SBE requires a pair. See [API credentials](#api-credentials).             |
| `spot_market_data_mode`            | `Sbe`     | `Json` keeps the credential-free Global Spot path. Binance US requires `Json`. |
| `use_usdm_raw_trades`              | `False`   | Subscribe USD-M trades to raw `<symbol>@trade` instead of `<symbol>@aggTrade`. |
| `instrument_provider`              | default   | Instrument selection, filters, and logging settings.                           |
| `update_instruments_interval_mins` | `60`      | Interval (minutes) between full instrument refreshes. `0` disables it.         |
| `instrument_status_poll_secs`      | `3,600`   | Interval (seconds) between status-only exchange-info polls. `0` disables it.   |
| `book_snapshot_timeout_secs`       | `10`      | Deadline for each diff-depth REST snapshot request; `0` disables it.           |
| `proxy_url`                        | `None`    | Proxy applied to HTTP and every market WebSocket connection.                   |
| `recv_window_ms`                   | `5,000`   | Signed HTTP receive window, inclusive range `1..=60000`.                       |
| `max_retries`                      | `3`       | Maximum retries for HTTP GET requests.                                         |
| `retry_delay_initial_ms`           | `1,000`   | Initial HTTP read retry delay in milliseconds.                                 |
| `retry_delay_max_ms`               | `10,000`  | Maximum exponential delay; a venue minimum can exceed it.                      |
| `us`                               | `False`   | Route a live Spot JSON client to Binance US.                                   |
| `transport_backend`                | `Sockudo` | WebSocket transport backend.                                                   |

### Execution client

Python requires `account_id`. Rust defaults to `BINANCE-001`.

| Option                             | Default   | Description                                                             |
| ---------------------------------- | --------- | ----------------------------------------------------------------------- |
| `account_id`                       | Required  | Nautilus account identity.                                              |
| `product_type`                     | `Spot`    | One of `Spot`, `UsdM`, or `CoinM`.                                      |
| `environment`                      | `Live`    | One of `Live`, `Testnet`, or `Demo`.                                    |
| `base_url_http`                    | `None`    | Optional HTTP endpoint override.                                        |
| `base_url_ws`                      | `None`    | Private stream override for Binance US and Futures.                     |
| `base_url_ws_trading`              | `None`    | Global Spot private events and orders, or regular USD-M Futures orders. |
| `use_ws_trading`                   | `True`    | Enable WebSocket order entry for Global Spot and regular USD-M orders.  |
| `ws_trading_setup_timeout_ms`      | `10,000`  | Timeout for each Global Spot WebSocket API setup response.              |
| `instrument_provider`              | default   | Instrument selection, filters, and logging settings.                    |
| `update_instruments_interval_mins` | `60`      | Interval (minutes) between precision-cache refreshes. `0` disables it.  |
| `proxy_url`                        | `None`    | Proxy applied to HTTP, private streams, and WebSocket trading.          |
| `recv_window_ms`                   | `5,000`   | Signed HTTP and WebSocket receive window, inclusive range `1..=60000`.  |
| `max_retries`                      | `3`       | Maximum retries for HTTP GET requests.                                  |
| `retry_delay_initial_ms`           | `1,000`   | Initial HTTP read retry delay in milliseconds.                          |
| `retry_delay_max_ms`               | `10,000`  | Maximum exponential delay; a venue minimum can exceed it.               |
| `us`                               | `False`   | Route a live Spot execution client to Binance US.                       |
| `api_key` / `api_secret`           | `None`    | Required at client creation. See [API credentials](#api-credentials).   |
| `use_gtd`                          | `True`    | Use native USD-M GTD; see [GTD policy](#gtd-policy).                    |
| `use_position_ids`                 | `True`    | Expose Futures IDs on order, fill, and hedge REST reports.              |
| `oms_type`                         | `None`    | `None` selects Futures netting; use `Hedging` for dual-side mode.       |
| `default_taker_fee`                | `0.0004`  | Fallback rate for exchange-generated USD-M fills.                       |
| `futures_leverages`                | `None`    | Initial leverage by Futures symbol.                                     |
| `futures_margin_types`             | `None`    | Initial margin type by Futures symbol.                                  |
| `treat_expired_as_canceled`        | `False`   | Map `EXPIRED` execution events to canceled events.                      |
| `use_trade_lite`                   | `False`   | Use lower-latency `TRADE_LITE` fills for tracked USD-M orders.          |
| `bnfcr_currency`                   | `USDT`    | Currency used to resolve `BNFCR` balances and fees.                     |
| `transport_backend`                | `Sockudo` | WebSocket transport backend.                                            |

**COIN-M Futures** requires `use_trade_lite=False` (the default) and uses `ORDER_TRADE_UPDATE` for fills.
The adapter rejects `True` before credential lookup or connection.

- **Python** raises `ValueError` when you construct `BinanceExecutionClientConfig`.
- **Rust** returns an error when you call `validate()` or create the execution client.

#### Futures leverage and margin types

For USD-M and COIN-M Futures, use Binance symbols such as `BTCUSDT` or `BTCUSD_PERP` as keys.
Both settings reject empty and whitespace-only keys.

- `futures_leverages` takes positive integers. Binance sets the leverage limit for each symbol.
- `futures_margin_types` accepts cross or isolated margin. Use `BinanceMarginType.CROSS` or
  `BinanceMarginType.ISOLATED` in Python and `BinanceMarginType::Cross` or `BinanceMarginType::Isolated`
  in Rust. TOML accepts `CROSSED` and `ISOLATED`, or `cross` and `isolated`.

Python checks both settings when you construct `BinanceExecutionClientConfig`. Rust checks them when you
call `validate()` or create the execution client. Invalid entries stop startup before any account changes.

If Binance returns an API error for a leverage request, the client logs a warning and continues startup.
Transport errors and unexpected HTTP responses stop startup.

### Live node configuration

:::warning[Check both Binance clients before starting the node]
**Client environments.** `BinanceDataClientConfig` and `BinanceExecutionClientConfig` each default
to `Live`. Setting `LiveNode` to `Environment.SANDBOX` does not change either default or simulate Binance
execution locally. If you select Demo only for data, the execution client can still place real orders
with live credentials.

**Simulated trading.** Select the same [environment](#environments) on both clients. Leave
[URL overrides](#base-url-overrides) unset or verify that each points to the selected environment.
:::

This example builds a Global Spot node for Binance Demo without starting it.

- Set `BINANCE_DEMO_API_KEY` and `BINANCE_DEMO_API_SECRET` for an [Ed25519 key](#key-types) before calling `build()`.
- Run the example in a process without another `LiveNode`.

```python
from nautilus_trader.adapters.binance import BinanceDataClientConfig
from nautilus_trader.adapters.binance import BinanceDataClientFactory
from nautilus_trader.adapters.binance import BinanceEnvironment
from nautilus_trader.adapters.binance import BinanceExecutionClientConfig
from nautilus_trader.adapters.binance import BinanceExecutionClientFactory
from nautilus_trader.adapters.binance import BinanceProductType
from nautilus_trader.common import Environment
from nautilus_trader.live import LiveNode
from nautilus_trader.model import AccountId
from nautilus_trader.model import TraderId

environment = BinanceEnvironment.DEMO
node = (
    LiveNode.builder("BINANCE-DEMO", TraderId.from_str("TRADER-001"), Environment.SANDBOX)
    .add_data_client(
        None,
        BinanceDataClientFactory(),
        BinanceDataClientConfig(product_type=BinanceProductType.SPOT, environment=environment),
    )
    .add_exec_client(
        None,
        BinanceExecutionClientFactory(),
        BinanceExecutionClientConfig(
            account_id=AccountId.from_str("BINANCE-001"),
            product_type=BinanceProductType.SPOT,
            environment=environment,
        ),
    )
    .build()
)
```

### Futures Credits Trading Mode (BNFCR)

Binance Futures Credits Trading Mode is an EU regulatory mode. It denominates the USD-M futures wallet,
margin, PnL, and fees in `BNFCR`. This internal credit unit replaces stablecoin balances and has a 1:1 peg to
USD.

`BNFCR` is not a tradable asset, so the adapter maps it to `bnfcr_currency` in the execution config (default
`USDT`). Thus, account balances and commissions reconcile against the traded contracts' settlement stablecoin.
Set `bnfcr_currency` to `USDC` when trading USDC-margined perpetuals. Any other unrecognized futures asset is
registered as a generic crypto currency rather than failing.

### Spot market data mode

`spot_market_data_mode` on `BinanceDataClientConfig` selects the Spot data transport. It affects Spot only.
Futures is unchanged.

| Mode   | Credentials        | Quotes       |
| ------ | ------------------ | ------------ |
| `Sbe`  | Ed25519 (required) | `bestBidAsk` |
| `Json` | None (public)      | `bookTicker` |

`Sbe` (default) uses Binance Simple Binary Encoding streams and requires Ed25519 keys (see
[Key types](#key-types)). The client refuses to connect without them. `Json` uses public streams with no
credentials. Global Spot still uses SBE responses for public REST market data in either mode.

Full Spot `BookDeltas` subscriptions use the `<symbol>@depth` diff-depth stream on the selected
transport, with REST snapshot synchronization. Explicit depth subscriptions use partial-book snapshots
(see [Order books](#order-books)).

For Spot JSON partial and diff depth streams, the `update_speed` subscription parameter accepts
`100` (default) or `1000` milliseconds. SBE and Futures ignore this parameter.

With the data client configured for JSON market data, subscribe to top-20 snapshots at 100ms:

```python
from nautilus_trader.model import BookType

self.subscribe_book_deltas(
    instrument_id,
    book_type=BookType.L2_MBP,
    depth=20,
    params={"update_speed": 100},
)
```

Unsubscribe before changing the depth or update speed for an instrument. Unsubscribe uses the
active stream, so it does not require the original params.

:::note
Exposed to Python as `BinanceSpotMarketDataMode` on
`nautilus_trader.adapters.binance`.
:::

### Key types

The table shows the key types the adapter supports. Check that the venue accepts your key for the
selected endpoint. The adapter does not support RSA.

| Client or transport               | Key requirement        | Authentication                                                               |
| --------------------------------- | ---------------------- | ---------------------------------------------------------------------------- |
| Spot JSON and Futures public data | None                   | Public market data.                                                          |
| Global Spot SBE streams           | Ed25519                | The client validates the private key and sends the API key in the handshake. |
| Global Spot execution             | Ed25519                | Private events require `session.logon` even with HTTP order entry.           |
| Signed Spot and Futures REST      | Ed25519 or HMAC-SHA256 | The adapter signs each request.                                              |
| USD-M WebSocket order entry       | Ed25519 or HMAC-SHA256 | The adapter signs each order request.                                        |

The REST and WebSocket API signers detect the key type from `api_secret`. They use Ed25519 for a valid
Ed25519 PKCS#8 private key and HMAC-SHA256 otherwise. This fallback cannot authenticate a Global Spot
[`session.logon`](https://github.com/binance/binance-spot-api-docs/blob/master/web-socket-api.md#log-in-with-api-key-user_data).

:::tip
Binance recommends Ed25519 for performance and security. See [Generating Ed25519 keys](#generating-ed25519-keys).
:::

:::note
Supply an unencrypted Ed25519 PKCS#8 private key as PEM or base64-encoded DER.
Spot SBE streams reject raw 32-byte seeds. The REST and WebSocket API signers treat them as HMAC secrets.
Encrypted (password-protected) PEM keys are not supported. If your key is encrypted,
decrypt it first: `openssl pkey -in encrypted.pem -out decrypted.pem`
:::

#### Generating Ed25519 keys

**Option 1: OpenSSL (recommended)**

```bash
# Generate private key (PKCS#8 PEM format)
openssl genpkey -algorithm ed25519 -out binance_ed25519_private.pem

# Extract public key
openssl pkey -in binance_ed25519_private.pem -pubout -out binance_ed25519_public.pem
```

**Option 2: Binance Key Generator**

Download the
[Binance Asymmetric Key Generator](https://github.com/binance/asymmetric-key-generator)
from the releases page and run it to generate a keypair.

**Registering with Binance**

1. Log in to Binance and go to **Profile** -> **API Management**.
2. Click **Create API** and select **Self-generated**.
3. Paste the contents of your public key file, including the `-----BEGIN PUBLIC KEY-----`
   header and footer.
4. Configure permissions (Enable Spot & Margin Trading, etc.).

**Using with NautilusTrader**

Set the private key as your API secret:

```bash
export BINANCE_API_KEY="your-api-key-from-binance"
export BINANCE_API_SECRET="$(cat binance_ed25519_private.pem)"
```

Or pass the PEM content directly in your configuration.

:::warning
Keep your private key secure. Never share it or commit it to version control.
:::

### API credentials

Use a matching key and secret for the selected [environment and product](#environments).
Binance US uses the same variable names as Global Live.

- **Execution.** Each explicit `api_key` or `api_secret` takes precedence. The client reads each omitted
  field from its environment variable. Missing execution credentials stop the node build.
  Futures execution checks again before each new session and rejects missing or blank credentials.
- **Data.** Set both fields in the config or omit both. Providing just one stops the build, even if the
  other is available in the environment. Public JSON and Futures data need neither field.
- **Spot SBE streams.** If you omit both fields, the client looks up the pair in the environment.
  A missing pair prevents connection. A pair with an invalid Ed25519 private key stops the build.
- **Instrument loading.** The standalone `load_binance_instruments` function rejects blank credentials
  in the config before sending a request.

The build rejects empty or whitespace-only credentials from the config or from environment variables
used for fallback. An explicit blank value prevents fallback. When Spot SBE reads the environment, it
rejects a blank value even if the other variable is unset. The error names the blank field without
showing its value. Validation preserves non-blank values, including line breaks in PEM keys.

A successful build does not confirm venue permissions.

:::warning
If you use `BINANCE_ED25519_*` or `BINANCE_*_ED25519_*`, rename them to the variables listed for your
environment. Binance clients detect Ed25519 keys from the secret value.
:::

### Product type

Configs select one supported product with the `product_type` field and
`BinanceProductType` enum:

- `SPOT`
- `USD_M` (USDT, USDC, or BNFCR collateral)
- `COIN_M` (cryptocurrency collateral)

Rust client constructors validate the configuration, then check the product before resolving
credentials or setting up transport.

- For Spot data and execution, set `config.product_type` to `BinanceProductType::Spot`.
- For Futures data and execution, set `config.product_type` to `BinanceProductType::UsdM` or
  `BinanceProductType::CoinM`. Only USD-M supports [`use_usdm_raw_trades`](#bars-and-historical-market-data).

When calling `BinanceFuturesDataClient::new` directly, pass `config.product_type` as the
`product_type` argument. The data client factory does this automatically.

:::note
Margin trading is not implemented. Other enum variants are rejected by the live clients and the
standalone instrument loader. See [Product support](#product-support).
:::

### Base URL overrides

Each client selects its own endpoints from `environment`, `product_type`, and `us`. An explicit URL
overrides the corresponding default for that client only. It does not change credential lookup or
redirect other transports. An override can point to production even when you select Demo or Testnet.

- **REST.** Set `base_url_http` on either client.
- **Market streams.** Set `base_url_ws` on the data client. Spot JSON ignores overrides whose host
  starts with `stream-sbe` or `demo-stream-sbe` and uses the default JSON endpoint.
- **Live USD-M.** The data client's `base_url_ws` applies to both market and public streams.
  The adapter normalizes Binance `fstream` overrides to `/market/ws` and `/public/ws` for data
  and `/private/ws` for the execution client's private stream.

On the execution client, `use_ws_trading=False` selects HTTP for orders. Private events still use a WebSocket.

| Execution client | Private events                                         | WebSocket order entry                    |
| ---------------- | ------------------------------------------------------ | ---------------------------------------- |
| Global Spot      | `base_url_ws_trading` even with `use_ws_trading=False` | `base_url_ws_trading`                    |
| Binance US Spot  | `base_url_ws` with a listen key                        | HTTP only                                |
| USD-M Futures    | `base_url_ws` with a listen key                        | `base_url_ws_trading` for regular orders |
| COIN-M Futures   | `base_url_ws` with a listen key                        | HTTP only                                |

Global Spot ignores the execution client's `base_url_ws`. It uses `session.logon` and
`userDataStream.subscribe` on the WebSocket API. USD-M always uses HTTP for
[independent batches and conditional algo orders](#gtd-policy).

### Binance US

Set `us=True` on the config for first-class Binance US Spot routing. Binance US is not a custom-URL alias. The
switch selects these endpoints and transports:

- `api.binance.us`.
- The public JSON stream.
- HTTP order entry using a [signing key](#key-types) accepted by Binance US.
- The port 443 listen-key private stream with periodic keepalive.

See the official Binance US [REST API](https://github.com/binance-us/binance-us-api-docs/blob/master/rest-api.md),
[market streams](https://github.com/binance-us/binance-us-api-docs/blob/master/web-socket-streams.md),
and [user data stream](https://github.com/binance-us/binance-us-api-docs/blob/master/web-socket-api.md)
documentation for the venue contracts behind this routing.

The supported combinations are deliberate:

- Data: `product_type=Spot`, `environment=Live`, `spot_market_data_mode=Json`.
- Execution: `product_type=Spot`, `environment=Live`. Order entry uses HTTP and private events use the
  listen-key stream.
- Futures, Testnet, Demo, and Spot SBE configurations with `us=True` fail validation.

Binance US public JSON covers live market data, depth snapshots, recent and aggregate trade
history, and kline history. Global Binance keeps its
existing credential-free Spot JSON behavior with `us=False` and
`spot_market_data_mode=Json`.

### Environments

Select the Binance environment on each client at [registration](#live-node-configuration).
The adapter uses different credential variables for Demo and Testnet.

| Environment | Config value                 | Description                                         |
| ----------- | ---------------------------- | --------------------------------------------------- |
| **Live**    | `BinanceEnvironment.LIVE`    | Production trading with real funds (default).       |
| **Demo**    | `BinanceEnvironment.DEMO`    | Demo Trading with simulated Spot and Futures funds. |
| **Testnet** | `BinanceEnvironment.TESTNET` | Legacy Spot and Futures test network.               |

#### Live (production)

The default environment uses real funds. Global Spot, Binance US, and Futures use the same variable
names for live credentials.

```python
config = BinanceExecutionClientConfig(
    account_id=AccountId.from_str("BINANCE-001"),
    api_key="YOUR_API_KEY",
    api_secret="YOUR_API_SECRET",
    product_type=BinanceProductType.SPOT,
    # environment=BinanceEnvironment.LIVE (default)
)
```

| Variable             | Description      |
| -------------------- | ---------------- |
| `BINANCE_API_KEY`    | Live API key.    |
| `BINANCE_API_SECRET` | Live API secret. |

#### Demo trading

Practice trading with simulated funds on production infrastructure. Demo
accounts use the same Binance login as your live account but trade with
virtual balances.

**How to get demo credentials**:

1. Log in at [binance.com/en/demo-trading](https://www.binance.com/en/demo-trading).
2. Go to **API Management** and create a demo API key.
3. Demo keys work for Spot and Futures demo endpoints.

| Endpoint     | Host                          |
| ------------ | ----------------------------- |
| Spot HTTP    | `demo-api.binance.com`        |
| Spot SBE WS  | `demo-stream-sbe.binance.com` |
| Spot WS      | `demo-stream.binance.com`     |
| Spot WS API  | `demo-ws-api.binance.com`     |
| USD-M HTTP   | `demo-fapi.binance.com`       |
| USD-M WS     | `demo-fstream.binance.com`    |
| USD-M WS API | `testnet.binancefuture.com`   |
| COIN-M HTTP  | `demo-dapi.binance.com`       |
| COIN-M WS    | `demo-dstream.binance.com`    |

```python
config = BinanceExecutionClientConfig(
    account_id=AccountId.from_str("BINANCE-001"),
    api_key="YOUR_DEMO_API_KEY",
    api_secret="YOUR_DEMO_API_SECRET",
    product_type=BinanceProductType.SPOT,
    environment=BinanceEnvironment.DEMO,
)
```

| Variable                  | Description      |
| ------------------------- | ---------------- |
| `BINANCE_DEMO_API_KEY`    | Demo API key.    |
| `BINANCE_DEMO_API_SECRET` | Demo API secret. |

#### Testnet

A legacy test network with its own user accounts, balances, and order books. Prefer
`environment=BinanceEnvironment.DEMO` for new simulated trading setups. Spot testnet remains at
`testnet.binance.vision`, with SBE streams at `stream-sbe.testnet.binance.vision`. Futures testnet
endpoints may route through the Demo Trading infrastructure.

**How to get Spot testnet credentials**:

1. Go to [testnet.binance.vision](https://testnet.binance.vision/).
2. Log in with GitHub.
3. Use an Ed25519 key for Global Spot execution or SBE data. See [Key types](#key-types).

**Futures testnet**: Existing configs with `BinanceEnvironment.TESTNET`
continue to work, but new Futures testing should use `BinanceEnvironment.DEMO`.

```python
config = BinanceExecutionClientConfig(
    account_id=AccountId.from_str("BINANCE-001"),
    api_key="YOUR_TESTNET_API_KEY",
    api_secret="YOUR_TESTNET_API_SECRET",
    product_type=BinanceProductType.SPOT,
    environment=BinanceEnvironment.TESTNET,
)
```

| Variable                             | Description                 |
| ------------------------------------ | --------------------------- |
| `BINANCE_TESTNET_API_KEY`            | Spot testnet API key.       |
| `BINANCE_TESTNET_API_SECRET`         | Spot testnet API secret.    |
| `BINANCE_FUTURES_TESTNET_API_KEY`    | Futures testnet API key.    |
| `BINANCE_FUTURES_TESTNET_API_SECRET` | Futures testnet API secret. |

:::note
Testnet credentials are completely separate from your live account. Market
data and liquidity differ from production.
:::

### Instrument loading

The instrument provider controls selection and filters:

```python
from nautilus_trader.adapters.binance import BinanceInstrumentProviderConfig

instrument_provider = BinanceInstrumentProviderConfig(
    load_all=False,
    load_ids=["BTCUSDT.BINANCE", "ETHUSDT.BINANCE"],
    filters={"quotes": ["USDT"], "bases": ["BTC", "ETH"]},
    log_warnings=True,
)
```

- **Selection.** At startup, on periodic refresh, and for bulk requests, `load_all=False` limits
  new definitions to `load_ids`. A single-instrument request fetches its exact ID independently
  of both settings.
- **Venue filters.** Instruments must match every configured filter. A single-instrument request
  fails if a filter excludes the ID. Supported filters are `symbols`, `bases`, and `quotes`, plus
  `contract_types` for Futures. `symbols` takes Binance symbols such as `BTCUSDT` for a USD-M
  perpetual, whose Nautilus ID is `BTCUSDT-PERP.BINANCE`. Each filter takes a non-blank string or a
  non-empty list of non-blank strings. Matching is case-insensitive, and list entries must be
  unique after trimming and case normalization. The adapter rejects `filter_callable`.
- **Request bounds.** Instrument requests fetch current definitions from Binance. Without `start`
  or `end`, a successful request updates the live cache and publishes new or changed definitions.
  With either bound, the definitions appear only in the response. A single-instrument request
  rejects bounds outside the supported Unix nanosecond range.
- **Commission rates.** Instrument loading never queries account rates or sets maker or taker rates on
  instruments. Enabling `query_commission_rates` (default `False`) only logs a notice during Binance US
  bulk loads. The notice uses warning level when `log_warnings=True` and debug level otherwise.

### Parser warnings

Some Binance instruments cannot be parsed into Nautilus objects if they contain
field values beyond what the platform handles. These instruments are skipped
with a warning.

Non-trading symbols are skipped with a debug log during bulk loads. They still
warn when explicitly selected through `load_ids` or the `symbols` filter.

To suppress these warnings:

```python
from nautilus_trader.adapters.binance import BinanceInstrumentProviderConfig

instrument_provider = BinanceInstrumentProviderConfig(
    load_all=True,
    log_warnings=False,
)
```

### Futures hedge mode

Binance Futures Hedge mode allows holding both long and short positions on the
same instrument simultaneously.

When `use_position_ids` is enabled (default), Futures order and fill reports include a
`venue_position_id` derived from the instrument and Binance position side. Hedge-mode REST position
reports use the same IDs, such as `ETHUSDT-PERP.BINANCE-LONG`. This identity is preserved through
REST history, user stream updates, stream recovery, exchange-generated fills, and tracked
`TRADE_LITE` fills.

One-way `BOTH` positions, orders, and fills remain unkeyed and use netting reconciliation. Set
`use_position_ids` to false only for virtual positions with `OmsType.HEDGING`, where the engine
manages position identity. With `use_position_ids=True`, the adapter rejects a submitted custom
position ID that differs from the canonical Binance hedge-leg ID before sending the order.

To use hedge mode, configure it on Binance, set
`oms_type=OmsType.HEDGING` on `BinanceExecutionClientConfig`, and keep `use_position_ids=True` to track
both venue position sides:

```python
from nautilus_trader.adapters.binance import BinanceExecutionClientConfig
from nautilus_trader.adapters.binance import BinanceProductType
from nautilus_trader.model import AccountId
from nautilus_trader.model import OmsType

config = BinanceExecutionClientConfig(
    account_id=AccountId.from_str("BINANCE-001"),
    product_type=BinanceProductType.USD_M,
    oms_type=OmsType.HEDGING,
    use_position_ids=True,
)
```

This configuration is required for startup reconciliation to retain the `LONG` and `SHORT` legs
separately.

If a cached open Binance hedge position has a different locally generated ID, the adapter rejects that
position row. It reports both the cached and expected IDs. Reconcile the cached state before retrying startup.
The adapter does not alias the old ID or create a duplicate venue position.

### COIN-M / USD-M architecture

Binance COIN-M Futures (CM / DAPI) and USD-M Futures (UM / FAPI) share a
unified architecture. This section covers the implications for the adapter.

See the [Important CM-UM Integration Notice](https://developers.binance.com/docs/derivatives/coin-margined-futures/Important-CM-UM-Integration-Notice)
for the full details.

#### WebSocket streams

Market-data stream payloads include `st` (symbol type: `1` = UM, `2` = CM) on
`<symbol>@aggTrade`, `<symbol>@ticker`, `<symbol>@bookTicker`,
`<symbol>@depth<levels>`, `<symbol>@miniTicker`, and all `!*@arr` streams.
UM-side single-symbol streams also include `ps` (pair symbol) on
`<symbol>@bookTicker`, `<symbol>@depth<levels>`, `<symbol>@miniTicker`, and
`<symbol>@rpiDepth`.

The adapter decodes JSON with `serde`, which ignores unknown fields by default, so these fields
are silently dropped.

All-market array streams (`!ticker@arr`, `!miniTicker@arr`, `!bookTicker`,
`!forceOrder@arr`, `!contractInfo`) deliver merged UM + CM content on both
`fstream` and `dstream`.

#### REST and WebSocket API

- Order placement and modification acknowledgement responses do not include
  `avgPrice` / `cumQuote` / `cumBase`. The adapter sources fills from the user
  data stream. Query endpoints (`GET /{f,d}api/v1/order`, `userTrades`) still
  return these fields.
- `PUT /dapi/v1/order` (COIN-M modify) requires both `price` and `quantity`.
  The adapter always sends both fields, falling back to the cached order's
  values for whichever the modify command omits.
- COIN-M conditional orders (STOP, TAKE_PROFIT, etc.) use the
  `/dapi/v1/algoOrder` endpoint. The adapter routes all futures conditional
  orders through the algo order API.
- `GET /dapi/v1/openOrders` with an invalid symbol returns error `-1121`.

#### Rate-limit pools

UM and CM share Binance rate-limit pools: 2400 weight/min per IP, plus 1200 orders/min and 300 orders/10s per
account. Rust futures HTTP clients in the same process share request-weight state across UM and CM for the
same environment or custom endpoint scope and configured egress path. They share order-count state across UM
and CM when authenticated with the same API key, regardless of egress path.

Live, testnet, demo, and unrelated custom endpoint scopes remain isolated.
Different configured egress paths have separate request-weight state, while
different API keys have separate order-count state. Separate processes and
multiple API keys for one Binance account still require external coordination.

#### dualSidePosition

UM and CM share the same `dualSidePosition` setting. Changing it on either
side affects both. Ensure both UM and CM have no open orders or positions
before flipping the setting.

## Contributing

:::info
To contribute to the Binance adapter, see the
[contributing guide](https://github.com/nautechsystems/nautilus_trader/blob/develop/CONTRIBUTING.md).
:::
