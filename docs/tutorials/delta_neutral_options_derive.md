# Delta-Neutral Options Strategy (Derive)

Use Derive testnet to select ETH options by delta and see how to price a short strangle when an option
has no two-sided quote. The [shared strategy tutorial](delta_neutral_options.md) explains the hedge and
includes a local test that simulates fills.

## Run the example

Run the Rust [Derive example](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/derive/examples/node_delta_neutral.rs)
from the repository root. Public testnet data requires no wallet or session key. The default node has no
execution client. Save the log to regenerate the charts.

```bash
cargo run -p nautilus-derive --example derive-delta-neutral --features examples 2>&1 | tee /tmp/derive_dn.log
```

The data client loads ETH instruments. The strategy subscribes to `ETH-PERP.DERIVE` quotes. With
`EXPIRY_FILTER = None`, the strategy uses the nearest unexpired ETH options. Wait for `Selected call`,
`Selected put`, and a `Greeks update` for each leg. Press Ctrl+C to stop.

## Read the strikes

This testnet run received slightly different underlying prices for the two legs. The strategy compares
each strike to the reference price in its own update. Your symbols and deltas will vary.

```text
Selected call: ETH-20261215-1400-C.DERIVE (strike=1400) delta=0.2756 underlying=1387.7
Selected put: ETH-20261215-1375-P.DERIVE (strike=1375) delta=-0.2872 underlying=1387.9
```

![Derive selected deltas against targets of plus and minus 0.20](assets/delta_neutral_options_derive/panel_d_strike_picker.png)

Selling one of each at those deltas would give `-0.2756 + 0.2872 = +0.0116 ETH`. This falls inside the
0.5 ETH hedge threshold. With no positions, the default run reports `portfolio_delta=0.0000`.

## Price the entry in USDC

Derive publishes Greeks and quotes on `ticker_slim`. When one side of the book is empty, the adapter
can still publish Greeks even though it has no two-sided quote. The strategy can therefore select
strikes before it sees a tradable ask.

For each sell limit, the strategy uses a positive ask if available. Otherwise it estimates a Black-Scholes
premium with the underlying price, strike, time to expiry, and zero rates. It prefers ask implied volatility
(IV) and falls back to mark IV. The strategy waits if it cannot price both legs above zero.

The runner sets `ENTRY_PREMIUM_OFFSET_TICKS` to one. With a 0.10 USDC tick, a 5.20 ask becomes a 5.30 limit.
A model price of 5.16 first rounds up to 5.20 and then becomes 5.30. The adapter receives a premium without
an IV parameter. Look for `Model premium` in the log to see the IV source and pricing inputs. A model
price gives no guarantee that a buyer will trade there. A small or negative offset can put the sell
limit at or below the best bid and cause an immediate fill.

## Try test orders

:::warning[Use a dedicated testnet subaccount]
Follow the [Derive setup guide](../integrations/derive.md) to configure USDC collateral, a session key,
and trading permissions. Provide `DERIVE_TESTNET_WALLET_ADDRESS`, `DERIVE_TESTNET_SESSION_PRIVATE_KEY`,
and `DERIVE_TESTNET_SUBACCOUNT_ID`. Keep `DERIVE_ENVIRONMENT` on `Testnet`.

Check `initial_margin` in `private/get_subaccount` or `net_initial_margin` in the adapter account snapshot.
Allow enough margin for both options, pending orders, and the perpetual hedge. A rejected hedge leaves the
exposure unchanged. If the delta still exceeds the threshold, the strategy can retry on the next Greeks
update or timer tick.

Follow the [test order steps](delta_neutral_options.md#enable-test-orders) before enabling execution.
Existing positions can trigger hedges, and stopping leaves positions open.
:::

To check account startup first, set `EXECUTE_ORDERS = true`, `ENTER_STRANGLE = false`, and
`HEDGE_ENABLED = false` on a flat testnet subaccount. Rerun the example and verify reconciliation and
Greeks updates. Stop the node and restore `HEDGE_ENABLED = true` before testing hedges.

The adapter uses the cached perpetual quote to calculate a worst acceptable price for each signed market
hedge. A missing quote can prevent a hedge. Review these runner settings before trading.

- `MARKET_ORDER_SLIPPAGE_BPS` allows 50 basis points of slippage. Tighter bounds can prevent a hedge
  from filling. Wider bounds allow worse fills.
- `MAX_FEE_PER_CONTRACT` caps fees at 1,000 USDC per contract.
- Setting `HEDGE_ENABLED` to `false` raises the threshold to `1e12`, effectively leaving option fills unhedged.

For a separate premium entry check on testnet, keep execution and hedging on, set `ENTER_STRANGLE = true`,
and rebuild. Run the example for 45 seconds, then press Ctrl+C. If you have GNU `timeout`, you can send
the interrupt automatically after building.

```bash
timeout --signal=INT 45 cargo run -p nautilus-derive --example derive-delta-neutral --features examples
```

Check the subaccount for open orders and positions after shutdown. The time limit only stops the node.

## Interpret the hedge

These charts use the observed strikes and the call's reference price. They simulate a position and exclude
fees and funding. The expiry payoff assumes a total credit of 1% of the reference price.

![ETH expiry profit and loss with a hypothetical premium](assets/delta_neutral_options_derive/panel_a_strangle_payoff.png)

With one day left, 60% IV, and zero rates, a fall in ETH increases the short put's positive delta.
When the combined delta exceeds +0.5 ETH, the strategy sells the perpetual.

![Short ETH call, put, and combined delta before hedging](assets/delta_neutral_options_derive/panel_b_delta_drift.png)

The simulation moves ETH up and down by 5%. Crosses mark the delta at each breach. Immediate hedge fills
bring the portfolio back to zero, and those positions count toward the next hedge.

![Simulated ETH delta with and without the perpetual hedge](assets/delta_neutral_options_derive/panel_c_hedge_threshold.png)

## Regenerate the charts

After `make sync`, use the saved log and a local Chrome installation for Plotly image export.
The script requires both selection lines. To reproduce the published charts offline, replace
`/tmp/derive_dn.log` with `docs/tutorials/delta_neutral_options_derive.md` in the command below.
The script reads the two captured lines from this page.

```bash
DN_LOG=/tmp/derive_dn.log uv run --project python --no-sync python docs/tutorials/assets/delta_neutral_options_derive/render_panels.py
```
