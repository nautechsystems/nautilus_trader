# Delta-Neutral Options Strategy (Bybit)

Use Bybit testnet to find two BTC options by delta and see how to price a sell order in implied volatility
(IV). The [options data tutorial](options_data_bybit.md) introduces the Greeks feed. The
[shared strategy tutorial](delta_neutral_options.md) shows how to reproduce a hedge locally.

## Run the example

Run the Rust [Bybit example](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/bybit/examples/node_delta_neutral.rs)
from the repository root. It uses public testnet data with no keys or execution client. Keep the log if
you want to regenerate the charts.

```bash
cargo run -p nautilus-bybit --example bybit-delta-neutral --features examples 2>&1 | tee /tmp/bybit_dn.log
```

The data client loads `Option` and `Linear` instruments. The strategy subscribes to quotes for
`BTCUSDT-LINEAR.BYBIT` and requests Black-Scholes Greeks for the nearest matching BTC expiry. Wait for the
selection and a `Greeks update` for each leg, then press Ctrl+C.

## Read the strikes

This testnet run selected a call above the underlying and a put below it. Your symbols and deltas will vary.

```text
Selected call: BTC-15DEC26-46250-C-USDT-OPTION.BYBIT (strike=46250) delta=0.1479 underlying=45609.90473436
Selected put: BTC-15DEC26-45000-P-USDT-OPTION.BYBIT (strike=45000) delta=-0.2473 underlying=45609.90473436
```

![Bybit selected deltas against targets of plus and minus 0.20](assets/delta_neutral_options_bybit/panel_d_strike_picker.png)

Selling one of each at those deltas would leave `-0.1479 + 0.2473 = +0.0994 BTC`. That falls inside the
0.5 BTC hedge threshold. The default run has no fills, so the logged `portfolio_delta` stays at zero.

## Price the entry in IV

Bybit prices the order from `order_iv` when present. The strategy subtracts `entry_iv_offset` from each leg's
mark IV. For a mark of 0.55, the default offset of zero sends `"0.55"`. An offset of 0.02 sends `"0.53"`.
Quoting below mark IV lowers the premium the seller asks for and can help the order fill sooner.

NautilusTrader also needs a valid premium for local limit order checks. The strategy takes a positive ask
when available. Otherwise it estimates the premium from the entry IV, underlying price, strike, and time to
expiry at zero rates. It rounds the sell price up to a valid tick. For example, a 55% IV and a 105 USDT ask
on a 5 USDT tick produce an order price of 105 and a separate `order_iv` of `"0.55"`.

## Try test orders

:::warning[Optional test orders]
Use a dedicated [Bybit testnet account](../integrations/bybit.md) with options and linear perpetual
permissions. Provide `BYBIT_TESTNET_API_KEY` and `BYBIT_TESTNET_API_SECRET`. Keep
`BYBIT_ENVIRONMENT` on `Testnet`. In demo mode the adapter sends `order_iv` through the HTTP create-order
endpoint for new orders and rejects amendments that specify `order_iv`.

Follow the [test order steps](delta_neutral_options.md#enable-test-orders) before enabling execution.
Existing positions can trigger hedges, and stopping leaves positions open.
:::

## Interpret the hedge

The next three charts illustrate a hypothetical short strangle at the observed strikes. They exclude
fees and funding. The first assumes a total credit of 1% of the call's reference price. A move far enough
past either strike consumes the premium and produces a loss.

![BTC expiry profit and loss with a hypothetical premium](assets/delta_neutral_options_bybit/panel_a_strangle_payoff.png)

With one day left, 60% IV, and zero rates, the short call dominates as BTC rises. Negative portfolio
delta calls for buying the perpetual when exposure exceeds the threshold.

![Short BTC call, put, and combined delta before hedging](assets/delta_neutral_options_bybit/panel_b_delta_drift.png)

The simulation moves BTC up and down by 5% and assumes immediate fills. Each cross marks the delta just
before a hedge. The next check includes all prior hedge fills.

![Simulated BTC delta with and without the perpetual hedge](assets/delta_neutral_options_bybit/panel_c_hedge_threshold.png)

## Regenerate the charts

After `make sync`, use the saved log and a local Chrome installation for Plotly image export.
The script requires both selection lines. To reproduce the published charts offline, replace
`/tmp/bybit_dn.log` with `docs/tutorials/delta_neutral_options_bybit.md` in the command below.
The script reads the two captured lines from this page.

```bash
DN_LOG=/tmp/bybit_dn.log uv run --project python --no-sync python docs/tutorials/assets/delta_neutral_options_bybit/render_panels.py
```
