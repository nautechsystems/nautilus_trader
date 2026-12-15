# Delta-Neutral Options Strategy

Delta measures how much an option price changes for a small move in the underlying. If a short call gains
exposure, how much of a perpetual should you buy to offset it? Run the same Rust strategy on
Bybit, Derive, OKX, or Deribit to see how NautilusTrader selects a pair of options. Then use a local test
to follow a hedge from the first fills to a neutral position.

A **short strangle** sells a call above the underlying price and a put below it, both with the same expiry.
The short call contributes negative delta and the short put contributes positive delta. A perpetual position
can offset the difference. As the underlying moves, the option deltas change and the hedge needs adjusting.

## Choose a venue

With the Rust toolchain installed, run **one** command from the repository root. The examples use public
market data without an account or keys. Execution and reconciliation are off. `Environment::Live` means
the node processes real-time events. The adapter's environment constant selects testnet or demo.

```bash
cargo run -p nautilus-bybit --example bybit-delta-neutral --features examples
cargo run -p nautilus-derive --example derive-delta-neutral --features examples
cargo run -p nautilus-okx --example okx-delta-neutral --features examples
bash scripts/strip-adapter-env.bash cargo run -p nautilus-deribit --example deribit-delta-neutral --features examples
```

The Deribit data client tries to authenticate if you have exported testnet credentials. The wrapper clears
adapter variables for that command so an expired key cannot interrupt the public feed.

| Venue                                     | Network | Hedge                        | Entry pricing      | Delta threshold |
| ----------------------------------------- | ------- | ---------------------------- | ------------------ | --------------- |
| [Bybit](delta_neutral_options_bybit.md)   | Testnet | `BTCUSDT-LINEAR.BYBIT`       | Implied volatility | 0.5 BTC         |
| [Derive](delta_neutral_options_derive.md) | Testnet | `ETH-PERP.DERIVE`            | Premium            | 0.5 ETH         |
| [OKX](../integrations/okx.md)             | Demo    | `BTC-USD-SWAP.OKX`           | Implied volatility | 0.005 BTC       |
| [Deribit](../integrations/deribit.md)     | Testnet | `BTC_USDC-PERPETUAL.DERIBIT` | Premium            | 0.5 BTC         |

1. Check `enter_strangle=false`, the hedge threshold, and the timer interval in the `Strangle` line.
1. Look for `Collecting Black-Scholes Greeks` and the number of options.
1. Check `Selected call` and `Selected put`. The call strike should exceed its logged underlying price
   and the put strike should fall below its own.
1. Wait for a `Greeks update` for **both** symbols. The option deltas move, but `portfolio_delta=0.0000`
   because you hold no positions.
1. Press Ctrl+C and wait for the node to exit.

Run the OKX example in its own node. If another actor uses the same data client and options, request
`greeks_convention = "BLACK_SCHOLES"` on the first subscription. The client shares subscriptions by
instrument, and the cache only keeps the latest update. Mixing conventions can leave the strategy
waiting for Black-Scholes Greeks when the last update uses price-adjusted delta.

## Follow the selection

The strategy finds the nearest unexpired series that matches the underlying, venue, hedge settlement currency,
and optional `expiry_filter`. The nearest series can expire later today. To target a later date, set the
filter to the expiry substring in a listed option symbol. On Deribit, the USDC perpetual selects USDC-settled
BTC options and excludes coin-settled options.

Every 10 seconds the strategy checks that both the venue timestamp and local receipt time of each
Black-Scholes update are at most 10 seconds old. For each side, it picks the out-of-the-money option closest
to the target among those with usable data. The targets are +0.20 for the call and -0.20 for the put.
An exact match depends on the strikes listed and the updates received.

If the log repeats `Waiting for OTM call and put Greeks`, check the expiry and the availability of Greeks
on both sides. If the expiry lapses before selection, the strategy looks for the next matching series.
If the put strike meets or exceeds the call strike, the strategy waits for another update. Once it selects
a pair, it keeps those strikes until you stop the node. At expiry it stops submitting new hedges.
Check any remaining perpetual position before restarting to select a new pair.

```mermaid
flowchart TD
    A[Subscribe to Greeks for the nearest expiry] --> B{Both sides available?}
    B -->|No| B1[Wait for the next selection check]
    B1 --> B
    B -->|Yes| C[Keep the selected pair and read cached positions]
    C --> D[Wait for new Greeks on both legs]
    D --> E[Check optional entry until submitted]
    E --> J[Compute net delta from filled positions]
    J --> F{Above threshold and able to hedge?}
    F -->|Yes| G[Submit one perpetual market order]
    G --> H[Update positions on fills]
    H --> I{Next event}
    F -->|No| I
    I -->|Timer| J
    I -->|Greeks| E
    I -->|Option quote| K[Check optional entry until submitted]
    K --> I
```

## Reproduce a hedge locally

Run the linear and inverse cases without a venue connection. The test injects fills, changes the call delta,
checks the resulting market order, and applies its fill. Both cases should pass.

```bash
cargo test -p nautilus-trading --features examples --lib test_strangle_fills_and_delta_hedge
```

Each option contributes its **signed filled quantity × contract multiplier × option delta**.
With a multiplier of 1 and one contract per leg, selling the call and put gives these exposures in BTC.

| Event                                | Short call | Short put | Perpetual | Net delta |
| ------------------------------------ | ---------- | --------- | --------- | --------- |
| Both legs fill                       | -0.20      | +0.20     | 0         | 0         |
| Call delta rises to +0.80            | -0.80      | +0.20     | 0         | -0.60     |
| Buy 0.60 BTC of the linear perpetual | -0.80      | +0.20     | +0.60     | 0         |

The inverse case uses an option multiplier of 0.01 BTC. The same move produces -0.006 BTC of exposure,
which exceeds the OKX example's 0.005 BTC threshold. At a swap midpoint of 100,000 USD, each 100 USD
contract contributes 0.001 BTC. The strategy buys **six contracts**. It reads multipliers from the cached
instruments and waits for a positive two-sided quote to size an inverse hedge.

- The strategy checks absolute net delta on each selected Greeks update and every 30 seconds. The timer
  uses the last known deltas.
- It submits a hedge only **above** the threshold and waits while its hedge order is pending or open.
- After a rejection or denial, it can retry on the next Greeks update or timer tick without a delay.
- It rounds to the nearest size increment and skips zero or below-minimum orders. Rounding and price
  changes can leave residual delta.

A short strangle has negative gamma, so a fast move near expiry can change delta sharply. Lowering
`rehedge_delta_threshold` triggers hedges on smaller moves. Shortening `rehedge_interval_secs` checks
exposure more often between updates. Both changes can increase trading costs, and a faster timer still
uses the last known deltas.

## Enable test orders

:::warning[Use a dedicated test account]
When the strategy selects the strikes, it reads all cached open positions on both options and the configured
perpetual. **An existing perpetual position alone can trigger a hedge**, even with entry disabled.
The strategy then tracks its own fills and fill corrections. If a restart selects different strikes,
the hedge calculation excludes the earlier options. With entry enabled, the strategy can sell a second
strangle while the first remains open. Check positions and orders before each run.
Switching to a production network puts real funds at risk.
:::

Open the venue's `node_delta_neutral.rs` under `crates/adapters/<venue>/examples/` and keep its test
network selected. Provide credentials for that network only. See the [Bybit](delta_neutral_options_bybit.md)
and [Derive](delta_neutral_options_derive.md) walkthroughs for their account requirements.

- The [OKX example](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/okx/examples/node_delta_neutral.rs)
  uses demo values for `OKX_API_KEY`, `OKX_API_SECRET`, and `OKX_API_PASSPHRASE`. It loads the `BTC-USD`
  instrument family, disables hyphens in client order IDs, and sends implied volatility (IV) via `px_vol`.
- The [Deribit example](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/deribit/examples/node_delta_neutral.rs)
  uses `DERIBIT_TESTNET_API_KEY` and `DERIBIT_TESTNET_API_SECRET`. It loads options and futures, including
  the perpetual. It prices each sell limit one tick above the ask or a model premium. The adapter sends
  `OPTION_AMOUNT_BTC` as the [option amount](../integrations/deribit.md#quantity-units). The default of
  `1` means **1 BTC per leg**. Omit `bash scripts/strip-adapter-env.bash` to pass the testnet credentials.

1. Set `EXECUTE_ORDERS = true` to enable reconciliation and hedging.
1. To sell a new strangle, also set `ENTER_STRANGLE = true`.
1. Rerun the command for your venue. With both selected option positions flat and no open or in-flight
   orders on either leg, the strategy waits until it can price both orders.
1. Check the venue for fills and rejections. **One leg can fill alone.** After submitting the two sell
   limits, the strategy does not resubmit rejected or canceled legs during that run.

On shutdown, the strategy requests cancellation of its outstanding orders and **leaves positions open**.
Manage exits and expiry separately. The short options have negative vega. Rising implied volatility can
increase their mark-to-market loss even when delta is near zero. Wide spreads on out-of-the-money
options can make entry and exit expensive. If prices gap, the perpetual hedge can fill well away from
the last quote. Funding and fees also affect returns. See [options and Greeks](../concepts/options.md) and the
[strategy configuration](https://github.com/nautechsystems/nautilus_trader/tree/develop/crates/trading/src/examples/strategies/delta_neutral_vol)
for details.
