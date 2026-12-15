# Options

Nautilus supports options trading across traditional and crypto markets. It provides option-specific
instrument types, venue-provided Greeks streaming, option chain aggregation, and a local Black-Scholes Greeks
calculator for risk management.

## Option instrument types

The platform defines several option instrument types:

| Instrument           | Description                                                                  |
| -------------------- | ---------------------------------------------------------------------------- |
| `OptionContract`     | Exchange-traded option on an underlying with strike and expiry.              |
| `OptionSpread`       | Exchange-defined multi-leg option strategy as one line.                      |
| `CryptoOption`       | Crypto option with crypto quote/settlement, with inverse or quanto style.    |
| `CryptoOptionSpread` | Crypto option spread with inverse, settlement currency, and fractional size. |
| `BinaryOption`       | Fixed-payout option that settles to 0 or 1.                                  |

Greeks-relevant metadata varies by instrument type:

- `OptionContract`, `CryptoOption`: full Greeks inputs including `strike_price`,
  `option_kind` (CALL/PUT), `expiration_ns`, `underlying`, `multiplier`.
- `OptionSpread`, `CryptoOptionSpread`: an exchange-defined multi-leg strategy published as a single tradable
  instrument. Has `underlying`, `expiration_ns`, and `strategy_type` (a venue-defined code). The spread itself
  carries no `strike_price` or `option_kind`. Venue-provided leg details are stored in `info` when the adapter
  supplies them. Orders execute against the spread as one line. `CryptoOptionSpread` additionally carries
  `is_inverse` and `settlement_currency` for venues like Deribit.
- `BinaryOption`: has `expiration_ns` and `outcome`/`description`, but no
  `strike_price`, `option_kind`, or `underlying`.

Both vanilla option types require `strike_currency` for the strike price, `quote_currency` for the premium,
and `settlement_currency` for settlement. For example, a Deribit inverse BTC option has a USD strike,
a BTC premium, and BTC settlement.

When upgrading, update positional Python calls to match each constructor signature. For stored definitions
that lack `strike_currency`, recover the currency terms from the venue or data provider. Rewrite affected
JSON, MessagePack, and Arrow records. Apply the updated PostgreSQL schema before rewriting affected rows.
PostgreSQL appends `strike_currency` to existing tables. Select the currency columns by name when
exporting data from both fresh and upgraded databases.

Vanilla `OptionContract` and `CryptoOption` also carry optional contract fields:

- `underlying_instrument_id`: the actual underlying instrument. It is independent of
  `OptionSeriesId.underlying_instrument_id`, which supplies the reference price.
- `premium_style`: when [option premiums and variation move cash](#premium-style).
- `exercise_style`: when the holder can exercise the option.
- `settlement_type`: what the option delivers on exercise.

See [Exercise style and settlement type](#exercise-style-and-settlement-type) for the values.

Adapters leave `premium_style` unset. They set the other contract fields as follows:

- **Interactive Brokers**: fills the underlying ID when the provider has already resolved that contract
  to an instrument; unresolved IDs remain `None`. The exercise style and settlement type remain `None`.
- **Deribit**: sets the exercise style to `EUROPEAN` and leaves the underlying ID and settlement type
  `None`. Its option definitions supply no exact underlying instrument ID, and its
  [inverse](https://support.deribit.com/hc/en-us/articles/31424939096093-Inverse-Options) and
  [linear](https://support.deribit.com/hc/en-us/articles/31424932728093-Linear-USDC-Options) options settle
  through futures in two steps, which a single settlement type does not represent.
- **Derive**, **OKX**, and **Bybit**: set the exercise style to `EUROPEAN` and the settlement type to `CASH`.
- **Tardis**: sets both fields from the
  [source exchange](../integrations/tardis.md#option-exercise-style-and-settlement-type).
- **Databento**: sets the exercise style and settlement type from each
  [option definition](../integrations/databento.md#option-exercise-style-and-settlement-type).

Deribit, Derive, OKX, Bybit, and Tardis instrument definitions omit exercise style and settlement type, so
these adapters apply each venue's contract specification. Tardis applies the Deribit, OKX, and Bybit rules
and leaves exercise style and settlement type unset for other source exchanges.

Rust builders and Python constructors accept these fields. JSON, dictionaries, Arrow, and PostgreSQL
preserve them. An otherwise valid JSON or Arrow record loads each omitted field as `None`.

The [Greeks calculator](greeks.md#instrument-greeks) uses `underlying_instrument_id` to find the pricing
reference. Equality and hashing depend only on the instrument ID.

[Simulated expiry settlement](#simulated-expiry-settlement) requires `underlying_instrument_id` and
`settlement_type`.

### Premium style

Premium style is independent of exercise style and settlement type.

| `premium_style` | Cash flow                                |
| --------------- | ---------------------------------------- |
| `UPFRONT`       | Exchange the premium at each fill.       |
| `FUTURES_STYLE` | Settle price changes in clearing cycles. |
| `None`          | Exchange the premium at each fill.       |

### Exercise style and settlement type

Exercise style and settlement type are independent of each other and of `option_kind`. For example, US
equity options are American-style and physically settled, and S&P 500 index (SPX) options are
European-style and cash-settled.

**Exercise style** (`exercise_style`):

| Value      | Exercise                                  |
| ---------- | ----------------------------------------- |
| `AMERICAN` | At any time up to expiration.             |
| `EUROPEAN` | Only at expiration.                       |
| `BERMUDAN` | Only on specified dates up to expiration. |
| `None`     | Unknown.                                  |

**Settlement type** (`settlement_type`):

| Value      | Settlement                                            |
| ---------- | ----------------------------------------------------- |
| `CASH`     | Pays the intrinsic value in the settlement currency.  |
| `PHYSICAL` | Delivers a position in the underlying.                |
| `None`     | Unknown, or no single type represents the settlement. |

## Simulated premium and variation

Futures-style options require a simulated margin account with a starting balance in the settlement
currency. The premium, cost, and settlement currencies must match. Trading fees post on the fill.

- Supply each official option clearing price as an [`InstrumentClose`](data/instrument_close.md)
  of type `SETTLEMENT`. Place it after any fills at the same replay timestamp that belong to the cycle.
- Reuse `ts_event` for a repeat of the same price. Replay rejects a conflicting price or an older
  clearing cycle. Clearing rows at or after scheduled expiry have no cash effect.
- The first cycle measures variation from the fill price. Later cycles use the previous clearing price
  for carried quantity and fill prices for new fills. The simulator rounds the value per contract in the
  settlement currency before multiplying by quantity.

Portfolio equity includes pending variation, even when the position is flat. Position PnL measures
the full trade from entry. The account balance reflects variation after each clearing row or expiry.

[Cash settlement](#cash-settlement) or [physical settlement](#physical-settlement) determines the
value of the final option fill. After the expiry fills close the position, the account books the
remaining cash flow against the last clearing basis.

## Simulated expiry settlement

The simulator exercises options at expiry for every `exercise_style`.

### Backtest inputs

- Set `underlying_instrument_id` and `settlement_type` from the contract if the adapter leaves them unset.
- Load the underlying under its exact ID, including its venue. Its quote currency must match the strike currency.
- Supply trade ticks for a tradable underlying or index price updates for an `IndexInstrument`.

If an input is missing at expiry, the option market closes and positions stay open. Later option data,
an `InstrumentClose`, or another expiry timer on the venue can trigger a retry.
See [expiry timing](backtesting/execution-flow.md#deferred-option-settlement).

A currency mismatch causes a terminal settlement error and leaves positions open.

### Cash settlement

The simulator uses the `CONTRACT_EXPIRED` price when supplied. Otherwise it pays intrinsic value.
The premium, cost, and settlement currencies must match.

For a linear payout based on intrinsic value, the strike currency must also match the settlement currency.

For an inverse payout based on intrinsic value, use an index reference or an underlying whose base
currency matches the settlement currency. The simulator divides intrinsic value by the underlying
price and rounds to the option's price precision.

### Physical settlement

An in-the-money option closes at zero and delivers the underlying at the strike to the option position's
account. The account must support trading the underlying. The simulator uses the originating execution
client when available.

Physical settlement requires a deliverable underlying. Reference indexes and spreads are ineligible.
Delivery also fails if the underlying expired before the settlement attempt.

An out-of-the-money option closes at the supplied `CONTRACT_EXPIRED` price or at zero if no price was supplied.

For cross-venue netting delivery, an open position owned by another account blocks delivery into that slot.
Strategy positions are keyed by instrument and strategy. Use distinct strategy IDs to keep separate
strategy positions when trading the same underlying on different accounts. Unclaimed `EXTERNAL`
positions use the delivery account and instrument.

## Simulated spread execution

Build spread IDs with `new_generic_spread_id` from signed leg ratios; venue-native IDs without encoded
legs cannot execute. Cache each leg instrument and its latest quote before submitting an order.

Strategy callbacks receive leg fills before the parent fill. Leg fills use derived order IDs without
cached orders, create leg positions, and book commissions. The parent fill reports the total commission
without creating a position; the portfolio does not book it again.

If leg preparation fails, the simulator skips that execution. Resting limit orders, including priced
market-to-limit remainders, keep working; orders that cannot rest are canceled.

When spread allocation searches a `SIGNIFICANT_FIGURES_5` price grid, the fallback examines up to
128 ticks in each direction from the leg's quote-based reference price. The simulator skips the
execution if it finds no exact allocation.

Cost currency means quote currency for linear legs, base currency for inverse legs, and settlement
currency for quanto legs.

**Requirements**:

- **Liquidity**: Keep `liquidity_consumption=false` (the default). With `true`, new spread orders are
  rejected and restored spread orders are canceled before matching or reserving liquidity.
- **FOK**: One fill candidate must cover the entire order. Orders requiring multiple candidates are
  canceled before any leg or parent fill, even when candidates share a price.
- **Numeric limits**: Quantity scaling uses checked `u128` arithmetic; price allocation uses checked
  `i128` and `Decimal` arithmetic. Executions are skipped if the required calculations exceed these ranges,
  even when the final values would fit after cancellation. Leg quantities must also be exactly representable
  as `Decimal` in position accounting.
- **Balances**: Calculated accounts without a base currency need balance entries for positive fees
  outside a leg's cost currency. Margin accounts also need an entry for each leg's cost currency.
- **Conversion rates**: Calculated accounts with a base currency need rates for each leg's cost and fee currencies.

:::warning[Cash-account limitations]
Spread legs bypass equity and binary-option short-sale inventory checks and can open short positions.
Avoid cash spreads containing these legs.

Insufficient cash stops a backtest with an error, possibly after fill callbacks. Discard results from
errored runs.

Sandbox execution continues after cash-accounting errors and can leave balances and positions
inconsistent. Stop the session after such an error.
:::

## Option identifiers

### Series references

`OptionSeriesId` includes a reference-price `InstrumentId` in equality, hashing, and ordering.
Python constructors default the optional final argument to `<UNDERLYING>.<VENUE>`.

```python
from nautilus_trader.model import InstrumentId
from nautilus_trader.model import OptionSeriesId

series_id = OptionSeriesId.from_expiry(
    "DERIBIT", "BTC", "USDC", "2026-03-20", InstrumentId.from_str("BTCUSDT.BINANCE")
)
```

Serialized forms:

- **Derived reference**: `VENUE:UNDERLYING:SETTLEMENT:EXPIRY`.
- **Other reference**: `VENUE:UNDERLYING:UNDERLYING_INSTRUMENT_ID:SETTLEMENT:EXPIRY`.

Both forms round-trip through `from_str`, including colons in reference symbols and nanosecond expiries.
Update four-field readers before using other references. Display keeps fractional expiry seconds in Python
values, message bus topics, and handler IDs.

| Rust API                        | Reference                                      |
| ------------------------------- | ---------------------------------------------- |
| `new`, `from_crypto_option`     | Required `InstrumentId`.                       |
| `new_derived`                   | Derived, with four arguments.                  |
| `from_expiry`, `from_expiry_ns` | Final `Option<InstrumentId>` (`None` derives). |

Rust struct literals require `underlying_instrument_id`. Derivation rejects empty or whitespace-only underlyings.

Local chain discovery and ATM bootstrap require derived references. The local engine rejects other
references and does not subscribe to the reference instrument. External-client commands are forwarded.

### Computed contract IDs

Rust `compute_option_instrument_id` combines `OptionContractSpec` and `OptionSymbologyScheme`.
The contract's actual underlying is independent of the series' price reference.

**CME Globex** accepts futures codes such as `ESH6`, rather than `ES`:

- **Roots**: ES, NQ, RTY, MES, MNQ, SR3 SOFR, and CL WTI weeklies on nominal weekday schedules.
- **Expiry**: Equity quarterlies take precedence when futures and quarterly-expiry months match. End-of-month
  (EOM) contracts use the last weekday.
- **Digits**: The year suffix follows the underlying's one- or two-digit convention. Strikes use whole
  index points for equities and hundredths for SOFR and WTI.

The **Options Symbology Initiative (OSI)** defaults to the underlying symbol, with an optional root
override and eight-digit strikes in exact thousandths.

Unsupported roots, expiry dates, and strike precision return typed errors. This includes nominal WTI monthly
dates and Micro E-mini (MES, MNQ) expiries on or after June 29, 2026.

:::info
Validate candidate IDs against instrument definitions for actual listings and holiday-adjusted expiries.
:::

## Option selection types

`OptionSideFilter` selects calls, puts, both, or out-of-the-money wings, including both sides at ATM.
Rust `StrikeSearchProfile` validates construction and deserialization:

- Non-empty, positive, unique increments in caller preference order.
- Non-negative grid origin.
- Positive candidate limit.

Chain subscription APIs accept neither type.

## Subscribing to Greeks

Venues like Deribit, Bybit, and OKX publish real-time Greeks alongside their options markets.
Nautilus provides two subscription levels:

- **Per-instrument Greeks**: subscribe to individual option contracts.
- **Option chain slices**: subscribe to an aggregated view of an entire option series.

### Per-instrument Greeks

Subscribe to venue-provided Greeks for a single option contract from an actor or strategy:

```python
from nautilus_trader.model import ClientId

client_id = ClientId("DERIBIT")
self.subscribe_option_greeks(instrument_id, client_id=client_id)
```

Handle incoming updates by implementing the `on_option_greeks` handler:

```python
def on_option_greeks(self, greeks) -> None:
    self.log.info(
        f"{greeks.instrument_id}: "
        f"delta={greeks.delta:.4f} gamma={greeks.gamma:.6f} "
        f"vega={greeks.vega:.4f} theta={greeks.theta:.4f} "
        f"mark_iv={greeks.mark_iv} underlying={greeks.underlying_price}"
    )
```

To stop receiving updates:

```python
self.unsubscribe_option_greeks(instrument_id, client_id=client_id)
```

### Option chain subscriptions

An option chain subscription aggregates quotes and Greeks across all strikes in an option series into
`OptionChainSlice` snapshots. The `DataEngine` creates an `OptionChainManager` for each actor's subscription.
Actors subscribing to the same series keep independent strike ranges and snapshot intervals.
The engine routes incoming data, runs snapshot timers, and manages quote, Greeks, and instrument status
subscriptions to data clients.

```python
from nautilus_trader.model import OptionSeriesId
from nautilus_trader.model import StrikeRange

series_id = OptionSeriesId(...)  # venue, underlying, settlement currency, expiry

# Subscribe to 5 strikes above and below ATM, snapshot every 1000ms
strike_range = StrikeRange.atm_relative(strikes_above=5, strikes_below=5)
self.subscribe_option_chain(
    series_id,
    strike_range=strike_range,
    snapshot_interval_ms=1000,
)
```

Handle snapshots by implementing the `on_option_chain` handler:

```python
def on_option_chain(self, chain) -> None:
    for strike in chain.strikes():
        call = chain.get_call(strike)
        put = chain.get_put(strike)
        if call and call.greeks:
            self.log.info(f"Call {strike}: delta={call.greeks.delta:.4f}")
```

- **Repeated subscribe**: Calls from the same actor for the same series retain the first configuration.
  Unsubscribe before changing the range, interval, client, or `params`.
- **Shared feeds**: Quote, Greeks, and instrument status feeds share ownership with other chains and direct
  subscriptions. The first physical subscription determines `params` until the last owner releases it.
- **Routing**: Wire subscription commands retain the selected client and venue parameters. Chain-owned
  Greeks feeds use the client's default convention coverage. Incoming data uses instrument-based topics
  and is not isolated by client.
- **Actor cleanup**: Actor unsubscribe, reset, fault, and disposal release only that actor's chain.
- **Engine cleanup**: Client removal releases that client's chains and pending reference-price requests before
  removing the adapter. Engine reset, disposal, and explicit disconnect remove all chain managers, handlers,
  timers, pending requests, and wire subscription ownership. After engine-side cleanup, unsubscribe, then
  subscribe again to resume the actor's chain.

#### Contract retirement

Streamed `Close` and `NotAvailableForTrading` statuses retire contracts for all owners, including in
backtests. Statuses from historical requests leave chain membership unchanged.

The series expiry timer retires the series for all owners. At expiry, a quote or Greeks tick received by a
delta chain also retires the series for all owners. For other ranges, the tick retires the contract for all owners.

Retirements survive client replacement and disconnect. Engine reset or disposal clears them.
A streamed `Trading` status restores eligibility for later definitions or subscriptions.

### Strike range filtering

`StrikeRange` controls which strikes are active in a chain subscription:

| Variant       | Description                                         | Example                          |
| ------------- | --------------------------------------------------- | -------------------------------- |
| `Fixed`       | Subscribe to an explicit set of strikes.            | `StrikeRange.fixed([...])`       |
| `AtmRelative` | N strikes above and N below the current ATM strike. | `StrikeRange.atm_relative(5, 5)` |
| `AtmPercent`  | All strikes within a percentage band around ATM.    | `StrikeRange.atm_percent(0.10)`  |
| `Delta`       | Strikes whose call or put delta is near a target.   | `StrikeRange.delta(0.25, 0.05)`  |

`StrikeRange::atm_percent` requires a finite, non-negative `pct`. `StrikeRange::delta` requires finite
`target` and `tolerance` values in [0, 1]. These Rust constructors return `Result`; the corresponding
Python factories raise `ValueError` for invalid values.

For dynamic strike ranges, subscriptions are **deferred until the ATM price is determined**. ATM is derived
from `OptionGreeks.underlying_price` updates in the selected convention. The engine can also seed ATM
from a reference price fetched over HTTP, before WebSocket updates arrive. As ATM shifts, the active strike
set rebalances automatically.

#### Delta discovery and selection

`Delta` uses venue-provided Greeks. A strike matches when the absolute call or put delta is within
`tolerance` of `target`. An out-of-the-money target such as `0.25` typically selects a strike on each side of ATM.

Once ATM is known, the chain subscribes to the nearest cached strike and up to ten on either side.
It keeps at most one call and one put per strike, up to 42 contracts. It chooses the lowest instrument ID
when contracts share a strike and option kind.

The discovery window follows the nearest ATM strike with a five-second cooldown. Listings and retirements
can update it immediately. The reported ATM strike can move before the window does.

The chain subscribes to incoming contracts before releasing outgoing contracts to keep shared feeds active.

If any fallback leg lacks Greeks in the selected convention, or if no strike matches, the slice uses
the window's center strike and up to five on each side.

When all fallback legs have Greeks and a strike matches, the slice includes the matching strikes in
the window. The slice includes both quoted legs at each strike, so one can have an out-of-band delta
or `greeks=None`.

### Greeks convention

The data engine uses Black-Scholes Greeks by default when it builds a chain. To select price-adjusted
Greeks, pass `params={"greeks_convention": "PRICE_ADJUSTED"}` to `subscribe_option_chain`. The
parameter accepts `BLACK_SCHOLES` or `PRICE_ADJUSTED` as a case-insensitive string or a nonempty list
of supported strings. Listing both selects Black-Scholes. For JSON-serializable values, Python
raises `ValueError` if the parameter is invalid.

When the selected convention is unavailable, quoted legs show `greeks=None` and delta selection uses
the ATM fallback if the reference price is known. Without a reference price, a dynamic chain waits for
a forward price from a Greeks update in the selected convention.

When a chain opens the shared OKX Greeks feed, OKX's data client emits both conventions. A direct
`subscribe_option_greeks` call that opens the feed can limit it to a single convention. Omit
`greeks_convention` on that call to make both available. See [OKX option Greeks](../integrations/okx.md#option-greeks).

### Snapshot vs. raw mode

The `snapshot_interval_ms` parameter controls publishing behavior:

- **Snapshot mode** (`snapshot_interval_ms=1000`): Quotes and Greeks accumulate in a
  buffer and publish as an `OptionChainSlice` on a timer. Suitable for periodic
  portfolio rebalancing or UI display.
- **Raw mode** (`snapshot_interval_ms=None`): A quote or selected-convention Greeks update for a
  subscribed instrument triggers publication if the slice has quotes. For `Delta`, updates from any
  discovery contract can trigger a slice with the same strikes and leg values as the previous slice.

`subscribe_option_chain` raises `ValueError` for `snapshot_interval_ms=0`. Use `None` for raw mode.

## Backtesting option chains

Option-chain backtests use the same `OptionChainManager` and `OptionChainAggregator`
path as live subscriptions. The prerequisite is a Nautilus Parquet catalog that
already contains the option instruments and the per-instrument data needed for the
chain:

- `QuoteTick` records for each option contract, carrying the replayed best bid and offer.
- `OptionGreeks` records for each option contract, carrying delta, implied volatility,
  convention, and the `underlying_price` used to seed ATM.
- `CryptoOption` or `OptionContract` instruments for the same instrument IDs.

Tardis replays satisfy this contract when option book snapshots or quotes are written
as `QuoteTick` and `option_summary` messages are written as `OptionGreeks`. The
backtest does not download or request missing catalog data during the run.

Configure a `BacktestNode` run with both data streams for the option instruments in
the series:

```python
from nautilus_trader.config import BacktestDataConfig
from nautilus_trader.config import DataCatalogConfig
from nautilus_trader.model import NautilusDataType

data = [
    BacktestDataConfig(
        data_type=NautilusDataType.QuoteTick,
        catalog=DataCatalogConfig(path="/path/to/catalog"),
        instrument_ids=option_instrument_ids,
    ),
    BacktestDataConfig(
        data_type=NautilusDataType.OptionGreeks,
        catalog=DataCatalogConfig(path="/path/to/catalog"),
        instrument_ids=option_instrument_ids,
    ),
]
```

Then subscribe from the strategy:

```python
strike_range = StrikeRange.delta(0.25, 0.05)
self.subscribe_option_chain(
    series_id,
    strike_range=strike_range,
    snapshot_interval_ms=1000,
)
```

Use an integer interval to reduce publication volume for large chains. See
[Snapshot vs. raw mode](#snapshot-vs-raw-mode).

Each `OptionChainSlice` joins the latest BBO and Greeks by instrument, then groups the result by strike and
option kind. A quote can arrive before Greeks, and Greeks can arrive before a quote. The aggregator keeps
latest state and attaches both when available. The `underlying_price` in `OptionGreeks` drives ATM detection.

Selection can happen either in the subscription range or inside the strategy:

- Moneyness: use `StrikeRange.atm_relative(...)` or `StrikeRange.atm_percent(...)`.
- Delta: use `StrikeRange.delta(target, tolerance)`, or inspect `entry.greeks.delta`
  in `on_option_chain`.
- Strike: use `StrikeRange.fixed([...])`, or read `chain.get_call(strike)` and
  `chain.get_put(strike)`.

Matching is quote-driven for options. Market orders and marketable limits fill as
takers against the opposing replayed BBO. Passive limit orders rest on the simulated
book and can fill as makers when later BBO updates trade through the limit price.
The model does not simulate L2 queue position for options.

### Configure option fees

Set the fee model explicitly on the simulated venue. The venue name does not select one.

```python
from decimal import Decimal

from nautilus_trader.execution import CappedOptionFeeModel
from nautilus_trader.execution import TieredNotionalOptionFeeModel

deribit_like = CappedOptionFeeModel(
    maker_rate=Decimal("0.0003"),
    taker_rate=Decimal("0.0003"),
)
okx_like = TieredNotionalOptionFeeModel(
    maker_rate=Decimal("0.0002"),
    taker_rate=Decimal("0.0005"),
)
```

Pass one of these objects as `fee_model` on `BacktestVenueConfig`. The Rust surface
uses `FeeModelAny::CappedOption(CappedOptionFeeModel::new(...))` and
`FeeModelAny::TieredNotionalOption(TieredNotionalOptionFeeModel::new(...))`.

#### Underlying prices for fees

The engine looks up the cached instrument by `underlying_instrument_id`. It prefers the last trade,
then the mark price, then the midpoint.

The underlying quote currency must match the premium currency for linear options or the strike
currency for inverse options. A known mismatch leaves the fee model without a price.

If the underlying or its market price is missing, the engine can use cached `OptionGreeks.underlying_price`.
`OptionGreeks` carries no price currency, so linear options require matching strike and premium currencies
for this fallback.

`CappedOptionFeeModel` requires a defined, non-negative underlying price for linear options.
If the underlying is priced in the strike currency, its price can serve as the expiry reference.
A capped linear fee needs a price in the premium currency. If the currencies differ, choose a fee
model that supports the contract's terms.

If the required price is missing or invalid, the backtest engine rejects unacknowledged market orders
and cancels acknowledged ones before they consume liquidity.

See `examples/backtest/tardis_option_chain.py` and the Rust `tardis-option-chain`
example in `crates/backtest/examples/`.

## Option chain architecture

The option chain system is event-driven. Its managers wrap `OptionChainAggregator` and `AtmTracker`, register
message bus handlers, publish snapshots, and queue wire subscription changes for the `DataEngine` to drain.

- **Rust owner identity**: A `SubscribeOptionChain` command's owner ID is its `correlation_id` when set,
  otherwise its `command_id`.
- **Rust delivery**: Register `register_option_chain_owner(command.owner_id(), handler)` to receive that
  owner's slices. Call `unregister_option_chain_owner` when the owner retires.
- **Rust release**: Set `UnsubscribeOptionChain.correlation_id` to the owner ID. Without it, an unsubscribe
  releases the chain only when exactly one owner exists. Low-level external commands can move an existing
  owner to another external client.

```mermaid
flowchart TD
    subgraph DataEngine
        DE[DataEngine]
    end

    subgraph "OptionChainManager (per subscription)"
        MGR[OptionChainManager]
        AGG[OptionChainAggregator]
        ATM[AtmTracker]
        TMR[SnapshotTimer]
    end

    DC[DataClient] -- QuoteTick --> DE
    DC -- OptionGreeks --> DE
    DE -- "handle_quote()" --> MGR
    DE -- "handle_greeks()" --> MGR
    MGR --> AGG
    MGR --> ATM
    ATM -- "reference price" --> AGG
    TMR -- "timer tick" --> MGR
    MGR -- "OptionChainSlice" --> MB((MessageBus))
    MB -- "on_option_chain" --> S[DataActor / Strategy]
    DE -- "sub/unsub" --> DC
```

### Component responsibilities

#### DataEngine

Tracks subscription owners within each `OptionSeriesId`:

- **Subscription**: on `SubscribeOptionChain`, it resolves instruments from the cache and requests a series
  reference price for dynamic strike ranges. It creates the manager, subscribes active instruments to the data
  client, and sets up the snapshot timer.
- **Timer tick**: the manager checks for rebalances, publishes a snapshot, and queues any wire subscription
  changes for the engine to drain.
- **Teardown**: owner unsubscribe, series expiry, or expiry of the last contract removes the manager,
  handlers, timer, and wire subscription ownership. Client and engine cleanup use the same ownership-release
  rules.

#### OptionChainManager

The `DataEngine` feeds the manager market data through `handle_quote()` and `handle_greeks()`. The manager
bootstraps the active instrument set internally on the first ATM price.

- **Snapshot mode**: timer callbacks call `publish_slice()`.
- **Raw mode**: each active quote or Greeks update in the selected convention calls `publish_slice()`
  immediately.

#### OptionChainAggregator

Accumulates quotes and Greeks into call/put buffers using **keep-latest semantics**. Instruments that did not
update since the last snapshot are still included.

Greeks that arrive before any quote for an instrument are held in a `pending_greeks` buffer and attached when
the first quote arrives. On each `snapshot()` call, the aggregator produces an immutable `OptionChainSlice`.

#### AtmTracker

Derives the ATM price reactively from the `underlying_price` field in incoming
`OptionGreeks` events. It can be pre-seeded from an HTTP reference price for the
option series, allowing instant bootstrap without waiting for WebSocket ticks.

### Bootstrap and rebalancing

Dynamic strike ranges (`AtmRelative`, `AtmPercent`, and `Delta`) need an ATM price to select instruments.

#### Bootstrap with a reference price

1. On `SubscribeOptionChain`, `DataEngine` finds eligible cached instruments for the series, excludes
   retired contracts, and requests a reference price from the data client.
1. When the price arrives, the engine creates the manager with that ATM price. The manager computes
   the active strikes during construction.
1. The engine subscribes the active instruments immediately.

#### Bootstrap without a reference price

Without a reference price, the manager starts with an empty active set and no ATM price. This can
happen when there is no matching client or cached option, the client returns no price, or the request
fails or times out after 30 seconds.

If the request reached a client with a cached sample option, the engine subscribes to that option's Greeks.
Without a client or sample, bootstrap depends on relevant Greeks already flowing from another subscription.

The manager selects the active instruments when a Greeks update in the selected convention includes an
`underlying_price`. It registers message bus handlers and queues wire subscriptions for the engine to drain.
The sample subscription joins the active set or the manager releases it.

#### Rebalancing

Once bootstrapped, the manager checks for an ATM rebalance when preparing each slice.
Price-based dynamic ranges use a hysteresis threshold and cooldown to limit churn near strike
boundaries. `Delta` uses the cooldown for ATM moves and also updates discovery when the contract
list changes.

## OptionGreeks data type

`OptionGreeks` carries venue-provided sensitivities and implied volatility for a
single option contract:

| Field              | Type               | Description                                         |
| ------------------ | ------------------ | --------------------------------------------------- |
| `instrument_id`    | `InstrumentId`     | The option contract these Greeks apply to.          |
| `convention`       | `GreeksConvention` | Numeraire convention for the Greeks.                |
| `delta`            | `float`            | Rate of change of option price per unit underlying. |
| `gamma`            | `float`            | Rate of change of delta per unit underlying.        |
| `vega`             | `float`            | Venue-reported vega.                                |
| `theta`            | `float`            | Venue-reported theta.                               |
| `rho`              | `float`            | Venue-reported rho, with zero as the default.       |
| `mark_iv`          | `float` or None    | Mark implied volatility.                            |
| `bid_iv`           | `float` or None    | Bid implied volatility.                             |
| `ask_iv`           | `float` or None    | Ask implied volatility.                             |
| `underlying_price` | `float` or None    | Underlying price at time of calculation.            |
| `open_interest`    | `float` or None    | Open interest for the contract.                     |
| `ts_event`         | `int`              | UNIX timestamp (nanoseconds) of the event.          |
| `ts_init`          | `int`              | UNIX timestamp (nanoseconds) when initialized.      |

## OptionChainSlice data type

`OptionChainSlice` is a point-in-time snapshot of an entire option series.

Properties:

| Property     | Type             | Description                                                          |
| ------------ | ---------------- | -------------------------------------------------------------------- |
| `series_id`  | `OptionSeriesId` | The option series identifier.                                        |
| `atm_strike` | `Price` or None  | Current ATM strike (if determined).                                  |
| `ts_event`   | `int`            | Highest `ts_event` of accepted quotes and Greeks (UNIX nanoseconds). |
| `ts_init`    | `int`            | Publication time as a UNIX timestamp (nanoseconds).                  |

For engine-published slices, `ts_event` never decreases within a subscription. Greeks count while
they wait for the first quote or when the chain uses them to set the ATM price. After a rebalance,
`ts_event` can be later than every quote and Greek in the slice.
Without new market data, a timer tick leaves `ts_event` unchanged.

The engine uses its clock for `ts_init` in raw mode, timer mode, and replay.

Call and put data are accessed through methods, not as direct properties.
Each `OptionStrikeData` returned by these methods contains a `quote` (`QuoteTick`)
and an optional `greeks` (`OptionGreeks`) for that strike.

Methods:

- `strikes()`: all unique strike prices in the chain.
- `strike_count()`, `call_count()`, `put_count()`: counts.
- `get_call(strike)`, `get_put(strike)`: full `OptionStrikeData`.
- `get_call_greeks(strike)`, `get_put_greeks(strike)`: Greeks only.
- `get_call_quote(strike)`, `get_put_quote(strike)`: quote only.
- `is_empty()`: true if the chain has no data.

## Adapter support

The following adapters support option Greeks subscriptions:

| Adapter             | Per-instrument Greeks | Option chains |
| ------------------- | --------------------- | ------------- |
| Deribit             | Yes                   | Yes           |
| Bybit               | Yes                   | Yes           |
| Derive              | Yes                   | Yes           |
| Interactive Brokers | Yes                   | Yes           |
| OKX                 | Yes                   | Yes           |

## See also

- [Greeks](greeks.md) - Local Greeks calculation and portfolio risk management.
- [Data](data/) - Built-in data types and the subscription model.
- [Actors](actors.md) - Subscription and handler reference table.
