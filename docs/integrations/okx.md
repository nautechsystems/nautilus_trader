# OKX

Founded in 2017, OKX is a cryptocurrency exchange that offers spot, margin, perpetual
swap, futures, options, spread, and event contract trading. This integration supports
live market data ingest and order execution on OKX.

## Overview

This adapter is implemented in Rust and exposed to Python through PyO3 bindings. It does not
require external OKX client libraries.

The OKX adapter includes multiple components, which can be used separately or together:

- `OKXHttpClient`: Low-level HTTP API connectivity.
- `OKXWebSocketClient`: Low-level WebSocket API connectivity for Rust callers.
- `OKXDataClient`: Market data feed manager.
- `OKXExecutionClient`: Account management and trade execution gateway.
- `OKXDataClientFactory`: Factory for OKX data clients.
- `OKXExecutionClientFactory`: Factory for OKX execution clients.

:::note
Most users configure a live trading node as shown below. They do not need to use these lower-level components
directly.
:::

## Examples

- [Python examples](https://github.com/nautechsystems/nautilus_trader/tree/develop/examples/live/okx/)
- [Rust examples](https://github.com/nautechsystems/nautilus_trader/tree/develop/crates/adapters/okx/examples/)

## Product support

| Product         | Instrument source    | Data | Exec | Notes                                        |
| --------------- | -------------------- | ---- | ---- | -------------------------------------------- |
| Spot            | `public/instruments` | Yes  | Yes  | Spot trading pairs.                          |
| Margin          | `public/instruments` | Yes  | Yes  | Spot instruments with margin or leverage.    |
| Perpetual swaps | `public/instruments` | Yes  | Yes  | Linear and inverse contracts.                |
| Futures         | `public/instruments` | Yes  | Yes  | Dated futures contracts.                     |
| Options         | `public/instruments` | Yes  | Yes  | Limit-style orders; requires family filters. |
| Spreads         | `sprd/spreads`       | Yes  | Yes  | Snapshots, quotes, trades on business WS.    |
| Event contracts | `public/instruments` | Yes  | No   | Parsed as Nautilus `BinaryOption`.           |

Relevant OKX docs:

- [Get instruments](https://www.okx.com/docs-v5/en/#public-data-rest-api-get-instruments).
- [Get limit price](https://www.okx.com/docs-v5/en/#public-data-rest-api-get-limit-price).
- [Get Spreads (Public)](https://www.okx.com/docs-v5/en/#spread-trading-rest-api-get-spreads-public).
- [Spread trading place order](https://www.okx.com/docs-v5/en/#spread-trading-rest-api-place-order).
- [Event contract series](https://www.okx.com/docs-v5/en/#public-data-rest-api-get-series).

:::note
**Options support**: The adapter supports options market data, venue-provided Greeks
(`subscribe_option_greeks`), and order execution for options instruments. See the
[Options trading](#options-trading) section below for details and the
[Options](../concepts/options.md) guide for subscription patterns.
:::

:::info
**Instrument multipliers**: For derivatives (`SWAP`, `FUTURES`, `OPTION`), instrument
multipliers are calculated as the product of OKX's `ctMult` and `ctVal` fields. This
keeps position sizing aligned with OKX contract size and value.
:::

:::info
For **spot and margin**, `max_quantity` uses OKX's base-currency limit for limit orders (`maxLmtSz`).
OKX reports the market-order size limit (`maxMktSz`) in USDT. If `maxLmtSz` is missing or contains a
valid size beyond NautilusTrader's quantity range or precision, the instrument loads with
`max_quantity` unset. Malformed values fail instrument parsing.
:::

:::info
**Price limits**: OKX exposes `initPxLmtPct`, `floatPxLmtPct`, and `maxPxLmtPct`
on `public/instruments` for spot, margin, swap, and futures instruments. The adapter
preserves non-empty values in the instrument `info` field as `okx_init_px_lmt_pct`,
`okx_float_px_lmt_pct`, and `okx_max_px_lmt_pct`. These fields describe exchange
band percentages, so they are not parsed as static Nautilus `min_price` or `max_price`
values.

Use `OKXHttpClient.request_price_limit(instrument_id)` when you need the current computed buy and sell limits
from OKX's `GET /api/v5/public/price-limit` endpoint. OKX documents the percentage fields as empty for options
and event contracts. The adapter leaves their instrument `info` unchanged.
:::

:::note
OKX finance-product endpoints such as `/api/v5/finance/okusd/*` are outside the OKX
trading adapter surface.
:::

## Instrument updates

The data client loads its instrument cache over REST at connect and subscribes to the OKX
instruments WebSocket channel for each configured instrument type. All update paths honor
the configured instrument types, families, and contract types, and unchanged definitions
are never republished.

| Source              | Trigger                                         | Publishes downstream                                   |
| ------------------- | ----------------------------------------------- | ------------------------------------------------------ |
| Connect load        | REST at connect                                 | Full cache, once                                       |
| Instruments channel | Venue push (incremental)                        | New or changed definitions, `InstrumentStatus` on each |
| REST reconciliation | `update_instruments_interval_mins` (default 60) | New or changed definitions only                        |

Each update first writes the data client, HTTP, and WebSocket caches. Then it publishes new or changed
definitions as `DataEvent::Data(Data::Instrument(_))`. Thus, consumers never observe a definition absent from
the caches. A material change is any serialized field other than `ts_event` and `ts_init`.

The data client uses a non-empty `seriesId` supplied by the public `instruments` WebSocket channel
for an event contract. If the field is missing or empty, the client reuses the known series from
the cached definition for the same instrument. When the update and cached definition both include
an `instIdCode`, the codes must match to reuse the series. With a non-empty `instrument_families`
list, the client caches and publishes WebSocket event contract definitions only for series in the
list. The client delivers instrument status independently of this filter, including when the series
is unknown.

`SPOT` and `MARGIN` share two-part symbols such as `BTC-USDT`. For these symbols,
`OKXDataClientConfig.instrument_types` determines the `instType` for single-instrument REST requests
and individual definition and status subscriptions on the public `instruments` channel.

- **Margin only** (`instrument_types=[OKXInstrumentType.MARGIN]`) selects `MARGIN`.
- **All other configurations** select `SPOT`, including the default and mixed-product selections.

For either selection, the REST row for the requested symbol must report the selected `instType`.
If the types differ or the configuration excludes the selected product, the data client emits one
`DataRequestFailed` with the original request ID. It preserves cached definitions and metadata and publishes no definition.

For a single-instrument request, the data client adds the `.OKX` suffix to the returned instrument or spread
ID and checks it against the requested ID. For an event contract with non-empty `instrument_families`, the
client searches the configured series listings for an `EVENTS` definition with the requested ID and the
queried series ID. When the list is unset or empty, the client searches the available series by instrument ID.
If no definition matches, the request fails without updating the instrument caches.

The same by-ID event lookup serves `OKXHttpClient.request_instrument`. If the fetched definition has an
older `ts_init`, the method returns the newer cached definition. When it accepts the fetched definition,
it uses the fetched price and size increments. If that definition omits `seriesId` or supplies an empty
value, the method reuses a cached series that passes the WebSocket update's identity checks. If there is
no matching series, the returned definition has no series.

For each single or bulk instrument request it receives, the OKX data client fetches current definitions
from REST. When both `start` and `end` are unset, the client returns the cached definition if it has the
same instrument ID and a later `ts_init`. A failed bulk request uses the same rule for usable definitions
in its partial response.

When `start` or `end` is set, the data client returns the fetched definitions and supplied bounds only in
the correlated response and leaves live instrument metadata and definition caches unchanged. Before
delivery, the data engine trims bulk responses to the supplied bounds using each definition's `ts_init`.
See [Historical requests](#historical-requests) for the effect of setting `end`.

- The instruments channel is incremental rather than a snapshot feed. A subscription or reconnect can begin
  without an initial payload. Thus, reconnect replay alone does not reconcile the instrument cache.
- Set the interval to `0` to disable periodic reconciliation. Instruments channel updates are always applied.
  One refresh task runs per connection lifecycle and is cancelled on disconnect, failed-connect teardown,
  stop, and dispose. Spread instruments are included when `load_spreads` is set.
- Instruments that disappear from a REST response are retained in the cache. They may still back open
  subscriptions. Suspension, expiry, and delisting arrive as `InstrumentStatus` events through the instruments
  channel.

## REST order book snapshots

REST snapshots preserve OKX's sequence ID (`seqId`) and book generation time (`ts`, converted from
milliseconds to nanoseconds), even when the book is empty.

- **Order books** from `request_book_snapshot` expose these values as `OrderBook.sequence` and `ts_last`.
  This applies to standard and [RPI](#rpi-market-data) requests, including direct calls to the Rust
  HTTP client's `request_book_snapshot` and `request_rpi_book_snapshot`.
- **Standard snapshot deltas** from `OKXHttpClient.request_orderbook_snapshot` share the same `sequence`,
  `ts_event`, and `ts_init` across the `OrderBookDeltas` batch, its leading `Clear`, and all `Add` deltas.

If a standard snapshot omits `seqId`, both the book and the deltas use zero.
Serializing the raw `OKXOrderBookSnapshot` includes `seqId` even when its value is zero.

In Rust, set `seq_id` in `OKXOrderBookSnapshot` literals. Use `0` if the sequence is unknown.
Include `seq_id` in exhaustive patterns or use `..` to ignore it.

## Order book subscriptions

Rust and Python v2 support the following subscriptions for L2 market-by-price (`L2_MBP`) books:

| Subscription                 | Delivery                            | Depth                                          |
| ---------------------------- | ----------------------------------- | ---------------------------------------------- |
| `subscribe_book_deltas`      | `OrderBookDeltas` on venue updates. | 50 or 400 levels per side; five for spreads.   |
| `subscribe_book_depth`       | Native `OrderBookDepth` snapshots.  | Up to five levels per side.                    |
| `subscribe_book_at_interval` | Cached `OrderBook` at the interval. | All levels retained from the selected channel. |

`subscribe_book_depth` uses OKX's native `books5` snapshots, published on changes at a 100 ms cadence.
`depth=None` defaults to five levels. Requests in `[1, 5]` select the best available levels from each
snapshot. Larger requests and `rpi=True` are rejected. Prices, sizes, and venue order counts come directly
from each snapshot. The adapter does not reconstruct depth snapshots from incremental data.

Delta and interval subscriptions retain the existing channel selection: requests in `[1, 50]` select
the 50-level channel when the configured VIP level permits it, otherwise the public 400-level `books`
channel. Other depths select a 400-level channel. The `rpi` parameter selects `books-rpi` when true.
Channel access remains subject to OKX account permissions. Selecting `vip_level` at VIP4 or above requires
complete API credentials, supplied in config or through the corresponding environment variables. The adapter
logs in on the public socket before subscribing to `books50-l2-tbt` or `books-l2-tbt`. Lower tiers use an
unauthenticated public socket. Setting a VIP level does not grant the corresponding venue permission.

Within each client, native depth consumers share one requested limit per instrument, including
unmanaged subscriptions. A conflicting requested depth is rejected.

Native depth uses a separate feed from deltas and interval books. Unsubscribing either feed leaves
the other active. Spread instruments use their existing shared five-level `sprd-books5` snapshot
feed, which remains active until both delta and depth consumers unsubscribe.

A managed book has one update source: deltas or depth. Compatible managed subscriptions share that source, but
managed depth cannot coexist with managed deltas or interval subscriptions for the same instrument. The data
engine rejects conflicting requests before changing the managed book. Consumers of the same source must agree
on client, book type, depth, and subscription parameters. Different clients may use different configurations
only when all consumers of that source are unmanaged.

To receive both deltas and depth, set `managed=True` on the delta subscription and `managed=False` on the
depth subscription. Unmanaged depth callbacks then leave the delta-managed book unchanged. DataTester selects
this arrangement when both subscriptions are enabled.

Interval delivery uses the data engine's existing delta subscription and timer. It publishes all retained
levels, independently of an unmanaged depth consumer's requested limit. During a connection outage or book
recovery, the timer can continue publishing the last cached book. Native depth delivery resumes with a new
full snapshot after reconnect. It does not depend on delta recovery. See
[order book recovery](#order-book-recovery) for recovery limits.

## Order book recovery

The data client recovers each delta book independently. During recovery, it suppresses incremental updates and
replaces the subscription to request a fresh snapshot. Output resumes only after the client accepts a
snapshot, which requires the replacement unsubscribe and subscribe requests to have been sent. Accepted
snapshots replace all existing price levels. An empty snapshot clears the book.

### Recovery triggers

Recovery starts when:

- A sequence gap occurs.
- An initial subscription send fails.
- An initial or post-reconnect snapshot times out.
- The venue rejects a book subscription.

On a sequence gap, the client drops the mismatched batch and suppresses further incremental updates.
`book_snapshot_timeout_secs` sets the snapshot deadline. For initial subscriptions, the deadline
starts after the subscription is sent, excluding time spent waiting to send.

Reconnecting resets book synchronization on the affected socket. Spread books receive full snapshots
on the business socket, so their recovery starts from an initial send failure, a missing initial
or post-reconnect snapshot, or a subscription rejection.

Stale-feed checks only log warnings, and skip books that a running recovery owns. They do not start
recovery because quiet markets can legitimately have no book changes.

### Retry loop and limits

The adapter uses the
[shared book recovery machinery](../developer_guide/adapters.md#order-book-recovery-ownership). Each
instrument has one recovery loop. It runs until a fresh snapshot is accepted, or until unsubscribe or shutdown
cancels it. Recovery never ends in a failed state.

```mermaid
stateDiagram-v2
    state "Recovering: replace subscription and await snapshot" as Recovering
    state "Retrying at a growing interval" as Ceiling
    state "Book output resumes" as Streaming

    [*] --> Recovering: Recovery triggered
    Recovering --> Recovering: Retryable failure or snapshot timeout
    Recovering --> Streaming: Fresh snapshot accepted
    Recovering --> Ceiling: Non-retryable rejection or retry budget spent
    Ceiling --> Ceiling: Attempt fails
    Ceiling --> Streaming: Fresh snapshot accepted
```

Sending a subscription request keeps the book in recovery until a fresh snapshot is accepted.

- **Attempts**: Up to eight within the initial budget.
- **Initial budget**: 180 seconds, including sends, snapshot waits, and retry delays.
- **Delay**: The first retry is immediate. Later retries use exponential backoff starting at one
  second, with up to one second of jitter and a ten-second cap.
- **After the budget**: Attempts continue at an interval that doubles from one minute to fifteen
  minutes, with up to five seconds of jitter. Each attempt is bounded by one minute, or by the
  snapshot timeout when that is longer. A non-retryable rejection moves straight to this interval.

A running recovery continues across reconnects with its existing budget. This prevents
cancellation between the replacement unsubscribe and subscribe requests. A recovery waiting between
attempts after its budget retries on the new connection at once. Replacing a subscription
preserves its reconnect intent. Unsubscribe and shutdown cancel recovery.

### Persistent failures

When the retry budget runs out, the client logs one error, then a warning for each failed attempt. At the
fifteen-minute interval, a persistently failing book sends about eight subscription requests an hour. This can
occur for an instrument the venue no longer serves. The rate stays well below OKX's limit of 480 per hour on
each connection. A late snapshot completes recovery at any point. Unsubscribe to stop recovery.

### Snapshot correlation limitation

Incremental book channels accept a snapshot only while establishing or recovering synchronization.
Once synchronized, the client discards unsolicited snapshots without replacing the book or resetting
its sequence. Channels that publish recurring full snapshots continue to accept them.

Book subscription sends wait for a completed transport write on the intended connection. Both sends in a
replacement use the same connection. A connection change fails the attempt.

Snapshot acceptance does not correlate subscription acknowledgements with recovery attempts.
A delayed snapshot from an earlier subscription can remain queued while a replacement is sent
and complete the current recovery when the gate opens. Write confirmation does not eliminate this
ambiguity. Recovery also cannot reliably distinguish an unsubscribe error from a subscribe error
when the venue response identifies only the book channel and instrument.

### Disabling snapshot deadlines

Setting `book_snapshot_timeout_secs` to `0` disables snapshot deadlines, including initial and
post-reconnect checks. Sequence gaps and subscription rejections still start recovery.

Within the retry budget, a missing snapshot leaves the current attempt waiting until one of these events:

- The client accepts a snapshot.
- A rejection arrives.
- Recovery is cancelled.
- The 180-second initial budget ends.

Attempts after the budget stay bounded as described above.

### Live recovery validation

The `okx-book-stress` harness is a development tool for changes to book synchronization and recovery. It
connects to OKX mainnet public market data and submits no orders. It checks emitted spot, RPI swap, and spread
books against the book stream contract. It also compares against an independent reconstruction of the venue
feed's best 20 levels.

The harness checks recovery without reconnects, including a dropped replacement snapshot when
deadlines are enabled. It then injects sequence gaps, drops and delays snapshots, forces reconnects,
and exercises unsubscribe and shutdown during recovery.

From the repository root, run:

```bash
CARGO_BUILD_JOBS=16 bash scripts/strip-adapter-env.bash \
  cargo test -p nautilus-okx --features examples --test okx-book-stress -- --timeout 10 --rounds 18
```

`--scenario` selects the run:

- `churn` (default): the fault rounds described above.
- `initial`: drops each book's first snapshot, once per round in a fresh session.
- `turnover`: unsubscribes and resubscribes books during recovery.
- `boundaries`: probes replacement cuts, retry exhaustion into the retry ceiling, and shutdown
  during a reconnect.

`--timeout` sets the snapshot timeout in seconds, where `0` disables snapshot deadlines, and
`--rounds` sets the number of rounds (18 by default).

The harness requires access to the public and business WebSocket endpoints and the public instrument
and spread APIs. Automated book lifecycle tests use local mock servers. See
[Stress harnesses](../developer_guide/spec_data_testing.md#stress-harnesses) for the shared flags
and output format.

## Symbology

OKX uses specific symbol conventions for different instrument types. Add the `.OKX`
suffix when referencing instruments in Nautilus, for example `BTC-USDT.OKX`.

### Symbol format by instrument type

#### SPOT

Format: `{BaseCurrency}-{QuoteCurrency}`

Examples:

- `BTC-USDT` - Bitcoin against USDT (Tether)
- `BTC-USDC` - Bitcoin against USDC
- `ETH-USDT` - Ethereum against USDT
- `SOL-USDT` - Solana against USDT

To subscribe to spot Bitcoin USD in your strategy:

```python
InstrumentId.from_str("BTC-USDT.OKX")  # For USDT-quoted spot
InstrumentId.from_str("BTC-USDC.OKX")  # For USDC-quoted spot
```

#### SWAP (perpetual swaps)

Format: `{BaseCurrency}-{QuoteCurrency}-SWAP`

Examples:

- `BTC-USDT-SWAP` - Bitcoin perpetual swap (linear, USDT-margined)
- `BTC-USD-SWAP` - Bitcoin perpetual swap (inverse, coin-margined)
- `ETH-USDT-SWAP` - Ethereum perpetual swap (linear)
- `ETH-USD-SWAP` - Ethereum perpetual swap (inverse)

Linear vs inverse contracts:

- **Linear** (USDT-margined): Uses stablecoins like USDT as margin.
- **Inverse** (coin-margined): Uses the base cryptocurrency as margin.

#### FUTURES (dated futures)

Format: `{BaseCurrency}-{QuoteCurrency}-{YYMMDD}`

Examples:

- `BTC-USD-261225` - Bitcoin futures expiring December 25, 2026
- `ETH-USD-261225` - Ethereum futures expiring December 25, 2026
- `BTC-USD-270326` - Bitcoin futures expiring March 26, 2027

Futures can be linear or inverse. The adapter derives this from OKX's `ctType` field.

#### SPREADS

Format: `{Leg1InstrumentId}_{Leg2InstrumentId}`

Examples:

- `BTC-USDT_BTC-USDT-SWAP` - Spread between BTC-USDT spot and BTC-USDT perpetual swap
- `ETH-USD-SWAP_ETH-USD-261225` - Spread between ETH-USD perpetual swap and dated future

Set `load_spreads=True` on the data client to load live OKX spread instruments from
the OKX [Get Spreads (Public)](https://www.okx.com/docs-v5/en/#spread-trading-rest-api-get-spreads-public)
endpoint. The adapter maps each OKX `sprdId` to a Nautilus spread instrument ID
with the `.OKX` venue suffix.

Spread instrument notes:

- Spread market data streams on the OKX business WebSocket: quotes (`sprd-bbo-tbt`),
  trades (`sprd-public-trades`), and 5-level book snapshots (`sprd-books5`). Spreads have
  no incremental book channel. Each `sprd-books5` update is delivered as `OrderBookDepth` to depth
  subscribers and as snapshot-flagged `OrderBookDeltas` to delta subscribers.
- The parser represents spot, swap, and futures leg combinations. It also represents
  option-leg spread definitions when OKX returns them through the same spread endpoint.
- OKX option RFQ and block trading workflows are separate from the Nitro spread order
  book API and are not routed by this spread path.

#### OPTIONS

Format: `{BaseCurrency}-{QuoteCurrency}-{YYMMDD}-{Strike}-{Type}`

Examples:

- `BTC-USD-261225-100000-C` - Bitcoin call option, $100,000 strike, expiring December 25, 2026
- `BTC-USD-261225-100000-P` - Bitcoin put option, $100,000 strike, expiring December 25, 2026
- `ETH-USD-261225-4000-C` - Ethereum call option, $4,000 strike, expiring December 25, 2026

Where:

- `C` = Call option
- `P` = Put option

#### EVENTS

OKX event contract instrument IDs use the market ID returned by the OKX instruments API.
The adapter represents these markets as Nautilus `BinaryOption` instruments.

Example:

- `BTC-ABOVE-DAILY-261224-1600-65000` - Event contract market in the
  `BTC-ABOVE-DAILY` series.

### Common questions

**Q: How do I know which contract type to use?**
A: Linear and inverse instruments have distinct symbols. Set `contract_types=[OKXContractType.LINEAR]`
or `[OKXContractType.INVERSE]` on either client config to filter discovery. `None` or an empty list loads both.

**Q: How do I load event contracts?**
A: See [Loading event contract instruments](#loading-event-contract-instruments).

## Retail price improvement (RPI)

Use Retail Price Improvement (RPI) for these tasks:

- Consume OKX's consolidated organic and RPI depth.
- Place RPI maker orders.
- Let standard orders take RPI liquidity.

The adapter maps these features to existing Nautilus order book, order, and lifecycle types. RPI routing is
opt-in, so standard subscriptions and orders remain unchanged.

### RPI market data

Pass `params={"rpi": True}` to `subscribe_book_deltas` or
`request_book_snapshot` to use the public `books-rpi` channel or
`GET /api/v5/market/books-rpi`. The feed combines organic quantity with RPI quantity that is
available for execution.

Each raw depth level has the wire shape `[price, totalQty, nonRpiQty, count]`:

| Wire field  | Rust type | Meaning                                      |
| ----------- | --------- | -------------------------------------------- |
| `price`     | `Decimal` | Price level.                                 |
| `totalQty`  | `Decimal` | Organic and available RPI quantity.          |
| `nonRpiQty` | `Decimal` | Quantity available without RPI taker access. |
| `count`     | `u64`     | Aggregated order count at the price level.   |

Nautilus `OrderBookDeltas` and `OrderBook` use `totalQty` as the level quantity. The typed raw model retains
`nonRpiQty`. The difference between the two quantities is the available RPI liquidity.

WebSocket snapshots and updates retain `seqId` and `prevSeqId`. Emitted deltas carry `seqId` as their
sequence. The data client checks each update's `prevSeqId` against the last accepted `seqId`. The values do
not need to increase by one. A mismatch starts [order book recovery](#order-book-recovery). Emission resumes
after an accepted snapshot with `prevSeqId: -1`.

The adapter applies the same linkage rule to standard incremental OKX book channels when `prevSeqId` is
present. `books-rpi` has no checksum.

For WebSocket subscriptions, `rpi=True` selects `books-rpi` instead of depth or VIP channel selection. For
REST snapshots, the requested depth becomes `sz`. OKX defaults to one level per side and accepts up to 400.

The low-level Rust clients expose:

- WebSocket: `OKXWebSocketClient.subscribe_book_rpi` and `unsubscribe_book_rpi`.
- REST: `OKXRawHttpClient.get_rpi_order_book` and
  `OKXHttpClient.request_rpi_book_snapshot`.

Public instrument responses expose the venue's RPI spacing thresholds:

| Wire field     | Rust type         | Instrument `info` key |
| -------------- | ----------------- | --------------------- |
| `rpiMinLevel`  | `Option<u64>`     | `okx_rpi_min_level`   |
| `rpiMinPxBand` | `Option<Decimal>` | `okx_rpi_min_px_band` |

`rpiMinLevel` counts organic price levels, while `rpiMinPxBand` measures basis points from the
opposite-side organic best price. The `info` map stores the price band as its exact decimal string.
The adapter does not reject or round an order from these values because OKX applies the
authoritative instrument and account rules. Use `rpi_px_round` or handle the venue rejection.

### RPI execution

Pass RPI controls through `params` on `submit_order_with` / `submit_order_list_with` (Rust),
`submit_order` / `submit_order_list`, or `modify_order`. These controls work with HTTP and private
WebSocket execution:

| Parameter          | Type   | Operations                    | Behavior                                                        |
| ------------------ | ------ | ----------------------------- | --------------------------------------------------------------- |
| `rpi`              | `bool` | Place and batch place         | Sends `ordType: rpi`; the Nautilus order must be `LIMIT`.       |
| `rpi_taker_access` | `bool` | Place and amend, single/batch | Lets a standard order take RPI liquidity.                       |
| `rpi_px_round`     | `bool` | Place and amend, single/batch | Lets OKX round an RPI maker price outward to an eligible level. |

```python
order = strategy.order_factory.limit(
    instrument_id=instrument_id,
    order_side=OrderSide.SELL,
    quantity=instrument.make_qty("250000"),
    price=instrument.make_price("0.0001600"),
)
strategy.submit_order(
    order,
    params={
        "rpi": True,
        "rpi_px_round": True,
    },
)
```

Use `rpi_taker_access` only with regular limit, market, FOK, or IOC orders. When it is enabled,
OKX applies its taker speed bump to eligible orders, including post-only orders. Use `rpi_px_round`
only on RPI maker orders. Omit inapplicable controls instead of passing `False`, because OKX can
reject unsupported combinations. Both controls default to `false`, and `rpi_taker_access` is not
inherited during an amendment. Repeat `rpi_taker_access=True` on every amendment that must retain
access.

The low-level Rust clients expose the same single and batch matrix:

| Operation   | REST method    | WebSocket method      |
| ----------- | -------------- | --------------------- |
| Place       | `place_order`  | `submit_order`        |
| Batch place | `place_orders` | `batch_submit_orders` |
| Amend       | `amend_order`  | `modify_order`        |
| Batch amend | `amend_orders` | `batch_modify_orders` |

The WebSocket batch amend tuple accepts an optional request ID and serializes it as `reqId`. It does not
replace the order's client ID.

### RPI minimum notional

RPI maker orders must meet both the instrument's `minSz` and the
[RPI minimum notional](https://www.okx.com/docs-v5/log_en/#2026-09-15-rpi-maker-minimum-notional-amount-thresholds),
effective 15 September 2026:

- `SPOT`: 500 USD.
- `FUTURES`: 2,000 USD.
- `SWAP`: 5,000 USD.

OKX exempts raw `EVENTS` orders from the RPI minimum notional.

OKX rejects an order below the applicable notional threshold with `54051`. The execution client emits
`OrderRejected` for a rejected placement.

OKX checks an amend that includes `newSz` again, with or without `newPx`. A rejected amend leaves the original
order active. The adapter emits `OrderModifyRejected` and stops tracking the amend as pending. A price-only
amend does not trigger this check. Each sub-order in a batch place or amend request is checked independently.

Orders already on the book when the rule took effect in production on August 18, 2026, are grandfathered.
Non-RPI orders, including orders with `rpiTakerAccess: true`, are exempt from this notional rule.
An order that meets `minSz` can still fail the RPI minimum-notional check.

### RPI responses and lifecycle

Private order messages parse both `ordType: rpi` and the migration alias `ordType: elp`. An unfilled RPI
placement can first appear on the private order channel as `state: canceled`, with `accFillSz` zero or empty.
In that case, the adapter emits a post-only order rejection without first emitting acceptance. The fallback
reason is `RPI order canceled before acceptance`. OKX can use this path when an RPI price fails its spacing
rule and `rpiPxRound` is false. Order reports represent RPI orders as Nautilus `LIMIT` orders with
`post_only=True`.

Use `get_account_instruments` to read the typed `OKXRpiPermission` value:

- `Disabled` maps to `rpi: "0"`.
- `Enabled` maps to `rpi: "1"` and does not grant permission to place RPI orders.
- `Permitted` maps to `rpi: "2"` and grants permission to place RPI orders.

The public instrument endpoint does not return account permissions. Raw fee responses expose `rpiMaker` as an
optional `Decimal`. An empty value means RPI is not applicable.

Responses may contain both RPI and ELP field names during the transition, which ends with OKX's
October 31, 2026 ELP name deprecation deadline. The adapter prefers `rpi`
and `rpiMaker`, reads `elp` and `elpMaker` as response aliases, and sends only RPI names. Raw trade
messages describe `source: "1"` as an RPI order.

### RPI exclusions

The adapter deliberately excludes the following:

- It does not expose obsolete `books-elp` subscriptions or emit `ordType: elp`.
- It does not treat the published RPI spacing thresholds as authoritative client-side validation.
- It does not apply RPI controls to algo orders. The regular HTTP order path rejects RPI controls
  for spread orders.
- It does not add generic post-only replay deduplication as part of RPI support.

OKX ignores `rpiPxRound` for options and raw event contract orders.

See the [OKX RPI migration changelog](https://www.okx.com/docs-v5/log_en/#2026-07-28)
and [RPI program guide](https://www.okx.com/help/okx-retail-price-improvement-program-rpi).

## Orders capability

Below are the order types, execution instructions, and time-in-force options supported
for linear perpetual swap products on OKX.

### WebSocket order identification

OKX WebSocket order operations use `instIdCode` (a numeric instrument identifier)
instead of the string `instId` parameter. The adapter resolves `instIdCode` values
from the instrument definitions fetched during startup and caches them for the
session lifetime. Order submissions fail with a clear error if the required
`instIdCode` is missing from the cache.

The initial execution connection requires usable instruments from every requested
instrument type or family. A failed request or a scope with no usable instruments
aborts the connection before WebSockets open, even if another scope succeeds.
Pre-open instruments and entries that cannot be parsed do not satisfy this
requirement. Options without configured instrument families remain skipped.

### WebSocket reconnects

If reauthentication fails or times out, the adapter reconnects before attempting another login.
It does not replay login requests onto replacement connections.

During reconnects, the adapter retains order commands that have not started a transport write.
It preserves their serialized payloads and request IDs, then sends them in FIFO order after any
required reauthentication. Queued commands do not wait for subscription restoration.
Order updates missed before private subscriptions are restored rely on execution reconciliation.

The recovery FIFO holds up to 1,024 commands. Overflow or a transport timeout before a write produces
a local send failure. The adapter does not automatically replay a command whose delivery is uncertain.
Local reconciliation timeouts do not cancel queued commands; see
[outbound commands during reconnect](../developer_guide/adapters.md#outbound-commands-during-reconnect).

### USD to USDC spot migration

OKX is consolidating USD and USDC spot books. This is a breaking venue change. Affected
`Crypto-USD` instruments are replaced by `Crypto-USDC` instruments. See the
[OKX changelog](https://www.okx.com/docs-v5/log_en/#2026-09-30-usd-spot-trading-pair-migration).

| Event                  | Time                            |
| ---------------------- | ------------------------------- |
| Parallel trading opens | 08:00 UTC on 23 September 2026. |
| USD pairs delisted     | 08:00 UTC on 30 September 2026. |

#### Instrument IDs

Subscribe to and trade the replacement instrument IDs:

| Before        | After          |
| ------------- | -------------- |
| `BTC-USD.OKX` | `BTC-USDC.OKX` |

OKX does not map old USD `instId` or `instIdCode` values to the new USDC instruments. The
adapter does not rewrite USD keys in the instrument or `instIdCode` caches. After
delisting, requests and subscriptions that still use a USD ID may fail or return no data.

#### Trading quote currency

The default `tradeQuoteCcy` is the quote currency in `instId`. Switching only the
instrument ID from `Crypto-USD` to `Crypto-USDC` changes the default trading quote from
USD to USDC.

Set `spot_trade_quote_ccy` on `OKXExecutionClientConfig`:

| `spot_trade_quote_ccy` | Effect                                                                            |
| ---------------------- | --------------------------------------------------------------------------------- |
| Unset (`None`)         | Omits the field; OKX uses the quote currency in `instId` (USDC on `Crypto-USDC`). |
| `"USD"`                | Keeps trading in USD on a `Crypto-USDC` instrument.                               |

The adapter sends `tradeQuoteCcy` on regular REST and WebSocket spot orders. It does not
send the field on algo or conditional orders.

The adapter rejects the order locally when:

- The configured value is absent from that instrument's `tradeQuoteCcyList`.
- The list is unknown.

The list is retained from instrument definitions, including
`GET /api/v5/account/instruments`, and stored on the instrument `info` map as
`okx_trade_quote_ccy_list`.

#### Account activation

:::warning
Call `OKXHttpClient.activate_feature("1")` to enable USDC order book trading only after OKX
rejects a `Crypto-USDC` order with error code `54109`, then submit the order again.
Activation is shared between a master account and its sub-accounts, so one successful call
from any of them covers all of them. The adapter never activates accounts implicitly.

Error code `51773` from `activate_feature` means OKX does not support activation for the account. It does not
mean USDC trading is unavailable. A successful order confirms that the account can trade the instrument.
:::

### Client order ID requirements

OKX requires client order IDs to be alphanumeric (letters and numbers only) and at most
32 characters. Hyphens (`-`) are rejected, so set the following on your strategy config:

```python
use_hyphens_in_client_order_ids = False
```

Nautilus client order IDs longer than 32 characters are also rejected. When you need UUID-based
identifiers, combine `use_uuid_client_order_ids=True` with `use_hyphens_in_client_order_ids=False`
so the generated value fits within the OKX limit.

### Order types

| Order type             | Linear perpetual swap | Notes                                                       |
| ---------------------- | --------------------- | ----------------------------------------------------------- |
| `MARKET`               | ✓                     | Immediate execution at market price.                        |
| `MARKET_TO_LIMIT`      | ✓                     | Market order converted to IOC limit.                        |
| `LIMIT`                | ✓                     | Execution at specified price or better.                     |
| `STOP_MARKET`          | ✓                     | Conditional market order through OKX algo orders.           |
| `STOP_LIMIT`           | ✓                     | Conditional limit order through OKX algo orders.            |
| `MARKET_IF_TOUCHED`    | ✓                     | Conditional market order through OKX algo orders.           |
| `LIMIT_IF_TOUCHED`     | ✓                     | Conditional limit order through OKX algo orders.            |
| `TRAILING_STOP_MARKET` | ✓                     | Trailing stop market order through OKX advance algo orders. |

:::info
**Conditional orders**: `STOP_MARKET`, `STOP_LIMIT`, `MARKET_IF_TOUCHED`,
`LIMIT_IF_TOUCHED`, and `TRAILING_STOP_MARKET` use OKX algo orders. The
`TRAILING_STOP_MARKET` path uses OKX's advance algo order API (`move_order_stop`) and
requires the `cancel-advance-algos` endpoint for cancellation.
:::

See [chase trigger orders](#chase-trigger-orders) for futures and swaps.

### Spread orders

OKX spread instruments use a separate spread trading order book and API family. The
execution client routes spread orders by spread instrument ID, such as the historical symbol
`ETH-USD-SWAP_ETH-USD-261225.OKX`, through the HTTP `/api/v5/sprd/*` endpoints.

The adapter uses OKX's spread REST endpoints for submit, cancel, mass cancel, order
status, and trade reports. With `load_spreads=True`, the execution client subscribes to the business WebSocket
[`sprd-orders` channel](https://www.okx.com/docs-v5/en/#spread-trading-websocket-private-channel-order-channel)
and includes spreads in order status and fill report requests that omit the instrument ID.
See [Execution client](#execution-client) for configuration.

The `sprd-orders` WebSocket channel omits fees. The adapter discards `filled` and `partially_filled`
updates that report a new fill. Cancellation updates can still produce a cancellation event.
Startup reconciliation recovers spread orders and fills from REST. For periodic open-order checks,
set `LiveExecutionEngineConfig.open_check_interval_secs`. See [Reconciliation](#reconciliation).

The adapter skips rejected trades from the REST
[`GET /api/v5/sprd/trades`](https://www.okx.com/docs-v5/en/#spread-trading-rest-api-get-trades-last-7-days)
response. It combines both legs' fees and rebates into one commission in the reported currency.

The fill report request fails if a required fill has missing or invalid leg fee data, fees in different
currencies, or a total that the adapter cannot represent exactly. During startup, this prevents reconciliation.

Supported spread order instructions:

- `LIMIT` with GTC time-in-force.
- `LIMIT` with IOC time-in-force. A priced IOC appears as `LIMIT` in order status reports, including at
  zero or a negative price.
- `LIMIT` with post-only execution.

Spread order lists, conditional orders, FOK time-in-force, and modify requests are not
supported by the OKX spread trading API path.

Relevant OKX docs:

- [Spread order placement](https://www.okx.com/docs-v5/en/#spread-trading-rest-api-place-order).
- [Spread order details](https://www.okx.com/docs-v5/en/#spread-trading-rest-api-get-order-details).

### Execution instructions

| Instruction   | Linear perpetual swap | Notes                                                 |
| ------------- | --------------------- | ----------------------------------------------------- |
| `post_only`   | ✓                     | Only for limit orders.                                |
| `reduce_only` | ✓                     | See the product and position-mode restrictions below. |
| `display_qty` | -                     | Ignored; orders are sent without a display quantity.  |

Low-level requests explicitly typed `MARGIN` support OKX's literal `reduceOnly` field in `isolated`
or `cross` trade mode. Futures and swaps use it in `net` position mode. In `long/short` position mode,
OKX does not accept that field. The adapter uses the closing `side` and `posSide` combination as
the enforcing venue instruction instead. Low-level clients deny a long/short-mode combination
that would increase the selected side. See
OKX's [place order documentation](https://www.okx.com/docs-v5/en/#order-book-trading-trade-post-place-order).

The execution client denies reduce-only orders for spot and option products locally with
`UNSUPPORTED_REDUCE_ONLY`. Spot denial applies in `cash`, `cross`, and `isolated` trade modes.
For spot closes, pass `reduce_only=False` to `close_position()` or set
`market_exit_reduce_only=False` for market exits.

### Time in force

| Time in force | Linear perpetual swap | Notes                                |
| ------------- | --------------------- | ------------------------------------ |
| `GTC`         | ✓                     | Good Till Canceled.                  |
| `FOK`         | ✓                     | Fill or Kill.                        |
| `IOC`         | ✓                     | Immediate or Cancel.                 |
| `GTD`         | -                     | *No native OKX order time-in-force.* |

:::note
**GTD (Good Till Date) time in force**: OKX supports request expiry through `expTime`,
but that is a request timeout rather than a native order expiry instruction.

If you need GTD functionality, use Nautilus's strategy-managed GTD feature. It handles
order expiration by canceling the order at the specified expiry time.
:::

### Batch operations

| Operation    | Linear perpetual swap | Notes                                     |
| ------------ | --------------------- | ----------------------------------------- |
| Batch Submit | ✓                     | Submit multiple orders in single request. |
| Batch Modify | ✓                     | Sent as individual amend requests.        |
| Batch Cancel | ✓                     | Cancel multiple orders in single request. |

Regular-order batch cancels split repeated targets into separate WebSocket requests so each reply
identifies one command UUID. Batches with distinct targets use up to 20 orders per request.

### Cancel-all orders

`Strategy.cancel_all_orders` supports `order_side` in both strategy-only and cross-strategy mode.
See [Cancel-all routing](../concepts/execution/index.md#cancel-all-routing) for strategy scope.

With `strategy_only=False` and an `order_side`, the adapter selects matching open orders from the cache
across strategies. It sends regular orders through batch cancellation and conditional and spread orders
through their individual-order cancellation APIs.

Side-filtered cancellation excludes orders absent from the cache and orders still in `SUBMITTED` state.
Without a side filter, ordinary non-spread cancellation also uses cached open orders. Spread instruments
use the venue bulk endpoint.

OKX still documents its
[WebSocket mass cancel API](https://www.okx.com/docs-v5/en/#order-book-trading-trade-ws-mass-cancel-order).
It cancels only pending market maker protection (MMP) orders within an option instrument family in
Portfolio Margin mode and requires explicit MMP permission. OKX's
[MMP access instructions](https://www.okx.com/docs-v5/en/#trading-account-rest-api-set-mmp) direct users to
apply through `institutional@okx.com` or their account manager; they do not specify a minimum VIP tier.

Keep the Rust config option `use_mm_mass_cancel` set to `false`. Setting it to `true` fails validation,
even for accounts with MMP permission, because the adapter submits ordinary orders that the MMP endpoint
does not cancel.

### Rejection reasons

When OKX rejects an order, modify, or cancel request with an error code, the `reason` on
`OrderRejected`, `OrderModifyRejected`, or `OrderCancelRejected` has the form
`OKX error <code>: <message>`, for example `OKX error 51000: Parameter instId error`. A WebSocket
response without a message produces `OKX error <code>` alone, and one that also carries a
`subCode` appends it as `(subCode=<code>)`. A conditional order that fails after acceptance
reports only its code, such as `OKX error 51008`, because OKX sends only a `failCode`.

Local modify and cancel refusals proven not sent produce `OrderModifyDenied` or `OrderCancelDenied`.
They carry the adapter's own message and no OKX error code.

`LIMIT` orders with non-positive prices produce `OrderDenied` with reason code `PRICE_NOT_POSITIVE`
before submission. With loaded instrument metadata, prices that require rounding to its price precision
or do not align with its price increment produce `VALIDATION_FAILED`.
Spread orders and single-order `px_usd` or `px_vol` placeholders skip these checks (see [pricing modes](#pricing-modes)).

### Position management

| Feature          | Linear perpetual swap | Notes                                |
| ---------------- | --------------------- | ------------------------------------ |
| Query positions  | ✓                     | HTTP position snapshots.             |
| Stream positions | ✓                     | WebSocket position reports.          |
| Position mode    | ✓                     | Net vs Long/Short mode (see below).  |
| Leverage control | -                     | Not exposed by the execution client. |
| Margin mode      | ✓                     | Supports isolated and cross modes.   |

The execution client subscribes to event-driven position updates for configured `MARGIN`, `SWAP`,
`FUTURES`, and `OPTION` instrument types. With `SPOT`, setting `use_spot_margin=True` also subscribes
to `MARGIN` positions. Streamed reports compare venue exposure with cached positions and log mismatches;
they do not update cached positions. Each report restarts the `position_check_threshold_ms` grace window
for periodic position checks. The subscription disables timer-driven pushes, which would repeatedly
restart that window.

See [instrument filters](#instrument-filters) for instrument recovery and buffering limits.
Mismatch logs can be transient: order and position updates can arrive out of order, and startup reports
can precede initial reconciliation.

#### Position modes

OKX supports two position modes for derivatives trading:

- **Net mode** (netting): One position per instrument. Buy and sell orders net against
  each other. This is the default and recommended mode for most traders.
- **Long/Short mode** (hedging): Separate long and short positions for the same
  instrument. This mode supports simultaneous long and short exposure.

:::note
Position mode applies account-wide. Set it through the OKX web or app interface, or with
`OKXHttpClient.set_position_mode`. The client configs do not set it. The adapter reports positions in both
modes. In net mode, it derives the position side from the signed quantity. In long/short mode, it uses the
`posSide` reported by OKX.
:::

When configured for `SWAP` or `FUTURES`, the execution client reads the account position mode on each
connection. For long/short accounts, set `oms_type=OmsType.HEDGING` on `OKXExecutionClientConfig` and use
a hedging OMS in your strategies. The adapter logs a warning when the client OMS differs from the account
position mode. Without an override, the client uses netting if any derivative instrument type is
configured, otherwise hedging.
The override applies to every product handled by the client. Use separate clients when options need
netting alongside futures or swaps in long/short mode.

For futures and swaps in long/short mode, the order side and `reduce_only` flag select the leg:

| Order side | `reduce_only` | OKX `posSide` | Effect                  |
| ---------- | ------------- | ------------- | ----------------------- |
| `BUY`      | `False`       | `long`        | Open or increase long.  |
| `SELL`     | `False`       | `short`       | Open or increase short. |
| `SELL`     | `True`        | `long`        | Close or reduce long.   |
| `BUY`      | `True`        | `short`       | Close or reduce short.  |

This mapping applies to single and batch WebSocket submissions and conditional (algo) submissions.
`close_fraction` also selects the closing leg.

Futures and swap orders, fills, and position reports in long/short mode use `{instrument_id}-LONG` or
`{instrument_id}-SHORT` as the venue position ID. Omit `position_id` on submission or use the selected
leg's ID; a conflicting ID causes a denial. Other products and net-mode reports have no venue position
ID. Use separate nodes when multiple OKX accounts trade the same instrument, because these IDs do not
include the account.

:::warning
In long/short mode, derivative orders and positions must use the client's configured `margin_mode`.
The adapter rejects conflicting `td_mode` overrides and incompatible position snapshots.
Do not mix cross and isolated positions for the same instrument and side: the venue position IDs do
not distinguish margin modes.

Before changing position or margin mode, close positions, cancel pending orders, and stop the node.
Trim cached orders and positions from the old mode, including persisted records. Set
`LiveExecutionEngineConfig.reconciliation_lookback_mins` shorter than the time since the change so
reconciliation does not replay the old mode's history. If runtime position checks are enabled through
`position_check_interval_secs`, apply the same bound to `position_check_lookback_mins`.
A shorter lookback does not clear cached state or exclude current positions and pending orders.
Use the same cleanup when upgrading cached hedge positions from numeric venue position IDs to
instrument-based IDs. See [Cache purging](../concepts/cache.md#bulk-purges) and
[Reconciliation](#reconciliation).
:::

#### Spot position reports

With `SPOT` or `MARGIN` in the execution client's `instrument_types` (`SPOT` is the default), set
`use_spot_position_reports=True` to report net spot wallet balances as positions.

- **Pairs**: Each loaded spot pair quoted in `spot_positions_quote_currency` (default `USDT`) reports
  its base currency net balance. Pairs with another quote currency get no report, so one balance
  never appears on two pairs.
- **Quantity**: The signed base currency `cashBal` comes from
  [`GET /api/v5/account/balance`](https://www.okx.com/docs-v5/en/#trading-account-rest-api-get-balance),
  including borrowing reflected in that balance. The adapter does not subtract `liab` again.
  It sums rows for the same currency before rounding.
- **Side and rounding**: Positive balances report `LONG`, and negative balances report `SHORT`.
  The absolute balance is rounded down to the instrument's size precision. A balance that rounds
  to zero gets no report in a request for all positions and a `FLAT` report in a targeted request.
- **Entry price**: Reports carry no average entry price.
- **Zero balances**: The client declares no bulk position coverage for spot. A cached position stays
  open when its pair gets no report, including when the balance falls to zero.
- **Failures**: The position report request fails when `cashBal` or `liab` cannot be parsed exactly,
  the balance sum overflows or loses precision, the quantity cannot be represented, or the response
  contains no account. No position reconciles from a failed request, including derivative positions
  in the same request.
- **Scope**: Reports cover wallet balances, including cross borrowing in Multi-currency margin mode.
  For borrowing-backed reports, set `margin_mode=OKXMarginMode.CROSS`. An unset `margin_mode` routes
  spot-margin orders as isolated, which these reports do not cover.
  Assets and liabilities held in separate margin positions, such as isolated margin and Futures-mode
  cross margin, are excluded. Borrowing in other account modes has not been validated against the
  venue. The adapter does not check the account mode.
- **OMS**: The option requires a `NETTING` OMS, because a balance is one net quantity per pair. The
  client fails to build under `HEDGING`, where a quantity correction opens a new position and leaves
  the cached position unchanged. A spot-only client defaults to `HEDGING`: set
  `oms_type=OmsType.NETTING`, and use a netting OMS in the strategies that trade these pairs.
- **Correction target**: A quantity correction goes to the strategy that lists the pair in
  `external_order_instrument_ids`, or to `EXTERNAL` when no strategy claims it. See
  [External order creation](../concepts/execution/reconciliation.md#external-order-creation). The
  correction reduces a cached position only when the target strategy holds it under a netting OMS. It
  opens an offsetting position, and leaves the cached position open, when another strategy holds the
  position, when the target strategy overrides the OMS to `HEDGING`, or when the position opened
  under `HEDGING` before the client changed to `NETTING`.

:::warning
The report covers the whole wallet cash balance of the base currency. This includes collateral and
balances unrelated to any strategy. A strategy that closes reported positions can sell wallet assets
or buy assets to cover wallet liabilities. Wallet changes without spot fills can trigger position
corrections.

Startup stops on an unresolved position when a reported balance has no cached position and the startup
reports contain no fills that explain it, because the report has no entry price. If no fills explain a
balance reversal, the correction closes the cached position, then startup stops because the opposite
side has no entry price.
To exclude balances you do not trade, set `LiveExecutionEngineConfig.reconciliation_instrument_ids`
to the instruments you trade. See
[Startup position validation](../concepts/execution/reconciliation.md#startup-position-validation).
:::

### Trade modes and margin configuration

Spot orders funded by cash use these trade modes (`tdMode`):

| Account mode          | `acctLv` | Spot `tdMode` |
| --------------------- | -------- | ------------- |
| Spot                  | `1`      | `cash`        |
| Futures               | `2`      | `cash`        |
| Multi-currency margin | `3`      | `cross`       |
| Portfolio margin      | `4`      | `cross`       |

:::warning[Futures-mode spot margin]
OKX blocks opening or increasing cross or isolated spot margin positions in Futures mode
(`acctLv=2`). You can still add or remove margin and manually close existing positions.
See [OKX's Futures mode notice](https://www.okx.com/help/okx-to-discontinue-spot-margin-trading-in-futures-mode).
:::

For cash-funded spot in Spot and Futures account modes (`tdMode=cash`) and spot orders in
Multi-currency margin mode (`acctLv=3`, `tdMode=cross`), market buys and sells use
`quote_quantity=False` for base units and `True` for quote units. Single and batch submissions use the
same units. Base-sized sells use OKX's default base units. Other explicit sizing requests use
`tgtCcy`. Select the trade mode for the account independently of the quantity units.

In Futures mode, OKX treats spot orders with `tdMode=cross` or `isolated` as native `MARGIN` orders.
For permitted orders on existing positions, market buys use quote units and market sells use base
units. OKX rejects the opposite units with `59110`.
Portfolio margin, borrowing-enabled Spot mode, and `spot_isolated` sizing require separate venue
validation before use.

Low-level `OKXWebSocketClient::batch_submit_orders` calls that pass `OKXInstrumentType::Margin`
require quote units for market buys and base units for market sells. Other explicit units are rejected
locally. This rule applies to that low-level argument, not the execution config's `instrument_types`.
See OKX's [market order quantity units](https://www.okx.com/docs-v5/en/#order-book-trading-trade-post-place-order).

For permitted regular HTTP orders in isolated `MARGIN` or Futures-mode cross `MARGIN`, set `ccy` to
the margin currency with Rust `OKXHttpClient::place_order`. Leave `tgt_ccy` unset in that request
for native `MARGIN` market orders. The execution client's WebSocket route sends `tgtCcy` for spot
market buys, including buys in `cross` and `isolated`.

Rust `place_order_with_domain_types` and Python `OKXHttpClient.place_order` omit `ccy`.
OKX rejects the request with `50014` when `ccy` is required.

Keep auto-borrow off in modes 3 and 4 to prevent borrowing beyond the cash balance.

Activate each account mode first on the OKX website or app. Later switches can use the
[OKX account-mode API](https://www.okx.com/docs-v5/en/#trading-account-rest-api-set-account-mode).
Nautilus HTTP clients do not expose account-mode switching, auto-borrow changes, or repayment.

[Auto-borrow (`autoLoan`)](https://www.okx.com/docs-v5/en/#trading-account-rest-api-set-auto-loan)
applies only to Multi-currency and Portfolio margin modes. Outstanding liabilities can block mode changes.
[One-click repayment](https://www.okx.com/docs-v5/en/#order-book-trading-trade-post-trade-one-click-repay-new)
requires auto-borrow (`51625`); see OKX's
[repayment methods](https://www.okx.com/help/borrowing-and-repaying-in-multi-currency-and-portfolio-margin-account-modes)
for alternatives.

#### Trade modes overview

The Python execution config selects trade modes as follows. OKX applies the account-mode
restrictions above to the selected trade mode.

| Instrument         | Trade mode | Configuration                                                         |
| ------------------ | ---------- | --------------------------------------------------------------------- |
| Cash spot          | `cash`     | Default for `SPOT` without spot margin.                               |
| Margin spot        | `isolated` | Enable spot margin; default, or `margin_mode=OKXMarginMode.ISOLATED`. |
| Margin spot        | `cross`    | Enable spot margin and set `margin_mode=OKXMarginMode.CROSS`.         |
| Swap/future/option | `isolated` | Default, or `margin_mode=OKXMarginMode.ISOLATED`.                     |
| Swap/future/option | `cross`    | `margin_mode=OKXMarginMode.CROSS`.                                    |

```python
from nautilus_trader.adapters.okx import OKXExecutionClientConfig
from nautilus_trader.adapters.okx import OKXInstrumentType
from nautilus_trader.adapters.okx import OKXMarginMode
from nautilus_trader.model import AccountId


exec_config = OKXExecutionClientConfig(
    account_id=AccountId.from_str("OKX-001"),
    instrument_types=[OKXInstrumentType.SWAP],
    margin_mode=OKXMarginMode.CROSS,
)
```

`tdMode=cash` requires Spot or Futures account mode. For spot orders in Multi-currency or Portfolio
margin mode, enable spot margin and select `CROSS`. An unset `margin_mode` selects `ISOLATED`, which
OKX rejects for spot margin in these account modes.
See the [OKX API changelog](https://www.okx.com/docs-v5/log_en/#2025-07-30).

Selecting `MARGIN` or setting `use_spot_margin=True` applies `margin_mode` to spot orders throughout that
client and selects Nautilus margin accounting. Use separate clients if cash and margin spot orders need
different defaults. The factory derives the Nautilus account type for accounting; it does not change OKX's
`acctLv`. Rust configs follow the same rules.

:::warning
**Manual trade mode override**: You can override the trade mode per order with
`params={"td_mode": "..."}`. This bypasses adapter selection and can lead to order
rejection when the value does not match the account or instrument, such as `isolated` for spot margin
in Multi-currency or Portfolio margin mode.

Only use manual override for requirements that cannot be met through configuration.
For long/short derivative orders, the override must match the configured margin mode.
:::

### Order querying

| Feature              | Linear perpetual swap | Notes                          |
| -------------------- | --------------------- | ------------------------------ |
| Query open orders    | ✓                     | List all active orders.        |
| Query order history  | ✓                     | Historical order data.         |
| Order status updates | ✓                     | Real-time order state changes. |
| Trade history        | ✓                     | Execution and fill reports.    |

### Contingent orders

| Feature            | Linear perpetual swap | Notes                                  |
| ------------------ | --------------------- | -------------------------------------- |
| Order lists        | ✓                     | Batch via WS; regular orders only.     |
| OCO orders         | -                     | Not submitted by `OKXExecutionClient`. |
| Bracket orders     | -                     | Not submitted by `OKXExecutionClient`. |
| Conditional orders | ✓                     | Stop and limit-if-touched orders.      |

The low-level HTTP client models OKX attached TP/SL and OCO payloads, but
`OKXExecutionClient` does not translate Nautilus OCO or bracket order lists into those payloads.

#### Conditional order architecture

Conditional orders (OKX algo orders) use HTTP for commands and WebSocket for status updates:

- **Submission**: HTTP `/api/v5/trade/order-algo` returns an immediate acknowledgment.
- **Status updates**: WebSocket business endpoint (`/ws/v5/business`). Stop and touched orders use
  `orders-algo`. Trailing stops use `algo-advance`. Both deliver real-time updates.
- **Cancellation**: HTTP while the algo parent is active.

For standard algo orders, cancellation and modification use the regular child's order ID and the
regular WebSocket route once the child becomes authoritative. For a [chase trigger](#chase-trigger-orders),
the adapter cancels the spawned chase algo through HTTP and denies modification after the chase
spawns. The Nautilus order identity stays unchanged in both cases.

The `orders-algo` channel sends updates only, while `algo-advance` also sends a snapshot on
subscription. The adapter keeps tracked order context across transport reconnects and deduplicates
replayed advance-algo snapshots. REST reconciliation remains responsible for cold-start and
missed-update recovery.

#### Supported conditional order types

| Order type             | Trigger types     | Notes                                                |
| ---------------------- | ----------------- | ---------------------------------------------------- |
| `STOP_MARKET`          | Last, Mark, Index | Market execution when triggered.                     |
| `STOP_LIMIT`           | Last, Mark, Index | Limit order placement when triggered.                |
| `MARKET_IF_TOUCHED`    | Last, Mark, Index | Market execution when price touched.                 |
| `LIMIT_IF_TOUCHED`     | Last, Mark, Index | Limit order placement when price touched.            |
| `TRAILING_STOP_MARKET` | -                 | Callback ratio or spread; optional activation price. |

See [trigger price types](#trigger-price-types) for account and order-type restrictions.

:::warning
OKX's `close_fraction` conditional-order parameter is not normalized to the generic `close_position` risk
contract. Do not add `OKX` to `full_position_exit_venues` based on `close_fraction`. Leave the venue unlisted
so ordinary quantity and notional checks apply.
:::

#### Chase trigger orders

Set `chase_params` when submitting a native `STOP_MARKET` order from a live OKX strategy. Use
`GTC` and a contract quantity on a dated future (`FUTURES`) or perpetual swap (`SWAP`). When the
trigger fires, OKX creates a chase algo that maintains a post-only order. The strategy keeps its
original client order ID for fills and cancellation.

Use decimal strings for the chase values. In this example, the working price follows the best bid
or ask with a 0.2% offset.

```rust tab="Rust"
use nautilus_core::params::Params;
use serde_json::json;

let params: Params = serde_json::from_value(json!({
    "chase_params": {"chase_type": "ratio", "chase_val": "0.002"},
}))?;
self.submit_order_with(order).params(params).call()?;
```

```python tab="Python"
self.submit_order(
    order,
    params={"chase_params": {"chase_type": "ratio", "chase_val": "0.002"}},
)
```

Set `chase_val` to `"0"` to follow the best bid or ask directly. The default `chase_type` is
`"distance"`, an absolute price offset. Supply both `max_chase_type` and a positive `max_chase_val`
to have OKX cancel when the chase reaches that maximum deviation.

The low-level Rust HTTP client exposes the venue request fields directly.

- **Place a trigger.** Call `OKXHttpClient::place_algo_order` with `ord_type` set to
  `OKXAlgoOrderType::Trigger` and `advance_ord_type` set to `Some(OKXAdvanceOrderType::Chase)`.
  Supply `adv_chase_params` and leave `order_px` unset.
- **Amend a pending trigger.** Call `OKXHttpClient::amend_algo_order` and supply the new chase
  distances in `adv_chase_params`.
- **Find the spawned order.** After the trigger fires, REST algo-order reads and WebSocket
  `orders-algo` updates report the spawned chase algo ID in `sub_algo_id_list`.

#### Algo sizing

Spot `STOP_MARKET` and `MARKET_IF_TOUCHED` buys use OKX `conditional` orders with explicit
`tgtCcy` for `cash`, `cross`, and `isolated`. On net-mode swaps and futures, reduce-only stop and
touched orders also use `conditional` unless `chase_params` is set. Stop orders use the stop-loss
leg and touched orders use the take-profit leg.

| Spot algo order                          | Base quantity                  | Quote quantity                  |
| ---------------------------------------- | ------------------------------ | ------------------------------- |
| Stop-market or market-if-touched buy     | Requests `tgtCcy=base_ccy`.    | Requests `tgtCcy=quote_ccy`.    |
| Trailing-stop-market buy                 | Denied locally.                | Uses OKX's native quote sizing. |
| Stop, touched, or trailing market sell   | Uses OKX's native base sizing. | Denied locally.                 |
| Stop-limit or limit-if-touched, any side | Uses OKX's native base sizing. | Denied locally.                 |

Derivative algo orders require contract quantity; quote quantity is denied locally.
These algo rules do not restrict ordinary market orders.
Ordinary spot market orders also support quote-sized sells.
Neither size unit guarantees a full fill. OKX documents balance-based size reduction for `trigger` orders.
OKX rejects strategy orders that would open or increase a Futures-mode spot margin position when
they trigger or execute. The native sizing rule for Futures-mode spot margin `STOP_MARKET` and
`MARKET_IF_TOUCHED` buys requires quote quantity. OKX rejects `base_ccy` with `59110`.
In Futures mode, cash spot supports base-sized buys with `tdMode=cash`.

Execution-client orders use `quote_quantity` and emit `OrderDenied` when local validation fails.
Rust `OKXHttpClient::place_algo_order_with_domain_types` requires the flag. Python
`OKXHttpClient.place_algo_order` defaults it to `False` and raises `ValueError` for unsupported parameters.
Pass `True` for quote budgets, including spot trailing buys.
HTTP algo requests include the quote currency as margin `ccy` for spot orders in `cross` or `isolated`.
Use HTTP for algo placement: Rust `OKXWebSocketClient::submit_algo_order` returns a local error.
See OKX's [algo order parameters](https://www.okx.com/docs-v5/en/#order-book-trading-algo-trading-post-place-algo-order).

For last-price triggers, OKX requires a stop-buy trigger at or above the last price and a touched-buy
trigger at or below it. It rejects triggers on the wrong side.

:::warning
Older versions send spot stop, touched, and trailing market buys in quote units, even when base quantity
is requested. Cancel and resubmit pending stop/touched buys to select the intended unit. For trailing buys,
resubmit with an explicit quote budget.

Cancel pending quote-sized algo orders before any process restart. A persisted cache keeps the order but
not its session context, so later updates arrive as untracked reports. Without persisted cache, and for
standalone HTTP algo orders at any time, [reconciliation](#reconciliation) can import the quote amount as
base quantity.
The [limits on amendments after restart](#modifying-conditional-orders) also apply.
:::

#### Modifying conditional orders

`modify_order` amends pending stop and touched orders through HTTP `amend-algos`.

- **Preserved terms**: Omitted prices and the trigger source stay unchanged.
- **OKX `conditional` orders**: Amend stop orders with stop-loss fields and touched orders with
  take-profit fields.
- **Confirmation**: The algo stream must confirm changed terms before `OrderUpdated` is emitted.
  An acknowledgment alone does not emit an update.

:::warning
Pending amendments require tracked session context. Orders recovered after a restart or without
that context emit `OrderModifyDenied` locally. Trailing-stop algo amendments also emit
`OrderModifyDenied` locally.
:::

#### Trigger price types

The adapter denies feeds other than default, last, mark, and index before submission. It also denies
mark/index on cash-spot and trailing orders. For other spot orders in `cross` or `isolated`, it forwards
mark/index to OKX. Eligible Futures-mode spot margin `STOP_MARKET` and `MARKET_IF_TOUCHED` buys and
derivative stop/touched orders support them. OKX rejects them for Multi-currency spot buys and
documents Last only for `SPOT` `trigger` orders.

Stop and touched orders use these sources where the account, instrument, and order type support them:

- **Last price** (`TriggerType.LAST_PRICE`): Uses the last traded price (default).
- **Mark price** (`TriggerType.MARK_PRICE`): Uses the mark price.
- **Index price** (`TriggerType.INDEX_PRICE`): Uses the underlying index price.

```python
# Mark-price stop loss on a derivative
stop_order = order_factory.stop_market(
    instrument_id=instrument_id,
    order_side=OrderSide.SELL,
    quantity=Quantity.from_str("0.1"),
    trigger_price=Price.from_str("45000.0"),
    trigger_type=TriggerType.MARK_PRICE,  # Use mark price for trigger
)
strategy.submit_order(stop_order)
```

## Risk management

### Liquidation and ADL event handling

The OKX adapter detects exchange-initiated risk management events:

- **Liquidation warnings**: When `instrument_types` includes `MARGIN`, `SWAP`, `FUTURES`, or `OPTION`, the
  execution client subscribes to `liquidation-warning` with `instType=ANY`. It logs a warning when OKX reports
  a position nearing liquidation. This is an early warning only: the position may already be liquidated by the
  time the message arrives, and the adapter surfaces it as a log message rather than a strategy-facing event.
- **Liquidation orders**: When the exchange liquidates a position, the adapter detects
  the liquidation category and logs warnings with order details. These orders continue
  through the normal order and fill pipeline.
- **Auto-deleveraging (ADL)**: When OKX closes your position to offset a counterparty's
  liquidation, the adapter detects and logs the ADL event with position details.

Liquidation-order and ADL detection is driven by the `category` field on the order record. The
recognized values are:

| `category`              | Meaning                       |
| ----------------------- | ----------------------------- |
| `full_liquidation`      | Full position liquidation.    |
| `partial_liquidation`   | Partial position liquidation. |
| `adl`                   | Auto-deleveraging close.      |
| `normal` / other values | Regular order flow.           |

Category detection runs on both paths:

- WebSocket `orders` channel (live order and fill updates).
- HTTP `GET /api/v5/trade/orders-history` (used during reconciliation and cold-start mass status).

:::info
**Liquidation and ADL events are logged at WARNING level** with details including order
ID, instrument, and state. Liquidation warnings instead log position side, size, margin ratio,
mark price, and margin mode. Monitor these logs as part of your risk management process.

The adapter forwards these exchange-generated orders as `OrderStatusReport` and `FillReport`
messages and sends position updates as `PositionStatusReport` messages. Because the orders are
untracked at dispatch time, this path does not emit strategy-owned order events directly.
:::

Upstream references:

- [Order channel and `category` field](https://www.okx.com/docs-v5/en/#order-book-trading-trade-ws-order-channel)
- [Liquidation warning channel](https://www.okx.com/docs-v5/en/#trading-account-websocket-position-risk-warning)
- [Auto-Deleveraging mechanism](https://www.okx.com/help/okx-contract-auto-deleveraging-adl)
- [Liquidation mechanism](https://www.okx.com/help/introduction-to-liquidation)

## Options trading

The OKX adapter supports trading options (`OPTION` instrument type) with some differences
from other derivatives. OKX options are inverse contracts settled in the underlying
cryptocurrency.
For full API details see the
[OKX Options Trading documentation](https://www.okx.com/docs-v5/en/#order-book-trading-trade-post-place-order).

Option instruments carry `exercise_style` `EUROPEAN` and `settlement_type` `CASH`. OKX definitions have
neither field; the values follow the [OKX options specification](https://www.okx.com/help/i-okx-options-introduction).

### Supported order types

Only limit-style orders are supported. OKX does not allow market orders for options.

| Order type        | Supported | Notes                                            |
| ----------------- | --------- | ------------------------------------------------ |
| `LIMIT`           | ✓         | Standard limit order.                            |
| `MARKET`          | -         | Rejected by the adapter before reaching the API. |
| `MARKET_TO_LIMIT` | -         | Rejected by the adapter before reaching the API. |

Options limit orders support FOK and IOC time-in-force. The adapter sends `fok` for FOK orders through
both HTTP and WebSocket APIs, as listed in the
[place-order request parameters](https://www.okx.com/docs-v5/en/#order-book-trading-trade-ws-place-order).
OKX reports `op_fok` for simple-options orders; the adapter continues to parse these as limit FOK orders.

Options trading requires account activation. Error `51198` indicates that the account must activate
options through the OKX app or website. This account restriction differs from an invalid `ordType`
rejection or an accepted FOK order that cancels because liquidity cannot fill its full quantity.

Conditional/algo orders (`STOP_MARKET`, `STOP_LIMIT`, `MARKET_IF_TOUCHED`,
`LIMIT_IF_TOUCHED`, `TRAILING_STOP_MARKET`) are not supported for options and are denied.

### Pricing modes

Options orders can be priced in three mutually exclusive ways. For USD or IV pricing, pass the
price in `strategy.submit_order(..., params=...)`:

| Mode  | Parameter | Description                                      |
| ----- | --------- | ------------------------------------------------ |
| Price | (default) | Standard limit price in the contract's currency. |
| USD   | `px_usd`  | Price in USD terms.                              |
| IV    | `px_vol`  | Price in implied volatility (1.0 = 100%).        |

Use a strategy configured for [OKX client order IDs](#client-order-id-requirements) and a loaded
`option`. Set `quantity` to a valid contract `Quantity` and `reference_price` to a positive `Price`
in the contract's currency with at most `option.price_precision` decimal places. Nautilus uses this
price for risk checks, so choose a value that reflects the intended option premium. The adapter
sends only the selected price field to OKX. Set the value in `params` to your intended limit before submitting.

To submit an order priced in USD:

```python
order = strategy.order_factory.limit(
    instrument_id=option.id,
    order_side=OrderSide.BUY,
    quantity=quantity,
    price=reference_price,
)
strategy.submit_order(order, params={"px_usd": "100.5"})
```

To submit an order priced in implied volatility:

```python
order = strategy.order_factory.limit(
    instrument_id=option.id,
    order_side=OrderSide.BUY,
    quantity=quantity,
    price=reference_price,
)
strategy.submit_order(order, params={"px_vol": "0.55"})
```

When modifying an order, the same `px_usd` or `px_vol` params can be passed to the modify
command to amend the price in the original pricing mode.

### Option Greeks

OKX publishes two parallel greek sets on the `opt-summary` channel:

- **Black-Scholes (`BLACK_SCHOLES`)**: Greeks denominated in USD. Matches the convention
  used by the Deribit and Bybit adapters.
- **Price-adjusted (`PRICE_ADJUSTED`)**: Greeks denominated in the underlying coin
  units. Matches OKX's native contract convention.

By default the adapter emits both on every `opt-summary` tick. Each emitted `OptionGreeks`
carries a `convention` field set to `GreeksConvention.BLACK_SCHOLES` or
`GreeksConvention.PRICE_ADJUSTED`, so receivers can branch per message.

To narrow a direct `subscribe_option_greeks` stream, pass `params["greeks_convention"]`:

- Single string: `"BLACK_SCHOLES"` or `"PRICE_ADJUSTED"` (case-insensitive).
- List of strings: `["BLACK_SCHOLES", "PRICE_ADJUSTED"]`.
- Omitted: adapter emits both.

Unknown entries log a warning and are skipped. If every requested entry is unknown, the
adapter falls back to emitting both.

```python
# Default (both conventions, receiver branches)
self.subscribe_option_greeks(instrument_id)


def on_option_greeks(self, greeks: OptionGreeks) -> None:
    if greeks.convention == GreeksConvention.BLACK_SCHOLES:
        self._handle_bs(greeks)
    else:
        self._handle_pa(greeks)
```

```python
# Single-convention narrowing
self.subscribe_option_greeks(
    instrument_id,
    params={"greeks_convention": "PRICE_ADJUSTED"},
)
```

```python
# Explicit list (equivalent to the default when both are listed)
self.subscribe_option_greeks(
    instrument_id,
    params={"greeks_convention": ["BLACK_SCHOLES", "PRICE_ADJUSTED"]},
)
```

:::note
The data engine deduplicates option-greeks subscriptions by `instrument_id`. If two actors on one node subscribe
to the same instrument with different single conventions, only the first subscription reaches the adapter.
To make both conventions available, omit `greeks_convention` or list both on the first subscription.
Each actor can then filter on `greeks.convention`. [Option chains](../concepts/options.md#greeks-convention)
validate the parameter and select one convention for the slice. A chain that opens the shared feed
uses the client's default coverage of both conventions.
:::

### Option chain reference price

For a [dynamic strike range](../concepts/options.md#bootstrap-and-rebalancing) with the default ATM source,
the data engine requests a reference price when it finds an eligible cached option. The OKX data client
looks up that option's forward price (`fwdPx`) in the
[option summary](https://www.okx.com/docs-v5/en/#public-data-rest-api-get-option-market-data).
The engine uses the price to select the initial strikes.

- **No price.** If no row matches or the forward price is empty or non-positive, the request succeeds
  without a price. The engine starts the live Greeks fallback immediately.
- **Failed request.** If the lookup fails, the client emits `DataRequestFailed` with the original request
  ID and reason. This includes a non-empty `fwdPx` that fails decimal parsing or a positive value that
  cannot fit in a `Price`. A pending chain starts the live Greeks fallback 30 seconds after the request starts.

### Position Greeks

OKX position payloads include position-level Black-Scholes Greeks (`delta_bs`, `gamma_bs`,
`theta_bs`, and `vega_bs`). The adapter's standard `PositionStatusReport` does not expose these
fields. The `opt-summary` stream described above provides the adapter's exposed per-instrument
Greeks.

### Restrictions

- Reduce-only option orders are rejected by the adapter because OKX does not support the
  instruction for options.
- Position side defaults to `Net`.

### Configuration

:::warning
Selecting `OKXInstrumentType.OPTION` requires a non-empty `instrument_families` list on both
`OKXDataClientConfig` and `OKXExecutionClientConfig`, for example `["BTC-USD"]`. Missing or empty
families fail config validation before the client connects.
:::

## Event contracts

OKX exposes prediction market contracts through `instType=EVENTS`. The adapter loads
these instruments as Nautilus `BinaryOption` instruments and preserves OKX metadata
in the instrument `info` field under the keys `series_id`, `inst_category`,
`inst_id_code`, `state`, and `rule_type`.

On public `instruments` channel updates, the definition's `info["state"]` is
`Settling` for `settling` and `Expired` for `expired`. For either state,
the `InstrumentStatus` event reports `NotAvailableForTrading` as its action.

### Loading event contract instruments

Use `OKXInstrumentType.EVENTS` in the data client config. Without `instrument_families`, the adapter
requests the event contract series list, then requests instruments for each series. When families
are set, it uses those values directly as series IDs.

```python
from nautilus_trader.adapters.okx import OKXDataClientConfig
from nautilus_trader.adapters.okx import OKXInstrumentType


data_config = OKXDataClientConfig(instrument_types=[OKXInstrumentType.EVENTS])
```

### Event contract market data

The low-level HTTP client exposes OKX's public event contract discovery endpoints:

- `request_event_contract_series`.
- `request_event_contract_events`.
- `request_event_contract_markets`.

The low-level WebSocket client supports the `event-contract-markets` channel through
`subscribe_event_contract_markets` and `unsubscribe_event_contract_markets`. This
channel publishes market status and floor-strike generation updates, has no initial
snapshot, and does not include `instId`, so the adapter forwards it as raw venue JSON.

:::note
OKX's standard market data endpoints return YES-side data for `EVENTS`. Derive NO-side
prices from YES-side prices when a strategy needs both outcomes.
:::

### Event contract execution pause

NautilusTrader pauses OKX event contract execution because its private execution and recovery
paths cannot reliably distinguish NO trades from YES trades. Both Rust and Python reject an
execution configuration that includes `EVENTS`, even when it also selects other products. The
execution client denies new event orders and amendments and rejects explicit event order, fill,
and position queries. Event market data remains available.

If you have placed event orders or hold event positions, take these steps before restarting:

1. Review open event orders, holdings for both outcomes, and fills on OKX. Cancel unwanted orders
   and verify their status on OKX. To exit before settlement, [sell the shares you hold](https://www.okx.com/en-gb/help/how-to-trade-event-contracts-and-settlement-logic)
   while the market is trading. Check fills and remaining holdings on OKX. If trading has ended,
   verify settlement on OKX.
1. Retain the local history and compare cached NautilusTrader orders, fills, and positions with the
   OKX records. Older event fills record the buy or sell side and can lose the outcome, so a NO fill
   may appear as YES. Restarting execution for other products leaves cached event orders and positions
   outside reconciliation. Keep strategies that depend on unresolved event state stopped.
1. To restart other products, remove `EVENTS` and its series filters from the execution configuration.
   For an event data-only node, omit the execution client. An empty execution instrument list defaults
   to `SPOT`. Keep `EVENTS` in the data configuration if you need its market data.

Raw venue requests through `OKXHttpClient` and `OKXWebSocketClient` remain available. For raw orders,
pass `"yes"` or `"no"` in `outcome`. OKX labels settlement fills with order category `delivery`.
Remove the obsolete `speed_bump` from existing raw calls. Use OKX's original records to verify the
outcome because the parsed NautilusTrader execution reports do not preserve it.

Upstream references:

- [WS channel](https://www.okx.com/docs-v5/en/#public-data-websocket-event-contract-markets-channel).
- [Place order request fields](https://www.okx.com/docs-v5/en/#order-book-trading-trade-post-place-order).
- [Removal of `speedBump`](https://www.okx.com/docs-v5/log_en/#2026-07-24).

## Authentication

You can use the OKX data client without API credentials for public market data that does not
require login.

Create API credentials in your OKX account for authenticated requests.

1. Log into your OKX account and navigate to the API management page.
2. Create a new API key with the required permissions for trading and data access.
3. Record your API key, secret key, and passphrase.

You can provide these credentials through environment variables:

```bash
export OKX_API_KEY="your_api_key"
export OKX_API_SECRET="your_api_secret"
export OKX_API_PASSPHRASE="your_passphrase"
```

Or pass them directly in the configuration (not recommended for production). Explicit values take
precedence over environment variables, even when blank.

Authenticated HTTP and WebSocket constructors reject empty or whitespace-only credentials and
identify the blank field in the error.

## Demo trading

OKX provides a demo trading environment for testing strategies without real funds.

### Setting up a demo account

1. Log into your OKX account at [okx.com](https://www.okx.com).
2. Navigate to **Trade** > **Demo Trading**.
3. Go to **Personal Center** within Demo Trading.
4. Select **Demo Trading API** and create a new API key.
5. Record your demo API key, secret key, and passphrase.

You can provide demo credentials through environment variables:

```bash
export OKX_API_KEY="your_demo_api_key"
export OKX_API_SECRET="your_demo_api_secret"
export OKX_API_PASSPHRASE="your_demo_passphrase"
```

### Configuration

Set `environment=OKXEnvironment.DEMO` in your client configuration:

```python
from nautilus_trader.adapters.okx import OKXDataClientConfig
from nautilus_trader.adapters.okx import OKXEnvironment


data_config = OKXDataClientConfig(environment=OKXEnvironment.DEMO)
```

When demo mode is enabled:

- REST API requests reuse the region's live host with the `x-simulated-trading: 1` header.
- WebSocket connections use demo endpoints (`wspap.okx.com` for the global region).

:::note
Demo API keys are separate from production keys. Create API keys for demo trading
through the Demo Trading interface. Production API keys do not work in demo mode.
:::

## Regional endpoints

OKX serves distinct endpoints per region, and an API key is only valid against the region
where it was registered (using a key against another region's endpoints returns
`API key doesn't exist`). Set `region` to select the correct endpoint set:

| Region   | Registered on | REST          | WebSocket host  |
| -------- | ------------- | ------------- | --------------- |
| `GLOBAL` | `www.okx.com` | `www.okx.com` | `ws.okx.com`    |
| `EEA`    | `my.okx.com`  | `eea.okx.com` | `wseea.okx.com` |
| `US`     | `app.okx.com` | `us.okx.com`  | `wsus.okx.com`  |

Despite its enum name, `US` also selects the endpoints for Australian accounts registered on
`app.okx.com`.

`region` defaults to `GLOBAL`. For example, an EEA account:

```python
from nautilus_trader.adapters.okx import OKXDataClientConfig
from nautilus_trader.adapters.okx import OKXRegion


data_config = OKXDataClientConfig(region=OKXRegion.EEA)
```

`region` selects the regional defaults, and combines with `environment` to pick the demo
hosts (for example `wseeapap.okx.com` for EEA demo). Explicit `base_url_http`, `base_url_ws_public`,
`base_url_ws_private`, and `base_url_ws_business` overrides always take precedence over the region defaults.

## Funding rates

The adapter receives funding rate data from the
[Funding Rate Channel](https://www.okx.com/docs-v5/en/#public-data-websocket-funding-rate-channel)
WebSocket stream. OKX provides both `fundingTime` and `nextFundingTime` in each message,
and the adapter computes `interval` as the difference between these two values.

For historical funding rate requests, the adapter computes the interval from consecutive
funding timestamps returned by the
[Get Funding Rate History](https://www.okx.com/docs-v5/en/#public-data-rest-api-get-funding-rate-history)
endpoint.

## Delta hedge currencies

The Rust method `OKXRawHttpClient::get_delta_hedge_currencies` returns OKX's public mapping of
currencies that share an underlying asset. Set `ccy` in `GetDeltaHedgeCurrenciesParams` to select
one currency, or leave it unset to retrieve the full mapping. For example, the `AAPL` row lists
`XAAPL` in `hedge_ccy`. See
[Get Delta hedge currencies](https://www.okx.com/docs-v5/en/#public-data-rest-api-get-delta-hedge-currencies).

## Historical requests

The OKX data client can return trades, bars, or funding rates without certifying that the source
covers the requested window.

| Coverage   | Condition                                            | Event                                      |
| ---------- | ---------------------------------------------------- | ------------------------------------------ |
| Complete   | The source meets the checks for the data type below. | Completed `DataResponseEnvelope`.          |
| Truncated  | A page cap cut the request short.                    | `DataRequestFailed` with the rows fetched. |
| Unverified | Any other successful fetch.                          | Plain `DataResponse`.                      |

Without `start`, coverage stays unverified unless the page cap truncates the request.

Only a complete window is written back to a catalog when the request sets `params={"update_catalog": True}`.
The data engine rejects a request that sets both `update_catalog` and `limit` before it reaches OKX, so set
`start` and leave `limit` unset. See [catalog write-back](../concepts/data/catalog.md#reading-data).

The data client emits one `DataRequestFailed` with the original request ID and cause for each failed
history request. A failure never certifies source coverage or writes rows to the catalog.

- **Truncation** fails the request with the reason `OKX page limit reached before the start of the window`.
  The failure includes a response even if no rows match. For bars and funding rates, split the window
  within the available history and set both `start` and `end`.
- **HTTP, OKX, and parsing errors** fail the request. The client parses bars and funding rates before
  it applies the time bounds. See [Trade history](#trade-history) for out-of-window trades.
- **Partial results** include usable rows from earlier pages and valid rows from a malformed page
  if OKX reported success for that page. The client keeps the most recent `limit` rows within the
  requested bounds and returns them oldest first. On an error or cancellation, `response` is absent
  if no usable rows remain.
- **Empty results** are successful when the client fetches the data and no rows match the request.

The data client emits a completed `DataResponseEnvelope` for successful instrument requests. The `update_catalog`
option writes definitions the catalog does not hold yet. A failed fetch of an instrument type, family, or the
spreads, or a definition that fails to parse, fails `request_instruments` with the reason and the definitions
it could read, which skips write-back. The adapter stamps definitions when it fetches them, after any `end` the
request can set, so leave `end` unset on `request_instruments`: the data engine trims a response to its window,
which would drop every definition.

If `load_spreads`, `instrument_types`, `instrument_families`, or `contract_types` excludes the requested
instrument, the data client's `request_instrument` emits `DataRequestFailed` with the reason and no definition.

Stopping, disconnecting, resetting, or disposing of the data client cancels pending requests for
instruments, book snapshots, trades, bars, funding rates, and option-chain reference prices. While the data
event receiver is open, the client emits one `DataRequestFailed` per canceled request with its original
request ID and cancellation reason. The client returns an error for new requests of these types until it
reconnects, and the data engine completes them as failed.

A canceled `request_instruments` call can include definitions it already fetched when a valid `start` or
`end` sets a response time bound. If shutdown cancels a history request, the failure includes any
usable rows the client already collected, even if a later page is still pending.

### Trade history

[`GET /api/v5/market/history-trades`](https://www.okx.com/docs-v5/en/#order-book-trading-market-data-get-trades-history)
covers the last three months. The default and maximum page size is 100 trades. Without time bounds,
the adapter requests one page unless `limit` exceeds 100. With only `end`, it seeks 100 matching trades
by default.

The adapter walks back from the newest trade by trade ID for up to 500 pages, including pages newer
than `end`. A request can reach at most the 50,000 most recent trades. Splitting an older window
does not prevent truncation.

The adapter returns trades oldest first. It compares the millisecond trade timestamps against inclusive
bounds at nanosecond precision. If you set both bounds, `start` must not be after `end`, and equal
bounds select the trades at that time. The adapter caps a future `end` at the current time.

**Coverage** requires a trade strictly earlier than `start`. If the adapter reaches `limit` before
it finds such a trade, it stops and leaves coverage unverified.

Both clients fail the request on a page decoding error. After decoding a page, they handle conversion
errors differently.

- The **data client** fails the request on a blank or zero timestamp or an in-window trade that fails
  conversion to `TradeTick`. It skips a trade that fails conversion if its nonzero timestamp falls
  outside the window. A skipped trade prevents the client from certifying coverage.
- The **standalone HTTP client** skips trades that fail conversion even inside the window. If the call
  fails, it returns an error without rows.

### Bar history

OKX defaults to 100 candles and allows up to 300 per request on both endpoints. The adapter pages
backward. For each page, the adapter measures the cursor's age relative to the time the request began.
A page can span the two-hour boundary.

- For a cursor less than two hours old, the adapter normally requests up to 300 bars from
  [`GET /api/v5/market/candles`](https://www.okx.com/docs-v5/en/#order-book-trading-market-data-get-candlesticks),
  which covers the latest 1,440 candles (24 minutes for one-second bars).
- For a cursor at least two hours old, or after a bounded one-second request switches to history,
  the adapter requests up to 100 bars from
  [`GET /api/v5/market/history-candles`](https://www.okx.com/docs-v5/en/#order-book-trading-market-data-get-candlesticks-history).

During pagination, the adapter caps each page at the remaining `limit`. Its 500-page budget counts
non-empty replies, including repeats. Empty replies can raise the HTTP request count above 500.
Pagination stops after three consecutive attempts that add no bars. Adding bars resets the count.

**Latest bars** use neither time bound. The adapter starts without a cursor. After each page that adds
bars, it sets `after` to the oldest candle's open time in milliseconds. If pages overlap, the data
client keeps distinct opens. The standalone HTTP client keeps only earlier opens on the next page.

- An **empty first page** triggers a request for up to 100 historical bars without a cursor.
  If both replies are empty, the adapter stops immediately.
- An **empty later page from the recent endpoint** triggers a history request with the same `after`
  and page size, up to 300. Two empty replies count as one attempt without progress, as does a repeated
  page. The adapter retries at the same cursor.
- An **empty page requested directly from history** stops pagination immediately.

**Time bounds** apply to the bar close (`ts_init`) and are inclusive. If you set both bounds, `start`
must not be after `end`, and equal bounds select the bar that closes then. The HTTP client returns no
bars for a future `start` and caps a future `end` at the request time. `DataActor.request_bars` rejects
a future `start` or `end`.

With both bounds, pagination starts at `end`. With only `start`, it starts at the request time.

The `after` cursor is an exclusive upper bound on candle open times in milliseconds. With **only `end`**,
the adapter sets the initial cursor based on the bar interval and the age of the capped `end`.

- **By default**, the adapter sets the cursor 1 ms before the capped `end`, then moves it back if needed
  to keep a buffer of at least one bar or one minute behind the request time, whichever is longer.
- **For one-second bars**, the adapter skips the buffer on all products if the capped `end` is less than
  60 seconds old at millisecond precision. It sets the cursor 1 ms before the last whole second at or
  before the capped `end` to include the latest eligible close.
- **For monthly bars**, the adapter skips the buffer if the capped `end` is less than 30 days old
  for `1M` or 90 days old for `3M` at millisecond precision. It sets the cursor to the last UTC+8
  month or quarter boundary at or before the capped `end`. This keeps the latest eligible bar
  on the first page even with `limit=1`. If the capped `end` is at or before the cutoff, the
  adapter sets the cursor 1 ms before it.

The newest bar's close price can still change until OKX confirms the candle.

OKX documents [one-second history](https://www.okx.com/docs-v5/en/#order-book-trading-market-data-get-candlesticks-history)
for the last three months on spot, margin, swaps, and futures, excluding options.
On those four products only, an empty recent page triggers the **history fallback** for one-second
requests with `start`, `end`, or both. The adapter keeps the bars already returned, retries at the same
cursor, and uses history for the rest of pagination. Other empty pages stop bounded pagination.

For a bounded request that uses only history, 500 full pages hold 50,000 one-second bars.
Allow for short or repeated pages when splitting the window.

If you set **both bounds** and pagination finds **no matching bars**, the adapter makes one final
request for 300 candles with `before` set to `end`. It uses history only if `end` is at least 101 days old.
Otherwise it uses the recent endpoint. With `before` alone, OKX returns the latest candles.
The adapter still filters by close time and applies `limit`.

**Coverage** requires the oldest returned bar to close in `[start, start + bar duration)`.
The adapter never certifies coverage for monthly bars or for results that include an unconfirmed
bar or reach `limit`. The data client also leaves coverage unverified if it has to reorder bars.

### Funding rate history

OKX documents up to three months of history for
[`GET /api/v5/public/funding-rate-history`](https://www.okx.com/docs-v5/en/#public-data-rest-api-get-funding-rate-history).
The endpoint can return older records, but do not rely on their availability. The adapter requests
one page of up to 400 records, the OKX maximum and default. Any explicit `limit` leaves coverage unverified.

Rust and Python typed history requests return `realizedRate`, the actual rate at each settlement,
in `FundingRateUpdate.rate`. The raw REST response contains both `realizedRate` and `fundingRate`,
the forecast. The live WebSocket subscription continues to report the current-cycle forecast.

Historical updates set `ts_event` and `ts_init` to the settlement time and leave `next_funding_ns`
unset. The adapter derives `interval` from the preceding settlement in the page, so the oldest
source row has no interval. If a row fails to decode or settlement times are invalid or out of
order, the data client returns usable rates in the failure with `interval` unset. With valid,
ordered timestamps, it keeps the intervals it can calculate even if a rate fails to parse. If an
interval exceeds the range of `u16` minutes, the request fails and the client keeps that settlement
with `interval` unset.

The adapter checks **coverage** when you set `start` and omit `limit`. A full page whose oldest record
falls after `start` indicates truncation. Otherwise, coverage requires at least two source records and an
oldest timestamp strictly earlier than `start` plus the interval between the two oldest records.

The adapter widens the millisecond query bounds by 1 ms to include settlements at either bound. It
checks coverage before trimming any record just before a `start` with sub-millisecond precision.

#### Strategy and backtest results

Strategy signals that use historical funding rates can change when the actual rate differs from
the forecast. [Backtests](../concepts/backtesting/accounts-and-margin.md#funding) settle these
updates only when `ts_event` falls on a boundary of a nonzero `interval`. For example, the newer
`BTC-USDT-SWAP` settlement in the OKX history fixture falls on its eight-hour boundary. A long
with 10,000 USDT of notional pays 1.50 USDT at the actual rate of `0.00015`. The forecast of
`0.0001515032` would produce a 1.515032 USDT debit before rounding.

#### Existing catalogs

Parquet rows saved from the previous typed REST history path hold the forecast as their single rate.
Keep the old catalog to reproduce past results. Rebuild the affected history in a clean catalog.
Writes to existing filenames keep the old file, and the catalog rejects other overlapping ranges
by default. Consolidation with deduplication keeps rows with different rates at the same timestamp.

1. Fetch the actual rates from OKX. If the endpoint no longer covers the period, use a retained raw
   capture or another authoritative source. Include the preceding settlement when needed to infer
   the first target row's interval. On data-engine requests, pass
   `params={"skip_catalog_data": True, "update_catalog": False}` to fetch directly without writing.
1. After calculating the intervals, trim any preceding row outside the target window. Write the
   target rows to the clean catalog, passing each verified window's `start` and `end` explicitly.
   Use disjoint windows.
1. Before replay, compare the replacement with the source. Check the covered windows and verify
   one row with the expected actual rate and interval per instrument and settlement time.

## Rate limiting

The adapter enforces OKX's per-endpoint quotas while keeping sensible defaults for REST
and WebSocket calls.

:::warning
OKX enforces per-endpoint and per-account quotas. A rate-limited request returns OKX error code `50011`.
Throttle requests on the affected key before retrying.
:::

### REST limits

Every request passes through an internal global bucket of 250 requests per second, plus the
endpoint-specific bucket below. The endpoint quotas mirror OKX's published limits where
available.

| Key / endpoint                          | Limit (req/sec) | Notes                                     |
| --------------------------------------- | --------------- | ----------------------------------------- |
| `okx:global`                            | 250             | Adapter-level shared bucket.              |
| `/api/v5/account/set-position-mode`     | 2               | OKX 5 requests / 2 seconds, rounded down. |
| `/api/v5/account/activate-feature`      | 2               | OKX 5 requests / 2 seconds, rounded down. |
| `/api/v5/account/balance`               | 5               | OKX 10 requests / 2 seconds.              |
| `/api/v5/account/bills`                 | 5               | OKX 5 requests / second.                  |
| `/api/v5/account/bills-archive`         | 2.5             | OKX 5 requests / 2 seconds.               |
| `/api/v5/account/trade-fee`             | 2               | OKX 5 requests / 2 seconds, rounded down. |
| `/api/v5/account/instruments`           | 10              | OKX 20 requests / 2 seconds.              |
| `/api/v5/account/positions`             | 5               | OKX 10 requests / 2 seconds.              |
| `/api/v5/account/positions-history`     | 5               | OKX 10 requests / 2 seconds.              |
| `/api/v5/public/instruments`            | 10              | OKX 20 requests / 2 seconds.              |
| `/api/v5/public/position-tiers`         | 5               | OKX 10 requests / 2 seconds.              |
| `/api/v5/public/event-contract/series`  | 5               | OKX 10 requests / 2 seconds.              |
| `/api/v5/public/event-contract/events`  | 5               | OKX 10 requests / 2 seconds.              |
| `/api/v5/public/event-contract/markets` | 5               | OKX 10 requests / 2 seconds.              |
| `/api/v5/public/opt-summary`            | 10              | OKX 20 requests / 2 seconds.              |
| `/api/v5/public/price-limit`            | 10              | OKX 20 requests / 2 seconds.              |
| `/api/v5/public/time`                   | 5               | OKX 10 requests / 2 seconds.              |
| `/api/v5/public/mark-price`             | 5               | OKX 10 requests / 2 seconds.              |
| `/api/v5/public/funding-rate-history`   | 5               | OKX 10 requests / 2 seconds.              |
| `/api/v5/public/delta-hedge-currencies` | 10              | OKX 20 requests / 2 seconds per IP.       |
| `/api/v5/market/index-tickers`          | 10              | OKX 20 requests / 2 seconds.              |
| `/api/v5/market/books`                  | 20              | OKX 40 requests / 2 seconds.              |
| `/api/v5/market/books-rpi`              | 20              | Adapter bucket; OKX publishes 20 / 2 sec. |
| `/api/v5/market/candles`                | 20              | OKX 40 requests / 2 seconds.              |
| `/api/v5/market/history-candles`        | 10              | OKX 20 requests / 2 seconds.              |
| `/api/v5/market/history-trades`         | 10              | OKX 20 requests / 2 seconds.              |
| `/api/v5/sprd/spreads`                  | 10              | OKX 20 requests / 2 seconds.              |
| `/api/v5/sprd/order`                    | 10              | OKX 20 requests / 2 seconds.              |
| `/api/v5/sprd/cancel-order`             | 10              | OKX 20 requests / 2 seconds.              |
| `/api/v5/sprd/mass-cancel`              | 5               | OKX 10 requests / 2 seconds.              |
| `/api/v5/sprd/orders-pending`           | 5               | OKX 10 requests / 2 seconds.              |
| `/api/v5/sprd/orders-history`           | 10              | OKX 20 requests / 2 seconds.              |
| `/api/v5/sprd/trades`                   | 10              | OKX 20 requests / 2 seconds.              |
| `/api/v5/trade/order`                   | 30              | OKX 60 requests / 2 seconds.              |
| `/api/v5/trade/batch-orders`            | 7               | OKX 300 orders / 2 seconds, rounded down. |
| `/api/v5/trade/amend-order`             | 30              | OKX 60 requests / 2 seconds.              |
| `/api/v5/trade/amend-batch-orders`      | 7               | OKX 300 orders / 2 seconds, rounded down. |
| `/api/v5/trade/cancel-batch-orders`     | 7               | OKX 300 orders / 2 seconds, rounded down. |
| `/api/v5/trade/orders-pending`          | 30              | OKX 60 requests / 2 seconds.              |
| `/api/v5/trade/orders-history`          | 20              | OKX 40 requests / 2 seconds.              |
| `/api/v5/trade/fills`                   | 30              | OKX 60 requests / 2 seconds.              |
| `/api/v5/trade/order-algo`              | 10              | OKX 20 requests / 2 seconds.              |
| `/api/v5/trade/cancel-algos`            | 1               | OKX 20 orders / 2 seconds.                |
| `/api/v5/trade/cancel-advance-algos`    | 1               | Conservative bucket, see below.           |
| `/api/v5/trade/amend-algos`             | 10              | OKX 20 requests / 2 seconds.              |
| `/api/v5/trade/orders-algo-pending`     | 10              | OKX 20 requests / 2 seconds.              |
| `/api/v5/trade/orders-algo-history`     | 10              | OKX 20 requests / 2 seconds.              |

All keys include the `okx:global` bucket. URLs are normalized with query strings removed
before rate limiting, so requests with different filters share the same quota.

The adapter's `/api/v5/market/books-rpi` bucket is 20 requests per second, while OKX publishes
20 requests per 2 seconds. The venue limit remains authoritative, so callers should keep RPI book
snapshot traffic within the published quota.

For order-based batch quotas, the adapter uses request-level buckets that assume full batches. It assumes 20
orders per regular batch request and 10 per algo-cancel request. OKX's public docs do not list a rate limit
for `/api/v5/trade/cancel-advance-algos`, so the adapter applies a conservative bucket. The HTTP client calls
that endpoint to cancel advance algo orders such as trailing stops.

### WebSocket limits

- Connection establishment: 3 requests per second (per IP).
- Subscription operations (subscribe/unsubscribe/login): 480 requests per hour per connection.

Order operation buckets mirror OKX's published limits where available.

| Operation key  | Limit (req/sec) | Notes                                                      |
| -------------- | --------------- | ---------------------------------------------------------- |
| `order`        | 30              | OKX 60 requests / 2 seconds.                               |
| `cancel`       | 30              | OKX 60 requests / 2 seconds.                               |
| `amend`        | 30              | OKX 60 requests / 2 seconds.                               |
| `batch-order`  | 7               | OKX 300 orders / 2 seconds, rounded down for full batches. |
| `batch-cancel` | 7               | OKX 300 orders / 2 seconds, rounded down for full batches. |
| `batch-amend`  | 7               | OKX 300 orders / 2 seconds, rounded down for full batches. |
| `mass-cancel`  | 2               | OKX 5 requests / 2 seconds, rounded down.                  |
| `algo-cancel`  | 1               | OKX 20 orders / 2 seconds, rounded down for full batches.  |

:::info
See the [OKX rate limit documentation](https://www.okx.com/docs-v5/en/#overview-rate-limits).
:::

## Reconciliation

For supported products selected for execution, the OKX adapter applies separate reconciliation
policies to current venue state and terminal history:

| Data                          | Unset lookback        | Explicit lookback     | OKX source                    |
| ----------------------------- | --------------------- | --------------------- | ----------------------------- |
| Pending regular orders        | All current orders    | All current orders    | Regular pending orders        |
| Live algo orders              | All current orders    | All current orders    | Algo pending orders           |
| Current positions             | All current positions | All current positions | Account positions             |
| Spot wallet balances (opt-in) | Nonzero balances      | Nonzero balances      | Account balance (`cashBal`)   |
| Terminal orders and fills     | 3 days                | Up to 7 days          | Order and trade history       |
| Fill lookback <= 3 days       | Recent fills          | Recent fills          | `/api/v5/trade/fills`         |
| Fill lookback > 3 days        | Not requested         | Extended fills        | `/api/v5/trade/fills-history` |

Values above 7 days are clamped to the longest complete window across the regular order history
and spread trade history endpoints used for reconciliation. This is not a limit on all archived data
available from OKX.

For `/api/v5/trade/fills` and `/api/v5/trade/fills-history`, `begin` and `end` filter by record
generation time (`ts`). Reports from these endpoints use the execution time (`fillTime`) for
`ts_event`, or use `ts` when `fillTime` is absent. The adapter converts either value from Unix
milliseconds to nanoseconds. A report's `ts_event` can fall outside the requested window.

Both fill endpoints return empty `ordId` and `clOrdId` for block trades. The adapter skips an in-scope
fill in the requested window if `ordId` is empty and logs its instrument and trade ID. Skipping such
a fill marks the whole bounded startup history incomplete.

Startup still reconciles explicit position reports. For instruments without a position report to apply,
the remaining bounded fills can update only order state. A cached spot or margin position can therefore
remain open after it closes at OKX while the node is offline. See
[Bounded history safety](../concepts/execution/reconciliation.md#bounded-history-safety).

Order reconciliation, including startup, does not infer executions from order status. Executions retain
the venue trade IDs and fees provided by private updates or fill reports. Queries do not request
additional fill history. Reconciliation accepts orders while fills are missing, including open orders at
startup, and applies the venue fills it can obtain. Missing executions and dependent terminal transitions
remain unresolved when history coverage is incomplete.

To recover missing private executions at runtime, enable `LiveExecutionEngineConfig.open_check_interval_secs`.
Set `open_check_open_only` to `false` to include terminal orders in bulk reports. In open-only mode,
missing orders outside in-flight recovery can still produce terminal reports through targeted queries.
Open-order checks and targeted follow-up queries request fills when a reported filled quantity exceeds the
cached quantity. Missing fills and dependent status transitions remain unresolved while venue fill reports
are unavailable or incomplete.
See [Fill reconciliation](../concepts/execution/reconciliation.md#fill-reconciliation).

At startup, the execution client can synthesize a flat report for a `SWAP`, `FUTURES`, or `OPTION`
position omitted from the position snapshot when all position queries complete and the client
queried that instrument type. The instrument must appear in the account's cached open positions or
in startup order or fill reports. A missing hedge leg must also have a venue position ID.

Periodic position checks treat an absent report as flat only for configured derivative instrument types.
Spot, margin, and spread instruments do not have complete bulk position coverage, so an absent report
does not close their cached positions. This includes pairs with [spot position reports](#spot-position-reports).
The adapter requests no native `MARGIN` positions.

OKX reports no size for a live algo order placed with `close_fraction`, because the order closes
the whole position when it triggers. REST order status reports use the size of the position that
OKX links to the order through `closeOrderAlgo`. Without a linked position, the report keeps a zero
quantity and the adapter logs a warning. Reconciliation does not load an external order with zero
quantity.

### History request limits

Set `OKXExecutionClientConfig.max_reconciliation_history_pages` to bound startup history requests:

- `None` (default) uses the 50-page safety cap.
- A positive value limits each history query to that many pages, up to 50.
- `0` skips all history requests during mass status.

The limit applies separately to:

- Regular order and fill history per queried instrument type.
- Algo history per combination of instrument type, algo order type, and terminal state.
- Spread order history and spread trade history.

Each page holds up to 100 records. Pending regular and spread orders, live algo orders, and current
positions keep their existing coverage regardless of age. Targeted queries and standalone report
generation ignore this limit.

:::warning
Skipped or truncated history sets `reports_complete = false`. The execution manager warns and
continues reconciliation. Fills and terminal order events from omitted pages can remain unrecovered;
marking reports incomplete does not restore that recovery coverage.
:::

### Unacknowledged submissions

OKX defines `50004` and `51149` as [unknown request outcomes](https://my.okx.com/docs-v5/en/#error-code).
The adapter leaves these submissions unresolved. The OKX client does not enable submission retention itself;
the default `RetainUnresolved` execution policy preserves them when reconciliation checks exhaust.

An invalid or mismatched algo placement acknowledgment also leaves the submission unresolved.
The adapter keeps the original order context so a matching private WebSocket update can resolve it.
For a non-chase child order with uncertain ownership after an invalid acknowledgment, the adapter
can look up the parent algo order. An inconclusive lookup leaves the child order for reconciliation
and logs a warning.

To resolve unacknowledged submissions locally after recovery exhaustion, select `ResolveLocally` when
constructing the node:

```rust
use nautilus_live::{
    config::LiveExecutionEngineConfig,
    execution::submission::SubmissionRecoveryPolicy,
};

let exec_engine = LiveExecutionEngineConfig {
    submission_recovery_policy: SubmissionRecoveryPolicy::ResolveLocally,
    ..Default::default()
};
```

This is a node execution-engine policy, not an OKX client setting. Recovery queries remain bounded. With the
default retention policy, exhaustion publishes `SubmissionRecoveryExhausted` once and preserves the submission
identity for later authoritative evidence without resubmitting the order. See
[submission recovery](../concepts/execution/reconciliation.md#submission-recovery) for confirmation and
query-budget rules. Retained submissions still unresolved at the node's `delay_post_stop` boundary produce an
[incomplete-recovery shutdown error](../concepts/live.md#submission-recovery-at-shutdown) after teardown.
When a cancel or update on an already accepted order times out, the retention policy restores the order's
prior status and does not close it. The policy does not provide crash-durable recovery or prove that
positions are flat.

### Request expiry

Set `order_request_ttl_ms` on the execution client config to send OKX's
[`expTime`](https://www.okx.com/docs-v5/en/#overview-transaction-timeouts) on WebSocket place and amend
requests, single and batch. OKX does not process a request once its server time is past `expTime`. The
default `None` omits `expTime`, and `0` is rejected.

```python
OKXExecutionClientConfig(
    account_id=AccountId("OKX-001"),
    order_request_ttl_ms=5_000,
)
```

- The adapter sets `expTime` to the local time plus the TTL when it builds the request. Time spent waiting
  for rate limits or a WebSocket reconnect counts against the TTL, so a request delayed past it reaches OKX
  expired and is rejected.
- `expTime` is compared with OKX's clock, not the local one. Allow for clock skew when choosing the TTL.

Algo and spread orders do not carry `expTime`.

## Configuration

### Instrument filters

Both client configurations reject `ANY` in `instrument_types` before discovery. The low-level Rust
WebSocket subscription for `liquidation-warning` accepts `instType=ANY`. See
[Liquidation and ADL event handling](#liquidation-and-adl-event-handling).

The execution configuration also rejects `EVENTS`. See [Event contract execution pause](#event-contract-execution-pause).

`instrument_families` filters discovery and the data client's `request_instrument` results. It matches
options, futures, and swaps by family. In the data client it also matches event contracts by series
ID. Spot, margin, and spread instruments are outside this filter.

`OPTION` requires at least one family. With a non-empty family list, a data client cannot combine
`EVENTS` with options, futures, or swaps because series IDs and derivative families have different
meanings. Use separate data clients. Family entries must be non-blank, and selection lists must not
contain duplicates.

`contract_types` filters discovery and the data client's `request_instrument` results by `LINEAR` or
`INVERSE`. Non-inverse products, including spot, margin, and event contracts, count as `LINEAR`.
An inverse-only filter excludes them. `None` and empty filter lists impose no restriction, except that
options still require families. `OKXContractType.NONE` is a venue metadata placeholder and matches no
instruments. Execution discovery fails if a selected type or family has no usable instruments after filtering.

At connect and reconciliation, execution family and contract filters do not hide current orders or positions
within the selected instrument types. The execution client fetches missing definitions for current exposure and targeted queries.
It prepares current-order and position definitions before opening private streams when filters are set.
Connect fails if those queries fail or a required active instrument cannot be recovered. Reconciliation
also fails if it cannot recover a required active instrument. Historical rows with missing
definitions mark history incomplete without triggering instrument lookups. These filters do not add unselected
product types to reconciliation.

Private streams retain order, fill, algo, spread, and position updates while fetching missing instrument
definitions. Updates resume in arrival order for each instrument after the core cache registers its definition.
For non-spread instruments, recovery also loads the numeric codes needed to submit, amend, and cancel orders.
Other instruments continue processing during recovery. Recovery uses the configured HTTP retry policy and
continues across transport reconnects. Pending registration ends when the client stops; it has no separate timeout
because startup can buffer instrument registration until other execution clients finish connecting.

Recovery retains at most 10,000 update rows across all instruments and recovers up to 64 instruments
concurrently. A failed lookup, an unavailable registration channel, or queue overflow marks the client
disconnected and logs the failure. If the core cache rejects a
definition, updates can remain pending until a matching registration, queue overflow, or shutdown.
Shutdown reports any incomplete recovery;
a later session does not replay the abandoned updates. Periodic checks on `LiveExecutionEngineConfig` can
reconcile current exposure, but do not replay missed updates. Both `open_check_interval_secs` and
`position_check_interval_secs` are off by default.

### Data client

The OKX data client provides the following Python configuration options.

| Option                             | Default                    | Description                                                                                                   |
| ---------------------------------- | -------------------------- | ------------------------------------------------------------------------------------------------------------- |
| `instrument_types`                 | `[OKXInstrumentType.SPOT]` | OKX instrument types to load.                                                                                 |
| `instrument_families`              | `None`                     | Required for options; derivative families or event series IDs.                                                |
| `contract_types`                   | `None`                     | Filters definitions by `LINEAR` or `INVERSE`.                                                                 |
| `load_spreads`                     | `False`                    | Loads live spread instruments.                                                                                |
| `base_url_http`                    | `None`                     | Override for the OKX REST endpoint.                                                                           |
| `base_url_ws_public`               | `None`                     | Override for the public WebSocket URL.                                                                        |
| `base_url_ws_business`             | `None`                     | Override for the business WebSocket URL.                                                                      |
| `api_key`                          | `None`                     | Falls back to `OKX_API_KEY` when unset.                                                                       |
| `api_secret`                       | `None`                     | Falls back to `OKX_API_SECRET` when unset.                                                                    |
| `api_passphrase`                   | `None`                     | Falls back to `OKX_API_PASSPHRASE`.                                                                           |
| `environment`                      | `LIVE`                     | Environment enum (`LIVE` or `DEMO`).                                                                          |
| `region`                           | `GLOBAL`                   | Region enum (`GLOBAL`, `EEA`, or `US`).                                                                       |
| `http_timeout_secs`                | `60`                       | Timeout per REST attempt; see [HTTP retries](#http-retries).                                                  |
| `max_retries`                      | `3`                        | Retry attempts for recoverable REST errors.                                                                   |
| `retry_delay_initial_ms`           | `1,000`                    | Initial delay before retrying.                                                                                |
| `retry_delay_max_ms`               | `10,000`                   | Maximum exponential backoff delay.                                                                            |
| `update_instruments_interval_mins` | `60`                       | Interval (minutes) between REST instrument cache reconciliations. `0` disables reconciliation.                |
| `book_stale_check_interval_secs`   | `5`                        | Interval (seconds) between stale book checks.                                                                 |
| `book_stale_threshold_secs`        | `30`                       | Idle time before a stale book warning.                                                                        |
| `book_snapshot_timeout_secs`       | `10`                       | Initial, reconnect, and recovery snapshot wait.                                                               |
| `vip_level`                        | `None`                     | Selects book channels; VIP4+ requires credentials. See [Order book subscriptions](#order-book-subscriptions). |
| `proxy_url`                        | `None`                     | Optional HTTP and WebSocket proxy URL.                                                                        |
| `transport_backend`                | `Sockudo`                  | WebSocket transport backend.                                                                                  |

Set `book_stale_check_interval_secs` or `book_stale_threshold_secs` to `0` to disable stale-feed warnings. Set
`book_snapshot_timeout_secs` to `0` to disable snapshot deadlines, as described in
[Order book recovery](#order-book-recovery). Quiet markets can idle without book updates. Increase
`book_stale_threshold_secs` for sparse instruments.

Supported data client `instrument_types` values are `SPOT`, `MARGIN`, `SWAP`,
`FUTURES`, `OPTION`, and `EVENTS`. See [Options trading](#options-trading) before selecting
`OPTION`.

With `load_spreads=True`, the data client discovers live spreads at connect and during instrument
refresh. OKX serves them from `/api/v5/sprd/spreads`, separately from the products in `instrument_types`.

### Execution client

The OKX execution client provides the following Python configuration options.

| Option                             | Default                    | Description                                                                              |
| ---------------------------------- | -------------------------- | ---------------------------------------------------------------------------------------- |
| `instrument_types`                 | `[OKXInstrumentType.SPOT]` | Tradable OKX instrument types.                                                           |
| `instrument_families`              | `None`                     | Derivative families. Required for options.                                               |
| `contract_types`                   | `None`                     | Discovery filter: `LINEAR` or `INVERSE`.                                                 |
| `load_spreads`                     | `False`                    | Subscribes to spread orders and adds spreads to unscoped order and fill reports.         |
| `account_id`                       | Required                   | Nautilus account ID for the client.                                                      |
| `oms_type`                         | `None`                     | Optional OMS override for the client.                                                    |
| `base_url_http`                    | `None`                     | Override for the OKX trading REST endpoint.                                              |
| `base_url_ws_private`              | `None`                     | Override for the private WebSocket URL.                                                  |
| `base_url_ws_business`             | `None`                     | Override for the business WebSocket URL.                                                 |
| `api_key`                          | `None`                     | Falls back to `OKX_API_KEY` when unset.                                                  |
| `api_secret`                       | `None`                     | Falls back to `OKX_API_SECRET` when unset.                                               |
| `api_passphrase`                   | `None`                     | Falls back to `OKX_API_PASSPHRASE`.                                                      |
| `environment`                      | `LIVE`                     | Environment enum (`LIVE` or `DEMO`).                                                     |
| `region`                           | `GLOBAL`                   | Region enum (`GLOBAL`, `EEA`, or `US`).                                                  |
| `use_spot_margin`                  | `False`                    | Applies `margin_mode` to spot; also enabled by `MARGIN`.                                 |
| `margin_mode`                      | `None`                     | Margin mode (`ISOLATED` or `CROSS`).                                                     |
| `spot_trade_quote_ccy`             | `None`                     | SPOT `tradeQuoteCcy` override. Set `"USD"` to keep USD after migrating to `Crypto-USDC`. |
| `use_spot_position_reports`        | `False`                    | Reports net spot balances; see [Spot position reports](#spot-position-reports).          |
| `spot_positions_quote_currency`    | `USDT`                     | Quote currency of the pairs that carry spot position reports.                            |
| `http_timeout_secs`                | `60`                       | Timeout per REST attempt; see [HTTP retries](#http-retries).                             |
| `max_retries`                      | `3`                        | Recoverable REST retries; see [HTTP retries](#http-retries).                             |
| `retry_delay_initial_ms`           | `1,000`                    | Initial delay before retrying.                                                           |
| `retry_delay_max_ms`               | `10,000`                   | Maximum exponential backoff delay.                                                       |
| `auth_timeout_secs`                | `None`                     | Override WebSocket authentication timeout.                                               |
| `proxy_url`                        | `None`                     | Optional HTTP and WebSocket proxy URL.                                                   |
| `transport_backend`                | `Sockudo`                  | WebSocket transport backend.                                                             |
| `max_reconciliation_history_pages` | `None`                     | Pages per startup history query, capped at 50; `0` skips history.                        |
| `order_request_ttl_ms`             | `None`                     | Place and amend request TTL, sent as `expTime`; see [Request expiry](#request-expiry).   |

Supported execution client `instrument_types` values are `SPOT`, `MARGIN`, `SWAP`,
`FUTURES`, and `OPTION`. See [Options trading](#options-trading) before selecting `OPTION` and
[Event contract execution pause](#event-contract-execution-pause) to manage existing event exposure.

When trading spreads, set `load_spreads=True` on both the [data client](#data-client) and the execution
client. See [Spread orders](#spread-orders) for the execution subscription and report coverage.

An explicit spread instrument ID selects the spread endpoints for targeted orders, order status
queries, and fill report queries with either execution setting. When the execution client's cache
lacks the spread definition, targeted bulk order status queries skip closed orders.
With `load_spreads=False`, they also skip active orders for that spread.

See [USD to USDC spot migration](#usd-to-usdc-spot-migration) for `spot_trade_quote_ccy`.

### HTTP retries

`http_timeout_secs` bounds each attempt. The total retry budget, including requests and backoff, is
`max(180, http_timeout_secs)` seconds. The budget can end before `max_retries` is reached.

The adapter makes at most one attempt per HTTP submission, amendment, or cancellation request.
The transport can resend a request that HTTP/2 reports as unprocessed.

Reads can retry after transient failures, including the pending-order lookup in a regular HTTP
cancel-all. The cancellation POST still uses one adapter attempt. Use WebSocket order updates or
query the order to resolve an ambiguous outcome.

`retry_delay_initial_ms` must be positive, and `retry_delay_max_ms` must be at least the initial delay
and fit the supported backoff duration. These constraints also apply when `max_retries=0`.

### Manual endpoint overrides

Setting `region` (see [Regional endpoints](#regional-endpoints)) selects the correct EEA or US endpoints
automatically, which is the recommended approach. The explicit `base_url_*` overrides below remain available
for proxies, custom routing, or endpoints not covered by a region. They take precedence over the `region`
default. The EEA bases are shown as an example.

| Config field           | Live base             | Demo base                | WebSocket path    |
| ---------------------- | --------------------- | ------------------------ | ----------------- |
| `base_url_http`        | `https://eea.okx.com` | `https://eea.okx.com`    |                   |
| `base_url_ws_public`   | `wss://wseea.okx.com` | `wss://wseeapap.okx.com` | `/ws/v5/public`   |
| `base_url_ws_private`  | `wss://wseea.okx.com` | `wss://wseeapap.okx.com` | `/ws/v5/private`  |
| `base_url_ws_business` | `wss://wseea.okx.com` | `wss://wseeapap.okx.com` | `/ws/v5/business` |

For WebSocket fields, join the base and path in the same row.

Use `base_url_ws_public` with data client configs and `base_url_ws_private` with execution client
configs. When overriding either WebSocket URL, also set `base_url_ws_business` because the adapter
does not derive a custom business WebSocket URL from the other override.

See the [OKX EEA API documentation](https://my.okx.com/docs-v5/en/) for the current
official endpoint list.

Use `OKXDataClientConfig` with `OKXDataClientFactory` and `OKXExecutionClientConfig` with
`OKXExecutionClientFactory`. The Python examples show a complete
`LiveNode.builder(...)` configuration for data and execution clients.

## Deterministic simulation testing

OKX is the reference implementation for the
[adapter DST contract](../concepts/dst.md#adapter-dst-contract), which the
[adapter developer guide](../developer_guide/adapters.md#deterministic-simulation) requires of
maintained adapters. This section records the audited OKX slice: the files the static gate covers,
the exclusion rationale for the rest, and the runtime slices the `dst` tests prove.

### Audited files

Audited OKX DST-path production files route state-affecting clock reads and timers through the DST
seams and sort reconnect and bulk-unsubscribe subscription commands. The static gate covers these
files in `crates/adapters/okx/src`:

- **book**: `mod.rs`, `recovery.rs`, `sync.rs`
- **common**: `parse.rs`, `task.rs`
- **Top level**: `config.rs`, `data.rs`, `execution.rs`
- **http**: `client.rs`, `models.rs`, `query.rs`
- **websocket**: `client.rs`, `dispatch.rs`, `handler.rs`, `messages.rs`, `parse.rs`,
  `subscription.rs`

:::warning
Static coverage alone does not establish runtime eligibility: these files also serve paths outside
a proven runtime slice.
:::

### Excluded files

The remaining non-Python OKX production files stay excluded because they carry no DST-path state,
clock, RNG, task, or transport surface:

- **Module declarations**: `lib.rs`, `common/mod.rs`, `http/mod.rs`, `websocket/mod.rs`.
- **Pure venue types**: `common/enums.rs`, `websocket/enums.rs`, `http/error.rs`,
  `websocket/error.rs`, `common/models.rs`.
- **Pure tables and deterministic mappings**: `common/urls.rs` (endpoint tables) and
  `common/consts.rs` (pure predicates, validators, and wire-value and channel resolvers; its
  `AHashSet` is contains-only retry lookup, never iterated).
- **Deterministic helpers**: `common/credential.rs`, whose HMAC signs a caller-provided timestamp
  and whose credential resolution reads only config or declared environment at construction, and
  `common/failure.rs`, which is pure error classification.
- **Construction wiring only**: `factories.rs`.
- **Test-only or placeholder**: `common/testing.rs`, `http/parse.rs`.

`check-dst-conventions` records this rationale next to `ADAPTER_PATHS`. Re-audit a file if it gains DST-path
runtime logic. The seven files under `src/python/` stay excluded by the repo-wide Python/FFI policy, not by
this audit (see
[Python and FFI are not in DST scope](../concepts/dst.md#python-and-ffi-are-not-in-dst-scope)).

### Proven and unproven slices

Focused Madsim tests in `crates/adapters/okx/tests/integration/dst.rs` prove this slice:

- **Subscribe bytes**: public WebSocket quotes, trades, and books. Business WebSocket bars.
- **Reconnect order**: multi-instrument quote reconnect in topic order. Reconnect also clears quote
  and funding caches in `data.rs` so a new generation cannot reuse prior values.
- **Login frame**: key, passphrase, and signature derived from the simulated wall clock.
- **Wire fields**: single order-submit, amend, and cancel. Algo cancel. Batch order-submit in input order.
- **Algo placement**: WebSocket submit returns the HTTP-required local error without connecting.

Complete request-to-wire-to-domain fresh-process comparison stays in the downstream DST harness.
These share the DST facades and convention gate but remain unproven:

- Other public channels: tickers, funding rates, index tickers, option summaries, other book
  depths, and the other candle granularities.
- Private data streams.
- Mass cancel, batch amend and cancel, and spread orders.
- HTTP report and reconciliation paths.

### Simulation test leg

The standard-precision leg runs the integration `dst` tests under `simulation` without the crate's
default `high-precision` feature.

## Contributing

:::info
For additional features or to contribute to the OKX adapter, please see our
[contributing guide](https://github.com/nautechsystems/nautilus_trader/blob/develop/CONTRIBUTING.md).
:::
