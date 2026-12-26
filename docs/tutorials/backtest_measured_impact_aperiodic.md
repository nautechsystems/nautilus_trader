# Model Market Impact with Measured Data (Aperiodic)

Backtest a tokenized Tesla perpetual with fills that get worse as orders get larger.
[Aperiodic](../integrations/aperiodic.md) publishes ready-made market microstructure metrics, so you
need no order book history. You load three months of hourly metrics, build a custom fill model from
them, and compare it with the default fill model at three order sizes.

The [complete program][python-program] runs on Aperiodic's Free plan.

## Why the default fill is not enough

With top-of-book quotes and the default fill model, a market order larger than the best quote fills the
rest [one tick worse](../concepts/backtesting/fill-prices-and-matching.md#l1-books), whatever the order
size. The median best ask in this data holds about 700 USDT, so a 1,000,000 USDT order pays almost the
same price as a 10,000 USDT order. The backtest then overstates how much capital a strategy can trade.

## Prerequisites

- An Aperiodic API key. Create an account through the
  [Aperiodic referral link](https://aperiodic.io/?ref=nautilus). The
  [Free plan](../integrations/aperiodic.md#free-plan) covers this market, period, and interval.
- Access to Binance's public USD-M API, which supplies the contract definition. It needs no key, but
  Binance blocks requests from some countries.
- [NautilusTrader 2.x](../getting_started/installation.md), installed with
  `uv pip install -U --pre nautilus_trader` or built from source.

With the package installed, download the [program][python-program] and run it:

```bash
python aperiodic_measured_impact.py
```

In a source checkout, run it from the repository root:

```bash
uv run --project python --no-sync python examples/backtest/aperiodic_measured_impact.py
```

The program reads `APERIODIC_API_KEY`, or prompts for the key without showing what you type. It makes 15
history requests and usually finishes in under a minute. The output starts like this:

```text
Loading history for TSLAUSDT-PERP.BINANCE
Loaded 2208 hours
Median hourly volume: 931,926 USDT

Order notional: 10,000 USDT (1% of median volume)
  Default   1051 orders    0.24 bps  net PnL         -7,327 USDT
  Custom    1051 orders    1.04 bps  net PnL         -8,173 USDT
```

## 1. Choose the data

The program loads five datasets for Binance TSLAUSDT, from July through September 2026:

| Dataset    | Fields                                               | Use                                   |
| ---------- | ---------------------------------------------------- | ------------------------------------- |
| `l1_price` | `bid_price`, `ask_price`, `bid_amount`, `ask_amount` | Last quote of each hour.              |
| `flow`     | `taker_buy_volume`, `taker_sell_volume`              | Strategy signal.                      |
| `impact`   | `kyle_like_lambda`                                   | Price impact per contract.            |
| `slippage` | `slippage_bps_vwap`                                  | Minimum impact.                       |
| `ohlcv`    | `volume_notional`                                    | Order size relative to market volume. |

All series use the arrival clock (`"true"`), which groups events by when Aperiodic received them:

```python
EXCHANGE = "binance-futures"
SYMBOL = "perpetual-TSLA-USDT:USDT"


def hourly_series(dataset: AperiodicDataset) -> AperiodicSeries:
    return AperiodicSeries(dataset, EXCHANGE, SYMBOL, "1h", "true")
```

`load_history` requests one month at a time because a request can span at most 31 days. Bounds select
interval closes, so each request starts at 01:00 on the first of the month, when the first hour closes.
The function then checks that every dataset covers every hour. A null in a field that the backtest uses
also stops the program.

## 2. Turn quotes into market data

`BacktestEngine` needs Nautilus market data to fill orders. `quotes_from_rows` converts each `l1_price` row
to a `QuoteTick`, timestamped at the close of its hour. Fills then start from the recorded bid or ask,
so the backtest already charges the spread and the fill model only adds impact.

The `flow` rows only drive the strategy, so they go to the engine unchanged as custom data. The strategy
receives them in `on_data`:

```python
engine.add_data(quotes_from_rows(instrument, history.l1_price))
engine.add_data(history.flow)
```

Add the quotes first. The engine then processes each hour's quote before the flow row with the same
timestamp. In the reverse order, the strategy trades on the previous hour's quote.

## 3. Build the fill model

### Estimate the impact

[`kyle_like_lambda`](https://aperiodic.io/metrics/price-impact?ref=nautilus) is the slope of trade returns against
signed trade size: the fractional price move per contract bought or sold.

:::warning[Multiply by quantity, not notional]
If you multiply lambda by the order's notional value, you overstate the impact by a factor of the
price, which averages about 360 in this data.
:::

[`slippage_bps_vwap`](https://aperiodic.io/metrics/slippage?ref=nautilus) measures how far beyond the
best quote takers traded in the hour, weighted by size. The model converts it from basis points (bps) to
a fraction and uses it as a floor, so a small order never pays less than the average taker did. It takes
the larger of the two values, not their sum, because both can include the same cost.

Both values are measurements, but the impact of your order is a model. It assumes that the whole order
moves the price along the slope, although lambda can also reflect informed trading and bounces between
the bid and ask.

```python
def impact(self, ts: int, quantity: Decimal) -> Decimal:
    last_closed = bisect_right(self.closes, ts) - 1
    if last_closed < 0:
        raise ValueError(f"No measured impact at or before {unix_nanos_to_iso8601(ts)}")
    return max(self.lambdas[last_closed] * quantity, self.floors[last_closed], Decimal(0))
```

The lookup uses the last hour that closed at or before the order. Using the hour in progress would let
the backtest see future data. The zero stops a fill from beating the best quote if both
measurements are negative.

### Return a book at that price

The engine calls `get_orderbook_for_fill_simulation` before it fills a market or limit order. For a market
order, the model returns a book with one level on the opposite side, which fills the whole order at one
price. When the model returns `None`, the engine uses its default fill:

```python
if not isinstance(order, MarketOrder):
    return None

impact = self.impact(order.ts_init, order.quantity.as_decimal())
if order.side == OrderSide.BUY:
    side, touch, move, rounding = OrderSide.SELL, best_ask, 1 + impact, ROUND_CEILING
else:
    side, touch, move, rounding = OrderSide.BUY, best_bid, 1 - impact, ROUND_FLOOR

if touch is None:
    return None

tick = instrument.price_increment.as_decimal()
rounded = (touch.as_decimal() * move / tick).to_integral_value(rounding) * tick
if rounded <= 0:
    raise ValueError(f"An impact of {impact:.0%} leaves no price for {order.quantity}")

price = Price.from_decimal_dp(rounded, instrument.price_precision)
book = OrderBook(instrument.id, BookType.L2_MBP)
level = BookOrder(side, price, order.quantity, order_id=1)
book.add(level, flags=0, sequence=0, ts_event=order.ts_init)
return book
```

Round the price to the tick. The engine skips a fill at any other price and logs only a warning, so the
order does not fill. The model rounds away from the best quote, so it overstates impact by less than
one tick. The program logs warnings and stops with an error if any order does not fill.

See [custom fill models](../concepts/backtesting/fill-models.md#custom-fill-models) for the full
interface.

## 4. Run the same orders through both models

`TakerFlow` holds at most one long position. When flat, it buys after an hour in which takers were net
buyers. When long, it sells after the first hour in which they were not. It has no expected edge. It
trades often, and its signal does not depend on fills, so both models receive the same orders and only
the fills differ.

Each call to `run` creates an engine for one fill model and one order size:

```python
engine.add_venue(
    venue=instrument.id.venue,
    oms_type=OmsType.NETTING,
    account_type=AccountType.MARGIN,
    starting_balances=[STARTING_BALANCE],
    book_type=BookType.L1_MBP,
    fill_model=fill_model,
    fee_model=MakerTakerFeeModel(maker_rate=Decimal(0), taker_rate=TAKER_FEE),
)
```

`TAKER_FEE` is 0.05%, or 5 bps. Replace it with the rate for your account. `STARTING_BALANCE` is
10,000,000 USDT, enough to keep trading through the largest loss below.

## 5. Check one fill

At a notional of 100,000 USDT, the first order buys 240.69 contracts at `2026-07-01 03:00` UTC:

| Step                | Value                                                                |
| ------------------- | -------------------------------------------------------------------- |
| Best ask            | 415.47 USDT, with 1.42 contracts available                           |
| Impact from lambda  | 0.00000114916 x 240.69 = 0.000277, or 2.77 bps                       |
| Floor from slippage | 0.66 bps, so lambda sets the impact                                  |
| Target price        | 415.47 x 1.000277 = 415.585 USDT                                     |
| Custom model fill   | 240.69 contracts at 415.59 USDT, 2.89 bps from the ask               |
| Default model fill  | 1.42 contracts at 415.47 and 239.27 at 415.48, 0.24 bps from the ask |

The program prints totals only. To inspect other fills, use the list that `run` returns with the PnL. It
pairs each fill with the quote at that time.

## 6. Compare the results

Each run submits 1,051 orders over 2,208 hours. Impact is the average distance of the fills beyond the
best quote, weighted by notional:

| Order notional | Share of median hourly volume | Default impact | Custom impact | Default net PnL | Custom net PnL |
| -------------: | ----------------------------: | -------------: | ------------: | --------------: | -------------: |
|         10,000 |                            1% |       0.24 bps |      1.04 bps |          -7,327 |         -8,173 |
|        100,000 |                           11% |       0.27 bps |      3.44 bps |         -73,643 |       -106,855 |
|      1,000,000 |                          107% |       0.28 bps |     31.79 bps |        -736,837 |     -4,048,189 |

Notional and PnL are in USDT. PnL is the change in account balance after fees. It excludes the
unrealized PnL of the last position, which stays open.

- **Fees cost more than impact at the two smaller sizes**: Each order pays 5 bps in fees, against a
  modeled impact of 1.04 and 3.44 bps.
- **Default impact stays near one tick**: PnL scales almost exactly with order size, which suggests
  unlimited capacity.
- **Custom impact grows with size**: From 10,000 to 100,000 USDT it rises only 3.3 times, because the
  floor sets the impact of most orders at the smaller size. From 100,000 to 1,000,000 USDT it rises 9.2
  times, close to the tenfold increase in quantity, and costs over six times the fee.

![Modeled impact in basis points against order notional](./assets/backtest_measured_impact_aperiodic/panel_a_impact_by_size.png)

**Figure 1.** Modeled impact of a buy order at each hour's ask, before rounding to the tick. Impact is
flat where the slippage floor applies, then rises in proportion to size. The table averages the
strategy's own orders after rounding. Its values sit above the median line because rounding and the most
expensive hours both raise the average.

## Know the limits

Treat the 1,000,000 USDT result as a warning, not an estimate. One such order is larger than all the
trades of a median hour combined, so the model extends lambda far past the trades behind it.

- **Linear impact**: The model extends a slope measured on individual trades to much larger orders.
  Compare it with your own fills before you rely on it.
- **Independent orders**: Your orders do not move the recorded prices, so later orders do not pay for
  earlier ones.
- **Hourly averages**: One value covers the whole hour, including any spike within it.
- **No delays**: Each hour's data is available the moment the hour closes, and orders fill at once, in
  full. Live data and orders both take time to arrive.
- **Current contract rules**: The program loads today's tick size and quantity step, which can differ
  from those in force during the backtest.
- **No funding**: The backtest omits perpetual funding payments.

## Regenerate the chart

In a source checkout with Chrome installed, run the renderer. It needs the same API key and loads the
history again:

```bash
uv run --project python --no-sync --with plotly --with kaleido \
    python docs/tutorials/assets/backtest_measured_impact_aperiodic/render_panels.py
```

## Adapt the backtest

- **Your strategy**: Replace `TakerFlow` in `run` and keep `ImpactFillModel`, which changes market orders
  only. Load impact and slippage for the same hours, across the whole period that you trade. Record each
  fill in `fills` as `TakerFlow` does, because `run` returns that list.
- **Another Binance market**: Set `INSTRUMENT_ID` and `SYMBOL`, for example to `SOLUSDT-PERP.BINANCE` and
  `perpetual-SOL-USDT:USDT`. To find symbols, see
  [Discover datasets and inspect listings](../integrations/aperiodic.md#discover-datasets-and-inspect-listings).
- **Another venue**: Also change `EXCHANGE`, the instrument loader, and the order sizing.

For every market, check that the order quantity uses the same unit as Aperiodic's trade size. One TSLAUSDT
contract is one share, but one `1000SHIBUSDT` contract is 1,000 coins, and an
[OKX contract](../integrations/aperiodic.md#provider-precision) can be a fraction of a coin.

[python-program]: https://github.com/nautechsystems/nautilus_trader/blob/develop/examples/backtest/aperiodic_measured_impact.py
