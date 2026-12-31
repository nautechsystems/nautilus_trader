# Portfolio

The Portfolio maintains account and position-derived state for a trading node or backtest. Strategies
use it to query accounts, PnL, exposure, margin, equity, and performance statistics.

## Currency conversion

The Python `Portfolio` can convert PnL and exposure from native cost currencies to an account base
currency or an explicit target currency. This supports instruments with different cost currencies
and accounts with different base currencies.

### Supported conversions

Currency conversion is available for the following portfolio queries:

- `realized_pnl()` and `realized_pnls()` convert realized PnL.
- `unrealized_pnl()` and `unrealized_pnls()` convert unrealized PnL.
- `total_pnl()` and `total_pnls()` convert total PnL.
- `net_exposure()` and `net_exposures()` convert net exposure.

All eight methods accept an optional `target_currency`. A successful targeted query contains only
that currency. The Portfolio converts each native value directly to the target, even when an
account has a different base currency.

### Single account behavior

With `PortfolioConfig.convert_to_account_base_currency=true` (the default), a query for one account without
`target_currency` converts values to the account's base currency when it has one. Otherwise, the result stays
in its native cost currency.

```python
# Returns exposure in the account's base currency (e.g., USD)
exposure = portfolio.net_exposures(venue=BINANCE, account_id=account_id)
```

### Multi-account behavior

When querying multiple accounts without `target_currency`, the output depends on whether the method
returns a currency map or one `Money` value:

- Collection methods can return a dictionary with one entry per output currency, using account base
  currencies where configured and native cost currencies otherwise. Provide `target_currency` to
  aggregate the complete result into one currency.
- Single-value methods return `None` if values from different accounts cannot resolve to one output
  currency.

`net_exposures()` also returns `None` if one instrument spans accounts with different base
currencies because its per-instrument exposure cannot resolve to one output currency.

```python
# Multiple accounts with the same base currency
exposures = portfolio.net_exposures(venue=BINANCE)
# Returns {USD: Money(...)}

# Accounts with different base currencies and separately resolvable instruments
exposures = portfolio.net_exposures(venue=BINANCE)
# Returns {USD: Money(...), EUR: Money(...)}

# Force single currency across accounts
exposures = portfolio.net_exposures(venue=BINANCE, target_currency=USD)
# Returns {USD: Money(...)}
```

### Calculation failures

PnL and exposure queries fail closed when any required price, xrate, or exact arithmetic operation
is unavailable. Their Python behavior depends on the method type:

- Single-value methods (`realized_pnl`, `unrealized_pnl`, `total_pnl`, and `net_exposure`)
  return `None`.
- `realized_pnls`, `unrealized_pnls`, and `total_pnls` raise `RuntimeError`.
- `net_exposures` returns `None`.

Collection queries **fail as one unit**. They never return a partial result or combine target and
source currencies. For example, one unpriced instrument invalidates the whole `unrealized_pnls`
or `total_pnls` result. A valid all-scope `net_exposures()` query returns `{}` when the portfolio
is flat.

:::warning
Exchange rate data must be available when using `target_currency` for cross-currency
aggregation.
:::

### Conversion price types

- **Position valuation**: prefers a current `MARK` price when `use_mark_prices` is enabled. Otherwise, it uses
  `BID` for a long position and `ASK` for a short position before trying the remaining price fallbacks.
- **Currency conversion**: uses a current `MID` xrate from the cache. If `use_mark_xrates` is enabled, a
  current `MARK` xrate takes precedence and `MID` stays the fallback. Explicit target-currency queries do not
  reuse a carried stale xrate.

### Exposure aggregation

`net_exposure()` values each open position for one instrument before adding long notional and subtracting
short notional. It returns the magnitude of that net valued notional, so the result does not keep direction. A
caller-supplied `price` values each selected position at the same price. Without an override or common mark
price, side-specific bid and ask prices can leave a valuation residual for equal opposing quantities.

`net_exposures()` groups and sums nonzero per-instrument magnitudes by output currency. It does not
net directional exposure between different instruments.

### Price overrides

The Python methods `unrealized_pnl`, `total_pnl`, and `net_exposure` accept an optional `price`.
When supplied, the Portfolio values the selected instrument at that price instead of reading a
cached market price. The calculation is fresh: it does not replace the cached PnL, exposure, or
market price used by later queries.

## Equity and mark-to-market

The Portfolio exposes pull-style queries for continuous portfolio valuation and
recorded snapshots. Per-currency results use the relevant account base currency
or native cost currency.

| Method                                         | Returns                                                |
| ---------------------------------------------- | ------------------------------------------------------ |
| `mark_values(venue, account_id)`               | Signed MTM totals for open positions.                  |
| `equity(venue, account_id)`                    | Total equity combining balance and position valuation. |
| `build_snapshot(account_id)`                   | Account-wide MTM totals and valuation metadata.        |
| `snapshots(account_id)`                        | Recorded account snapshots in emission order.          |
| `missing_price_instruments(venue, account_id)` | Instruments flagged as unpriceable.                    |

Longs contribute their notional and shorts its negation. Flat positions are skipped.

Equity and mark-value failures depend on scope:

- `equity(account_id=...)` returns `{}` for an unknown account. For a known account, it raises
  `RuntimeError` if exact snapshot valuation fails.
- `equity(venue, ...)` and `mark_values(venue, ...)` return `{}` and log an error if a per-currency
  total exceeds `Money` bounds.
- `build_snapshot()` returns `None` if exact PnL or equity valuation fails, including `Money` overflow.

### Equity formula

Equity starts with `balances_total` and adds open-position values per currency. The balances stay
exact: only the added values round.

| Account type                            | Values added to the balance                               |
| --------------------------------------- | --------------------------------------------------------- |
| Cash without a base currency, or Wallet | Position marks, with balance exceptions below             |
| Cash with a base currency, or betting   | All open-position marks                                   |
| Calculated margin                       | Signed premium marks + unrealized PnL of other positions  |
| Reported margin                         | Unrealized PnL of all open positions                      |
| Reported margin with cash balances      | See [reported cash balances](#reported-cash-balances)     |
| Reported equity balances, any type      | Nothing: see [equity balances](#reported-equity-balances) |

A reported margin account with [cash balances](#reported-cash-balances) covers its whole account:
`equity()` takes its open positions on every venue, so you can query it at the account venue or at the
venue of any open position. Every other account takes the positions on the queried venue.

Without `account_id`, `equity()` takes the account issued under the venue. If there is none, it takes
the account of a position on the venue: an open position before a closed one, and among open ones an
account that reports cash or equity balances first, the lowest account ID when several do. The sum for
an account without cash or equity balances covers every account's positions on the venue, so pass
`account_id` where accounts share a venue.

#### Cash and Wallet valuation

For positions owned by Cash accounts without a base currency or Wallet accounts, exclude a non-inverse base
asset's mark under two conditions. The balance must already hold that asset, and the instrument's cost
currency must differ from its base currency. Inverse instruments and uncredited assets keep their marks.

`mark_values()` always returns gross open-position values, including credited assets. `equity()` and
snapshots count each non-inverse base asset once, through its balance or its mark.

#### Margin valuation

Calculated margin accounts (`calculate_account_state=true`) update cash from fills. Reported accounts use
venue balances. Venue-scoped margin queries apply each position owner's rule. See [accounting](accounting.md)
for balance updates.

Premium-based instruments, including options and binary options, exchange notional cash on fill.
Their signed marks represent assets or liabilities. Futures and perpetuals exchange no notional cash
and use the unrealized PnL pipeline.

:::note
Venue totals may represent cash or include position value. Unless the account state marks them as
cash or equity, Portfolio takes them as they are and adds position values, so reported-account equity
may differ from venue equity.
:::

- Snapshots report unrealized PnL separately for all positions, including options.
- Spread combos create no portfolio positions and do not update calculated balances. Legs carry their value.

#### Reported cash balances

An adapter sets `balances_are_cash: true` in `AccountState.info` when each balance total is the cash
held in that currency. The total excludes the market value of holdings paid for with cash and
includes the unsettled variation of open futures. The last account state decides, so each state must
carry the key.

For a reported margin account with the key, equity adds these values for each of its open positions.
When another account's sum includes them, a margin account adds their unrealized PnL and any other
account their mark value.

| Position                                                          | Value added                                    |
| ----------------------------------------------------------------- | ---------------------------------------------- |
| Stock, bond, spot commodity, or tokenized asset                   | Signed mark value                              |
| Currency pair with a non-fiat base or quote currency              | Signed mark value                              |
| Warrant, binary option, or option without a futures-style premium | Signed mark value                              |
| Pair of two fiat currencies                                       | Nothing: the two cash balances already hold it |
| Future, futures spread, or option with a futures-style premium    | Nothing: the cash balance holds the variation  |
| Any other                                                         | Unrealized PnL                                 |

A position that takes a mark value and has no price adds nothing, so equity then lacks the whole
value of the holding.

Interest and dividends that have accrued but are not yet cash go under `balances_accrued`, as a map
from currency code to decimal string. For an account with cash balances, equity adds each amount in
its own currency. Balance totals and free balances do not include them.

#### Reported equity balances

An adapter sets `balances_are_equity: true` in `AccountState.info` when each balance total is the
account's equity, such as a net liquidation value that already holds every holding, the open profit or
loss, and the accrued amounts. The last account state decides, so each state must carry the key. Set
it or `balances_are_cash`, not both.

For a reported account with the key, `equity()` and `total_equity` in snapshots are the balance totals.
No position is added, so a holding without a price does not change these totals. The figure is as of the
venue's last update. Snapshots still report unrealized PnL, and list the positions they cannot price in
`unpriced_instruments`. [Portfolio returns](#returns-position-vs-portfolio) skip a snapshot that lists
one, also for these accounts.

### Price fallback

Valuation asks `Cache` for a price in this order, stopping at the first match:

1. Mark price, if `use_mark_prices=true` (the default) in `PortfolioConfig` and a mark price is cached.
2. Side-appropriate quote: `BID` for longs, `ASK` for shorts.
3. Last trade price.
4. Most recent cached bar close (populated when `bar_updates=true`).

Set `use_mark_prices=false` to skip the mark tier and begin with the side-appropriate quote.

A price at or below zero counts as a current price only for instruments that allow negative prices (futures,
option, futures spread and option spread instruments, and spot commodities). This excludes non-premium inverse
instruments because their notional divides by price. A quote side at or below zero also needs a non-zero size,
since an empty side can arrive as a zero price with zero size. Otherwise the Portfolio skips the price and
moves to the next source.

If none of the four yield a current price, the Portfolio carries the last valid price
for that instrument and position side. The next snapshot lists the instrument in
`stale_instruments`. If the position has never had a valid price, it goes into the
missing-price tracker, is listed in `unpriced_instruments`, and is excluded from the sum.

### Base currency conversion

When `convert_to_account_base_currency=true` (the default) and the account has a
`base_currency` set, cost-currency values are converted to the base currency
using `MID` xrates from `Cache.get_xrate()`. With `use_mark_xrates=true`, the cached
mark xrate from `Cache.get_mark_xrate()` is used first and falls back to `MID` if
unavailable. The output dictionary then has a single key matching the base currency.

When `convert_to_account_base_currency=false`, or the account has no `base_currency`,
results are keyed by each position's native cost currency and no xrate
conversion is applied.

If no current xrate is available for a required conversion, the Portfolio carries the last valid rate and
lists its source currency in `stale_currencies`. If no valid rate has ever been available, the position is
unpriceable and flagged through the missing-price tracker. It is not silently valued at a 1.0 rate.

### Funding currency conversion

A spot purchase splits the equity of a cash account over two currencies, and a backtest cash account that
trades spot pairs cannot set a base currency. When a snapshot of a Cash or Wallet account holds more than one
currency and conversion is enabled, `base_currency_equity` is the whole account valued in its funding currency:

- The funding currency is the only currency with a non-zero starting balance. An account funded with USDT that
  buys BTC is valued in USDT.
- Each other balance is valued through its spot pair into the funding currency, such as `BTCUSDT`, with the
  [price fallback](#price-fallback) for a long or short position according to the sign of the balance. A pair on
  the account's own venue takes precedence.
- If the account has no single funding currency or any other non-zero balance lacks a direct pair, the
  snapshot leaves `base_currency_equity` as `None` and skips price checks for funding conversion.
- Otherwise, if no matching pair has a usable price for a holding, the snapshot lists its preferred pair in
  `unpriced_instruments` and leaves `base_currency_equity` as `None`.

`total_equity` always keeps the native amounts.

In live trading, starting balances come from the first account state used to initialize the account,
not necessarily from its original funding. If a node restarts while the account holds both BTC and USDT,
and that state contains both non-zero balances, the funding currency can no longer be inferred. The snapshot
may then have no resolved total, even if it had one before the restart.

### Snapshot valuation metadata

`PortfolioSnapshot.total_equity` always provides the per-currency MTM breakdown.
When base-currency conversion is enabled and the account has a base currency,
`base_currency_equity` provides the headline scalar in that currency. An account without a base currency
follows the [funding currency](#funding-currency-conversion) rules. The value is `None` when conversion is
disabled.

`is_stale` is true when the snapshot uses a carried price or xrate, or excludes a
position that has never had all required valuation inputs. The related fields identify
the cause:

- `stale_instruments`: Instruments valued with carried prices.
- `stale_currencies`: Source currencies converted with carried xrates.
- `unpriced_instruments`: Instruments excluded because no complete valid valuation has
  ever been available. For an account with [equity balances](#reported-equity-balances), the
  total already holds them.

Call `build_snapshot(account_id)` for an on-demand sample. Call `snapshots(account_id)` to read the bounded
recorded sequence. The methods are available from the Rust Portfolio and Strategy API and from the Python
Portfolio binding. Building a snapshot does not add it to the recorded sequence. Only the configured lifecycle
emission records snapshots.

### Automatic equity curve

`PortfolioConfig.equity_curve=true` (the default) records and publishes a mark-to-market snapshot:

- When each account registers.
- At each UTC midnight, even while the account is flat.
- When the backtest or live node shuts down.

Set `equity_curve=false` for workloads such as optimizer runs that do not consume an equity curve. On-demand
`equity()` and `build_snapshot()` calculations stay available.

The separate `snapshot_interval_ms` setting stays opt-in. When set, it adds fine-grained snapshots only while
the account has an open position.

### Missing-price tracking

The tracker keeps the latest missing set for each account-filtered query scope and the unfiltered venue scope.
`missing_price_instruments(venue)` returns their venue-wide union. Pass `account_id` to return only that
account's current set. For an account with cash balances, `equity()` also records under the queried
venue what it cannot value on other venues. `mark_values()` does not value those positions, so it
leaves the record.
Without `account_id`, an `equity()` query that takes a margin account with cash balances records under
that account, so the record of another account's instrument stays. For an account with equity balances,
`equity()` values no position and records nothing.

Each observation stays authoritative until the same scope runs again. A filtered result does not declare an
earlier unfiltered result resolved. The tracker has two observable behaviors:

- A warning log fires once per instrument when at least one scope first reports it after no scope reported it.
  The warning does not repeat on each subsequent call. Once each reporting scope observes recovery, a future
  drop re-warns.
- When a venue goes flat (no open positions), its tracker entry is cleared so stale instruments do not stay
  flagged.

`build_snapshot(account_id)` updates that account's scope. Snapshots recorded by the equity curve or
`snapshot_interval_ms` do not update the tracker. They report unpriced positions in `unpriced_instruments`.

Call `missing_price_instruments(venue)` to inspect the current set.

:::tip
If `equity()` understates what you expect, check `missing_price_instruments(venue)`
before investigating the math. An instrument without a usable mark, quote, trade, or bar
price is excluded from the total and appears in the missing-price tracker.
:::

### Venue and account scope

Python collection queries accept optional `venue` and `account_id` scopes. If both are provided, the account
must be issued under the venue or hold a position there, or the query raises `ValueError`. With
`account_id=None`, a venue query aggregates across each account on that venue.

`balances_locked`, `instrument_initial_margins`, and `instrument_maintenance_margins` read a single
account instead. Without `account_id`, they resolve only when exactly one account is issued under
the venue and return `None` otherwise.

An account-filtered valuation reconciles only that account's observation, so
flags raised by other accounts on the same venue survive.

### Python query boundary

The Python Portfolio is a read-only query facade for portfolio state. It does not expose initialization,
reset, or update commands. The Rust engine stays responsible for authoritative mutation. Statistic
registration is the exception, because it configures analysis rather than portfolio state. The facade also
does not expose the internal recorded realized-PnL cache.

`account()` returns a detached, point-in-time copy. The copy **does not reflect later account updates**, and
changing it does not affect the Portfolio. Call `account()` again to get the latest account state.

## Portfolio statistics

`Portfolio.statistics()` computes a new `PortfolioStatistics` value from all accounts, cached positions,
position snapshots, recorded close-time PnLs, and portfolio snapshots. It recomputes the statistics on each
call, so invoke it sparingly on hot paths.

`Portfolio.statistics()` raises `ValueError` if a currency's starting or current balance total
falls outside the `Money` range. See [float conversion limits](value_types.md#converting-to-other-types)
for precision-related errors.

The result contains:

- PnL statistics for each currency.
- Return statistics from the preferred return series described below.
- General statistics derived from positions.

The default set includes `WinRate`, `ProfitFactor`, `SharpeRatio`, and `LongRatio`. See the [Analysis API
Reference](/docs/python-api-latest/analysis.html) for all built-in statistic types.

Pass another built-in type, such as `MaxDrawdown`, to `Portfolio.register_statistic()` to add it to
`Portfolio.statistics()`, backtest results, and post-run logs. A standalone `PortfolioAnalyzer` keeps its own
registrations, which do not reach the Portfolio.

After a backtest, `engine.get_result()` exposes these categories through `stats_pnls`,
`stats_returns`, and `stats_general`, plus the selected `returns_series`. When `run_analysis=true`,
the engine also logs the three statistic categories under `PORTFOLIO PERFORMANCE` after the run.

### Custom statistics

Subclass `PortfolioStatistic` and override the calculation methods for the input categories the statistic
supports. Each category receives the same data the built-in statistics use, and a statistic contributes a
value only where it overrides the matching method. `Portfolio.statistics()` feeds the first three categories.
Benchmark-relative results come from `PortfolioAnalyzer.get_performance_stats_returns_vs_benchmark()`, which
takes the benchmark series from the caller.

| Method                                  | Input                                        | Result category          |
| --------------------------------------- | -------------------------------------------- | ------------------------ |
| `calculate_from_returns`                | Returns keyed by UNIX nanoseconds            | `returns`                |
| `calculate_from_realized_pnls`          | Realized PnLs for one currency, oldest first | `pnls`                   |
| `calculate_from_positions`              | Positions and position snapshots             | `general`                |
| `calculate_from_returns_with_benchmark` | Strategy returns and benchmark returns       | `PortfolioAnalyzer` only |

```python
from nautilus_trader.analysis import PortfolioStatistic


class TradeCount(PortfolioStatistic):
    def calculate_from_realized_pnls(self, realized_pnls: list[float]) -> float | None:
        return float(len(realized_pnls))


engine.portfolio.register_statistic(TradeCount())
```

The name defaults to the class name split on word boundaries, so `TradeCount` registers as
"Trade Count". Override the `name` property to choose the name directly. Registering a statistic
whose name matches an existing one replaces it, and `Portfolio.deregister_statistic()` removes one
by name.

A registration persists across `Portfolio.statistics()` calls and analyzer state resets, so it reaches
backtest results and post-run logs for the whole run. Register before the run to cover each query.

Return a `float`, or `None` when the metric is undefined for the given data. Define the result for empty or
insufficient data: return `None` when the metric is unknown, or use a domain-appropriate default such as
`0.0`. A statistic that raises, or that returns a non-numeric value, logs an error and contributes no value
for that category. The remaining statistics still calculate.

Each category is called for a registered statistic, including on a run that closed no trades, where the PnL
category receives an empty list.

:::warning
A calculation method runs while the Portfolio holds its internal state borrowed, so calling a
Portfolio method that mutates state from inside one panics. Keep a statistic a pure function of
the data it is given.
:::

## Returns: position vs portfolio

The analyzer tracks two distinct return series:

- **Position returns** (`analyzer.position_returns()`) measure realized return per position
  as a side-aware price return relative to the average open price. This reflects the
  instrument's price movement between entry and exit, independent of account size or
  leverage.
- **Portfolio returns** (`analyzer.portfolio_returns()`) measure daily percentage change in
  mark-to-market account equity. A $900 gain on a $100,000 account reports roughly 0.9%
  for that day.

When complete portfolio snapshots span **at least two distinct UTC dates**, the analyzer uses the final
snapshot from each date and computes portfolio returns automatically. It uses them as the primary series for
statistics, tearsheets, and the monthly returns heatmap.

Daily sampling follows these rules:

- A snapshot emitted exactly at UTC midnight closes the preceding date, keeping the daily tier consistent with
  fine-grained samples.
- The first valid registration sample anchors the opening value for a partial first date.
- A snapshot that lists an unpriced instrument is skipped, also for an account with equity balances.
- Missing or unpriced account dates are forward-filled after each account has an initial valid sample.
- Multiple snapshots on the same date count as one date, so intra-day trading alone does not produce portfolio
  returns.

When portfolio returns are unavailable, the analyzer falls back to position returns. Python tearsheets can
also fall back to account reports.

The convenience accessor `analyzer.returns()` resolves this preference: portfolio returns
when present, position returns otherwise.

### Multi-currency accounts

Portfolio returns require each account's snapshot equity to resolve to one common currency. Conversion to the
base currency, or to the [funding currency](#funding-currency-conversion) of an account without one, normally
provides that scalar. When a snapshot does not resolve or accounts resolve to different currencies, the
analyzer falls back to position returns. An explicit tearsheet currency can select matching per-currency
equity where available.

:::warning
Annualized statistics based on position returns describe closed positions, not daily changes in account equity.
The Sharpe ratio compounds returns within each UTC day and defaults to 252 days per year, even when the
series includes weekends.
:::

For multi-currency portfolio returns, convert balances to a common currency first. Then calculate percentage
changes externally.

### Multi-account calculation

Backtest analysis aggregates all cached accounts after resolving them to a common
currency. The tearsheet follows the same account-wide aggregation rule for multi-venue
backtests.

## Related guides

- [Positions](positions.md): Position tracking within portfolios.
- [Reports](reports.md): Generate portfolio analysis reports.
- [Visualization](visualization.md): Visualize portfolio performance.
