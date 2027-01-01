# Deribit

Founded in 2016, Deribit is a cryptocurrency derivatives exchange for options, futures,
perpetuals, spot, and combo instruments. It is one of the largest crypto options exchanges
by volume, and a leading platform for crypto derivatives trading.

This integration supports live market data ingest and order execution with Deribit.

## Overview

The Deribit adapter is implemented in Rust and exposed to Python through configurations,
factories, clients, enums, and constants. Deribit uses JSON-RPC 2.0 over both HTTP and WebSocket
transports. The adapter prefers WebSocket for subscriptions, real-time data, and order
operations, and uses HTTP for instrument loading, historical requests, and reconciliation.

Components:

- `DeribitRawHttpClient`: Low-level HTTP client owning JSON-RPC framing, signing, rate limits, and retries.
- `DeribitHttpClient`: Domain HTTP client parsing venue responses into Nautilus types. Reach the raw client
  with `inner()`.
- `DeribitWebSocketClient`: Low-level WebSocket connectivity for Rust callers.
- `DeribitDataClient`: Market data feed manager.
- `DeribitDataClientFactory`: Data client factory.
- `DeribitExecutionClient`: Account management and trade execution gateway.
- `DeribitExecutionClientFactory`: Execution client factory.

Python surface available from `nautilus_trader.adapters.deribit`:

- `DeribitDataClientConfig`, `DeribitExecutionClientConfig`
- `DeribitDataClientFactory`, `DeribitExecutionClientFactory`
- `DeribitHttpClient`
- `DeribitCurrency`, `DeribitEnvironment`, `DeribitProductType`
- `DeribitBookSummary`, `DeribitVolatilityIndex`
- `get_deribit_http_base_url`, `get_deribit_ws_url`
- `DERIBIT`, `DERIBIT_CLIENT_ID`, and `DERIBIT_VENUE`

:::note
Most users configure a live trading node as shown below. They do not need to use these lower-level components
directly.
:::

## Examples

- [Python examples](https://github.com/nautechsystems/nautilus_trader/tree/develop/examples/live/deribit/)
- [Rust examples](https://github.com/nautechsystems/nautilus_trader/tree/develop/crates/adapters/deribit/examples/)

## Deribit documentation

- [API reference](https://docs.deribit.com/)
- [Rate limits](https://docs.deribit.com/articles/rate-limits)
- [Connection management](https://docs.deribit.com/articles/connection-management-best-practices)
- [Market data collection](https://docs.deribit.com/articles/market-data-collection-best-practices)
- [Order management](https://docs.deribit.com/articles/order-management-best-practices)
- [Access scope](https://docs.deribit.com/articles/access-scope)

Read the Deribit documentation with this NautilusTrader integration guide.

## Product support

Each client loads the product families listed in its `product_types` configuration on connect, plus any
`load_ids` those families did not already include. The data client then refreshes those product families
every `update_instruments_interval_mins` and publishes the definitions, including new listings.
A failed refresh keeps the cached definitions and retries at the next interval. The execution client
applies published definitions for its `product_types`, `load_ids`, and instruments loaded from account
activity. On the data client, `auto_load_missing_instruments` also fetches an uncached instrument on
first subscribe. See [Lazy-load on subscribe](#lazy-load-on-subscribe).

| Product type      | Data feed | Trading | Notes                                          |
| ----------------- | --------- | ------- | ---------------------------------------------- |
| Perpetual futures | ✓         | ✓       | Loaded with `DeribitProductType.FUTURE`.       |
| Dated futures     | ✓         | ✓       | Loaded with `DeribitProductType.FUTURE`.       |
| Options           | ✓         | ✓       | Loaded with `DeribitProductType.OPTION`.       |
| Spot              | ✓         | ✓       | Loaded with `DeribitProductType.SPOT`.         |
| Future combos     | ✓         | ✓       | Loaded with `DeribitProductType.FUTURE_COMBO`. |
| Option combos     | ✓         | ✓       | Loaded with `DeribitProductType.OPTION_COMBO`. |

## Symbology

Deribit uses specific symbol conventions for different instrument types.
All instrument IDs should include the `.DERIBIT` suffix when referencing them
(e.g., `BTC-PERPETUAL.DERIBIT` for BTC perpetual).

### Quantity units

Nautilus quantities map directly to Deribit's `amount` field. Inverse futures, including perpetuals
and futures spreads, use USD. Spot, linear derivatives, options, and option spreads use the base
currency. For inverse USD amounts, the adapter sends the same quantity with either value of
`quote_quantity`. Deribit's `contract_size` converts between `amount` and the optional `contracts` field.
The Nautilus multiplier is one.

For derivatives, `is_inverse` is true when `instrument_type` is `reversed` and false when the field
is `linear`, `null`, or omitted. A single-instrument lookup fails on any other string, including an
empty string. Bulk lookups log a warning and skip that definition while returning the other valid
instruments.

### Perpetual futures

Format: `{Currency}-PERPETUAL`

Examples:

- `BTC-PERPETUAL` - Bitcoin perpetual swap.
- `ETH-PERPETUAL` - Ethereum perpetual swap.

To subscribe to BTC perpetual in your strategy:

```python
InstrumentId.from_str("BTC-PERPETUAL.DERIBIT")
```

### Dated futures

Format: `{Currency}-{DDMMMYY}`

Examples:

- `BTC-25DEC26` - Bitcoin future expiring December 25, 2026.
- `ETH-26MAR27` - Ethereum future expiring March 26, 2027.

```python
InstrumentId.from_str("BTC-25DEC26.DERIBIT")
```

### Options

Format: `{Currency}-{DDMMMYY}-{Strike}-{Type}`

Examples:

- `BTC-25DEC26-100000-C` - Bitcoin call option, $100,000 strike, expiring December 25, 2026.
- `BTC-25DEC26-80000-P` - Bitcoin put option, $80,000 strike, expiring December 25, 2026.
- `ETH-26MAR27-4000-C` - Ethereum call option, $4,000 strike, expiring March 26, 2027.

Where:

- `C` = Call option.
- `P` = Put option.

```python
InstrumentId.from_str("BTC-25DEC26-100000-C.DERIBIT")
```

The adapter sets `exercise_style` to `EUROPEAN` on every option, as the Deribit contract specification
defines. `settlement_type` stays `None`; see [Options](../concepts/options.md).

### Spot

Format: `{BaseCurrency}_{QuoteCurrency}`

Examples:

- `BTC_USDC` - Bitcoin against USDC.
- `ETH_USDC` - Ethereum against USDC.

```python
InstrumentId.from_str("BTC_USDC.DERIBIT")
```

Deribit disallows `reduce_only` on both spot routes. See the
[rules for all spot instruments](https://docs.deribit.com/articles/spot-trading-venues#what-applies-to-every-spot-instrument).
To close a spot position, pass `reduce_only=False` to `close_position()` or `close_all_positions()`.
For market exits in a strategy that trades only spot, set `market_exit_reduce_only=False`.
See [Time in force](#time-in-force) for spot market order restrictions and `FOK` on spot `LIMIT` orders.

When present, Deribit's `is_cbe_routed` and `is_csr` flags are copied into instrument `info`.
A spot pair is treated as routed to Coinbase Exchange if either key exists.
The adapter rejects these features locally for routed pairs:

- Order types other than `MARKET`, `LIMIT`, and `STOP_LIMIT`.
- Time in force other than `GTC`, `IOC`, and `FOK`, or `FOK` on `MARKET` orders.
- Stop-limit triggers other than `LAST_PRICE` or `DEFAULT`.
- Contingent orders, including brackets.
- Public trade and bar history requests and subscriptions.

Post-only remains supported with `reject_post_only=true`. Order book data remains supported.
Fills arrive through the user streams even when placement responses contain no trades.
See the [Deribit JSON-RPC changelog](https://docs.deribit.com/changelogs/jsonrpc).

### Future combos

Format: `{Currency}-FS-{LegA}_{LegB}`

Legs are dated futures or the perpetual (denoted `PERP` inside combo names, even though the
standalone instrument is `BTC-PERPETUAL`). The combo expires with its earliest leg.

Examples:

- `BTC-FS-25DEC26_PERP` - calendar spread between the December 2026 future and the perpetual.
- `BTC-FS-26MAR27_25DEC26` - inter-month spread between two dated futures.

```python
InstrumentId.from_str("BTC-FS-25DEC26_PERP.DERIBIT")
```

The adapter models future combos as `CryptoFuturesSpread`. It prices the spread between legs in USD
and uses a crypto settlement currency.

### Option combos

Format: `{Currency}-{Strategy}-{DDMMMYY}-{Strikes}`

Strategy codes include CS (call spread), PS (put spread), STRG (strangle), STRD (straddle),
BOX (box), and RR (risk reversal). The strikes segment separates multiple strikes with `_`.

Examples:

- `BTC-CS-25DEC26-70000_75000` - 70k / 75k call spread expiring December 25, 2026.
- `BTC-STRG-26MAR27-72000_80000` - 72k / 80k strangle expiring March 26, 2027.
- `BTC-STRD-26MAR27-77000` - 77k straddle expiring March 26, 2027.
- `BTC-BOX-26MAR27-58000_60000` - 58k / 60k box expiring March 26, 2027.

```python
InstrumentId.from_str("BTC-STRG-26MAR27-72000_80000.DERIBIT")
```

The adapter models option combos as `CryptoOptionSpread`, priced in the base currency under Deribit's
inverse-option convention. Fractional `size_increment` (e.g. `0.1`) is preserved end-to-end.

## Traded expirations

Deribit exposes active traded expirations through the `public/get_expirations` HTTP endpoint.
Option-chain loaders can use the high-level HTTP client to refresh active option series without
scanning every instrument.

```rust tab="Rust"
use nautilus_deribit::http::models::DeribitCurrency;

let expirations = client
    .request_option_expirations(DeribitCurrency::BTC)
    .await?;
```

```python tab="Python"
from nautilus_trader.adapters.deribit import DeribitCurrency
from nautilus_trader.adapters.deribit import DeribitHttpClient

client = DeribitHttpClient()
expirations = await client.request_option_expirations(DeribitCurrency.BTC)
```

The high-level method returns option expirations only. For lower-level Rust requests, call
`client.inner().get_expirations(...)` with `GetExpirationsParams`. Deribit returns a currency-keyed result for
concrete currencies such as `BTC`, and a direct kind-keyed result for `currency=any`. The adapter handles both
shapes.

## Combo instruments

Instrument loading includes combos when `product_types` contains the future-combo or
option-combo variant. In Python, use `DeribitProductType.FUTURE_COMBO` or
`DeribitProductType.OPTION_COMBO`. Deribit exposes the leg makeup of every active combo on
`/public/get_combos`, and the combo's trading metadata (tick size, contract size, expiration,
min trade amount) on the standard `/public/get_instruments?kind=option_combo|future_combo`
response. The adapter merges both, attaching `deribit_combo_id`, `deribit_combo_state`, and
`deribit_combo_legs` to the loaded instrument's `info` map so strategies can resolve legs
without a second venue call.

### Trade publishing

Deribit publishes each combo trade twice:

- On the combo's trade channel (`trades.{combo_name}.{interval}`): the parent trade plus a
  `legs[]` array describing each leg fill.
- On each leg's trade channel (`trades.{leg_instrument}.{interval}`): a standalone trade for the
  leg, tagged with `combo_id` and `combo_trade_id` pointing back to the parent.

A subscriber to a plain option or future therefore sees combo-origin fills on its existing trade stream, and a
subscriber to the combo itself sees the combo-level trade. The adapter does not fan out combo parent messages
into extra leg ticks. It forwards upstream parent and per-leg messages as separate `TradeTick`s against their
respective `InstrumentId`s. Thus, a subscriber to both the combo and an underlying leg sees one combo tick
plus one leg tick for that combo trade. It does not receive duplicate ticks against the same instrument.

To have the Deribit data client open the real leg trade channels alongside a combo trade
subscription, pass `params={"subscribe_combo_legs": True}` to `subscribe_trades`. When
unsubscribing that combo trade stream, Nautilus also closes the leg subscriptions opened by
this opt-in.

Deribit already publishes block trades and Block RFQs per leg, so the adapter forwards
them through the standard 1:1 trade path. See [Trade ID provenance](#trade-id-provenance)
for how block- and RFQ-origin trades are tagged on the resulting `TradeTick`.

### Historical combo trades

The standard per-instrument trades endpoint accepts combo instrument names. To sweep all combos
of a given product kind in one call, use `get_last_trades_by_currency` via
`DeribitHttpClient::inner()`:

```rust
use nautilus_deribit::http::{
    models::{DeribitCurrency, DeribitProductType},
    query::GetLastTradesByCurrencyParams,
};

let params = GetLastTradesByCurrencyParams::builder()
    .currency(DeribitCurrency::BTC)
    .kind(DeribitProductType::FutureCombo)
    .count(50_u32)
    .include_old(true)
    .build()?;
let resp = client.inner().get_last_trades_by_currency(params).await?;
```

Each returned `DeribitPublicTrade` carries `legs: Option<Vec<DeribitTradeLeg>>` plus the
`combo_id` and `combo_trade_id` fields used to correlate per-leg trades.

## Trade ID provenance

Public `TradeTick`s emitted by the adapter prefix the venue trade ID when the trade
originated from a Block RFQ, a block trade, or a combo. Strategies that need to
distinguish these from plain trades can pattern-match the prefix on `TradeTick.trade_id`.
The raw Deribit `trade_id` is preserved after the prefix, so reconciliation against
Deribit's own IDs is a prefix strip.

| Prefix       | Source field     | Meaning                                                        |
| ------------ | ---------------- | -------------------------------------------------------------- |
| `RFQ-`       | `block_rfq_id`   | Trade originated from a Block RFQ.                             |
| `BLK-`       | `block_trade_id` | Trade is a non-RFQ block trade.                                |
| `COMBO-`     | `combo_id`       | Per-leg trade whose parent originated from a combo instrument. |
| *unprefixed* | (none of above)  | Standard trade.                                                |

Precedence when multiple tags are present: `RFQ-` > `BLK-` > `COMBO-`. Block RFQs are themselves block trades
on Deribit, so the RFQ tag wins. Combos executed as block trades are tagged `BLK-` because the block flow is
the more important reconciliation signal.

This applies only to public trades (`TradeTick`). `FillReport.trade_id` is unchanged so
reconciliation against `get_user_trades_*` keeps working.

:::note
This is a one-way convention introduced in NautilusTrader 1.228.0. Replay data captured before that release
lacks prefixes. If you store and compare `trade_id` strings across releases, strip the prefix on the new-data
side. Alternatively, filter by prefix only on data captured after the upgrade.
:::

## Market data

Live subscriptions are served from WebSocket channels. Historical requests go over HTTP. Every channel that
takes an `{interval}` resolves it through the `interval` subscription parameter and the default selection
rules described under [Order book subscriptions](#order-book-subscriptions).

The adapter rejects trade and bar subscriptions and history requests for [routed spot pairs](#spot).
Order book data remains available.

| Nautilus subscription | Deribit channel                                                           | Notes                                                                      |
| --------------------- | ------------------------------------------------------------------------- | -------------------------------------------------------------------------- |
| Instruments           | `instrument.state.{kind}.{currency}`                                      | `kind` and `currency` params both default to `any`.                        |
| Instrument status     | `instrument.state.{kind}.{currency}`                                      | Channel derived from the instrument ID; every instrument on it is emitted. |
| Book deltas           | `book.{instrument}.raw` or `book.{instrument}.{group}.{depth}.{interval}` | `L2_MBP` only; see [Order book subscriptions](#order-book-subscriptions).  |
| Book depth            | `book.{instrument}.{group}.10.{interval}`                                 | Always the grouped channel, fixed at depth 10.                             |
| Quotes                | `quote.{instrument}`                                                      | Top of book; this channel takes no interval.                               |
| Trades                | `trades.{instrument}.{interval}`                                          | See [Trade publishing](#trade-publishing) for combo behavior.              |
| Bars                  | `chart.trades.{instrument}.{resolution}`                                  | See [Bars](#bars).                                                         |
| Mark prices           | `ticker.{instrument}.{interval}`                                          | Parsed from the ticker payload.                                            |
| Index prices          | `ticker.{instrument}.{interval}`                                          | Parsed from the ticker payload.                                            |
| Option greeks         | `ticker.{instrument}.{interval}`                                          | Options only.                                                              |
| Funding rates         | `perpetual.{instrument}.{interval}`                                       | Perpetuals only; other instruments are rejected.                           |
| Volatility index      | `deribit_volatility_index.{index_name}`                                   | Custom data; see [Volatility index](#volatility-index).                    |

| Nautilus request             | Deribit endpoint                                | Notes                                               |
| ---------------------------- | ----------------------------------------------- | --------------------------------------------------- |
| Instrument                   | `public/get_instrument`                         | Uses the symbol from a single `InstrumentId`.       |
| Instruments                  | `public/get_instruments`                        | Scoped to the configured `product_types`.           |
| Trades                       | `public/get_last_trades_by_instrument_and_time` | Accepts combo instrument names.                     |
| Bars                         | `public/get_tradingview_chart_data`             | See [Bars](#bars).                                  |
| Funding rates                | `public/get_funding_rate_history`               | See [Funding rates](#funding-rates).                |
| Book snapshot                | `public/get_order_book`                         | Requires the instrument in the client cache.        |
| Option-chain reference price | `public/ticker`                                 | Used internally to bootstrap dynamic strike ranges. |
| `DeribitBookSummary`         | `public/get_book_summary_by_currency`           | Custom data; see [Book summaries](#book-summaries). |

The adapter completes each accepted request for instruments (single or bulk), trades, bars, funding
rates, book snapshots, and book summaries once with its original request ID. If a lookup for a
configured product type fails, the bulk instrument response carries any usable instruments in `data`
along with `failure_reason`.

A trade history request can return rows collected before a page fails or the request is canceled.
When partial rows are available, `on_historical_trades()` receives them before `on_data_response()`
reports `failure_reason`.
See [Historical completion](../concepts/actors.md#historical-completion).

### Instrument status

The adapter maps the [documented Deribit instrument states](https://docs.deribit.com/subscriptions/market-data/instrumentstatekindcurrency)
to `InstrumentStatus` events. The `is_trading` flag is true only for `TRADING`.

| Deribit state | Market status action        | Meaning                                       |
| ------------- | --------------------------- | --------------------------------------------- |
| `open`        | `TRADING`                   | The order book accepts orders.                |
| `settlement`  | `PAUSE`                     | Trading pauses during settlement or delivery. |
| `delivered`   | `CLOSE`                     | The contract has expired and settled.         |
| `inactive`    | `SUSPEND`                   | Deribit has deactivated the order book.       |
| `locked`      | `HALT`                      | The order book accepts cancellations only.    |
| `halted`      | `HALT`                      | An error has halted trading.                  |
| `archivized`  | `NOT_AVAILABLE_FOR_TRADING` | Deribit has archived the expired instrument.  |

After [daily settlement](https://support.deribit.com/hc/en-us/articles/29734325712413-Settlement)
at 08:00 UTC, contracts that have not expired normally reopen.

The adapter also accepts the legacy states `created` (`PRE_OPEN`), `started` (`TRADING`),
`settled` and `closed` (`CLOSE`), and `terminated` (`NOT_AVAILABLE_FOR_TRADING`).
For an unknown state, the adapter logs a warning and skips that notification.

### Notification coalescing

Deribit documents a minimum 10 ms send interval for the channels below, with an immediate send
for the first change after a quiet period. See the [Deribit JSON-RPC changelog](https://docs.deribit.com/changelogs/jsonrpc).

- Raw book notifications can combine multiple price-level changes.
- Public raw trade notifications can carry multiple distinct trades.
- Quote notifications carry the latest top of book.
- Raw order notifications retain the latest state per order, so intermediate states can be skipped.

The adapter receives fills as separate trade records on `user.trades.any.any.raw`, a channel
outside the announced 10 ms rule.

The adapter decodes each order or trade in a `user.orders` or `user.trades` notification separately, and
each trade in a submit reply. It skips a record that it cannot read, such as an order without a valid
`order_id`, logs a warning with the reason, and still processes the others. It accepts a trade without
`order_type` or `liquidity`. Without `liquidity`, the fill has no liquidity side.

A trade without a price, amount, or fee is unreadable. The order lacks that fill until Deribit sends a
readable copy of the trade. Nautilus can also infer the fill when reconciliation or a
[`QueryOrder` with a venue order ID](#order-querying) reports the filled quantity.

If Nautilus has already inferred the fill, a readable copy of the trade that arrives later counts it a
second time. This applies to trades in submit replies and in notifications.

A fill can arrive before the first status of an order that this client did not submit. The adapter
holds the fill until that status arrives, so that Nautilus creates the order before it applies the
fill. Without a status, it releases the fill after about 500 ms, or earlier on a reconnect, a stop,
or a cancellation of the order by this client. It does not hold a fill that Deribit marks as a
liquidation of your side.

If the status of such an order includes a fill that has not arrived yet, Nautilus infers the fill
and can count it again when it arrives.

Deribit documents a 100 ms send interval for routine raw ticker updates. Changes to the best bid,
best ask, or instrument state can prompt an immediate send.
See the [Deribit ticker channel](https://docs.deribit.com/subscriptions/market-data/tickerinstrument_nameinterval).

### Bars

Deribit chart resolutions are `1`, `3`, `5`, `10`, `15`, `30`, `60`, `120`, `180`, `360`, and
`720` minutes, plus `1D`. Both the live and historical paths require `EXTERNAL` aggregation.

Historical requests are strict: a bar type that does not map onto one of those resolutions is
rejected, as is any aggregation other than minute, hour, and day.

Live subscriptions snap instead. The requested step is rounded **up** to the next supported resolution, so a
2-minute step opens Deribit's 3-minute channel and a 6-minute step opens the 10-minute channel. Anything
longer than 720 minutes becomes `1D`. Aggregations other than minute, hour, and day fall back to 1 minute with
a warning.

Each received candle is stamped with the `BarType` derived from the venue resolution, always with a `LAST`
price type. Subscribe with a bar type that names a supported resolution and `LAST`. Otherwise, bars publish
under a different `BarType` than your subscription and never reach your handler.

`Bar.volume` comes from the chart `cost` field (USD) for inverse perpetuals and inverse futures,
and from the `volume` field (base currency) for everything else, including options and option
spreads flagged inverse. This keeps `Bar.volume` and `TradeTick.size` on one unit per instrument.

## Order book subscriptions

Deribit publishes L2 (market-by-price) book data. Use `BookType.L2_MBP` for
`subscribe_book_deltas`, `subscribe_book_depth`, and `subscribe_book_at_interval`.

### Raw feeds

Raw order book channels require authentication to limit abuse. They send an initial full snapshot
followed by incremental changes. See [Notification coalescing](#notification-coalescing) for send
timing and batching.

### Aggregated feeds

Grouped channels deliver complete depth-limited snapshots at the selected interval, such as
100 ms. Each snapshot replaces the subscribed book.

- Available without authentication.
- Recommended for most use cases.
- Lower message volume, easier to process.
- The data client defaults to grouped 100 ms snapshots without authentication.

`subscribe_book_depth` emits `OrderBookDepth` snapshots with up to 10 levels per side and zero order counts
because Deribit does not supply counts. These snapshots do not replace a raw-delta book or change its
sequence tracking. Grouped `subscribe_book_deltas` subscriptions emit deltas that replace the subscribed
book, including when they share a channel with a depth subscription.

The lower-level `DeribitWebSocketClient::subscribe_book` defaults to the non-grouped
`book.{instrument}.100ms` channel. That channel sends an initial snapshot followed by incremental
updates linked by `prev_change_id`.

### Subscription parameters

Use these parameters to select a Deribit book feed.

| Parameter  | Values                                      | Notes                                                                      |
| ---------- | ------------------------------------------- | -------------------------------------------------------------------------- |
| `interval` | `raw`, `100ms`, `agg2`                      | `agg2` batches at about 1 second intervals. `raw` requires authentication. |
| `group`    | `none`, [price group][deribit-grouped-book] | Defaults to `none`. Applies only to grouped channels.                      |
| `depth`    | `1`, `10`, `20`                             | Grouped levels per side for book delta subscriptions. Defaults to `10`.    |

For book deltas, pass `params["interval"]` to set the interval explicitly. If you omit it, the data
client uses `raw` on an authenticated connection and the grouped `100ms` feed otherwise.

The typed `depth` argument takes precedence over `params["depth"]`. The data client validates the
selected depth and explicit interval before routing book deltas. The [raw channel][deribit-raw-book]
delivers the full book.

`subscribe_book_at_interval` uses the delta subscription rules to select the source feed.
Its `interval_ms` sets the local snapshot interval. `subscribe_book_depth` uses 10 levels and
maps an omitted or `raw` interval to grouped `100ms`.

The final delta unsubscribe releases its reference to the original channel. Deribit receives an
unsubscribe when the channel loses its last reference. An active depth subscription keeps its
channel open, whether it shares the delta channel or uses a different one.

When calling the Rust data client directly, send one matching unsubscribe per accepted acquisition.
Reuse the original `params` and leave any omitted values omitted. Use distinct Deribit feed
parameters for different delta channels on the same instrument.

[deribit-grouped-book]: https://docs.deribit.com/subscriptions/orderbook/bookinstrument_namegroupdepthinterval
[deribit-raw-book]: https://docs.deribit.com/subscriptions/orderbook/bookinstrument_nameinterval

```python
from nautilus_trader.model import BookType
from nautilus_trader.model import InstrumentId

instrument_id = InstrumentId.from_str("BTC-PERPETUAL.DERIBIT")

# Public 100ms aggregated feed when no API credentials are configured.
strategy.subscribe_book_deltas(instrument_id, BookType.L2_MBP)

# Raw feed. This is also the authenticated default when no interval is supplied.
strategy.subscribe_book_deltas(
    instrument_id,
    BookType.L2_MBP,
    params={"interval": "raw"},
)

# Force an aggregated feed on an authenticated connection.
strategy.subscribe_book_deltas(
    instrument_id,
    BookType.L2_MBP,
    params={"interval": "100ms", "depth": 10},
)
```

:::note
Raw order book feeds require an authenticated WebSocket connection. Ensure API credentials are
configured before subscribing to raw feeds.
:::

### Sequence gap recovery

The adapter tracks sequence by exact channel. For non-grouped channels, it checks each incremental
update's `prev_change_id` against the last accepted `change_id` and drops deltas before the first
snapshot. The numeric `change_id` can jump while this chain remains intact. Grouped channels stream
standalone snapshots that need no chain validation.

When a gap is detected (a missed message), or a level in a book message fails conversion to `Price`
or `Quantity` (for example, a value beyond their range), the adapter drops that message and starts
a bounded recovery. A valid snapshot can reseed the sequence and complete recovery before the first
subscription replacement starts. When recovery replaces a subscription, the adapter:

1. Suppresses updates for the affected book until it accepts a fresh snapshot.
2. Unsubscribes from the affected channel.
3. Resubscribes once the unsubscribe is acknowledged, to obtain a fresh snapshot.
4. Resumes normal processing once the channel delivers a snapshot that converts,
   reseeding the sequence from it.

During recovery, the strategy will not receive stale or incomplete book updates. A user-initiated
unsubscribe while a recovery runs cancels the recovery instead of reopening the channel. Recovery
retries transient failures with backoff, then keeps retrying on a 1-15 minute ceiling until a fresh
snapshot arrives. A rejected resubscribe retries within the budget for retryable venue codes
and skips to the ceiling otherwise.

A replacement resubscribes only after the venue acknowledges the channel's unsubscribe. Until then,
the attempt keeps the unsubscribe in flight and each retry re-sends it. Deribit echoes
unsubscribed channels even when they were already gone, so a rejected resubscribe cannot stall
later attempts waiting for an acknowledgement that never comes. Each replacement resubscribes at
most once; a retrying attempt ignores late acknowledgements to earlier attempts.

The adapter polls book health every second. `book_snapshot_timeout_secs` (default 10) bounds each
wait for an initial or post-reconnect snapshot, and each phase of a recovery replacement: the
unsubscribe/resubscribe round trip, then the snapshot wait. One attempt can therefore take up to
twice the timeout. `book_stale_threshold_secs` (default 120) recovers a book whose frames stop
arriving, including a book still waiting for its subscribe acknowledgement. A zero value disables
the corresponding timer; with both disabled, only sequence gaps and conversion failures start a
recovery.

A book on a quiet instrument legitimately goes minutes without frames, and each quiet spell longer
than the stale threshold triggers an unsubscribe/resubscribe cycle. Set the threshold to zero to
disable stale recovery when that churn is unwanted; gaps and snapshot timeouts still start a
recovery.

:::note[Non-grouped book intervals]
`DeribitWebSocketClient::subscribe_book` and `subscribe` reject a second non-grouped interval for
the same instrument on one connection. A conflicting call sends no subscription requests.

To switch intervals, release all subscriptions to the old interval before subscribing to the new
one. Once the release takes effect, the client drops frames from the old channel. The new channel
starts with its own snapshot, which can have a lower sequence or an earlier timestamp than the last
update from the old interval.

Grouped channels, including depth subscriptions, are outside this limit and recover independently.
The data client uses a non-grouped channel for `raw` deltas and grouped channels for other intervals.
:::

The adapter logs a warning and skips a malformed level, including a value that does not parse as a
decimal. A level whose amount rounds to zero at the instrument's size precision is treated as
absent: snapshots skip it, incremental updates delete it, and the adapter logs a warning.

### Live recovery validation

The `deribit-book-stress` harness replays Deribit's public mainnet grouped feeds
(`book.BTC-PERPETUAL.none.10.100ms` and `book.ETH-PERPETUAL.none.10.100ms`) through a
fault-injecting relay and compares every emitted snapshot batch with its raw venue frame. It reads
mainnet because testnet books outside ETH-PERPETUAL sit silent for minutes, so absence faults are
untestable there. The harness subscribes read-only public channels and places no orders.

```bash
bash scripts/strip-adapter-env.bash -- cargo test -p nautilus-deribit --features examples --test deribit-book-stress -- --scenario churn --timeout 10
bash scripts/strip-adapter-env.bash -- cargo test -p nautilus-deribit --features examples --test deribit-book-stress -- --scenario initial --timeout 10
bash scripts/strip-adapter-env.bash -- cargo test -p nautilus-deribit --features examples --test deribit-book-stress -- --scenario disabled --timeout 0
bash scripts/strip-adapter-env.bash -- cargo test -p nautilus-deribit --features examples --test deribit-book-stress -- --scenario edges --timeout 2
```

Raw-channel sequencing and gap recovery are covered by the mock-based conformance test
`test_book_gap_recovery_emits_valid_stream`, which drives a gap through the shared recovery runner
and checks the emitted stream with `BookStreamChecker`. Authenticated raw legs need testnet
credentials and continuous flow, so the live harness does not cover them.

## Funding rates

Deribit exchanges funding continuously, so live and historical `FundingRateUpdate` values leave
`interval` and `next_funding_ns` unset.
See [Deribit funding specifications](https://support.deribit.com/hc/en-us/articles/31424939178397-Funding-Specifications).

Call `request_funding_rates()` for a loaded perpetual. Historical rows use Deribit's hourly
`interest_1h` for `rate`. The adapter converts the venue observation time from milliseconds to
nanoseconds for both `ts_event` and `ts_init`. Deribit reports the rolling eight-hour value
separately in `interest_8h`.
See [Deribit funding history API](https://docs.deribit.com/api-reference/market-data/public-get_funding_rate_history).

- Both time bounds are inclusive. If you omit `end`, it defaults to the time the adapter starts
  the request. If you omit `start`, it defaults to one hour before the effective end.
- `limit` keeps the newest eligible rows. The callback returns rows in chronological order.
- The adapter reads windows of up to 31 days, newest first, and stops once it can satisfy the limit.

Use `on_funding_rate()` for current `interest` updates and `on_historical_funding_rates()` for hourly
history. `cache.funding_rate(instrument_id)` returns the last inserted value, which can be an older
hourly observation after a history request.

If a history request fails or is canceled after collecting rows, `on_historical_funding_rates()`
receives those rows before `on_data_response()` reports `failure_reason`.

## Deribit specific data

### Book summaries

Request `DeribitBookSummary` custom data to fetch one bulk snapshot filtered by currency and product
kind. Each response item includes the Nautilus instrument ID, implied volatility, open interest,
prices, volume, and other fields returned by `public/get_book_summary_by_currency`.

On success, the actor or strategy receives one `on_historical_data` callback.
Each item is a `CustomData` wrapper containing a `DeribitBookSummary` in its `data` field:

```python
from nautilus_trader.adapters.deribit import DERIBIT_CLIENT_ID
from nautilus_trader.adapters.deribit import DeribitBookSummary
from nautilus_trader.model import CustomData
from nautilus_trader.model import DataType


def on_start(self) -> None:
    self.request_data(
        DataType(
            DeribitBookSummary.__name__,
            metadata={"currency": "BTC", "kind": "option"},
        ),
        DERIBIT_CLIENT_ID,
    )


def on_historical_data(self, data: list[CustomData]) -> None:
    for item in data:
        summary = item.data
        if isinstance(summary, DeribitBookSummary):
            self.log.info(
                f"{summary.instrument_id}: mark_iv={summary.mark_iv}, "
                f"open_interest={summary.open_interest}",
            )
```

The `currency` metadata field is required. The optional `kind` field defaults to `option`.
Decimal-backed venue fields, such as `mark_iv` and `open_interest`, are exposed to Python as strings
or `None`.

- When Deribit returns an empty result, `on_historical_data` receives an empty list, followed by
  `on_data_response`.
- Venue errors, adapter shutdown cancellations, and adapter rejections such as missing `currency`
  skip `on_historical_data`. The `on_data_response` hook receives `data=None` with `failure_reason` set.

### Volatility index

The adapter emits `DeribitVolatilityIndex` custom data from Deribit's
`deribit_volatility_index.{index_name}` WebSocket channel. Deribit provides
volatility index streams such as `btc_usd` and `eth_usd`.

| Field        | Type    | Description                                              |
| ------------ | ------- | -------------------------------------------------------- |
| `index_name` | `str`   | Deribit volatility index name, for example `btc_usd`.    |
| `volatility` | `float` | Current volatility index value.                          |
| `ts_event`   | `int`   | UNIX timestamp in nanoseconds when the update occurred.  |
| `ts_init`    | `int`   | UNIX timestamp in nanoseconds when the object was built. |

Subscribe from an actor or strategy with `DataType(DeribitVolatilityIndex.__name__)`.
The `index_name` metadata key is required:

```python
from nautilus_trader.adapters.deribit import DeribitVolatilityIndex
from nautilus_trader.model import ClientId
from nautilus_trader.model import DataType

self.subscribe_data(
    data_type=DataType(DeribitVolatilityIndex.__name__, metadata={"index_name": "btc_usd"}),
    client_id=ClientId.from_str("DERIBIT"),
)
```

## Orders capability

An order's instrument must be loaded by the execution client.
The adapter validates order parameters and queues `OrderSubmitted` before sending an order.
For the following cases, the adapter queues `OrderDenied` and returns `Ok(())` without sending the order.

- `UNSUPPORTED_ORDER_TYPE` for an unsupported order type.
- `UNSUPPORTED_QUOTE_QUANTITY` for a quote quantity in unsupported units.
- `UNSUPPORTED_REDUCE_ONLY` for a reduce-only spot order.
- `UNSUPPORTED_TIME_IN_FORCE: FOK` for a spot market-style order with `FOK`.
- `UNSUPPORTED_TIME_IN_FORCE: <value>` for a non-routed spot market-style order with `DAY`,
  `AT_THE_OPEN`, or `AT_THE_CLOSE`.
- `UNSUPPORTED_TIME_IN_FORCE: <value>` for a derivative market-style order with any value other than
  `GTC` or `GTD`.
- `VALIDATION_FAILED: Deribit does not support display_qty` for an explicit display quantity.

For other validation or event-queue failures, the adapter returns an error without sending the order.
The execution engine handles that error as `OrderDenied`.

For order lists, the adapter skips closed members. It validates the remaining members and queues
all `OrderSubmitted` events before sending any member. A validation or queuing failure prevents
all venue requests for that list. If the first failure matches one of the cases above, the adapter
queues `OrderDenied` for each remaining member and returns `Ok(())` once all denials are queued.
The offending member receives the specific reason and the other members receive `ORDER_LIST_DENIED`.

### Order types

- For **plain options**, only `MARKET` and `LIMIT` pass the adapter's local order type check.
- For **option combos**, only `LIMIT` passes.

Passing this check does not guarantee order type availability, acceptance, or execution on Deribit.
See [Spot](#spot) for additional restrictions on routed pairs.

| Nautilus order type    | Deribit order type | Supported | Notes                                   |
| ---------------------- | ------------------ | --------- | --------------------------------------- |
| `MARKET`               | `market`           | ✓         | Executes against available liquidity.   |
| `LIMIT`                | `limit`            | ✓         | Execution at specified price or better. |
| `STOP_MARKET`          | `stop_market`      | ✓         | Conditional market order on trigger.    |
| `STOP_LIMIT`           | `stop_limit`       | ✓         | Conditional limit order on trigger.     |
| `MARKET_IF_TOUCHED`    | `take_market`      | ✓         | Take-profit style market order.         |
| `LIMIT_IF_TOUCHED`     | `take_limit`       | ✓         | Take-profit style limit order.          |
| `TRAILING_STOP_MARKET` | `trailing_stop`    | -         | *Not currently implemented*.            |
| `TRAILING_STOP_LIMIT`  | N/A                | -         | *Not supported by Deribit*.             |
| `MARKET_TO_LIMIT`      | `market_limit`     | -         | *Not currently implemented*.            |

### Option premium tick sizes

For plain options, the adapter sets `price_increment` to the contract's base `tick_size`.
It does not store Deribit's price-dependent `tick_size_steps` on the option or apply them to order prices.

Check the premium before you submit or amend a limit order.

1. Look up the contract by `instrument_name` and read the raw response from
   [Deribit's `public/get_instrument`](https://docs.deribit.com/api-reference/market-data/public-get_instrument).
1. Compare the premium with the `above_price` thresholds in `tick_size_steps`. Below the first threshold
   or if there are no steps, use the base `tick_size`. Between thresholds or above the last one,
   use the `tick_size` of the step with the highest threshold below the premium.
1. Check that the premium is an exact multiple of that tick size.

For example, if the base tick is `0.0001` BTC and the tick above `0.005` BTC is `0.0005` BTC,
`0.0061` BTC fails the tick size check despite being a multiple of the base tick.
The premium `0.0065` BTC passes because it equals 13 ticks of `0.0005` BTC.

### Execution instructions

| Instruction      | Supported | Notes                                                                                   |
| ---------------- | --------- | --------------------------------------------------------------------------------------- |
| `post_only`      | ✓         | Order will be rejected if it would take liquidity. Uses `reject_post_only=true`.        |
| `reduce_only`    | ✓         | Derivatives only. The order can only reduce an existing position.                       |
| `quote_quantity` | ✓         | USD-quoted inverse perpetuals, inverse dated futures, and inverse futures spreads only. |
| `display_qty`    | -         | *Not currently implemented*. The adapter denies iceberg and other display instructions. |

### Time in force

| Time in force | Supported | Notes                                                                              |
| ------------- | --------- | ---------------------------------------------------------------------------------- |
| `GTC`         | ✓         | Good till canceled (`good_til_cancelled`).                                         |
| `GTD`         | ✓         | Derivatives only; expires at 8:00 UTC (`good_til_day`).                            |
| `IOC`         | ✓         | Immediate or cancel (`immediate_or_cancel`). Derivatives: limit-style orders only. |
| `FOK`         | ✓         | Fill or kill (`fill_or_kill`). Limit-style orders only.                            |

The adapter sends `time_in_force` on limit-style orders (`LIMIT`, `STOP_LIMIT`, and `LIMIT_IF_TOUCHED`).

[Deribit's JSON-RPC rules][spot-order-rules] list `fill_or_kill` for **spot `LIMIT` orders** on both routes.
The adapter allows `FOK` on these orders and sends `time_in_force=fill_or_kill`.

The venue can still reject the order. On December 29, 2026, Deribit Testnet rejected a routed
`BTC_USDC` limit sell with `FOK` and no `post_only`. The response gave the
[general rejection code `11030`](https://docs.deribit.com/articles/spot-trading-venues#errors-and-rejections)
(`other_reject`) with `time_in_force` as the reason.

Market-style orders (`MARKET`, `STOP_MARKET`, and `MARKET_IF_TOUCHED`) follow these rules:

- **Derivatives with `GTC`**: the adapter omits the field and Deribit applies `good_til_cancelled`. If the
  order cannot fill in full, the remainder can rest at the edge of Deribit's allowed price range.
- **Derivatives with `GTD`**: the adapter sends `good_til_day` for `STOP_MARKET` and `MARKET_IF_TOUCHED`.
  A Nautilus `MARKET` order cannot use `GTD`.
- **Derivatives with any other value**: the adapter denies the order. Deribit refuses `immediate_or_cancel`
  and `fill_or_kill` on these types. To use `IOC` or `FOK`, submit a `LIMIT` order.
- **Spot with `GTC` or `IOC`**: the adapter omits `time_in_force` on orders that pass validation.
- **Spot with `FOK`**: the adapter denies the order locally because omitting the field would lose the
  fill-or-kill guarantee.
- **Spot with `DAY`, `AT_THE_OPEN`, or `AT_THE_CLOSE`**: the adapter denies the order locally because
  omitting the field would lose the session or auction constraint. [Routed pairs](#spot) report
  their own reasons.

For spot `MARKET` orders, Deribit accepts an omitted `time_in_force` on both routes. It also
accepts `good_til_cancelled` on its own matching engine and `immediate_or_cancel` on the Coinbase
route. See the [Deribit JSON-RPC spot order rules][spot-order-rules].

[spot-order-rules]: https://docs.deribit.com/articles/spot-trading-venues#json-rpc

:::note
**GTD on Deribit**: Unlike other exchanges where GTD accepts an arbitrary expiry time,
Deribit's `good_til_day` always expires at 8:00 UTC the same or next day. Custom expiry times
will be logged as warnings and the order will use the exchange's fixed expiry behavior.
:::

### Trigger types

Conditional orders (stop orders) support different trigger price sources:

| Trigger type  | Supported | Notes                                                |
| ------------- | --------- | ---------------------------------------------------- |
| `last_price`  | ✓         | Uses the last traded price. Also used for `DEFAULT`. |
| `mark_price`  | ✓         | Uses the mark price.                                 |
| `index_price` | ✓         | Uses the underlying index price.                     |

Any other Nautilus trigger type is dropped from the request rather than mapped. Deribit requires
`trigger` on stop-loss and take-profit orders, so use one of the three above for conditional
orders.

```python
# Example: Stop loss using mark price trigger
stop_order = order_factory.stop_market(
    instrument_id=instrument_id,
    order_side=OrderSide.SELL,
    quantity=Quantity.from_str("0.1"),
    trigger_price=Price.from_str("45000.0"),
    trigger_type=TriggerType.MARK_PRICE,  # Use mark price for trigger
)
strategy.submit_order(stop_order)
```

### Batch operations

| Operation                | Supported | Notes                                                                    |
| ------------------------ | --------- | ------------------------------------------------------------------------ |
| Submit order list        | ✓         | Sends each order as an individual Deribit order. No atomic venue batch.  |
| Batch cancel by order ID | ✓         | Sends individual `private/cancel` requests for each venue order ID.      |
| Cancel all by instrument | ✓         | Uses `private/cancel_all_by_instrument` when no side filter is supplied. |
| Side-filtered cancel all | ✓         | Filters cached open orders locally, then cancels each matching order.    |
| Batch modify             | -         | *Not currently implemented*: single order modify is supported.           |

### Post-only behavior

Deribit offers two post-only modes:

1. **Price adjustment (Deribit default)**: If a post-only order would cross the spread and execute,
   Deribit automatically adjusts the price to one tick inside the spread.
2. **Reject mode**: Order is immediately rejected if it would cross the spread.

The Nautilus adapter uses **reject mode** (`reject_post_only=true`) for deterministic behavior.
The adapter emits `OrderRejected` with `due_post_only=true` for error code `11054` or an order result
with `order_state="rejected"` and `reject_reason="post_only_reject"`. Other rejections set this flag to
`false`. These rules also apply to rejections forwarded from Coinbase Exchange.

This allows strategies to differentiate between:

- Orders rejected due to post-only violation (attempted to take liquidity).
- Orders rejected for other reasons (insufficient margin, invalid price, etc.).

### Order replies

An order result in Deribit's submit reply resolves an order that is still `SUBMITTED` as follows:

- **Accepted**: the result carries a valid fill for the order, or it carries no valid fill and
  `order_state` is `open`, `untriggered`, `triggered`, or `speed_bumped`. The adapter emits
  `OrderAccepted`, then `OrderFilled` for each valid fill.
- **Rejected**: `order_state` is `rejected`. The adapter emits `OrderRejected`, even if the result has no
  valid `order_id`.
- **Canceled**: `order_state` is `cancelled` and `filled_amount` is zero, as for an `IOC` order that finds no
  match. The adapter emits `OrderAccepted`, then `OrderCanceled`.
- **Unresolved**: in any other case, the order stays `SUBMITTED` until an order update, a fill, or an
  [order query](#order-querying) resolves it.

The adapter logs an error when it cannot read an order result:

- **Any command**: it discards a result without a valid `order_id`, except to reject a submitted order.
- **Edit**: it also discards a result with a trade that it cannot read or that lacks `order_type` or
  `liquidity`. In a submit result, it skips only the [unreadable trade](#notification-coalescing).

After a discarded result, the command stays [in flight](../concepts/execution/policies.md#command-outcomes),
and the adapter takes the order update and any fills from the notifications.

### Order modification

The adapter uses Deribit's native `private/edit` endpoint rather than cancel-and-replace.
This provides several advantages:

| Benefit                     | Description                                                       |
| --------------------------- | ----------------------------------------------------------------- |
| Single request              | Faster execution, lower latency than cancel + new order.          |
| Queue priority preservation | Keeps position when only reducing quantity or keeping same price. |
| Fill history maintained     | Partial fills remain linked to the same order ID.                 |

**Queue priority rules**:

- **Decreasing quantity only**: Keeps queue position.
- **Same price**: Keeps queue position.
- **Increasing quantity or changing price**: Loses queue position (treated as new order).

A modify command must carry the venue order ID and a price. If either is missing, the adapter emits
`OrderModifyDenied` without reaching Deribit. Quantity is optional and falls back to the cached order's current
quantity.

#### Speed bumps

On affected instruments, a speed bump briefly holds an order that would match immediately.

- Under Deribit's [December 8, 2026 JSON-RPC release](https://docs.deribit.com/changelogs/jsonrpc#release-08-12-2026),
  Deribit refuses a modify during the hold with error `11030` (`other_reject`). The adapter emits
  `OrderModifyRejected`. The order can still trade at its existing terms, and a fresh modify can succeed
  after the hold ends. Deribit also uses `11030` for other refusals.
- An order canceled during the hold can still fill when Deribit releases it. Deribit cancels any unfilled
  remainder. The adapter routes fills received after `OrderCanceled` through reconciliation.

### Position management

| Feature          | Supported | Notes                                                              |
| ---------------- | --------- | ------------------------------------------------------------------ |
| Query positions  | ✓         | Fetched from `private/get_positions` for reconciliation.           |
| Position mode    | -         | *Not supported by Deribit*: net position mode only.                |
| Leverage control | -         | *Not supported by Deribit*: no direct leverage setting.            |
| Margin mode      | -         | *Not currently implemented*: Deribit exposes account margin modes. |

The execution client subscribes to `user.orders`, `user.trades`, and `user.portfolio` (balance and
margin), not to Deribit's combined `user.changes` channel, so no position push reaches the adapter.
Live position state is maintained by Nautilus from the fills on `user.trades` and in
[order queries](#orders-without-a-venue-order-id), and `private/get_positions` supplies the venue
snapshot that reconciliation compares against.

The execution client publishes portfolio changes per currency, including explicit zero balances.
It clears a currency's account-wide margin entry when both margin requirements are zero and
retains balances and live margins for other currencies. The HTTP account snapshot sets the
account-wide margins at startup and replaces them on account queries. See
[Margin scopes](../concepts/accounting.md#margin-scopes).

The standalone Rust WebSocket client emits events for individual currencies. It filters portfolio
notifications when both equity and cash balance are zero.

#### Option expiry

While connected, the execution client checks for confirmed delivery of expired options with open
positions every 30 seconds, independently of startup reconciliation.

- Nautilus **closes positions** at the intrinsic payout when the signed delivery quantity matches
  cached account exposure. On a mismatch, it logs a discrepancy and leaves positions open.
- Nautilus calculates **realized PnL** from trades and commissions recorded through normal
  execution and reconciliation, using the payout as the exit price. Missing offsetting trades can
  skew PnL. Deribit includes delivery fees in account balance updates.
- **Delivery polling** follows `load_ids`. Match `reconciliation_instrument_ids` to that list to
  align both scopes. Nautilus logs missing position reports for unexpired options with cached
  open positions.
- Nautilus blocks **late fills** from updating positions until the settled position is purged from
  the cache.

### Order querying

| Feature              | Supported | Notes                          |
| -------------------- | --------- | ------------------------------ |
| Query open orders    | ✓         | List all active orders.        |
| Query order history  | ✓         | Historical order data.         |
| Order status updates | ✓         | Real-time order state changes. |
| Trade history        | ✓         | Execution and fill reports.    |

`QueryOrder` with a venue order ID sends `private/get_order_state` over the WebSocket.

#### Orders without a venue order ID

An order can lack a venue order ID, for example when Deribit's reply to its submission is lost or
unusable. `QueryOrder` then searches for the order over HTTP:

1. The adapter searches the open orders and recent order history of the command's instrument for a
   Deribit `label` equal to the client order ID.
1. If the order is in the cache, the adapter ignores orders on another instrument or side, and older
   orders. An order is older if Deribit created it more than 5 seconds before the cached submit time.
   If the local clock runs more than 5 seconds ahead of Deribit's, the adapter can also ignore the
   queried order.
1. If the order has fills, the adapter reads its trades. For a combo order, these are the combo's own
   trades, not its leg trades.
1. The adapter reports the order status and any trades that it has not reported yet. A trade that
   also arrives on `user.trades` counts once.

**Superseded status**: the adapter drops a working status, with its trades, if the same client session
submitted the order and already knows that Deribit accepted or closed it.

In the cases below, the adapter logs a warning with the client order ID and reports nothing. You can
query the order again:

- **Order lookup**: a request fails, the search does not leave exactly one order, or the adapter does
  not support an order that uses the client order ID, such as a trailing stop order.
- **Order identity**: the client session already knows the venue order ID under another client order
  ID, or the client order ID under another venue order ID.
- **Fill lookup**: a request fails, or the trades found total less than the order's filled quantity or
  more than its quantity.

Some orders can stay unresolved, however often you repeat the query:

- **Triggered stop orders**: when a stop or take-profit order triggers, Deribit creates a new order
  with its own order ID. A lookup may not resolve an order that triggered while its submit reply was
  lost or unusable.
- **Reused client order IDs**: if the same client session still tracks an earlier order with the same
  client order ID, a lookup cannot resolve the new order. Use a unique ID for each order.
- **Older closed orders**: Deribit removes closed orders from [recent history][deribit-retention]
  after 30 minutes. The adapter does not search older records.

[deribit-retention]: https://docs.deribit.com/articles/accessing-historical-trades-orders

### Contingent orders

| Feature                        | Supported | Notes                                                                          |
| ------------------------------ | --------- | ------------------------------------------------------------------------------ |
| Order lists                    | ✓         | Submitted sequentially as independent orders; there is no atomic venue list.   |
| Native linked orders           | -         | *Not currently implemented*: Deribit exposes `linked_order_type`.              |
| OCO orders                     | -         | *Not currently implemented*: Deribit exposes `one_cancels_other`.              |
| Bracket orders                 | -         | *Not currently implemented*: Deribit exposes `one_triggers_one_cancels_other`. |
| Conditional stop orders        | ✓         | Stop market and stop limit orders.                                             |
| Conditional take-profit orders | ✓         | Market-if-touched and limit-if-touched orders.                                 |

### Liquidation handling

Deribit tags any trade that was triggered by a liquidation. On the
`user.trades` stream and `private/get_user_trades_*` endpoints, the optional
`liquidation` field indicates which side was being liquidated:

| Value  | Meaning                       |
| ------ | ----------------------------- |
| `"M"`  | Maker side was liquidated.    |
| `"T"`  | Taker side was liquidated.    |
| `"MT"` | Both sides were liquidated.   |
| absent | Normal non-liquidation trade. |

For each liquidation-tagged fill, the adapter logs a warning with the instrument, trade ID, order ID, and
liquidation side. Then it emits the `FillReport` through the normal pipeline. Deribit does not operate an ADL
mechanism distinct from the liquidation + insurance-fund / portfolio margin process, so there is no separate
ADL signal to surface.

Upstream references:

- [`user.trades.{instrument_name}.{interval}` channel](https://docs.deribit.com/subscriptions/user/usertradesinstrument_nameinterval)
- [Liquidation documentation](https://support.deribit.com/hc/en-us/articles/25944769313309-Liquidations)

## Rate limiting

Deribit uses credit-based and endpoint-specific rate limits. The official Deribit limits are
authoritative, and they can vary by endpoint, account tier, and current venue policy. The adapter
adds local token buckets to reduce avoidable throttling, but it does not replace Deribit's own
server-side checks.

### HTTP limits

Every HTTP request consumes `deribit:global`. Ticker and book snapshot requests use the shared
`deribit:ticker_book` bucket in place of `deribit:{method}`. Order and account methods also
consume their category buckets.

| Bucket / key          | Adapter bucket        | Notes                                                          |
| --------------------- | --------------------- | -------------------------------------------------------------- |
| `deribit:global`      | 20 req/sec, 100 burst | Applied to every HTTP request.                                 |
| `deribit:orders`      | 5 req/sec, 20 burst   | Matching-engine methods when driving the HTTP client directly. |
| `deribit:account`     | 5 req/sec, 5 burst    | Account, position, order state, and user trade endpoints.      |
| `deribit:ticker_book` | 1 req/sec, 5 burst    | Shared by HTTP ticker and book snapshot requests.              |
| `deribit:{method}`    | 20 req/sec, 100 burst | Default per-method quota for other HTTP requests.              |

Deribit applies a combined production limit of 1 request per second with a burst of 5 to
`public/ticker`, `public/get_order_book`, and `public/get_order_book_by_instrument_id`.
Each call also counts against the default non-matching-engine budget. Deribit counts
authenticated requests per sub-account and unauthenticated requests per IP address.
Production and Testnet use separate venue credit pools. See the
[Deribit JSON-RPC changelog](https://docs.deribit.com/changelogs/jsonrpc).

The adapter applies this local limit to unauthenticated `public/ticker` and `public/get_order_book`
requests on both networks. Each HTTP client has its own local buckets, which its clones share.
Clients on the same network and outgoing IP address can draw from the same venue pool.

Use ticker and book WebSocket subscriptions for continuous updates.

### WebSocket limits

The adapter combines adjacent queued subscribe requests that use the same public or private method without adding a delay.
It splits large subscribe and unsubscribe sets so each serialized JSON-RPC request stays within 32,000 bytes, including
the envelope. Restored subscriptions use the same size bound after reconnect.

| Operation             | Adapter bucket      | Notes                                                          |
| --------------------- | ------------------- | -------------------------------------------------------------- |
| Subscribe/unsubscribe | 3 req/sec, 10 burst | Also the default bucket for every non-order WebSocket request. |
| Order operations      | 5 req/sec, 20 burst | Buy, sell, edit, and cancel via WebSocket.                     |

:::note
The Nautilus adapter uses WebSocket for order submission (not HTTP) for lower latency.
Order operations are rate-limited by `DERIBIT_WS_ORDER_QUOTA` (5 req/sec, 20 burst).
:::

### Credit-based system details

Deribit replenishes non-matching-engine credits continuously. Current public documentation lists
the default non-matching-engine pool as follows:

**Non-matching engine requests**:

| Parameter        | Value              | Notes                           |
| ---------------- | ------------------ | ------------------------------- |
| Cost per request | 500 credits        | Each API call consumes credits. |
| Maximum pool     | 50,000 credits     | Allows 100 request burst.       |
| Refill rate      | 10,000 credits/sec | ~20 sustained requests/second.  |

**Matching engine requests (default tier)**:

| Parameter      | Value          | Notes                            |
| -------------- | -------------- | -------------------------------- |
| Sustained rate | 5 requests/sec | Continuous rate limit.           |
| Burst capacity | 20 requests    | Maximum burst before throttling. |

Higher matching-engine limits are available for market makers and high-volume traders based on
7-day trading volume tiers.

Some Deribit endpoints have stricter method-specific limits. For example, current venue docs list
`public/get_instruments` at 1 request per second with a 50 request burst, and subscription methods
at about 3.3 requests per second with a 10 request burst. Keep `product_types` scoped to the
families you need and avoid repeated full instrument reloads in live systems.

The Nautilus adapter implements broad token bucket rate limiters configured as:

- `DERIBIT_HTTP_REST_QUOTA`: 20 req/sec with 100 burst (global and per-method HTTP)
- `DERIBIT_HTTP_ORDER_QUOTA`: 5 req/sec with 20 burst (matching-engine HTTP)
- `DERIBIT_HTTP_ACCOUNT_QUOTA`: 5 req/sec with 5 burst (account HTTP)
- `DERIBIT_HTTP_TICKER_BOOK_QUOTA`: 1 req/sec with 5 burst (HTTP ticker and book snapshots combined)
- `DERIBIT_HTTP_TRANSACTION_LOG_QUOTA`: 1 req/sec (`private/get_transaction_log`)
- `DERIBIT_WS_ORDER_QUOTA`: 5 req/sec with 20 burst (matching-engine WebSocket)
- `DERIBIT_WS_SUBSCRIPTION_QUOTA`: 3 req/sec with 10 burst (subscribe, unsubscribe, and other non-order requests)

For more details, see the
[Rate limits article](https://docs.deribit.com/articles/rate-limits).

:::warning
When credits run out, Deribit returns `too_many_requests` (code `10028`) and can close the session.
Repeated violations may result in temporary throttling.
:::

When a retryable HTTP read carries `data.wait` or `Retry-After`, the next attempt waits at least
the longer of those hints and the configured backoff. If that delay does not fit the remaining
retry budget, the read returns the error without waiting.

## Connection management

### Platform limits

| Limit                                            | Current Deribit guidance |
| ------------------------------------------------ | ------------------------ |
| Active sessions per API key or login             | 16                       |
| Session and connection-scoped connections per IP | 32                       |
| Web app connections per browser session          | 2                        |

### Session-based authentication

The adapter uses **separate WebSocket sessions** for data and execution clients, each with its own
authentication scope:

| Client           | Session Name         | Purpose                                             |
| ---------------- | -------------------- | --------------------------------------------------- |
| Data client      | `nautilus-data`      | Market data subscriptions (raw feeds require auth). |
| Execution client | `nautilus-execution` | Order operations (buy, sell, edit, cancel).         |

**Authentication flow**:

1. WebSocket connects to Deribit.
2. Client authenticates using `client_signature` grant type with session scope.
3. Tokens are refreshed before expiry.
4. On reconnection, re-authentication is retried with exponential backoff (up to 3 attempts).
   If all attempts fail, only public channel subscriptions are restored.

This session-based approach allows:

- Independent token management per client type.
- Isolated failure domains (data auth failure does not affect execution).
- Clear audit trail in Deribit's session logs.

### Connection readiness

`is_connected()` requires an active WebSocket. When credentials are configured, the data client also
requires successful authentication on that socket. The execution client requires authentication and
confirmation of the order, trade, and portfolio subscriptions. If re-authentication fails, public
feeds can resume while the credentialed client remains unready.

A repeated `connect()` uses the existing session. After any required account or instrument bootstrap,
it waits up to 10 seconds for WebSocket readiness. It returns an error if the transport closes,
re-authentication exhausts its retries, or the wait times out.

### Best practices

The adapter follows Deribit's
[recommended connection practices](https://docs.deribit.com/articles/connection-management-best-practices):

1. **Uses WebSocket subscriptions** for real-time data instead of REST polling, resulting in fewer requests,
   lower latency, and reduced rate limit consumption.
2. **Authenticates all connections** when credentials are provided. Authenticated users benefit
   from higher rate limits and are less likely to be IP rate-limited.
3. **Implements heartbeats** (30 second interval by default) to maintain connection health and detect
   disconnections early.
4. **Handles reconnection** automatically with re-authentication and subscription recovery.

:::tip
Always provide API credentials even for public data access. Authenticated connections have higher
rate limits, and Deribit contacts authenticated clients before applying restrictions during
high-load periods.
:::

:::note
The adapter rejects unsupported heartbeat intervals before connecting. See the
[data client configuration options](#data-client-configuration-options) and
[Deribit's heartbeat API](https://docs.deribit.com/api-reference/session-management/public-set_heartbeat).
:::

## Authentication

Deribit uses API key authentication with HMAC-SHA256 signatures for private endpoints.

To create API credentials:

1. Log into your Deribit account at [deribit.com](https://www.deribit.com)
   (or [test.deribit.com](https://test.deribit.com) for testnet).
2. Navigate to **Account** -> **API**.
3. Click **Add new key** and configure permissions:
   - Enable **read** for market data access
   - Enable **trade** for order execution
   - Enable **wallet** if you need account balance access
4. Note down your **Client ID** (API key) and **Client Secret** (API secret).

:::warning
Keep your API secret secure. Never share it or commit it to version control.
:::

### API key scopes

Each API key on Deribit is assigned a default access scope, which defines the maximum permissions.
Configure appropriate permissions when
[creating your API key](https://docs.deribit.com/articles/creating-api-key):

| Scope              | Required For                                                  |
| ------------------ | ------------------------------------------------------------- |
| `account:read`     | Account information, portfolio data, and the transaction log. |
| `trade:read`       | View orders and positions.                                    |
| `trade:read_write` | Place, modify, and cancel orders.                             |
| `wallet:read`      | View wallet balances and wallet transaction history.          |

**Recommended minimum for trading**: `account:read`, `trade:read_write`, `wallet:read`

:::tip
Follow the principle of least privilege. For data-only access (market data, no trading),
create a read-only key without `trade:read_write`.
:::

## Testnet

Deribit provides a testnet environment for testing strategies without real funds.
To use the testnet, set `environment=DeribitEnvironment.TESTNET` in your client configuration:

```python
from nautilus_trader.adapters.deribit import DeribitDataClientConfig
from nautilus_trader.adapters.deribit import DeribitEnvironment
from nautilus_trader.adapters.deribit import DeribitExecutionClientConfig
from nautilus_trader.adapters.deribit import DeribitProductType
from nautilus_trader.model import AccountId

product_types = [DeribitProductType.FUTURE]
account_id = AccountId.from_str("DERIBIT-001")

data_config = DeribitDataClientConfig(
    product_types=product_types,
    environment=DeribitEnvironment.TESTNET,
)

exec_config = DeribitExecutionClientConfig(
    account_id=account_id,
    product_types=product_types,
    environment=DeribitEnvironment.TESTNET,
)
```

When testnet mode is enabled:

- HTTP requests use `https://test.deribit.com`.
- WebSocket connections use `wss://test.deribit.com/ws/api/v2`.
- Loads credentials from `DERIBIT_TESTNET_API_KEY` and `DERIBIT_TESTNET_API_SECRET` environment variables.

:::note
Testnet API keys are separate from production keys. Create API keys specifically
for the testnet through the testnet interface at [test.deribit.com](https://test.deribit.com).
:::

## Configuration

### Data client configuration options

| Option                             | Default    | Description                                                        |
| ---------------------------------- | ---------- | ------------------------------------------------------------------ |
| `api_key`                          | `None`     | Deribit API key. Loads from environment variables when omitted.    |
| `api_secret`                       | `None`     | Deribit API secret. Loads from environment variables when omitted. |
| `product_types`                    | `[FUTURE]` | Product types to load.                                             |
| `environment`                      | `MAINNET`  | Environment enum (`MAINNET` or `TESTNET`).                         |
| `base_url_http`                    | `None`     | Override for the HTTP JSON-RPC base URL.                           |
| `base_url_ws`                      | `None`     | Override for the WebSocket base URL.                               |
| `proxy_url`                        | `None`     | Optional proxy URL for HTTP and WebSocket transports.              |
| `http_timeout_secs`                | `60`       | Request timeout in seconds for HTTP calls.                         |
| `max_retries`                      | `3`        | Maximum retry attempts for recoverable errors.                     |
| `retry_delay_initial_ms`           | `1,000`    | Initial delay in milliseconds before retrying.                     |
| `retry_delay_max_ms`               | `10,000`   | Maximum delay in milliseconds between retries.                     |
| `heartbeat_interval_secs`          | `30`       | WebSocket heartbeat interval in seconds, in the range [10, 300].   |
| `auth_timeout_secs`                | `None`     | Seconds to await the WebSocket auth result; unset means 30.        |
| `update_instruments_interval_mins` | `60`       | Interval (minutes) between instrument refreshes. `0` disables it.  |
| `book_snapshot_timeout_secs`       | `10`       | Snapshot wait bound in seconds; `0` disables it.                   |
| `book_stale_threshold_secs`        | `120`      | Stale-feed threshold in seconds; `0` disables it.                  |
| `auto_load_missing_instruments`    | `False`    | Lazy-load uncached instruments on subscribe.                       |
| `load_ids`                         | `None`     | Extra instruments to load on connect. Empty or unset adds none.    |
| `transport_backend`                | `Sockudo`  | WebSocket transport backend.                                       |

#### Lazy-load on subscribe

`subscribe_*` commands look up the instrument in the local cache before sending the WebSocket subscribe so the
handler can parse the inbound frames. With `auto_load_missing_instruments = False` (the default), a
subscription returns an error if its instrument was not preloaded by `product_types` or `load_ids`. It does
not silently succeed and then drop subsequent frames at the handler.

To load missing instruments on first subscribe, set `auto_load_missing_instruments = True`. The client fetches
the instrument over HTTP, seeds the WebSocket handler cache, and then forwards the subscribe. HTTP failures
are logged and the WebSocket subscribe is skipped.

### Execution client configuration options

| Option                   | Default    | Description                                                        |
| ------------------------ | ---------- | ------------------------------------------------------------------ |
| `account_id`             | Required   | Nautilus account ID for generated reports and events.              |
| `api_key`                | `None`     | Deribit API key. Loads from environment variables when omitted.    |
| `api_secret`             | `None`     | Deribit API secret. Loads from environment variables when omitted. |
| `product_types`          | `[FUTURE]` | Product types to load.                                             |
| `environment`            | `MAINNET`  | Environment enum (`MAINNET` or `TESTNET`).                         |
| `base_url_http`          | `None`     | Override for the HTTP JSON-RPC base URL.                           |
| `base_url_ws`            | `None`     | Override for the WebSocket base URL.                               |
| `proxy_url`              | `None`     | Optional proxy URL for HTTP and WebSocket transports.              |
| `http_timeout_secs`      | `60`       | Request timeout in seconds for HTTP calls.                         |
| `max_retries`            | `3`        | Maximum retry attempts for recoverable errors.                     |
| `retry_delay_initial_ms` | `1,000`    | Initial delay in milliseconds before retrying.                     |
| `retry_delay_max_ms`     | `10,000`   | Maximum delay in milliseconds between retries.                     |
| `auth_timeout_secs`      | `None`     | Seconds to await the WebSocket auth result; unset means 30.        |
| `load_ids`               | `None`     | Reconciliation scope. Empty or unset means every instrument.       |
| `transport_backend`      | `Sockudo`  | WebSocket transport backend.                                       |

`transport_backend` selects between the `Sockudo` and `Tungstenite` WebSocket transports. The default is
`Sockudo` when the `transport-sockudo` Cargo feature is enabled, as in published Python wheels. A Rust build
without that feature defaults to `Tungstenite`.

Set the same `load_ids` on the data and execution clients. A non-empty set limits reconciliation to
those instruments, including when `product_types` loads other instruments. With `load_ids` unset or
empty, every instrument is in scope. Set `reconciliation_instrument_ids` to the same set, or a
continuous position check can treat an omitted position as flat.

Report requests fail when the adapter cannot resolve the instrument for an in-scope order that may
be active or an in-scope non-flat position. Bulk order reads also fail when the adapter cannot parse
an in-scope order from an open orders endpoint or an in-scope history order that may be active.

For in-scope orders and fills inside the request window, direct bulk reads fail when a closed order
or fill has no cached instrument or the adapter cannot parse a closed history order. Unbounded
mass status logs missing historical instruments and fails on closed history parse errors.

HTTP fill history accepts trades that omit `order_type` or `liquidity`. The adapter first applies
the instrument and time filters. A fill request filtered by venue order ID then skips a trade
whose valid order ID differs from the requested ID before parsing its fill data.

Direct reads, filtered reads, and mass status fail on any of these conditions.

- A trade that cannot be excluded by the filters has invalid required data, such as an unreadable
  order ID or an invalid commission.
- Copies of the same trade for the same order contain conflicting fill data.
- Pagination cannot cover the request window.

Bounded mass status uses and declares the same cutoff for closed orders and fills. It includes
active orders regardless of age.

- It keeps available reports and marks history incomplete if an in-window closed history order cannot be
  parsed, an in-window closed order or fill lacks a cached instrument, or a fill lacks an order
  report. It also marks history incomplete if the cutoff is at least 30 minutes old when report
  collection ends because of Deribit's [recent closed-order retention][deribit-retention].
- If a successful position snapshot omits an instrument in the order or fill reports, the adapter
  emits an explicit flat report when the cache has an open position or the adapter skipped an
  in-window historical row it could not parse or map. This rule excludes spot pairs and expired
  options.

See [Bounded history safety](../concepts/execution/reconciliation_startup.md#bounded-history-safety).

The execution client waits up to 10 seconds after emitting the initial account snapshot for the
account to appear in the engine cache. Connect fails if the account is still missing.

After the private WebSocket reconnects, the execution client can defer reduce-only orders
until the replacement socket authenticates. It rejects an unsent order if the connection drops or
re-authentication fails after its retries or times out.
During [live node shutdown](../concepts/live.md#submission-recovery-at-shutdown), `delay_post_stop`
limits when the client can dispatch deferred orders. The client rejects orders still waiting at
disconnect, which can leave positions open.

During startup the execution client spends up to five seconds trying to load missing definitions for
in-scope open orders and non-flat positions. It publishes the definitions it loads before
reconciliation and logs failed lookups. Report generation uses the adapter's HTTP cache and does
not fetch missing definitions.

After a stop or reset, the next connect refetches `load_ids` omitted from the `product_types` queries,
even if they are cached. A new connection after stop also reloads the instruments needed by current
account activity. Reset clears the adapter's HTTP and WebSocket instrument caches when the client
has no established session. A client that retains its session keeps its definitions to decode
order and fill updates. It republishes retained account definitions missing from the engine cache
on the next connect.

### Production configuration

Below is an example live node using Deribit data and execution clients:

```python
from nautilus_trader.adapters.deribit import DeribitDataClientConfig
from nautilus_trader.adapters.deribit import DeribitDataClientFactory
from nautilus_trader.adapters.deribit import DeribitEnvironment
from nautilus_trader.adapters.deribit import DeribitExecutionClientConfig
from nautilus_trader.adapters.deribit import DeribitExecutionClientFactory
from nautilus_trader.adapters.deribit import DeribitProductType
from nautilus_trader.common import Environment
from nautilus_trader.live import LiveNode
from nautilus_trader.model import AccountId
from nautilus_trader.model import TraderId

product_types = [DeribitProductType.FUTURE]
trader_id = TraderId.from_str("TRADER-001")
account_id = AccountId.from_str("DERIBIT-001")

node = (
    LiveNode.builder("DERIBIT-NODE-001", trader_id, Environment.LIVE)
    .add_data_client(
        None,
        DeribitDataClientFactory(),
        DeribitDataClientConfig(
            product_types=product_types,
            environment=DeribitEnvironment.MAINNET,
            api_key=None,
            api_secret=None,
        ),
    )
    .add_exec_client(
        None,
        DeribitExecutionClientFactory(),
        DeribitExecutionClientConfig(
            account_id=account_id,
            product_types=product_types,
            environment=DeribitEnvironment.MAINNET,
            api_key=None,
            api_secret=None,
        ),
    )
    .build()
)
```

### API credentials

There are multiple options for supplying your credentials to the Deribit clients.
Either pass the corresponding values to the configuration objects, or
set the following environment variables:

For Deribit live (production) clients:

- `DERIBIT_API_KEY`
- `DERIBIT_API_SECRET`

For Deribit testnet clients:

- `DERIBIT_TESTNET_API_KEY`
- `DERIBIT_TESTNET_API_SECRET`

:::tip
We recommend using environment variables to manage your credentials.
:::

### Product types

The `product_types` configuration option controls which Deribit product families are loaded.
Available options via the `DeribitProductType` enum:

- `DeribitProductType.FUTURE` - Perpetual and dated futures.
- `DeribitProductType.OPTION` - Call and put options.
- `DeribitProductType.SPOT` - Spot trading pairs.
- `DeribitProductType.FUTURE_COMBO` - Future spread instruments.
- `DeribitProductType.OPTION_COMBO` - Option spread instruments.

Example loading multiple product types:

```python
from nautilus_trader.adapters.deribit import DeribitDataClientConfig
from nautilus_trader.adapters.deribit import DeribitProductType

config = DeribitDataClientConfig(
    product_types=[
        DeribitProductType.FUTURE,
        DeribitProductType.OPTION,
    ],
    # ... other config
)
```

### Base URLs

The `environment` option selects these defaults. Set `base_url_http` or `base_url_ws` to point
either transport somewhere else, such as a local proxy or a capture harness.

| Environment | HTTP URL                   | WebSocket URL                      |
| ----------- | -------------------------- | ---------------------------------- |
| Production  | `https://www.deribit.com`  | `wss://www.deribit.com/ws/api/v2`  |
| Testnet     | `https://test.deribit.com` | `wss://test.deribit.com/ws/api/v2` |

## Server infrastructure

Deribit's matching engine is located in **Equinix LD4, Slough, UK**. For latency-sensitive strategies,
consider hosting in or near London. Colocation and cross-connect options are available directly
from Deribit for institutional clients.

For most users connecting via internet, the adapter's built-in retry logic, heartbeat monitoring,
and automatic reconnection handling provide reliable connectivity.

For more details, see the [Server Infrastructure article](https://support.deribit.com/hc/en-us/articles/25944617582877-Server-Infrastructure).

## Contributing

:::info
For additional features or to contribute to the Deribit adapter, please see our
[contributing guide](https://github.com/nautechsystems/nautilus_trader/blob/develop/CONTRIBUTING.md).
:::
