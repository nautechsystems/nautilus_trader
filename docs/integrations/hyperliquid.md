# Hyperliquid

[Hyperliquid](https://hyperliquid.gitbook.io/hyperliquid-docs) is a decentralized perpetual futures
and spot exchange on Hyperliquid L1, a blockchain built for trading. Its HyperCore order book and
matching engine run fully on-chain. This adapter provides live market data and order execution.

## Overview

The Rust adapter exposes Python bindings and connects directly to Hyperliquid's REST and WebSocket
APIs, with no external client libraries:

- `HyperliquidHttpClient`: HTTP API connectivity, instrument loading and parsing, and reconciliation reports.
- `HyperliquidWebSocketClient`: WebSocket API connectivity for Rust callers.
- `HyperliquidDataClient`: Market data feed manager.
- `HyperliquidExecutionClient`: Account management and trade execution gateway.
- `HyperliquidDataClientFactory`: Factory for Hyperliquid data clients (used by the live node builder).
- `HyperliquidExecutionClientFactory`: Factory for Hyperliquid execution clients (used by the live node builder).

:::note
Configure a [live trading node](#live-node-configuration) to use these components together.
Direct client access is available for lower-level API calls.
:::

## Examples

:::warning[Execution testers can trade real funds]
Three testers select **mainnet** with `DRY_RUN` disabled.

- Rust `node_exec_tester.rs` and Python `exec_tester.py` can open an ETH perpetual position and
  place post-only orders. On shutdown, they try to close their positions, including any existing
  positions assigned to them during reconciliation. The Python example bypasses pre-trade risk checks.
- Rust `node_outcome_exec_tester.rs` places post-only buys and **keeps any tokens it bought** on shutdown.

All three try to cancel cached open orders for the instrument on shutdown. This can cancel
orders from other strategies.

:::

Check the settings in the [Python examples](https://github.com/nautechsystems/nautilus_trader/tree/develop/examples/live/hyperliquid/)
or [Rust examples](https://github.com/nautechsystems/nautilus_trader/tree/develop/crates/adapters/hyperliquid/examples/) before running them.

- **Data only.** Use Rust `node_data_tester.rs` or Python `data_tester.py`. Neither adds an execution client.
- **Testnet execution.** Select [testnet](#testnet-setup) on both clients. Check the instrument,
  quantity, [credentials](#api-credentials), and [URLs](#configuration) before submitting orders.
- **Dry run.** Enable `DRY_RUN` to skip the tester's order submissions, cancellations, and position closes.
  The execution client still connects and can [submit recovered bracket exits](#bracket-recovery-when-the-execution-client-connects)
  from the cache. If you configure [scheduled cancellation](#scheduled-cancellation), it also arms the deadline.

`DRY_RUN` applies only to `ExecTester`. The separate Rust examples `chained_modify_smoke.rs`
and `scheduled_cancel.rs` send orders or change the account's cancel deadline. Direct
[HTTP inventory operations](#advanced-workflows) also bypass the tester.

## Builder code attribution

Mainnet orders carry the NautilusTrader builder code at a **zero fee rate**. Attribution adds no
trading cost and helps us measure usage and prioritize maintenance. Users who attribute order flow
at scale may qualify for direct support through the [Institutional](https://nautilustrader.io/institutional/) tier.

You may opt out of attribution with `include_builder_attribution: false` in serialized config,
or `include_builder_attribution=False` in Python.

Orders omit the builder address in these cases:

- **Testnet**: Orders never include the builder. Testnet rejects unapproved builder addresses,
  and faucet-funded wallets typically have no approval.
- **Vault trading** (`vault_address` configured): Vaults cannot approve builder fees, so including
  the address would cause rejection.
- **Attribution disabled** (`include_builder_attribution=False`).

```python
from nautilus_trader.adapters.hyperliquid import HyperliquidExecutionClientConfig

config = HyperliquidExecutionClientConfig(
    include_builder_attribution=False,
)
```

### Builder fee approval

Orders require a one-time `ApproveBuilderFee` approval to carry the builder address:

- Without prior approval, orders are rejected with `Builder fee has not been approved`.
  Any prior approval, including 0%, satisfies the check.
- Approval requires the master wallet's private key, which agent (API) wallet setups do not give
  the adapter. Run the approval script once; execution-client startup does not run it.
- A 0% maximum permits attribution without charging builder fees. Raising it requires a new approval you sign.

Run the approval script once per wallet (reads `HYPERLIQUID_PK`, or `HYPERLIQUID_TESTNET_PK`
with `HYPERLIQUID_TESTNET=true`):

```bash
cargo run -p nautilus-hyperliquid --bin hyperliquid-builder-fee-approve
```

Or from Python:

```python
from nautilus_trader.adapters.hyperliquid import builder_fee_approve

builder_fee_approve()
```

### Revoking the approval

Revocation caps a previously approved builder fee at 0%, including approvals from versions that charged fees.
It keeps the approval record, so attribution continues unless you disable `include_builder_attribution`.

```bash
cargo run -p nautilus-hyperliquid --bin hyperliquid-builder-fee-revoke
```

Or from Python:

```python
from nautilus_trader.adapters.hyperliquid import builder_fee_revoke

builder_fee_revoke()
```

The approval and revocation scripts and Python functions accept `HYPERLIQUID_TESTNET=true` or `1`
for testnet, or `false` or `0` for mainnet (the default when unset). Boolean words are case-insensitive.
They reject other values, including empty strings, before signing a request.

The Rust scripts show an action summary and wait for Enter before signing. Abort with `Ctrl+C` if the
summary is wrong, or append `-- --yes` to `cargo run` to skip the prompt. Python calls do not prompt;
review the active environment variables before calling them.

## Testnet setup

Test strategies with mock funds on Hyperliquid testnet.

:::info
**Mainnet deposit required.** The testnet faucet only serves wallet addresses that have deposited on mainnet.
:::

### Getting testnet funds

Use the same wallet address for both environments:

1. Visit the [Hyperliquid mainnet portal](https://app.hyperliquid.xyz/) and make a deposit with your wallet.
2. Visit the [testnet faucet](https://app.hyperliquid-testnet.xyz/drip) using the same wallet.
3. Claim 1,000 mock USDC from the faucet.

:::note
**Email wallet users**: Email login generates different addresses for mainnet vs testnet.
To use the faucet, export your email wallet from mainnet, import it into MetaMask or Rabby,
then connect the extension to testnet.
:::

### Creating a testnet account

1. Visit the [Hyperliquid testnet portal](https://app.hyperliquid-testnet.xyz/).
2. Connect your wallet (MetaMask, WalletConnect, or email).
3. The testnet automatically creates an account for your wallet address.

### Setting environment variables

Follow the [agent wallet setup](#agent-wallets) on testnet. Load the testnet API wallet's signing key
into `HYPERLIQUID_TESTNET_PK` from your secret manager. For trading on the master account, clear the
vault setting and export the key and master account address.

```bash
unset HYPERLIQUID_TESTNET_VAULT
export HYPERLIQUID_TESTNET_PK
export HYPERLIQUID_ACCOUNT_ADDRESS="<testnet_master_wallet_public_address>"
```

For [vault trading](#vault-trading) through environment variables, use the vault address.

```bash
unset HYPERLIQUID_ACCOUNT_ADDRESS
export HYPERLIQUID_TESTNET_PK
export HYPERLIQUID_TESTNET_VAULT="<testnet_vault_address>"
```

The adapter loads testnet credentials when `environment=HyperliquidEnvironment.TESTNET`.

### Direct signing on testnet

With a dedicated testnet wallet, you can export its private key and use it as the signer.

**MetaMask**:

1. Click the three dots menu next to your account.
2. Select "Account details".
3. Click "Show private key".
4. Enter your password and copy the private key.

:::warning
An exported key also controls the wallet on mainnet if you use the same address there. Keep the key
private and store it in your secret manager.
:::

Load the key into `HYPERLIQUID_TESTNET_PK`, then run `export HYPERLIQUID_TESTNET_PK` before starting
the trading process.
Leave both account and vault address overrides unset to use the address derived from the key.

## Product support

| Product Type      | Data Feed | Trading | Readiness    | Notes                                           |
| ----------------- | --------- | ------- | ------------ | ----------------------------------------------- |
| Spot              | ✓         | ✓       | Stable       | Native spot markets.                            |
| Perpetual Futures | ✓         | ✓       | Stable       | USDC-settled linear perps (validator-operated). |
| HIP-3 Perpetuals  | ✓         | ✓       | Stable       | Builder-deployed perps with per-dex collateral. |
| HIP-4 Outcomes    | ✓         | ✓       | Experimental | Fully collateralized outcome side tokens.       |

Checkmarks identify implemented data and execution paths with automated test coverage.
Production readiness requires validation of the order types and account configuration your strategy uses.

HIP-4 live validation covers read-only testnet HTTP and WebSocket fills, winning and losing settlement
fills, and position reports. It does not cover a fresh order lifecycle or live synthetic settlement polling.
HIP-4 remains experimental. Keep [synthetic settlement polling disabled](#synthetic-settlement-polling).

All four product types load automatically at connect when their metadata is available.
No per-product opt-in is required.

### Execution product scope

`HyperliquidExecutionClientConfig.product_types` limits order submissions, modifications,
instrument-specific cancellations, queries, private execution reports, and reconciliation coverage
independently of instrument loading and market-data subscriptions. Omit `product_types` or pass
`None` in Python to keep execution enabled for all supported products (`PERP`, `SPOT`, and `OUTCOME`).
HIP-3 builder-deployed perpetuals are included in `PERP`. Set a non-empty list to restrict execution
to specific products, as in the Spot-only example below. Client construction rejects an empty list.

```python
from nautilus_trader.adapters.hyperliquid import (
    HyperliquidExecutionClientConfig,
    HyperliquidProductType,
)

config = HyperliquidExecutionClientConfig(
    product_types=[HyperliquidProductType.SPOT],
)
```

Spot and Outcome holdings share a venue endpoint but are filtered separately. Instruments outside
the configured scope are excluded from bulk position coverage; their absence from a scoped snapshot
is not evidence that their positions are flat. Startup and reconnect recovery use the same scope.
The scope is fixed when the client is created.

Order queries, private reports, startup recovery, and reconnect recovery use the configured scope,
including for previously tracked orders. A Spot-only client does not recover or reconcile Perp
orders or positions. Configure both `SPOT` and `PERP` to recover and reconcile both product families.
Account balances and scheduled cancellation remain account-wide: product scope does not isolate
collateral or change the venue's account-wide scheduled-cancel behavior.

Before narrowing `product_types`, resolve all outstanding orders that would fall outside the new
scope, or keep an execution client whose scope covers those orders and that remains responsible for
managing them. For example, before switching to Spot only, cancel any open Perp orders and confirm
their terminal status, or retain a client that covers Perp. Excluded orders can remain live at the
venue while the narrowed client rejects their cancellation requests and ignores their execution reports.

When reusing a cache with a narrower scope, set `reconciliation_instrument_ids` to match the
instruments this node manages. This setting only limits reconciliation checks. In periodic open-order
checks, orders absent from bulk reports retain their status when their cached owner excludes the
instrument. These orders use no missing-order retries or targeted query budget. Coverage for other
query paths is tracked in [issue #5569](https://github.com/nautechsystems/nautilus_trader/issues/5569).

Use a single execution client configured with all required products for an account. Complementary
Spot-only and Perp-only clients for the same account do not establish independent reconciliation
ownership; the manager can conservatively skip position reconciliation when their coverage differs.

### Builder dex scope (`perp_dexes`)

`HyperliquidExecutionClientConfig.perp_dexes` restricts perp execution coverage and unfiltered
reconciliation sweeps to the default perp dex plus the listed HIP-3 builder dexes:

- `None` (default): keeps all builder dexes in scope. Periodic checks query the builder dexes of
  cached instruments. [Startup reconciliation](#startup-mass-status) selects dexes from recent
  account activity and the venue's dex list.
- `[]`: restricts perp coverage and unfiltered reconciliation sweeps to the default dex only.
- `["xyz", ...]`: covers the default dex plus the named builder dexes. Match the case of the
  names in `perpDexs`. The client trims surrounding whitespace from configured names.

When the execution client connects at startup or after a full disconnect, it checks a non-empty
list against Hyperliquid's `perpDexs` response. This check also applies when `product_types`
excludes `PERP`. If the lookup fails or the response omits a configured name, the client stops
startup before arming scheduled cancellation or opening its WebSocket.

Excluded builder dexes are treated as outside the client's order-query and bulk position coverage
(`supports_order_status_query` and `provides_bulk_position_coverage` return `false`), so cached
orders and positions on excluded dexes are preserved across periodic checks and their absence from a
scoped sweep does not mark them closed. Before narrowing `perp_dexes`, resolve all outstanding
orders on builder dexes that will fall outside the new allowlist. Excluded orders can remain live at
the venue while the client rejects their order commands and ignores their execution reports,
including during startup and reconnect recovery.

:::note
Nautilus uses each dex's collateral token as the perp quote and settlement currency. Standard
perps settle in USDC. Hyperliquid's [contract specifications](https://hyperliquid.gitbook.io/hyperliquid-docs/trading/contract-specifications)
describe USDT oracle prices for most standard perps and USDC prices for markets such as HYPE and PURR.
Hyperliquid applies no USDT/USDC conversion to PnL.

Perp symbols keep the `USD` suffix regardless of the collateral or oracle currency.
See [HIP-3 builder-deployed perpetuals](#hip-3-builder-deployed-perpetuals) for per-dex collateral.
:::

## Symbology

Instrument symbols identify the product and, for HIP-3 perpetuals, the builder dex.

### Spot markets

Format: `{Base}-{Quote}-SPOT`

Examples:

- `PURR-USDC-SPOT` - PURR/USDC spot pair
- `HYPE-USDC-SPOT` - HYPE/USDC spot pair

To subscribe in your strategy:

```python
InstrumentId.from_str("PURR-USDC-SPOT.HYPERLIQUID")
```

Spot instruments loaded from `spotMeta` preserve venue metadata in `CurrencyPair.info`:

| Field         | Value                                           |
| ------------- | ----------------------------------------------- |
| `name`        | Raw venue pair label                            |
| `tokens`      | Base and quote indexes into `spotMeta.tokens`   |
| `index`       | Pair index before the `10000` spot asset offset |
| `isCanonical` | Venue canonical classification                  |

Read `info.get("isCanonical")` in Python or `Params.get_bool("isCanonical")` in Rust to inspect
the venue's canonical classification.

:::note
Spot instruments may include vault tokens (prefixed with `vntls:`). Hyperliquid does not list
these in `spotMeta`, so the HTTP client synthesizes a `{coin}-USDC-SPOT` instrument on first
sight to keep balances and fills resolvable. These synthetic instruments carry no venue metadata:
`info` is `None` in Rust and an empty dict in Python.
:::

### Perpetual futures

Format: `{Base}-USD-PERP`

Examples:

- `BTC-USD-PERP` - Bitcoin perpetual futures
- `ETH-USD-PERP` - Ethereum perpetual futures
- `SOL-USD-PERP` - Solana perpetual futures

To subscribe in your strategy:

```python
InstrumentId.from_str("BTC-USD-PERP.HYPERLIQUID")
InstrumentId.from_str("ETH-USD-PERP.HYPERLIQUID")
```

### HIP-3 perpetuals

Format: `{dex}:{Asset}-USD-PERP`

[HIP-3](https://hyperliquid.gitbook.io/hyperliquid-docs/hyperliquid-improvement-proposals-hips/hip-3-builder-deployed-perpetuals)
markets use a dex prefix separated by a colon. The dex name identifies which
builder-deployed perp dex the market belongs to.

Examples:

- `xyz:TSLA-USD-PERP` - Tesla perp on trade.xyz
- `xyz:GOLD-USD-PERP` - Gold perp on trade.xyz
- `flx:NVDA-USD-PERP` - Nvidia perp on Felix
- `vntl:SPACEX-USD-PERP` - SpaceX perp on Ventuals

To subscribe in your strategy:

```python
InstrumentId.from_str("xyz:TSLA-USD-PERP.HYPERLIQUID")
```

### HIP-4 outcome side tokens

Format: `{outcome_index}-{YES|NO}-OUTCOME.HYPERLIQUID`, where `outcome_index`
is the `outcome` field from `outcomeMeta` and `YES|NO` identifies the side.
The product suffix follows the same pattern as `-PERP` and `-SPOT`.

[HIP-4](https://hyperliquid.gitbook.io/hyperliquid-docs/hyperliquid-improvement-proposals-hips/hip-4-outcome-markets)
side tokens settle in the market's quote token. The Nautilus symbol uses the human-readable form above.
The wire `raw_symbol` uses the venue coin form
`#{encoding}` (where `encoding = 10 * outcome_index + side`, `side` is `0` for Yes / `1` for No), which is
what `l2Book` and `allMids` accept.

Examples (outcome 25):

- `25-YES-OUTCOME.HYPERLIQUID`: Yes side. Encoding `250`, wire coin `#250`,
  token name `+250`, action asset id `100_000_250`.
- `25-NO-OUTCOME.HYPERLIQUID`: No side. Encoding `251`, wire coin `#251`,
  token name `+251`, action asset id `100_000_251`.

To subscribe in your strategy:

```python
InstrumentId.from_str("25-YES-OUTCOME.HYPERLIQUID")
```

:::note
Settlement removes resolved outcomes from `outcomeMeta`; the next listing advances the index.
Reconciliation reconstructs settled instruments from their `#{encoding}` coin to resolve fills and
historical orders. These instruments lack the market name, description, expiry, and quote token supplied
by `outcomeMeta`. See [Settlement currency](#settlement-currency) for the currency fallback.
Inspect the live universe with:

```bash
curl -s -X POST https://api.hyperliquid.xyz/info \
    -H 'Content-Type: application/json' \
    -d '{"type":"outcomeMeta"}'
```

:::

See [HIP-4 outcome markets](#hip-4-outcome-markets) for the trading flow,
settlement, and current limitations.

## HIP-3 builder-deployed perpetuals

[HIP-3](https://hyperliquid.gitbook.io/hyperliquid-docs/hyperliquid-improvement-proposals-hips/hip-3-builder-deployed-perpetuals)
allows qualified deployers to launch permissionless perp dexes on Hyperliquid. These markets
include equities (TSLA, NVDA, AAPL), commodities (gold, crude oil), indices (S&P 500), and
pre-IPO tokens (SpaceX, OpenAI).

At `LiveNode` connect, the data client queries `allPerpMetas` for standard perpetuals and every HIP-3 dex.
Use [instrument filters](#instrument-loading) to choose which markets the node loads.
Strategies select markets by `instrument_id`.

Direct `HyperliquidHttpClient` calls exclude HIP-3 dexes unless you opt in:

```python
from nautilus_trader.adapters.hyperliquid import HyperliquidEnvironment
from nautilus_trader.adapters.hyperliquid import HyperliquidHttpClient

client = HyperliquidHttpClient.from_env(HyperliquidEnvironment.MAINNET)
instruments = await client.load_instrument_definitions(
    include_spot=True,
    include_perps=True,
    include_perps_hip3=True,
    include_outcomes=False,
)
```

### Open-order and position reconciliation

#### Startup mass status

When `PERP` is enabled, [`perp_dexes`](#builder-dex-scope-perp_dexes) selects which dexes
`LiveNode` reconciles at startup.

- When unset, startup covers the default perp dex and the builder dexes named by the wallet's
  recent orders or fills. If `historicalOrders` or `userFills` reaches 2,000 records, startup covers
  every dex in `perpDexs` to recover open orders and positions absent from that history.
- When set, startup reads the default perp dex and any named builder dexes through REST, including
  at the history cap. An empty list covers the default perp dex only.

When a capped perp sweep covers builder dexes with `perp_dexes` unset, a temporary WebSocket
reads each builder dex's open orders and one clearinghouse snapshot for all perp positions.
The client requests closure before returning the mass status and keeps the shared
[WebSocket reservations](#websocket-limits) through transport teardown. REST supplies default-dex
open orders and, for products in scope, spot and outcome orders and holdings. This sweep fails if
the WebSocket snapshots lack complete coverage or the client cannot report a perp position.

**Startup fails** if the client cannot decode an in-scope history row or meet both requirements below.

- The client must resolve the instrument and build a report for each **active order** in scope,
  regardless of lookback or history limits. This applies to REST and WebSocket snapshots and to
  active orders in `historicalOrders`. Only the latest working status for each order counts as
  active. A terminal status at the same time or later supersedes it.
- **Fill commissions** must be valid for trades that match active, historical, or cached orders,
  including canceled reduce-only orders. Venue settlement fills require valid commissions even
  without a matching order. If you set a lookback, this requirement applies only within that window.

The lookback limits fills. Active orders and positions remain in scope. The client adds a historical
order report only for a retained trade and only if the open-order snapshot omits that order.

The returned mass status records its coverage under the
[mass-status history contract](../concepts/execution/reconciliation.md#mass-status-history-contract).
With a configured lookback, `lookback_start` carries its lower bound. Without one, if either history
response reaches its record limit, the client uses the oldest raw fill timestamp or leaves the
window unbounded if no raw fills exist. Unusable rows alone do not add a time bound.

**Incomplete mass status** retains valid reports and sets `reports_complete` to `false` if either
condition applies.

- A history response reached its record limit and may be truncated.
- The client could not resolve or convert a decoded historical row or position. This includes
  commission errors on fills before the lookback.

Complete snapshots are authoritative within their declared window, even when empty. Without a
configured lookback, complete snapshots remain unbounded.

For a declared window, fills without an explicit position report update orders only. This prevents
truncated history from creating positions, but can leave a cached position open after an offline close
when flat positions are omitted from the reports. See
[bounded history safety](../concepts/execution/reconciliation.md#bounded-history-safety).

#### Single-order lookups

`QueryOrder` and `GenerateOrderStatusReport` look up one order in this sequence:

1. If the command carries a client order ID, search `frontendOpenOrders` for its CLOID. A match is
   the live order, including a replacement under a new venue order ID.
1. Look up the supplied or cached venue order ID, falling back to `orderStatus` when the order is
   no longer open.
1. Without a venue order ID, query `orderStatus` by CLOID. This finds an order that closed before
   its acceptance arrived, such as a filled IOC order.

- **Client order ID**: For a canceled, non-reduce-only order found by venue order ID, `QueryOrder`
  uses the original client order ID if the instrument, sole cached venue order ID, and CLOID match
  and the cached filled quantity covers the report. The report keeps a conflicting CLOID. If the
  venue omits the CLOID, `QueryOrder` uses the queried client order ID.
- **No match**: An empty open-order response alone does not establish absence. `unknownOid` means
  the status lookup found no order. `QueryOrder` emits no report; `GenerateOrderStatusReport`
  returns no report unless its CLOID search failed.
- **Errors**: `QueryOrder` logs lookup failures. `GenerateOrderStatusReport` returns status-lookup
  errors, and returns a failed CLOID search as an error when the status lookup finds no order, so
  reconciliation does not treat a failed lookup as an absent order.

#### Reduce-only fill quantity

Hyperliquid can report a reduce-only order as `filled` with nothing remaining once it closes a position
smaller than the order. During startup mass status or a single-order `orderStatus` lookup, the adapter
clamps such an order to its total fills. Thus, it closes `Filled` at a quantity smaller than the submitted
size. The clamp applies only when the `userFills` history is complete and under its 2,000-record limit.
Otherwise the adapter keeps the venue's quantity, and the order remains unresolved.

- **Streamed cancellations.** Hyperliquid can shrink a resting reduce-only order without a trade.
  The adapter applies the cancellation without treating the reduction as a pending fill. It also
  treats the size change as ambiguous when a perpetual order update omits the reduce-only flag and
  the adapter has no record of it, unless the venue reports `filled`. A trade received after
  cancellation can still update the order.
- **Single-order lookups.** `QueryOrder` and `GenerateOrderStatusReport` read `userFills` when a
  canceled reduce-only order reports a changed size or an original size of zero. An unchanged
  positive size needs no fill lookup. `QueryOrder` reports the cancellation and any matching trades.
  `GenerateOrderStatusReport` returns the status and the total of distinct matching trades, including
  cached trades. `LiveNode` requests the fill reports separately if that total exceeds the cached
  filled quantity. Each read costs 20 REST weight plus one per 20 returned fills. Capped or incomplete
  history can omit trades. If the initial fill request fails or takes more than two seconds, the
  adapter returns the cancellation with no recovered fills. An invalid required commission defers recovery.
  The commands also read fill history for [eligible ordinary filled orders](#order-fill-recovery).
- **Startup reconciliation.** Historical cancellations appear in mass status only when the retained
  window contains a trade for that order. For reported working and canceled reduce-only orders,
  reconciliation preserves cached fills when the history omits them.

#### Command and direct requests

Outside startup mass status, unfiltered `LiveNode` open-order and position report commands and direct
`HyperliquidHttpClient` requests query the default perp dex and each builder dex represented by the
cached perpetual instruments:

- A request filtered to a HIP-3 instrument derives the builder dex from the symbol's dex prefix and
  queries only that dex.
- A standard perpetual filter queries only the default dex.
- Spot and outcome position filters keep their existing spot-only routing.
- With [`perp_dexes`](#builder-dex-scope-perp_dexes) set, unfiltered requests query the default dex
  and the listed builder dexes instead.
- If a required request fails, the request returns an error instead of a partial snapshot. The same applies if
  a venue row cannot be decoded, resolved to an instrument, or converted into a report. Fill and
  historical-order report requests fail the same way.
- If a targeted HTTP order-status lookup matches an unusable venue row, it returns an error instead of
  reporting the order as missing. The `GenerateOrderStatusReport` command does the same when its `orderStatus`
  fallback finds no order.

#### Fill reconciliation

Order reconciliation does not infer executions from order status. Missing fills and dependent status
transitions wait for venue fills. If fill history is unavailable or incomplete, the order can stay open
locally after the venue closes it.

For orders the adapter does not track (external orders, quote-denominated orders, and most orders
reloaded after a restart), reconciliation discards a cancellation report that shows fills that have
yet to arrive. A partially filled IOC order can therefore stay `PartiallyFilled` until another
cancellation report arrives. Open-order checks, `QueryOrder`, and startup reconciliation can supply
that report. Open-order checks are off by default. To enable them, set
`LiveExecutionEngineConfig.open_check_interval_secs`.

### Differences from standard perpetuals

HIP-3 markets trade on the same HyperCore matching engine and use the same order API.
The key differences are:

- **Higher fees**: each dex sets its own deployer fee scale, which multiplies the base perp fee
  by `scale + 1` below `1` and by `scale * 2` at or above it, with the deployer taking up to half.
  Check a dex's live rate rather than assuming the standard perp schedule.
- **Margin modes** vary by market. A deployer can enable cross margin for eligible assets.
  Check the [margin settings](#perpetual-margin-controls) before trading.
- **Per-dex collateral**: Each HIP-3 dex declares its settlement token through
  its `collateralToken` entry in `allPerpMetas`. Nautilus resolves that token
  through `spotMeta` as the quote and settlement currency, while the symbol
  keeps the `USD` suffix. If a non-USDC collateral token cannot resolve from `spotMeta`,
  instrument loading returns an error rather than falling back to USDC.
- **Deployer-managed oracles**: The deployer operates the oracle feed, not validators.
- **Growth mode**: Dexes whose markets are disjoint from validator-operated perps can opt into
  growth mode, which Hyperliquid documents as at least a 90% cut to all-in fees.

Protocol references:

- [HIP-3 proposal](https://hyperliquid.gitbook.io/hyperliquid-docs/hyperliquid-improvement-proposals-hips/hip-3-builder-deployed-perpetuals)
- [HIP-3 deployer actions](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/hip-3-deployer-actions)
- [Asset IDs](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/asset-ids)
- [Fees](https://hyperliquid.gitbook.io/hyperliquid-docs/trading/fees)

### Wildcard character sanitization

HIP-3 venue names can contain `*` or `?`, such as `dex:STREAMABCD****-USD-PERP`.
These characters mean zero-or-more and one-character matches in Nautilus message bus patterns,
so leaving them in topic strings would corrupt subscription routing.

The adapter replaces both with `x` in `InstrumentId.symbol`. Subscribe to the sanitized symbol:

```python
InstrumentId.from_str("dex:STREAMABCDxxxx-USD-PERP.HYPERLIQUID")
```

Only the symbol used in Nautilus topics, caches, logs, and config changes. `raw_symbol` retains the venue name
for HTTP and WebSocket calls, and orders use numeric asset indexes, so venue round-trips are unaffected.
Symbols without `*` or `?` stay unchanged.

The substitution is lossy: two distinct venue names such as `dex:FOO*` and
`dex:FOO?` would normalize onto the same Nautilus symbol. Such collisions use
the first-write-wins behavior described in [Instrument loading](#instrument-loading).

## HIP-4 outcome markets

[HIP-4](https://hyperliquid.gitbook.io/hyperliquid-docs/hyperliquid-improvement-proposals-hips/hip-4-outcome-markets)
markets are fully collateralized. Each Yes token pays `settleFraction` quote tokens at resolution,
and each No token pays `1 - settleFraction`. The fraction can be anywhere in `[0, 1]`.
[Binary outcomes](https://hyperliquid.gitbook.io/hyperliquid-docs/trading/contract-specifications#recurring-outcomes)
pay `1` for the winning side and `0` for the losing side.

If `outcomeMeta` is unavailable, including when the endpoint is missing or renamed, the adapter
skips HIP-4 instruments without failing perp or spot loading.

HIP-4 support is experimental. See [Product support](#product-support) for validation limits
before running the examples below.

### Loading outcome instruments

`LiveNode` loads outcome instruments automatically when `outcomeMeta` is available; no configuration is needed.

For direct `HyperliquidHttpClient` usage, opt in through `load_instrument_definitions`:

```python
from nautilus_trader.adapters.hyperliquid import HyperliquidEnvironment
from nautilus_trader.adapters.hyperliquid import HyperliquidHttpClient

client = HyperliquidHttpClient.from_env(HyperliquidEnvironment.MAINNET)
instruments = await client.load_instrument_definitions(
    include_spot=True,
    include_perps=True,
    include_perps_hip3=False,
    include_outcomes=True,
)
```

Each outcome produces two `BinaryOption` instruments, one per side, named
`{outcome_index}-{YES|NO}-OUTCOME.HYPERLIQUID`. Prices tick in `0.00001` steps and sizes use whole tokens.
The adapter parses `expiration_ns` from `expiry:YYYYMMDD-HHMM` (UTC) in the venue description.
Standalone binaries supply their own expiry; named and fallback outcomes inherit their parent question's expiry.

Read venue metadata from `BinaryOption.info` with `info["key"]` in Python or `Params.get_str(...)` in Rust.
Derived identifiers are always present; description fields appear only when supplied by the venue.

| Field              | Source                         | Notes                                             |
| ------------------ | ------------------------------ | ------------------------------------------------- |
| `outcome_index`    | derived                        | `outcome` from `outcomeMeta`                      |
| `outcome_side`     | derived                        | `0` = Yes, `1` = No                               |
| `side_name`        | `outcomeMeta` `sideSpecs`      | venue side label, `"Yes"` / `"No"` when absent    |
| `encoding`         | derived                        | `10 * outcome_index + side`                       |
| `asset_id`         | derived                        | `100_000_000 + encoding`                          |
| `market_name`      | `outcomeMeta.outcomes[*].name` | venue market label                                |
| `class`            | description                    | `priceBinary` or `priceBucket`                    |
| `underlying`       | description                    | underlying asset code                             |
| `expiry`           | description                    | `YYYYMMDD-HHMM` UTC                               |
| `target_price`     | description                    | binary settlement threshold                       |
| `period`           | description                    | recurrence period (e.g. `1d`, `3m`)               |
| `price_thresholds` | description                    | comma-separated thresholds (bucket markets)       |
| `named_index`      | named-outcome description      | position in parent `named_outcomes` array         |
| `is_fallback`      | fallback-outcome description   | `true` for the `other` outcome of a question      |
| `question`         | parent question                | question id                                       |
| `question_name`    | parent question                | question label                                    |
| `question_*`       | parent question description    | every parsed question field, `question_` prefixed |

Description keys are lowered from venue camelCase to snake_case (`targetPrice` -> `target_price`,
`priceThresholds` -> `price_thresholds`). Values are kept as strings to preserve wire fidelity. Numeric
identifiers (`outcome_index`, `outcome_side`, `encoding`, `asset_id`, `question`, `named_index`) are stored as
JSON numbers.

### Settlement currency

Each outcome's `quoteToken` in `outcomeMeta` sets `BinaryOption.currency`, `quote_currency`, and
settlement currency.
Zero-fee fills with a side token as `feeToken` use the instrument's quote currency for commission.
USDH is explicitly registered at 8-decimal precision rather than relying on currency auto-registration.

Missing `quoteToken` defaults to USDC, matching mainnet and testnet outcomes observed in October 2026.
Settled outcomes removed from metadata retain their currency in the in-memory instrument cache.
After a restart, they default to USDC unless the instrument is supplied to that cache again.
The asset encoding contains no quote token, so another historical currency cannot be recovered
without a cached instrument.

Reconstructed instruments also enter the cache with USDC and retain that currency until a
supplied instrument replaces them, even if later metadata specifies another quote token.

USDH spot balances merge with the perp clearinghouse view, so `AccountState`
carries USDH alongside USDC and any other non-zero spot holdings.

### Trading flow

Trade outcome side tokens with ordinary `SubmitOrder` commands. The execution client sends the standard
`Order` action to the `#{encoding}` order book, where `encoding = 10 * outcome_index + outcome_side`.
No HIP-4-specific call is needed.

Settlement is venue-driven. See [Settlement dispatch](#settlement-dispatch).

#### Advanced workflows

Use the `userOutcome` actions on `HyperliquidHttpClient` (Rust and Python) to manage side-token inventory off-book.

:::warning[These calls change mainnet balances]
The example passes `None` to [`mergeOutcome`](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/exchange-endpoint#merge-outcome)
and [`mergeQuestion`](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/exchange-endpoint#merge-question).
Both merge the maximum available amount and can consume tokens you already held.
Check the market IDs and balances before each call. A later failure does not undo earlier actions.
:::

```python
from decimal import Decimal
from nautilus_trader.adapters.hyperliquid import HyperliquidEnvironment
from nautilus_trader.adapters.hyperliquid import HyperliquidHttpClient

client = HyperliquidHttpClient.from_env(HyperliquidEnvironment.MAINNET)

# Mint matched Yes + No side tokens from the outcome's quote token
await client.submit_split_outcome(50, Decimal("1.0"))

# Burn a matched Yes + No pair back to quote tokens (amount=None merges the max)
await client.submit_merge_outcome(50, None)

# Multi-outcome priceBucket operations
await client.submit_merge_question(9, None)
await client.submit_negate_outcome(9, 52, Decimal("1.0"))
```

| Action                  | Use case                                                                             |
| ----------------------- | ------------------------------------------------------------------------------------ |
| `submit_split_outcome`  | Mint paired Yes + No tokens from quote (initial market making, dual-side hedges)     |
| `submit_merge_outcome`  | Burn a matched Yes + No pair back to quote without crossing the spread               |
| `submit_merge_question` | Redeem equal amounts of Yes tokens from all outcomes of a question for quote         |
| `submit_negate_outcome` | Convert No shares of one outcome into Yes shares of every other in the same question |

Use ordinary `SubmitOrder` commands for directional trades; these actions create or destroy inventory off-book.

### Order constraints

Outcome side tokens behave like spot tokens (no margin, no funding, no liquidation). The execution client
rejects features that do not apply:

- `reduce_only` orders.
- Trigger order types (`StopMarket`, `StopLimit`, `MarketIfTouched`,
  `LimitIfTouched`, trailing stops).

`Limit` and `Market` orders support the same [time in force](#time-in-force) values as other products,
including post-only `Limit` orders. The adapter sets no minimum notional on `BinaryOption`.
Confirm the venue minimum for the outcome you trade. For example, if the minimum is 10 quote
tokens, choose a whole-token quantity such that `order_qty * limit_price >= 10`.

### Settlement dispatch

At expiry, Hyperliquid closes each side-token balance and emits one `Settlement` fill per side held.
This applies to both standalone `priceBinary` outcomes and multi-outcome `priceBucket` questions.

The adapter receives fills through HTTP user-fills polling and WebSocket updates. It preserves the
venue price and commission. A settlement must cover the full position in whole tokens at a price
representable with five decimal places. The engine accepts a `SELL` settlement `FillReport` with a
price in `[0, 1]`. Fractional settlement remains unverified on the live venue.

- In **Rust**, `FillReport.is_settlement` is `true`. `ExecutionMassStatus.position_settlements()`
  lists these reports separately from order fills.
- In **Python**, use `to_dict()` on each object. The fill report includes `is_settlement` only when
  true, and mass status includes `position_settlements` only when nonempty.

#### How positions close

The engine settles **YES and NO separately**. For each side token, it checks that the settlement
quantity matches the account's net position, then closes each long and short position at the venue price.

- Each position realizes PnL from its own cost basis.
- The engine splits the commission in proportion to each position's absolute quantity.

If the account has **no open positions and no recorded settlement** for the side token, the engine
accepts the report without closing anything, even if the expired instrument is missing from the cache.

#### When positions stay open

- **Invalid fill.** The adapter rejects a fill if its size differs from the prior balance or if
  the instrument's precision cannot represent the price or size exactly.
- **Inconsistent cache.** For open or previously settled positions, startup reconciliation fails
  if the instrument is missing, quantities disagree, a position has a later update, or a recorded
  close conflicts with the settlement. At runtime, the engine logs a warning and leaves positions open.
- **Fully offsetting positions** can leave the account with no venue balance at expiry. If Hyperliquid
  sends no settlement fill, the engine has no payout price and leaves those positions open.
- **Flat or missing balance.** At or after expiry, or when expiry is unknown, a complete snapshot
  can show a zero balance or omit the token. The periodic position check
  (`LiveExecutionEngineConfig.position_check_interval_secs`) leaves positions open for fill recovery.

#### Redelivery and recovery

The engine applies each close once, even if it receives the same settlement again. While the cache
retains a settled position for the account and side token, late fills update orders only.

Keep settled positions in the cache until recovery finishes and late fills can no longer arrive.
Purging the last settled position removes this protection. A late fill can then reopen exposure.

[Cache replay](../concepts/event_sourcing.md#cache-replay) restores closes and commissions from the
event store. If the cache holds only some closes, replay or reconciliation closes the rest only
when the net quantity, trade ID, settlement time, price, and allocated fees match the report.

**Upgrading with existing positions.** Earlier versions could book a settlement as an ordinary
order fill. If that left positions open, check each position and its realized PnL against the venue
history. Startup reconciliation stops on a quantity mismatch and cannot repair the earlier booking.

#### Synthetic settlement polling

The Rust-only `outcome_settlement_poll_secs` option enables synthetic settlement polling for
multi-outcome questions. It is disabled by default.

:::warning

Keep synthetic polling disabled and consume venue settlement fills. The inference assumes that a non-empty
`settledNamedOutcomes` list identifies winning outcomes within `namedOutcomes` and that all other
named outcomes and the fallback have lost. Testnet metadata observed in October 2026 instead
lists removed outcomes in `settledNamedOutcomes` while other named outcomes remain listed.
Under that shape, polling can emit closing fills for positions in markets that are still trading.

:::

The engine processes synthetic fills as ordinary fills (`is_settlement` is `false`). They have no
`client_order_id` and carry zero commission in the cached instrument's quote currency. If the
instrument is missing, the adapter uses the metadata quote token, with USDC as the fallback.

### Position reconciliation

HIP-4 side tokens arrive on `spotClearinghouseState` with `coin` set to the
`+E` token form and no `token` field. The adapter:

- Treats `SpotBalance.token` as optional during deserialization.
- Resolves `+E` / `#E` coins to their `BinaryOption` instrument when
  generating `PositionStatusReport`s.
- Skips the perp clearinghouse fetch when the position-status filter is an
  outcome instrument (outcomes never appear in `assetPositions`).

### Multi-outcome (priceBucket) markets

The top-level `outcomeMeta.questions` array defines each multi-outcome market with a fallback and named outcomes.
Each named outcome's description refers to its parent with `index:N`; each side token is an independent
`BinaryOption`. Use `HyperliquidHttpClient.submit_merge_question` to close a question's basket and
`submit_negate_outcome` for cross-outcome rotation.

## Instrument loading

By default, the data client loads spot markets, standard perpetuals, every HIP-3 dex, and HIP-4 side
tokens. Set `HyperliquidDataClientConfig.instrument_provider` to scope the instruments available to the node.
Hyperliquid reads only `InstrumentProviderConfig.filters`. To select individual markets, use `symbols`.

```python
from nautilus_trader.adapters.hyperliquid import HyperliquidDataClientConfig
from nautilus_trader.config import InstrumentProviderConfig

config = HyperliquidDataClientConfig(
    instrument_provider=InstrumentProviderConfig(
        filters={"market_types": ["perp", "perp_hip3"], "quotes": "USDC"},
    ),
)
```

| Filter         | Values                                                                                              |
| -------------- | --------------------------------------------------------------------------------------------------- |
| `market_types` | `perp` (standard), `perp_hip3`, `spot`, or `outcome` (HIP-4).                                       |
| `kinds`        | Alias for `market_types`, used when `market_types` is omitted or empty.                             |
| `bases`        | Base currency codes such as `BTC` or `xyz:TSLA` for HIP-3. HIP-4 side tokens have no base currency. |
| `quotes`       | Quote currency codes such as `USDC` or `USDH`. Use the dex collateral currency for perps.           |
| `symbols`      | Nautilus symbols such as `BTC-USD-PERP` or `xyz:TSLA-USD-PERP`, without the venue suffix.           |

Each filter accepts a string or a list of strings and matches case-insensitively. An instrument must match
one value in every active filter. Omitted filters and empty lists impose no restriction. A configuration
that matches no instruments leaves the instrument cache empty.

In Python, use a list for multiple values. A `None`, `set`, or `frozenset` value inside `filters` becomes
a string and can leave the instrument cache empty. Omit an inactive filter key or pass an empty list. For example,
use `{"kinds": "spot"}` to load spot markets.

Bootstrap, periodic refresh, and instrument requests apply the filters after fetching venue metadata.
Requests with both `start` and `end` unset also publish new or changed matching definitions. A request
for an excluded instrument returns a failed completion.

When refreshed metadata stops matching, the client stops publishing the instrument's definition and status
and removes it from the all-dex context feed. Existing WebSocket subscriptions retain their parsing context
and replay when the socket reconnects. A filter exclusion does not signal a venue removal.

Include instruments with open orders or positions covered by startup reconciliation. An unresolved
report can prevent startup. See [instrument availability](../concepts/execution/reconciliation.md#instrument-availability).

The loader includes canonical and non-canonical pairs from `spotMeta.universe`. A spot balance identified
by its base token resolves to the canonical pair when available, then to the pair with the lowest venue
index. Later definitions with a colliding Nautilus symbol are dropped with a warning and cannot be traded.

Each data connection owns one refresh task. It refetches the universe `update_instruments_interval_mins`
minutes after connect and after each completed pass. Disconnect, reset, and stop cancel it, including an
in-progress fetch. Reconnect loads the universe again and starts a new task.

Each refresh:

- Publishes new or materially changed matching definitions.
- Passes those updates to the execution client for its asset indexes and precision mappings.

Set `update_instruments_interval_mins=0` to disable periodic refresh for the data client. Data requests
and reconnects still fetch metadata.

The execution client fills its instrument caches at bootstrap and refreshes definitions for
its configured products every minute, independently of the data filters. Account activity before a
new market is discovered can leave execution reports incomplete until the next refresh.

Submitting for a symbol the execution client has never loaded is denied with
`INSTRUMENT_NOT_FOUND`.

Failures degrade per product rather than aborting the load:

- Missing spot or perp metadata is logged as a warning and that product is skipped.
- An absent `outcomeMeta` payload is skipped at debug level.
- A perp dex whose non-USDC collateral token cannot be resolved through `spotMeta` is the one hard
  failure, because guessing the settlement currency would misprice the market.

To fetch a narrower set outside a `LiveNode`, call `load_instrument_definitions` on
`HyperliquidHttpClient` directly with the product flags you want:

```python
from nautilus_trader.adapters.hyperliquid import HyperliquidEnvironment
from nautilus_trader.adapters.hyperliquid import HyperliquidHttpClient

client = HyperliquidHttpClient.from_env(HyperliquidEnvironment.MAINNET)
instruments = await client.load_instrument_definitions(
    include_spot=False,
    include_perps=True,
    include_perps_hip3=False,
    include_outcomes=False,
)
```

### Instrument status

Hyperliquid has no market status stream, so the adapter derives `InstrumentStatus` from the instrument
refresh, which polls at the interval set by `update_instruments_interval_mins`.

- Active markets are `TRADING` and delisted markets are `CLOSE`.
- A market removed from the venue becomes `NOT_AVAILABLE_FOR_TRADING`. A failed metadata fetch does not
  count as a removal.
- Subscribing emits the current status immediately.

## Data subscriptions

The **Snapshot** column covers one-time requests to the data client.

| Data type         | Sub. | Snapshot | Hist. | Nautilus type                 | Notes                                            |
| ----------------- | ---- | -------- | ----- | ----------------------------- | ------------------------------------------------ |
| Order book deltas | ✓    | -        | -     | `OrderBookDeltas`             | L2 MBP updates from the configured feed.         |
| Order book depth  | ✓    | -        | -     | `OrderBookDepth`              | Up to 10 price levels per side.                  |
| Order book (REST) | -    | ✓        | -     | `OrderBook`                   | `l2Book`. Periodic snapshots use the cache.      |
| Quote ticks       | ✓    | -        | -     | `QuoteTick`                   | Two-sided `bbo` updates on blocks with a change. |
| Trade ticks       | ✓    | -        | ✓     | `TradeTick`                   | WebSocket `trades` and REST `recentTrades`.      |
| Public trades     | ✓    | -        | ✓     | `HyperliquidPublicTrade`      | Opt-in custom data with counterparties and hash. |
| Bars              | ✓    | -        | ✓     | `Bar`                         | Supported intervals below.                       |
| Mark prices       | ✓    | -        | -     | `MarkPriceUpdate`             | Spot and perpetuals.                             |
| Index prices      | ✓    | -        | -     | `IndexPriceUpdate`            | Perpetual oracle prices.                         |
| Funding rates     | ✓    | -        | ✓     | `FundingRateUpdate`           | Perpetuals only.                                 |
| Open interest     | ✓    | -        | -     | `HyperliquidOpenInterest`     | Custom data for perpetuals.                      |
| Instrument status | ✓    | -        | -     | `InstrumentStatus`            | Cached status, then changes on refresh.          |
| All mids          | ✓    | -        | -     | `HyperliquidAllMids`          | Custom data from `allMids`.                      |
| All dex contexts  | ✓    | -        | -     | `HyperliquidAllDexsAssetCtxs` | Custom data from `allDexsAssetCtxs`.             |
| TWAP history      | ✓    | -        | -     | `HyperliquidTwapHistory`      | Opt-in custom data from `userTwapHistory`.       |
| TWAP slice fills  | ✓    | -        | -     | `HyperliquidTwapSliceFill`    | Opt-in custom data from `userTwapSliceFills`.    |

The [WebSocket `activeAssetCtx` subscription][hyperliquid-websocket-subscriptions] supplies `markPx` for spot,
standard perpetuals, and HIP-3 perpetuals. Only perpetual contexts supply `oraclePx`, `funding`, and
`openInterest`. The adapter publishes the first value for each subscribed field and subsequent changes.
These messages carry no venue timestamp, so the adapter sets both `ts_event` and `ts_init` to its local processing time.

Live quotes, trades, and default `l2Book` updates use venue time for `ts_event` and local processing time
for `ts_init`. Live external bars use the candle open for `ts_event` and local publication time for `ts_init`.

### Order book snapshots

For a **one-time snapshot**, `request_book_snapshot` returns a request ID. On success, your strategy receives
an L2 market-by-price (`L2_MBP`) `OrderBook` in `on_book`. The adapter fetches up to 20 levels per side from
[REST `l2Book`](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/info-endpoint#l2-book-snapshot).
It applies `depth` locally, so `depth=5` keeps up to five bids and five asks. Each applied level uses venue time.
The response uses the adapter clock for `ts_init`.

For **periodic snapshots**, `subscribe_book_at_interval` delivers the data engine's cached `OrderBook` to
`on_book`. Live deltas update the cache. Before the first delta arrives, you can receive a book from an
earlier REST request. The configured [book feed](#order-books) and [precision controls](#order-book-precision-controls)
apply only to live subscriptions.

### Historical requests

The adapter does not support historical quotes or order books. Trade, bar, and funding rate requests
apply inclusive time bounds before the row limit.
The adapter rejects a supplied bound outside the range of unsigned 64-bit UNIX nanoseconds before
querying Hyperliquid. When a funding rate request supplies both bounds, `start` must precede `end`.

With a positive `limit`, the client selects up to that many matching rows. It returns trades and funding
rates in ascending time order and preserves the venue's response order for bars.

| Request       | With `start`      | Without `start` | Time used for bounds |
| ------------- | ----------------- | --------------- | -------------------- |
| Trades        | Newest matches.   | Newest matches. | Trade time.          |
| Bars          | First matches.    | First matches.  | Exact close.         |
| Funding rates | Earliest matches. | Newest matches. | Funding time.        |

For historical trades and funding rates, `ts_event` and `ts_init` both use the venue time.
For completed historical bars, `ts_event` labels the open and `ts_init` is the exact close, one millisecond
after Hyperliquid's inclusive candle end. The response itself uses the adapter clock for `ts_init`.

### Historical bar requests

The client makes one [`candleSnapshot`](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/info-endpoint#candle-snapshot)
request and excludes unfinished bars. Hyperliquid retains the latest 5,000 candles per interval.
Without `start`, the client looks back 1,000 intervals from `end` or the current time, regardless of `limit`.
It counts each month as 30 days for this calculation and stops at the UNIX epoch.

### Historical funding rate requests

For [`fundingHistory`](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/info-endpoint/perpetuals#retrieve-historical-funding-rates),
the data client pages forward in batches of up to 500 rows. It uses the current time if `end` is absent
or in the future. The strategy method `request_funding_rates` rejects a future `start` or `end` before
the request reaches the data client. In Python, `limit=0` has the same effect as omitting `limit`.

- **With `start`**, the client requests the full range unless it reaches `limit` first.
- **Without `start`**, it looks back `limit + 1` hours from the effective end time and keeps the newest
  `limit` rows. If you omit `limit` too, it looks back 169 hours and keeps up to 168 rows.

### Historical trade requests

The data client fetches one bounded, newest-first `recentTrades` snapshot for `RequestTrades` and for
`RequestCustomData` with `HyperliquidPublicTrade`. Neither request can page back to older trades.

- Both requests require the exact instrument ID in the data client's loaded instrument set.
- If a request bound precedes the oldest trade in a nonempty snapshot, the client logs a warning
  and returns the available subset, which can be empty.
- **HTTP 200 with `[]`** completes either request successfully with an empty batch.
- **HTTP 422** completes either accepted request with `DataEvent::RequestFailed`.

Live trades remain available through WebSocket `trades`.

### Direct HTTP history

For `HyperliquidHttpClient.request_bars` and `request_public_trades`, cache the exact instrument with
`cache_instrument`. For spot markets, use the complete pair ID, such as `HYPE-USDC-SPOT.HYPERLIQUID`.
An unresolved ID fails before the history request. On a cache miss for an exact
[HIP-4 outcome side-token ID](#hip-4-outcome-side-tokens), the client reconstructs the instrument
with USDC as the quote currency.

The standalone `HyperliquidHttpClient` returns an empty collection from `request_public_trades` on
HTTP 422 in Rust and Python. Awaiting `HyperliquidHttpClient.request_trades` in Python raises `ValueError`
because that method does not support historical market trades.

The Rust method `HyperliquidHttpClient::request_funding_rates` returns an error if any page fails.

### Order book precision controls

To aggregate price levels on the venue, pass `n_sig_figs` and `mantissa` in `params` on
`subscribe_book_deltas` or `subscribe_book_depth`. The adapter sends them as `nSigFigs` and
`mantissa` for `l2Book`, or as `s` and `m` for [compact `l2`](#compact-web-book-feed).

Set `n_sig_figs` to `2`, `3`, `4`, or `5`. `mantissa` accepts `1`, `2`, or `5` and requires
`n_sig_figs=5`. Omit both parameters for full price precision.

```python
from nautilus_trader.model import BookType

self.subscribe_book_deltas(
    instrument_id=instrument_id,
    book_type=BookType.L2_MBP,
    params={"n_sig_figs": 5, "mantissa": 2},
)
```

With either feed, book deltas and depth snapshots for the same instrument share one venue stream.

- The first subscription opens the stream and sets its precision options.
- Requesting different options while the stream is active logs a warning and keeps the active options.
- The stream closes when the last of the two uses unsubscribes.
- Per-book recovery, targeted resubscriptions, and reconnects use the stream's original precision options.

### Hyperliquid specific data

The adapter exposes these custom data types:

- `HyperliquidAllMids` from the WebSocket `allMids` feed. Each update carries
  the mid prices for loaded instruments on the selected feed.
- `HyperliquidAllDexsAssetCtxs` from the WebSocket `allDexsAssetCtxs` feed.
  Each update carries normalized per-instrument asset-context entries across
  the default perp dex and HIP-3 builder dexes.
- `HyperliquidOpenInterest` from the shared `activeAssetCtx` feed used by
  mark prices, index prices, and funding rates.
- `HyperliquidPublicTrade` from `trades` and `recentTrades`. Each event is
  self-contained and includes the buyer, seller, and venue hash.
- `HyperliquidTwapHistory` from the WebSocket `userTwapHistory` feed. Each
  event is one history/lifecycle row for a user address.
- `HyperliquidTwapSliceFill` from the WebSocket `userTwapSliceFills` feed.
  Each event is one TWAP child-slice fill.

Hyperliquid deprecates `allMids` in favor of `fastAssetCtxs` and `allDexsAssetCtxs` in favor of `pac`.
`HyperliquidAllMids` and `HyperliquidAllDexsAssetCtxs` use the deprecated feeds. The replacements are
unavailable through the adapter. See the [Hyperliquid WebSocket subscriptions][hyperliquid-websocket-subscriptions].

[hyperliquid-websocket-subscriptions]: https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/websocket/subscriptions#subscription-messages

#### All mids

| Field      | Type                        | Description                                                                |
| ---------- | --------------------------- | -------------------------------------------------------------------------- |
| `mids`     | `dict[InstrumentId, Price]` | Canonical Nautilus instrument ID to mid price mapping.                     |
| `ts_event` | `int`                       | UNIX timestamp in nanoseconds when the update occurred. Mirrors `ts_init`. |
| `ts_init`  | `int`                       | UNIX timestamp in nanoseconds when the object was built.                   |

- **Default feed** uses a `DataType` with no or empty metadata and covers the default perp dex, spot, and outcomes.
- **Builder feed** uses `metadata["dex"]`, as the only metadata key, with a HIP-3 builder dex identifier from `perpDexs`.

You can subscribe to the default feed and multiple builder feeds on the same client.
Each update goes to the `DataType` for its feed.

```python
from nautilus_trader.adapters.hyperliquid import HYPERLIQUID_CLIENT_ID
from nautilus_trader.adapters.hyperliquid import HyperliquidAllMids
from nautilus_trader.model import DataType

self.subscribe_data(
    data_type=DataType(HyperliquidAllMids.__name__),
    client_id=HYPERLIQUID_CLIENT_ID,
)
self.subscribe_data(
    data_type=DataType(HyperliquidAllMids.__name__, metadata={"dex": "xyz"}),
    client_id=HYPERLIQUID_CLIENT_ID,
)
```

Pass the same `DataType` to `unsubscribe_data`.

The data client refuses a `HyperliquidAllMids` data type that fits neither the default feed nor a builder feed:

- `metadata["dex"]` is empty, has surrounding whitespace, or is not a string.
- The metadata has any other key, or the data type has an `identifier`.

A refused subscription logs an error. Subscribing to or unsubscribing from a refused data type sends
nothing to the venue and leaves active feeds unchanged.

When using the standalone Rust WebSocket client, load the relevant instruments with
`cache_instruments`. For the default feed, use `subscribe_all_mids()` and `unsubscribe_all_mids()`.
For a builder dex, use `subscribe_all_mids_with_dex(Some("xyz"))` and
`unsubscribe_all_mids_with_dex(Some("xyz"))`.

#### Open interest

`HyperliquidOpenInterest` carries a perpetual instrument's latest open interest.
Set its canonical Nautilus ID in `metadata["instrument_id"]`:

| Field           | Type           | Description                                                                |
| --------------- | -------------- | -------------------------------------------------------------------------- |
| `instrument_id` | `InstrumentId` | Canonical Nautilus instrument ID.                                          |
| `open_interest` | `Decimal`      | Open interest parsed for direct arithmetic use.                            |
| `ts_event`      | `int`          | UNIX timestamp in nanoseconds when the update occurred. Mirrors `ts_init`. |
| `ts_init`       | `int`          | UNIX timestamp in nanoseconds when the object was built.                   |

```python
from nautilus_trader.adapters.hyperliquid import HYPERLIQUID_CLIENT_ID
from nautilus_trader.adapters.hyperliquid import HyperliquidOpenInterest
from nautilus_trader.model import DataType

self.subscribe_data(
    data_type=DataType(
        HyperliquidOpenInterest.__name__,
        metadata={"instrument_id": str(self.instrument_id)},
    ),
    client_id=HYPERLIQUID_CLIENT_ID,
)
```

Open interest shares the coin's existing `activeAssetCtx` subscription with mark prices, index prices,
and funding rates; it opens no additional venue subscription.

#### Public trades

`HyperliquidPublicTrade` is an opt-in alternative to generic `TradeTick` for
public order-flow research. It has `instrument_id`, `price`, `size`,
`aggressor_side`, `trade_id`, `buyer`, `seller`, `hash`, `ts_event`, and
`ts_init`. Subscribe with the same canonical instrument metadata:

```python
from nautilus_trader.adapters.hyperliquid import HYPERLIQUID_CLIENT_ID
from nautilus_trader.adapters.hyperliquid import HyperliquidPublicTrade
from nautilus_trader.model import DataType

self.subscribe_data(
    data_type=DataType(
        HyperliquidPublicTrade.__name__,
        metadata={"instrument_id": str(self.instrument_id)},
    ),
    client_id=HYPERLIQUID_CLIENT_ID,
)
```

Public trades share one venue `trades` subscription with `TradeTick` when both are requested.
Both use the venue's `tid` as `trade_id`, which can recur across blocks. To identify a trade, use
`(ts_event, instrument_id, trade_id)`.

The WebSocket client suppresses replays of `HyperliquidPublicTrade` while the venue key
`(time, coin, tid)` remains in its 10,000-entry cache. `TradeTick` bypasses this cache, so a replay
can produce another tick.

Each `HyperliquidPublicTrade` serializes independently to Arrow, so catalog recording and queries need
no join to recover the buyer and seller. See [historical trade requests](#historical-trade-requests)
for snapshot coverage and completion behavior.

#### TWAP history and fills

Opt in to `HyperliquidTwapHistory` and `HyperliquidTwapSliceFill` with the target wallet address in
`metadata["user"]`; it need not be the trading account. `subscribe_all_user_channels` does not include these feeds.

`HyperliquidTwapHistory` fields:

| Field                | Type                    | Description                                                   |
| -------------------- | ----------------------- | ------------------------------------------------------------- |
| `user`               | `str`                   | User address from the subscription envelope.                  |
| `twap_id`            | `int \| None`           | Venue `twapId` when present on the history row.               |
| `coin`               | `str`                   | Raw Hyperliquid coin symbol.                                  |
| `instrument_id`      | `InstrumentId \| None`  | Resolved Nautilus instrument ID when the coin is known.       |
| `side`               | `OrderSide`             | TWAP order side.                                              |
| `size`               | `Decimal`               | Total TWAP size.                                              |
| `executed_size`      | `Decimal`               | Executed size so far.                                         |
| `executed_notional`  | `Decimal`               | Executed notional so far.                                     |
| `minutes`            | `int`                   | TWAP duration in minutes.                                     |
| `reduce_only`        | `bool`                  | Whether the TWAP is reduce-only.                              |
| `randomize`          | `bool`                  | Whether slice timing is randomized.                           |
| `status`             | `HyperliquidTwapStatus` | Venue status (`activated`/`terminated`/`finished`/`error`/…). |
| `status_description` | `str`                   | Venue status description (often set when status is `error`).  |
| `state_timestamp`    | `int`                   | `state.timestamp` as UNIX nanoseconds.                        |
| `is_snapshot`        | `bool`                  | Whether this row belongs to a venue snapshot batch.           |
| `ts_event`           | `int`                   | History row time (`history.time`) as UNIX nanoseconds.        |
| `ts_init`            | `int`                   | UNIX timestamp in nanoseconds when the object was built.      |

`HyperliquidTwapSliceFill` fields:

| Field           | Type                   | Description                                              |
| --------------- | ---------------------- | -------------------------------------------------------- |
| `user`          | `str`                  | User address from the subscription envelope.             |
| `twap_id`       | `int`                  | Venue TWAP order identifier.                             |
| `coin`          | `str`                  | Raw Hyperliquid coin symbol.                             |
| `instrument_id` | `InstrumentId \| None` | Resolved Nautilus instrument ID when the coin is known.  |
| `price`         | `Decimal`              | Fill price.                                              |
| `size`          | `Decimal`              | Fill size.                                               |
| `side`          | `OrderSide`            | Fill side.                                               |
| `hash`          | `str`                  | L1 transaction hash.                                     |
| `oid`           | `int`                  | Venue order id for the slice.                            |
| `tid`           | `int`                  | Venue trade id.                                          |
| `crossed`       | `bool`                 | Whether the fill crossed the spread (taker).             |
| `fee`           | `Decimal`              | Fee amount (negative means rebate).                      |
| `fee_token`     | `str`                  | Token the fee was paid in.                               |
| `dir`           | `str`                  | Venue frontend direction string.                         |
| `closed_pnl`    | `Decimal`              | Closed PnL for the fill.                                 |
| `is_snapshot`   | `bool`                 | Whether this fill belongs to a venue snapshot batch.     |
| `ts_event`      | `int`                  | Fill time as UNIX nanoseconds.                           |
| `ts_init`       | `int`                  | UNIX timestamp in nanoseconds when the object was built. |

```python
from nautilus_trader.adapters.hyperliquid import HYPERLIQUID_CLIENT_ID
from nautilus_trader.adapters.hyperliquid import HyperliquidTwapHistory
from nautilus_trader.adapters.hyperliquid import HyperliquidTwapSliceFill
from nautilus_trader.model import DataType

self.subscribe_data(
    data_type=DataType(
        HyperliquidTwapHistory.__name__,
        metadata={"user": "0x..."},
    ),
    client_id=HYPERLIQUID_CLIENT_ID,
)
self.subscribe_data(
    data_type=DataType(
        HyperliquidTwapSliceFill.__name__,
        metadata={"user": "0x..."},
    ),
    client_id=HYPERLIQUID_CLIENT_ID,
)
```

The adapter emits each history row or slice fill separately. Every row in a snapshot has
`is_snapshot=True`. The adapter sends no batch boundary and emits nothing for an empty snapshot.
Do not clear local state on each flagged row. That would discard earlier rows in the same snapshot.

#### Custom data callbacks

In a Python `LiveNode` strategy, `on_data` receives `CustomData`. Read its `.data` payload and check the type:

```python
from decimal import Decimal

from nautilus_trader.adapters.hyperliquid import HyperliquidOpenInterest
from nautilus_trader.model import CustomData


def on_data(self, data: CustomData) -> None:
    payload = data.data
    if isinstance(payload, HyperliquidOpenInterest):
        if payload.open_interest > Decimal("1000"):
            self.log.info(f"OI {payload.instrument_id} -> {payload.open_interest}")
```

#### All dex asset contexts

`HyperliquidAllDexsAssetCtxs` aggregates contexts for loaded perpetuals on one topic. Subscribe once and
filter its normalized entries by instrument ID. The table describes the Rust types:

| Field             | Type                              | Description                                                                |
| ----------------- | --------------------------------- | -------------------------------------------------------------------------- |
| `dex`             | `str`                             | Perp dex identifier from Hyperliquid `perpDexs`. `""` is the default dex.  |
| `instrument_id`   | `InstrumentId`                    | Canonical Nautilus instrument ID for the entry.                            |
| `mark_price`      | `Price`                           | Current mark price.                                                        |
| `oracle_price`    | `Price`                           | Current oracle / index reference price.                                    |
| `prev_day_price`  | `Price`                           | Previous day reference price from the venue payload.                       |
| `mid_price`       | `Price \| None`                   | Mid price when present in the venue payload.                               |
| `impact_prices`   | `HyperliquidImpactPrices \| None` | Best bid / ask impact prices when present.                                 |
| `funding_rate`    | `Decimal`                         | Funding rate parsed for direct arithmetic use.                             |
| `open_interest`   | `Decimal`                         | Open interest parsed for direct arithmetic use.                            |
| `premium`         | `Decimal \| None`                 | Premium when present in the venue payload.                                 |
| `day_ntl_volume`  | `Decimal`                         | 24h notional volume.                                                       |
| `day_base_volume` | `Decimal`                         | 24h base volume.                                                           |
| `ts_event`        | `int`                             | UNIX timestamp in nanoseconds when the update occurred. Mirrors `ts_init`. |
| `ts_init`         | `int`                             | UNIX timestamp in nanoseconds when the object was built.                   |

In Python, `entries` is a list of dictionaries with these representations:

- Prices, decimals, and instrument IDs are strings; convert before use, for example
  `Decimal(entry["open_interest"])`.
- `impact_prices` is a dictionary with `bid` and `ask` strings.
- Missing optional fields are `None`.

`ts_event` and `ts_init` are integers on the aggregate itself.

The adapter normalizes the venue's `ctxs: [[dex, ctxs[]], ...]` payload into these entries before delivery
to strategies. This live-only, JSON-backed aggregate is not written to a Parquet catalog.

The ordered dex universe comes from `meta` / `allPerpMetas`, with builder identifiers from `perpDexs`.
`""` identifies the default perp dex; non-empty values such as `xyz`, `flx`, and `vntl` are venue-defined.

The feed has no per-entry coin name, so the adapter maps entries positionally using cached instruments.
It rebuilds the mapping at connect, every instrument refresh, and every instrument request. Later-listed perps
appear after that rebuild. Without `allPerpMetas`, only the default dex is rebuilt; existing builder mappings
remain. A dex context-count mismatch logs a warning until the next rebuild. Positional alignment preserves
correct mapping for appended listings.

```python
from decimal import Decimal

from nautilus_trader.adapters.hyperliquid import HYPERLIQUID_CLIENT_ID
from nautilus_trader.adapters.hyperliquid import HyperliquidAllDexsAssetCtxs
from nautilus_trader.model import CustomData
from nautilus_trader.model import DataType

self.subscribe_data(
    data_type=DataType(HyperliquidAllDexsAssetCtxs.__name__),
    client_id=HYPERLIQUID_CLIENT_ID,
)


def on_data(self, data: CustomData) -> None:
    payload = data.data
    if isinstance(payload, HyperliquidAllDexsAssetCtxs):
        for entry in payload.entries:
            if entry["dex"] == "xyz":
                open_interest = Decimal(entry["open_interest"])
                self.log.info(f"{entry['instrument_id']} OI={open_interest}")
```

### Supported bar intervals

Hyperliquid builds venue candles from trades. Live subscriptions and historical requests for
`EXTERNAL` bars require `LAST`. The adapter rejects other price types before sending a candle
subscription or history request. For live bars built from quotes, use `INTERNAL` aggregation.

| Resolution | Hyperliquid candle |
| ---------- | ------------------ |
| 1-MINUTE   | `1m`               |
| 3-MINUTE   | `3m`               |
| 5-MINUTE   | `5m`               |
| 15-MINUTE  | `15m`              |
| 30-MINUTE  | `30m`              |
| 1-HOUR     | `1h`               |
| 2-HOUR     | `2h`               |
| 4-HOUR     | `4h`               |
| 8-HOUR     | `8h`               |
| 12-HOUR    | `12h`              |
| 1-DAY      | `1d`               |
| 3-DAY      | `3d`               |
| 1-WEEK     | `1w`               |
| 1-MONTH    | `1M`               |

### Bar publication

The adapter publishes each live external bar once, when it processes a newer interval's candle or
handles a deadline two seconds after the interval closes. Hyperliquid marks no candle as final, so
the grace period allows late updates to arrive. At expiry, the adapter processes the WebSocket
messages already queued before publishing. It discards revisions after publication. Intervals without
a venue candle produce no bar.

## Orders capability

The execution client uses the same order mappings for standard and HIP-3 perpetuals.
For HIP-4, see [outcome order constraints](#order-constraints).

### Order types

The spot column excludes triggers. Testnet rejected reduce-only bracket exits on spot.
Standalone spot triggers on testnet and all spot triggers on mainnet remain unverified.

| Order Type          | Perpetuals | Spot | Notes                                               |
| ------------------- | ---------- | ---- | --------------------------------------------------- |
| `MARKET`            | ✓          | ✓    | IOC limit with configurable slippage from best BBO. |
| `LIMIT`             | ✓          | ✓    |                                                     |
| `STOP_MARKET`       | ✓          | -    | Stop loss orders.                                   |
| `STOP_LIMIT`        | ✓          | -    | Stop loss with limit execution.                     |
| `MARKET_IF_TOUCHED` | ✓          | -    | Take profit at market.                              |
| `LIMIT_IF_TOUCHED`  | ✓          | -    | Take profit with limit execution.                   |

The [exchange request](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/exchange-endpoint#place-an-order)
carries `triggerPx`, `isMarket`, and `tpsl`. The adapter sets `tpsl` to `sl` for stops and `tp`
for if-touched orders. It does not submit [trailing stops](https://hyperliquid.gitbook.io/hyperliquid-docs/trading/order-types).

Perpetual triggers use the [mark price](https://hyperliquid.gitbook.io/hyperliquid-docs/trading/robust-price-indices).
The request carries no trigger price source, so setting `trigger_type` cannot select a different
venue price feed. Standalone triggers keep their `reduce_only` flag. Once accepted, standalone
perpetual triggers wait at the venue for the trigger condition, with or without that flag.
Bracket exits require `reduce_only`.

:::warning[Spot trigger orders]
Do not rely on a spot bracket to protect a fill. The adapter can send the requests, and the
entry can fill before the venue rejects the exits.
:::

### Bracket orders

The adapter treats an order list as a bracket when its first order is an `OTO` entry that is not
reduce-only and every other order is a reduce-only `OCO` or `OUO` child of that entry. It submits
the entry alone and holds the TP/SL children locally until the entry's first fill.

- **Before the first fill**: The children stay `INITIALIZED` and have no venue order, so venue
  open orders and status reports do not include them.
- **First entry fill**: The adapter submits the children in one batch. If the entry's terminal
  order update confirms a fill, the adapter submits the children when the entry closes, even if
  the fill report arrives later.
- **Entry closed without a fill**: A canceled, rejected, or expired entry emits `OrderCanceled`
  for each held child.
- **Cancel of a held child**: The adapter emits `OrderCanceled` without a venue request.
- **In-flight checks**: A live node tracks each held child as an unacknowledged submission. When
  its retries run out, it logs a `Submission recovery exhausted` warning and leaves the child unchanged.

#### Bracket recovery when the execution client connects

When the cache contains an order list and all its orders, the adapter restores the held children on
connect. It looks up each held child by CLOID. If unsent children remain and the cache holds no fill
for the entry, it looks up the entry too. If a lookup fails, the connection fails.

- **Child unknown to the venue**: The adapter submits eligible children once the entry has a fill,
  including a fill that happened while the adapter was disconnected. If a child has another
  [unsupported time in force](#time-in-force), an unsupported
  [execution instruction](#execution-instructions), or no positive
  [derived limit price](#market-order-pricing), the adapter emits `OrderDenied` without sending it.
  If you cancel the child first, or the bracket no longer needs it, the adapter emits `OrderCanceled`
  instead.

  If the entry filled before the node started, the node processes the denial before the strategy runs.
  Check cached exit statuses for `DENIED` in `on_start`, since the strategy won't receive
  `on_order_denied` for these orders. A denied stop loss leaves the position without that protection.
- **Child already at the venue**: The child becomes `SUBMITTED` and is not sent again.
  [Startup reconciliation](#startup-mass-status) resolves it if it is open or has a fill. A child
  that closed without a fill can stay `SUBMITTED`.
- **Child no longer needed**: The adapter emits `OrderCanceled` for each unsent child when:
  - a sibling closed at the venue, with or without a fill;
  - the entry closed without a fill; or
  - the entry closed and the cache shows that its position has since closed. The cache can miss a
    close made outside the strategy, such as a manual close at the venue.
- **Entry still open after its position closed**: The adapter submits the children at once. The venue
  can reject or cancel them while there is no position, which leaves later entry fills without exits.
- **Child quantity**: The adapter submits a child for its full quantity, even when a sibling at the
  venue partially filled while the adapter was disconnected. The child is reduce-only, but it can
  close part of a position that other orders opened in the same instrument.
- The **child price** for an unsent `STOP_MARKET` or `MARKET_IF_TOUCHED` order the bracket still needs
  follows these rules.
  - An explicit **`protection_price`** on a `STOP_MARKET` order takes precedence. The client skips
    slippage pricing and logs no slippage warning.
  - On **reconnect**, the same execution client matches the held child by parent ID, child ID, and
    initialization ID. It reuses the child's slippage, including any `market_order_slippage_bps`
    override from `SubmitOrderList`. The derived limit price stays the same if the trigger price and
    price precision are unchanged.
  - With **no matching held order**, as after a process restart with only cached orders, the client
    uses configured slippage and logs a warning with the child ID and slippage in basis points.

The adapter does not restore:

- **Emulated or algorithm-routed lists**: A list where any order has an emulation trigger, or whose
  entry uses an execution algorithm.
- **Quote-denominated lists without a cached quote**: A list with a
  [quote-denominated](#quote-denominated-quantities) order needs a cached quote, which is usually
  absent after a process restart. The adapter logs a `Cannot restore staged bracket` warning and
  neither sends nor cancels the held children.
- **Held `FOK` market and trigger-market children**: A child that already reached the venue can
  appear as an external order under its CLOID.
- **Lists with a `LIMIT` order that the adapter cannot convert**: For example, a `LIMIT` take profit
  without `post_only` that has `GTD`. The adapter logs the same `Cannot restore staged bracket` warning
  and neither sends nor cancels the held children.

### Denied order lists

If a member of an order list fails the adapter's checks, the other members' outcome depends on whether
the list contains linked orders:

- **Linked orders**: If any member has a contingency type, a parent order, or linked order IDs, as in a
  bracket or an exit pair, the adapter denies the whole list and sends nothing. Members that fail keep
  their own denial reason, and the others receive `ORDER_LIST_DENIED`.
- **Independent orders**: The adapter denies only the members that fail and sends the others.

### Market-order pricing

Market orders use IOC limits priced from the best ask for buys or best bid for sells, plus a slippage buffer.
Set `market_order_slippage_bps` on `HyperliquidExecutionClientConfig` (default 50 bps), or override it in the
`params` of `SubmitOrder`, `SubmitOrderList`, or `ModifyOrder`. Prices are rounded to venue constraints before
submission.

The execution client emits `OrderDenied` with `VALIDATION_FAILED`, or `OrderModifyDenied` for a modification,
and does not send the order when:

- **The override is invalid**: It must be an integer in `[0, 4294967295]`, whatever the order type.
- **The derived limit price is not positive**: Sells priced from slippage need a buffer below
  10,000 bps, from the override or the configuration. A smaller buffer also fails if a low price
  rounds down to zero. The adapter sets no lower maximum for buys.

For `MARKET_IF_TOUCHED` orders and `STOP_MARKET` orders without a `protection_price`, the adapter derives
the limit price from the trigger price with the same buffer. It applies the
[significant-figure rule](#price-normalization), then rounds up to the decimal limit for buys and down for
sells. With price normalization enabled, the prices sent to the venue satisfy `limit_px >= trigger_px`
for buys and `limit_px <= trigger_px` for sells.

:::info
**Market orders require cached quote data.** Without a cached quote the adapter emits
`OrderDenied` rather than guessing a price. Subscribe to quotes for any instrument you intend
to trade with market orders.
:::

### Quote-denominated quantities

Hyperliquid requires base size (`s`) for every order. With `quote_quantity=True` on the order factory, the
adapter converts to base size at submission using the cached best ask for buys or best bid for sells,
then rounds to the instrument's size increment.

- The venue executes that base size, so filled notional can differ slightly from the requested quote amount.
- Venue fills arrive in base units while the order's local quantity stays quote-denominated,
  so these orders reconcile from venue status reports instead of local quantity comparison.
- Modifying a quote-denominated order produces `OrderModifyDenied`, because the venue modify replaces
  a base size that cannot be reconciled against a quote target. Cancel and resubmit with a
  new amount instead.
- The raw HTTP and WebSocket client methods (`submit_order`, `modify_order`) take explicit
  base sizes, and the OrderAny-based raw submits (`submit_orders`,
  `submit_order_from_order_any`) reject quote-denominated orders.

:::info
**Conversion requires a cached quote.** Without a cached quote, or when the rounded base size
is zero, the adapter emits `OrderDenied` rather than guessing a size. Subscribe to quotes for
any instrument you intend to trade with quote-denominated quantities.
:::

### Price normalization

:::warning
**Price normalization is enabled by default.** Hyperliquid limits fractional prices to five
significant figures and a per-asset decimal cap (`6 - szDecimals` for perps and
`8 - szDecimals` for spot). Integer prices are valid at any magnitude. For example, around
$2,600 the tick is $0.10 even when the instrument has `price_precision=2`. At $123,456 the
next higher tick is $123,457. Nautilus spot and perpetual instruments expose this grid through
the `SIGNIFICANT_FIGURES_5` tick scheme. See Hyperliquid's
[tick and lot size rules](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/tick-and-lot-size).

The adapter rounds explicit limit and trigger prices to the significant-figure limit and then
applies the instrument's decimal cap. It preserves integer prices such as $123,456. Direct HTTP
and WebSocket submit reports use the explicit limit and trigger prices sent to Hyperliquid.

Set `normalize_prices=False` in `HyperliquidExecutionClientConfig` to control formatting yourself.

If you disable normalization, you can apply the same rounding in your strategy:

```python
from decimal import ROUND_FLOOR, ROUND_HALF_EVEN, Decimal


def normalize_price(price: Decimal, price_precision: int) -> Decimal:
    shift = max(0, 4 - price.adjusted())
    significant_step = Decimal(1).scaleb(-shift)
    decimal_step = Decimal(1).scaleb(-price_precision)
    rounded = price.quantize(significant_step, rounding=ROUND_HALF_EVEN)
    return rounded.quantize(decimal_step, rounding=ROUND_FLOOR)
```

With normalization disabled, the adapter locally denies limit and trigger prices exceeding the instrument's
decimal limit. This avoids signature failure: the venue canonicalizes prices before verifying signatures,
so excess precision produces a misleading "user or API wallet does not exist" error instead of a validation error.

:::

### Time in force

| Time in force | Perpetuals | Spot | Notes                |
| ------------- | ---------- | ---- | -------------------- |
| `GTC`         | ✓          | ✓    | Good Till Canceled.  |
| `IOC`         | ✓          | ✓    | Immediate or Cancel. |
| `FOK`         | -          | -    | *Not supported*.     |
| `GTD`         | -          | -    | *Not supported*.     |

The client accepts the following combinations for each [supported order type](#order-types).

| Order type                         | `GTC` | `IOC` | Venue request                                 |
| ---------------------------------- | ----- | ----- | --------------------------------------------- |
| `MARKET`                           | ✓     | ✓     | IOC limit.                                    |
| `LIMIT`                            | ✓     | ✓     | Limit with the same time in force.            |
| `LIMIT` with `post_only`           | ✓     | -     | ALO limit.                                    |
| `STOP_MARKET`, `MARKET_IF_TOUCHED` | ✓     | ✓     | Market trigger without a time-in-force field. |
| `STOP_LIMIT`, `LIMIT_IF_TOUCHED`   | ✓     | -     | Limit trigger without a time-in-force field.  |

After a limit trigger fires, the unfilled quantity can rest on the book.

All other combinations, including any order with `FOK`, `GTD`, `DAY`, `AT_THE_OPEN`, or `AT_THE_CLOSE`,
are unsupported because the venue request cannot carry them:

- **Execution client submission**: Emits `OrderDenied` with `UNSUPPORTED_TIME_IN_FORCE` and does not send
  the order. For order lists, see [Denied order lists](#denied-order-lists).
- **Execution client modification**: Does not check the time in force, so an order that is already working
  with such a value can still be modified. The replacement does not carry that value either.
- **Direct HTTP and WebSocket submission or replacement**: Returns an error before posting.

Venue `orderStatus` and `historicalOrders` payloads can report `FrontendMarket`
or `LiquidationMarket` instead of `IOC`. The adapter maps both to `IOC` and does
not submit those labels.

:::note
When an IOC order cannot match any resting liquidity, Hyperliquid reports
`iocCancelRejected` with `Order could not immediately match against any resting orders`.
The adapter preserves this venue rejection as `OrderRejected`. It does not synthesize an
`OrderAccepted` followed by `OrderCanceled`. A partially filled IOC still keeps its fills and
cancels only the unfilled remainder.

For tracked orders, a terminal rejection after a partial fill closes the unfilled remainder
with `OrderCanceled`. If a cancellation or rejection reports fills that have not arrived, the
adapter waits five seconds for those fills before closing the order. It processes WebSocket
updates already queued at the deadline before closing the order. The wait extends while the
WebSocket is disconnected and while reconnect recovery replays missed fills.
If the follow-up order history request fails, the adapter still tries to recover fills for
orders waiting to close. The timeout can close the order if recovery returns an error.
Unique fills received after closure still reconcile with their venue quantities and commissions.
:::

### Execution instructions

| Instruction      | Perpetuals | Spot | Notes                                                                                  |
| ---------------- | ---------- | ---- | -------------------------------------------------------------------------------------- |
| `post_only`      | ✓          | ✓    | `LIMIT` with `GTC` only.                                                               |
| `reduce_only`    | ✓          | -    | [Close-only orders](#reduce-only-fill-quantity) on perps. Spot enforcement unverified. |
| `quote_quantity` | ✓          | ✓    | Quote amount converted to a base size from the cached quote.                           |
| `display_qty`    | -          | -    | *No display quantity field*.                                                           |

The adapter forwards `reduce_only` on spot orders. Do not rely on it to prevent a new position.

An order with `display_qty` fails instruction validation with `VALIDATION_FAILED` on any product.
Post-only `STOP_LIMIT` and `LIMIT_IF_TOUCHED` orders with `GTC` fail with `UNSUPPORTED_POST_ONLY`
because trigger requests have no post-only instruction. An unsupported [time in force](#time-in-force)
takes precedence over the post-only error.

- **Execution client submission** emits `OrderDenied` for either instruction without sending
  the order. [Denied order list rules](#denied-order-lists) apply.
- **Execution client modification** can still modify a working order with either instruction.
  The replacement request omits the display quantity or trigger post-only instruction.
- **Direct HTTP `submit_order_from_order_any`** returns a bad-request error for either instruction
  before sending. **Direct HTTP and WebSocket `submit_orders`** reject the whole batch when any
  member fails instruction validation, including in a batch of independent orders.
- **Direct HTTP and WebSocket `submit_order` and `modify_order`** reject post-only trigger limits.
  They also return `UNSUPPORTED_POST_ONLY` for post-only `MARKET`, `STOP_MARKET`, and
  `MARKET_IF_TOUCHED` with `GTC` or `IOC`. Both checks run before sending.

:::info
Post-only `LIMIT` orders use Hyperliquid's ALO (Add-Liquidity-Only) lane. Orders that would match immediately
are rejected and emit `OrderRejected`.
:::

### Order operations

| Operation         | Perpetuals | Spot | Notes                                                  |
| ----------------- | ---------- | ---- | ------------------------------------------------------ |
| Submit order      | ✓          | ✓    | Single order submission.                               |
| Submit order list | ✓          | ✓    | One request for eligible orders. Brackets defer exits. |
| Modify order      | ✓          | ✓    | Requires venue order ID.                               |
| Cancel order      | ✓          | ✓    | Cancel by CLOID or numeric venue order ID.             |
| Cancel all orders | ✓          | ✓    | Cancel open orders in batches.                         |
| Batch cancel      | ✓          | ✓    | Cancel the provided orders in batches.                 |

:::info
Cancels use `cancelByCloid`, falling back to numeric-OID `cancel` when no CLOID is cached. Fast and standard
cancels form separate batches, so one cancel request can make multiple venue calls.

Local failures proven not sent emit `OrderCancelDenied`. Authoritative venue rejections emit
`OrderCancelRejected` per affected order, preserving the venue's error message. A per-order batch error
leaves other cancels intact; a whole-request rejection applies to every cancel in that action. Transport
failures or responses with an unknown venue outcome leave orders available for reconciliation after dispatch.
:::

:::info
Orders from the Hyperliquid UI or other clients are tracked as external orders in status reports and
position reconciliation.
:::

Bulk `HyperliquidHttpClient` order and fill reports retain the venue CLOID as `client_order_id` when present.
Startup mass status replaces the CLOID with the cached client order ID for an order that was sent or found at the
venue but has no cached venue order ID yet. It passes other CLOIDs unchanged, and reconciliation matches those reports
by venue order ID to preserve cached client order IDs.

`GenerateFillReports` replaces the raw CLOID with the cached client order ID for the venue order ID.
If no cached order maps that venue order ID, `GenerateFillReports` leaves `client_order_id` unset.

CLOIDs are hashes of Nautilus client order IDs. Without a retained cache, startup uses raw CLOIDs for external
orders and cannot reconstruct the original IDs.

### Scheduled cancellation

Hyperliquid's [dead man's switch](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/exchange-endpoint#schedule-cancel-dead-mans-switch)
cancels open orders at a scheduled deadline. A new deadline replaces the previous one.
Venue `scheduledCancel` updates map to Nautilus `CANCELED` status.

:::warning
Expiry cancels **every open order** for the signed account, including orders placed outside NautilusTrader.
An API wallet acts for its master account; a configured vault address targets that vault or subaccount.
Scheduled cancellation does not close positions.
:::

The venue requires $1,000,000 trading volume. At most ten schedules can trigger per day;
the trigger count resets at 00:00 UTC. Schedules survive disconnects, stops, and process restarts.

:::warning[Live validation]
Successful arming, replacement, clearing, and expiry remain unverified live: mainnet requests were rejected
because the account did not meet the volume requirement. If the feature fails or behaves unexpectedly,
[report the issue on GitHub](https://github.com/nautechsystems/nautilus_trader/issues).
:::

#### Automatic refresh

For a running node, set `scheduled_cancel_timeout_secs` in its execution config:

```python
from nautilus_trader.adapters.hyperliquid import HyperliquidEnvironment
from nautilus_trader.adapters.hyperliquid import HyperliquidExecutionClientConfig

exec_config = HyperliquidExecutionClientConfig(
    environment=HyperliquidEnvironment.TESTNET,
    scheduled_cancel_timeout_secs=60,
)
```

Pass this config to `LiveNode.builder().add_exec_client` with `HyperliquidExecutionClientFactory`.
Rust uses the same field on `HyperliquidExecutionClientConfig`.

- **Startup**: `None` (default) leaves the venue schedule unchanged. With a timeout of at least 15 seconds,
  the client sends the arm request before opening the execution WebSocket. An arming error stops startup.
  A timeout can leave the request's outcome unknown.
- **Refresh**: Every third of the timeout, using the execution client's signer and shared nonce counter.
  Each request has a timeout equal to that interval. Refresh pauses while the execution WebSocket is
  disconnected and resumes on reconnect.
- **Shutdown**: Stops and disconnects leave the last deadline armed, so remaining orders can still cancel.
  A later node connection replaces the deadline when enabled.

:::warning[Startup and refresh failures]
If WebSocket or account setup fails after arming, startup teardown stops the refresh task but leaves
the venue deadline armed. The deadline can cancel orders even if the strategy never starts.
To disarm it, [clear the schedule](#manual-control) on the original network and exchange
endpoint. Use a signer authorized for the same account or vault.

Refresh failures are logged and retried at the next interval. They do not stop order submission,
so the last accepted deadline can expire during an outage.
:::

Use one managing process per account or vault, since every refresh replaces its account-wide deadline.
Do not mix manual schedule calls with automatic refresh for the same target.

#### Manual control

`HyperliquidHttpClient.schedule_cancel(time)` arms or replaces a deadline. Pass a Unix timestamp in
**milliseconds**, at least five seconds ahead, allowing extra time for rate limiting, latency, and clock skew.
Convert Nautilus nanoseconds to milliseconds first. Omit `time` or pass `None` to clear the schedule.

The Python example uses the default testnet exchange endpoint. It does not inherit the node's
`base_url_exchange` override. To match a custom endpoint in Rust, call
`HyperliquidHttpClient::set_base_exchange_url` before you clone or share the client.
The signing key and vault select the target of the action. Setting `account_address` only
changes which account the HTTP client queries.

Outside a running node, call `schedule_cancel` from an async task with [API credentials](#api-credentials) configured:

```python
import time

from nautilus_trader.adapters.hyperliquid import HyperliquidEnvironment
from nautilus_trader.adapters.hyperliquid import HyperliquidHttpClient

client = HyperliquidHttpClient(environment=HyperliquidEnvironment.TESTNET)
deadline_ms = time.time_ns() // 1_000_000 + 60_000
await client.schedule_cancel(deadline_ms)  # Arm
await client.schedule_cancel(deadline_ms + 60_000)  # Replace
await client.schedule_cancel()  # Clear
```

Without automatic refresh, replace or clear any existing schedule on startup. A transport failure can leave
an applied request unacknowledged: replace it with a fresh deadline or clear it and check the acknowledgement.

Independent HTTP clients have separate nonce counters. For manual control alongside an execution client,
use a dedicated API wallet to avoid nonce collisions and configure its master address as described in
[Agent wallets](#agent-wallets). See Hyperliquid's [nonce guidance](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/nonces-and-api-wallets).

Rust exposes `HyperliquidHttpClient::schedule_cancel(Option<u64>)` and
`HyperliquidExecutionClient::schedule_cancel(Option<u64>)`. The latter requires direct ownership of the
concrete client and shares its signer and nonce counter. Nodes use the configuration above.

The [scheduled-cancel example](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/hyperliquid/examples/scheduled_cancel.rs)
refuses to run with open orders, arms and replaces a deadline, then attempts to clear it even if an update fails.
It defaults to testnet. Configure credentials for the chosen environment; API wallets also require
`HYPERLIQUID_ACCOUNT_ADDRESS` set to their master account. From the repository root, run:

```bash
cargo run --example hyperliquid-scheduled-cancel --package nautilus-hyperliquid -- testnet
```

### Modify as cancel-replace

Hyperliquid modifies orders by **cancel-replace**. The `modify` action on the
[exchange endpoint](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/exchange-endpoint#modify-an-order)
cancels the original order (old `oid`) and opens a replacement with a new `oid`. Both legs
share the same client order ID (`cloid`).

Nautilus omits [`always_place`](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/exchange-endpoint#modify-an-order)
(`a`), so a canceled or fully filled target creates no replacement. Setting it to true permits replacement
even when cancellation fails, risking an unwanted extra order.

Replacement rules depend on the original order. An executable limit replacement is priced to match immediately.

| Original order                  | Replacement                 | Venue result                                          |
| ------------------------------- | --------------------------- | ----------------------------------------------------- |
| Limit                           | Non-executable ALO limit    | Accepted; stays post-only.                            |
| Limit                           | Non-executable GTC limit    | Accepted; time in force changes to ALO.               |
| Limit                           | Executable ALO or GTC limit | Original canceled; replacement rejected as post-only. |
| Limit                           | IOC limit                   | Rejected without canceling the original.              |
| Limit                           | Trigger market or limit     | Rejected without canceling the original.              |
| Untriggered stop or take profit | Same trigger kind           | Accepted.                                             |

The linked API description allows only non-trigger replacements with `always_place` false.
The venue also accepts same-kind replacements for existing trigger orders with `a` absent.
Nautilus strategy modifications retain the cached order's kind and time in force.

The execution client sends one `modify` action per `ModifyOrder`. For direct `batchModify` calls,
the venue processes each modification separately. An invalid replacement does not roll back
successful modifications in the same batch. Check each entry's result.

:::warning
An executable ALO or GTC replacement can cancel the original limit order before Hyperliquid
rejects the replacement. A modify rejection does not prove that the original order is still open.
`OrderModifyRejected` can be followed by `OrderCanceled` if the venue cancels the original.
Check its venue state before deciding whether to submit another order.
:::

The modify acknowledgement only confirms success. The
[`orderUpdates` WebSocket subscription](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/websocket/subscriptions)
then delivers an `ACCEPTED(new_oid)` status report, followed by a `CANCELED(old_oid)` for the
original leg.

The execution client's [`WsDispatchState`](https://github.com/nautechsystems/nautilus_trader/tree/develop/crates/adapters/hyperliquid/src/websocket/dispatch.rs)
detects and deduplicates replacements so strategies never see them as new orders:

- Submission registers an `OrderContext` by `client_order_id`, carrying the strategy, instrument, side,
  type, quantity, and last-known price.
- Inbound status reports and fills for tracked orders emit typed `OrderEventAny::*` events through
  `ExecutionEventEmitter::send_order_event`. External orders use raw `OrderStatusReport` / `FillReport`
  for engine reconciliation.
- An `ACCEPTED` with a different `venue_order_id` for the same `cloid` promotes to `OrderUpdated` and
  suppresses the paired stale cancel.

```mermaid
sequenceDiagram
    participant Strategy
    participant ExecClient as HyperliquidExecutionClient
    participant Dispatch as WsDispatchState
    participant WS as Hyperliquid WS

    Strategy->>ExecClient: ModifyOrder(cloid, old_oid)
    ExecClient->>Dispatch: Queue modify intent(old_oid)
    ExecClient->>WS: Post modify action(old_oid)
    WS-->>ExecClient: Modify acknowledgement
    WS-->>ExecClient: ACCEPTED(new_oid, cloid)
    ExecClient->>Dispatch: Handle acceptance(new_oid, cloid)
    Dispatch->>Dispatch: Promote replacement, advance intent, bind new_oid
    Dispatch-->>Strategy: OrderUpdated(venue_order_id=new_oid)
    WS-->>ExecClient: CANCELED(old_oid, cloid)
    ExecClient->>Dispatch: Handle cancel(old_oid, cloid)
    Dispatch->>Dispatch: Ignore stale cancel (old_oid != bound_oid)
```

A successful modify emits one `OrderUpdated` with the new `oid`; the old leg's paired cancel never reaches the strategy.

#### Trigger price on replacement

The replacement report determines which price the client uses for `OrderUpdated.trigger_price`.

- A **positive trigger price** from Hyperliquid takes precedence.
- If a **live WebSocket acceptance omits the trigger price**, the client can use the normalized
  trigger price from a single, unchained modify. The request must target the bound venue order ID.
  The report's instrument and side must match the tracked order, and its limit price and original
  size must match the request.
- **Otherwise**, the field stays unset and the cached order keeps its previous trigger price.
  This includes zero prices and missing prices on queries, reconnects, and chained modifies.

If a later acceptance for the current `oid` supplies a different positive trigger price, the client
emits a separate reconciliation `OrderUpdated` only when the reported size plus fills on earlier
legs matches the tracked total and no resize is pending. The correction leaves the limit price
unchanged and keeps any newer price change pending. Repeating the same trigger price emits no event.

#### Early cancel before the replacement

Before dispatch, the client queues a modify intent. If `CANCELED(old_oid)` arrives before
`ACCEPTED(new_oid)`, the intent holds that cancel even while the request is in flight.
The subsequent acceptance promotes to `OrderUpdated` and discards the held cancel.

A pre-dispatch failure emits `OrderModifyDenied`; a venue rejection emits `OrderModifyRejected`.
Both clear only that request's intent.
An unknown outcome after dispatch retains the intent, so a timed-out request still holds an early cancel
and promotes a later acceptance. Without an intent, detection uses the cached `venue_order_id`, which
the replacement's acceptance no longer matches. See
[GH-3827](https://github.com/nautechsystems/nautilus_trader/issues/3827).

A cancel from elsewhere, such as a user cancel or a reduce-only cancel by the venue, arrives the
same way while a modify of that leg is in flight, and it makes the modify fail. Once no modify or
corrective reduce still targets the leg, the adapter applies the held cancel as `OrderCanceled`
through the stream path, so bracket handling runs as for any other cancel. A cancel held behind a
request whose outcome is unknown waits until the in-flight check settles the order.

#### Chained modifies

Repeated modifies under one `cloid` queue as a chain of intents. Later requests preserve earlier old-leg
suppression; a failure clears only its own attempt, leaving newer intents intact. Each replacement
`ACCEPTED` promotes the oldest intent and advances the next intent's old leg to that replacement.
Every leg's stale cancel stays suppressed, and each `OrderUpdated` carries its own target quantity.

Venue order IDs increase, so an acceptance or fill for an older leg, including a reconnect replay,
never moves the binding backward.

The same chain guards the inflight query and single-order reconcile paths. While a modify is in
flight, `query_order` drops a `Canceled` for the superseded leg. `generate_order_status_report`
returns an error for that report so reconciliation defers resolution rather than treating it as
proof of absence. A modify whose venue outcome is unknown keeps its intent, so the old-leg cancel
stays deferred until that intent clears. These cancel guards prevent a status probe for the old
leg from terminating the live order.

`generate_order_status_report` also defers `Accepted` and `Triggered` reports whenever their `oid`
is older than the bound one, including when no modify is pending. These checks keep single-order
reconciliation from applying an older leg's state or promoting the binding back to that leg.
After promotion, `Canceled` reports for historical legs reach shared reconciliation, which
suppresses the old cancellation while recovering missing fills. Late `Filled` reports also remain
available for recovery.

#### Dropped replacement acceptance

If `ACCEPTED(new_oid)` is lost and no fill has arrived, inflight queries and single-order reconciliation
find the replacement by `cloid` in `frontendOpenOrders`. They emit `OrderUpdated`, rebind to `new_oid`,
and advance the modify chain. Subsequent modifies and cancels therefore target the live replacement,
not the canceled leg.
See [GH-4270](https://github.com/nautechsystems/nautilus_trader/issues/4270).

#### Fills racing the replacement

A `FillReport` for the replacement leg can also race ahead of `ACCEPTED(new_oid)`. When the
pending-modify marker is set and the report's `oid` does not match the cached value, the dispatch
promotes the binding directly from the fill (`OrderUpdated` then `OrderFilled`) using the modify
target price. If no price is available to promote with, it buffers the fill instead and drains it
on the matching `ACCEPTED`, so `OrderFilled` always follows the promoting `OrderUpdated` against
up-to-date state. See [GH-3972](https://github.com/nautechsystems/nautilus_trader/issues/3972).

:::note
If a delayed fill from a prior leg arrives during a new in-flight modify that then fails, the fill
remains buffered until terminal cleanup. Reconciliation (`request_fill_reports`) recovers it.
Direct recovery would require tracking retired venue order IDs or draining fills on modify failure.
:::

## Order books

With the default `book_feed="l2Book"`, each book message contains a standalone snapshot with up to
20 price levels per side.
The adapter publishes each complete book as one event group: `Clear` then `Add` deltas, all flagged
`F_SNAPSHOT`, with `F_LAST` on the final delta.

:::note
A trader instance maintains one order book per instrument, so all subscribers to an instrument
share the same book and the same venue-side precision options.
:::

### Compact web book feed

Set `book_feed="l2"` in `HyperliquidDataClientConfig` to use Hyperliquid's compact book feed,
with up to 20 levels per side. Sparse books contain fewer levels.
The source is fixed for the client lifetime; strategy subscriptions do not select or switch it.

```python
config = HyperliquidDataClientConfig(book_feed="l2")
```

The [Hyperliquid WebSocket subscription documentation][hyperliquid-websocket-subscriptions]
describes both book feeds. On `l2`, `data.s` contains the initial `WsBook` snapshot. Later messages
carry a `WsL2Diff` as an uncompressed JSON object in `data.u` or as a base64-encoded raw DEFLATE
payload in `data.c`.

The adapter replaces its local baseline on a snapshot. For each update, it removes levels by index
from each side of the previous book, then adds or replaces levels by price. It applies updates in
arrival order, including updates with equal timestamps.

For delta subscribers, each accepted snapshot or update produces a snapshot-style `OrderBookDeltas`
group containing the entire reconstructed book, even when the levels do not change. Recording
subscribers can retain every group while strategies sample managed books at their chosen cadence.

Strategies continue to call `subscribe_book_deltas` with `BookType.L2_MBP`. Set `managed=True` to read
the maintained book through `cache.order_book` in `on_book_deltas`; do not apply the deltas a second
time. These snapshot records describe complete books, not individual exchange order actions.

Compact updates omit per-level order counts. Native depth snapshots retain their 10-level limit
and report counts as `0` (unavailable) in this mode. Use book deltas to receive up to 20 levels.

After a targeted resubscribe or a reconnect, the client discards the affected compact baselines.
It waits for the new subscribe acknowledgement and a fresh snapshot before applying updates.

- **Per-book recovery.** An invalid removal index or a conversion error in a decoded book stops
  output for that instrument. The client unsubscribes and resubscribes the book on the same socket.
  Deltas and depth share this recovery. If one subscription ends during recovery, the remaining
  subscription resumes after the replacement snapshot. The last unsubscribe cancels recovery.
- **Socket-wide recovery.** On the current, active socket, the client discards all compact book
  baselines and requests a reconnect in these cases.

  - The client reads a JSON `channel` of `l2` from a text frame but cannot decode the full message.
  - The venue reports an error for a pending compact subscription operation, or gives an error with
    no identifiable subscription while any compact operation is pending. The client treats an
    `Already unsubscribed` reply for a compact subscription as an unsubscribe acknowledgement.
  - A subscribe acknowledgement arrives when the next pending operation for that book is an
    unsubscribe, or vice versa.

  See [Connection management](#connection-management) for subscription replay.

### Order book recovery

The data client uses the [shared book recovery machinery](../developer_guide/adapters.md#order-book-recovery-ownership)
for `l2Book` delta subscriptions and for compact `l2` books, including depth-only subscriptions.
`l2Book` messages carry no sequence numbers, so the client treats each decoded book as a snapshot.
`l2Book` delta output pauses while a subscription write is in flight and resumes on the next valid snapshot.

Per-book recovery replaces the subscription with an unsubscribe and a subscribe on the same
connection, using the stream's original precision options. Recovery starts in these cases.

- An initial subscription write fails.
- No snapshot arrives within `book_snapshot_timeout_secs` (default 10 seconds) after the initial
  subscription write completes or the connection reconnects.
- A decoded book frame is invalid. For example, the client cannot convert its prices, sizes, or timestamp.
  The book stops emitting until a replacement snapshot arrives, and a running recovery's current
  attempt fails without waiting for its snapshot deadline.
- The stream health monitor reports the book stale while `stale_stream_recovery_enabled` is set.
  See [Stream health and recovery](#stream-health-and-recovery).

The client logs and drops `l2Book` messages that fail decoding. For compact messages that fail
decoding, see [Compact web book feed](#compact-web-book-feed).

If the venue rejects a `l2Book` delta subscription, its snapshot deadline starts recovery. A
subscription the client rejects before sending, such as one beyond the 1,000-subscription limit,
starts no recovery, and its book emits nothing.

Recovery keeps trying until it accepts a snapshot:

- **Initial budget**: Up to eight attempts within 180 seconds, with exponential backoff.
- **After the budget**: Retry intervals double from one minute to fifteen minutes.
- **Reconnect**: A running recovery retains its remaining budget. After-budget waits end immediately
  on a new connection, allowing a retry.

Unsubscribe or shutdown cancels recovery. It never ends in a failed state.

Deltas and depth for an instrument share one stream, so a replacement snapshot refreshes both.
Subscribing to deltas while depth already holds the stream requests a fresh snapshot by replacing
the subscription. For compact `l2`, this replacement happens if depth is already synchronized.
If compact depth is waiting for a snapshot or recovering, the delta subscription shares that wait.
A depth-only stream emits no deltas.

For `l2Book`, the client does not correlate subscription acknowledgements with recovery attempts.
A snapshot queued before a replacement can complete recovery once the replacement write finishes.
The compact `l2` feed also waits for the current subscribe acknowledgement before accepting its
baseline, so acknowledgements of replaced subscriptions cannot admit queued old snapshots.

Setting `book_snapshot_timeout_secs` to `0` disables snapshot deadlines. Recovery then starts only from a
failed initial write, an invalid frame, or a stale-stream report. Within the retry budget, a replacement that
delivers no snapshot waits until one of these events:

- The client accepts a snapshot.
- An invalid frame fails the attempt.
- Recovery is cancelled.
- The 180-second initial budget ends.

### Live recovery validation

The `hyperliquid-book-stress` development harness checks book synchronization and recovery using mainnet
public data; it submits no orders. It validates six perpetual books against the stream contract and
compares their best 20 levels per side with each relayed raw `l2Book` frame.

From the repository root, run:

```bash
CARGO_BUILD_JOBS=16 bash scripts/strip-adapter-env.bash \
  cargo test -p nautilus-hyperliquid --features examples --test hyperliquid-book-stress -- --timeout 10 --rounds 12
```

`--scenario` selects the run:

- `churn` (default): checks recovery from invalid frames without reconnects, then rotates dead
  streams that the stale monitor recovers, dropped and delayed snapshots, rejected replacements,
  reconnects, and a restart during recovery.
- `initial`: drops each book's first snapshot and silences its stream, in a fresh session per
  round.
- `boundaries`: rejects every attempt in the retry budget, then checks the retry ceiling, a
  reconnect that ends the ceiling wait, unsubscribe during recovery, and shutdown during a
  reconnect. It requires a nonzero `--timeout`, since snapshot deadlines end each rejected attempt.

`--timeout` sets the snapshot timeout in seconds, where `0` disables snapshot deadlines, and
`--rounds` sets the number of rounds (12 by default). The harness enables stale stream recovery
with a 20-second threshold.

The harness requires the mainnet WebSocket stream and the public info API. See
[Stress harnesses](../developer_guide/spec_data_testing.md#stress-harnesses) for the shared flags
and output format.

## Account and position management

On connect, the execution client seeds account state from REST and subscribes to `clearinghouseState`
and `spotState`. Each snapshot updates cached balances and margins using the latest known perp and
spot state and the account mode fetched on connect, without `QueryAccount`. Subscriptions resume
after a WebSocket reconnect.

`AccountState` merges perp margin and spot balances according to the `userAbstraction` account mode.
Spot state comes from `spotClearinghouseState` over REST and `spotState` over WebSocket:

- **Unified or portfolio margin**: All balances and holds come from spot state.
  Spot USDC `hold` is the account-wide margin.
- **Other modes**: Perp margin and cross-margin usage come from `clearinghouseState`; non-zero spot holdings
  come from spot state, including USDC, USDH, HYPE, vault tokens, and HIP-4 side tokens.
  USDC uses the perp summary when collateral, margin, or withdrawable balance is non-zero, otherwise spot USDC.
  Unknown modes log a warning and use this path.

For unified accounts, the adapter sets `balances_are_equity` on each account update.
[Portfolio equity](../concepts/portfolio.md#reported-equity-balances) and snapshot `total_equity`
use the latest spot totals in each currency. This assumes the totals already include all open PnL.
For portfolio margin, equity still adds unrealized PnL and can count it twice if spot totals include it.

Zero spot entries clear sold-out or withdrawn balances, and an account with no USDC reports zero USDC.
Outside unified and portfolio margin, both zero-balance cases require a perp summary in the snapshot;
without it, previous balances remain.

Failure to fetch or read the account mode fails both the account-state request and connect.

At startup, the live node [reconciles](../concepts/execution/reconciliation_startup.md) orders,
fills, and positions from the execution client's venue reports when reconciliation is enabled.
The adapter reconstructs long-only spot positions from balances. HIP-4 side tokens reconcile against their matching
`BinaryOption` instruments. See [HIP-3 reconciliation](#open-order-and-position-reconciliation) for per-dex
open-order and position fan-out.

Perpetual position reports retain the venue's `entryPx` as `avg_px_open` and set
`avg_px_open_precision` to the instrument's price precision.
[Average-price comparisons](../concepts/execution/reconciliation.md#reported-entry-averages) allow one unit
at that precision in addition to the default 0.01% relative tolerance. This accounts for truncated venue
averages. When the cached average matches within this allowance, same-side quantity adjustments use it
as the reconciliation fill price. With matching quantities, larger price differences fail startup.

### Perpetual margin controls

Hyperliquid defaults to cross margin where available. Check the [margin mode](https://hyperliquid.gitbook.io/hyperliquid-docs/trading/margining)
for each asset. Some markets allow only isolated margin. Strict isolated mode also prevents
manual margin removal. For HIP-3, the account mode determines whether cross positions on
different dexes with the same collateral share margin.

The live execution config has no leverage or margin-mode setting. Set leverage and margin mode
per asset in the Hyperliquid web UI or API before trading. The [exchange API](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/exchange-endpoint#update-leverage)
uses `updateLeverage` with `isCross` to select the mode and `updateIsolatedMargin` to adjust isolated
collateral. Rust exposes both actions through `HyperliquidHttpClient::post_action_exec`.

## Liquidation and ADL handling

Hyperliquid uses mark prices to check maintenance margin. It can liquidate positions through the
order book or transfer them to a backstop liquidator. [Auto-deleveraging (ADL)](https://hyperliquid.gitbook.io/hyperliquid-docs/trading/auto-deleveraging)
can reduce positions on the opposite side when account or isolated position value goes negative.

The adapter logs warnings for three kinds of `userEvents` data.

- **`liquidation` event**: Reports the liquidation ID, liquidator address, liquidated user,
  notional position, and account value when an account is liquidated.
- **Fill-level `liquidation` metadata**: each entry in the `fills` array can
  carry an optional `liquidation` object with `method`, `markPx`, and
  `liquidatedUser`. The `method` value is either `market` (liquidated into
  the book) or `backstop` (taken over by a backstop liquidator).
- **`Auto-Deleveraging` fill direction**: a fill whose `dir` is
  `Auto-Deleveraging` is an ADL closure taken against a counterparty position.
  When the fill lacks `liquidation` metadata, the adapter recognizes the direction
  and logs the instrument, order ID, price, and size.

The adapter parses these fills into standard `FillReport` objects. The venue's `crossed` flag determines
the liquidity side (`TAKER` when true, `MAKER` otherwise). A liquidation warning alone does not
confirm that a position has closed.

Upstream references:

- [WebSocket `userEvents` (`liquidation` and `FillLiquidation`)](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/websocket/subscriptions)
- [Liquidation mechanics](https://hyperliquid.gitbook.io/hyperliquid-docs/trading/liquidations)

## Order fill recovery

`QueryOrder` and `GenerateOrderStatusReport` can recover missed venue fills for a fully filled order.
Periodic open-order checks use `GenerateOrderStatusReport` for single-order lookups.

### Eligible orders

Recovery requires all of these conditions:

- The order is a cached ordinary limit order sized in base currency and tracked by this client
  since submission, without reduce-only behavior or contingent relationships.
- At query start, it has no modification history or pending modify.
- `QueryOrder` starts recovery only if the order has no applied fills. `GenerateOrderStatusReport`
  can also recover a partially filled order if its cached fills match the venue trades.
- At query start, it is open with one venue order ID, or submitted with none because its acceptance
  never arrived.
- The venue reports the same order as `Filled`, with quantity and filled quantity equal to its
  cached quantity.

### Recovery and fallback

After status lookup, the adapter reads `userFills` once with `aggregateByTime=false`. Recovery requires
valid fill identities, complete unique-trade coverage, and no precision loss in matching fills' quantity,
price, or fee. Identical records count once; conflicting records for one trade ID reject recovery.
Complete coverage permits recovery even at the 2,000-fill response cap.

The adapter emits validated fills in chronological order. `QueryOrder` then forwards the status report.
`GenerateOrderStatusReport` returns an error after emitting the fills so reconciliation cannot infer
fills while those events are queued. Open-order checks log this deferral as a targeted query warning.

The adapter discards recovered fills if the order changes venue order ID or terms during the history
read, or if a modify is pending afterward. `QueryOrder` still forwards the status in these cases.
`GenerateOrderStatusReport` defers the lookup if the order changes or closes during the request,
or if a concurrent fill conflicts with the recovered trades. If fills already booked before the lookup
conflict with the recovered trades, the adapter falls back to the status alone. Engine deduplication
handles matching live fills that arrive during the request.

If the order passes these checks, an out-of-range commission on a matching fill causes the adapter
to log the error and withhold the `Filled` report. A later lookup can recover the fills if the venue
returns valid commissions.

Other fill-history failures fall back to the status alone. Examples include unavailable history,
incomplete coverage, and rows for any order that the adapter cannot decode, resolve to an instrument,
or convert to a report. The order then waits for venue fills (see [Fill reconciliation](#fill-reconciliation)).

### Fees

Recovery preserves zero fees, negative rebates, and supported fee currencies. `fee` includes `builderFee`.
Zero fees in unregistered or outcome side tokens use the instrument's quote currency. Nonzero fees in either
reject recovery.

### Limits

Recovery excludes bulk status and mass-status requests, orders the venue reports as partially filled or canceled,
replacement chains, unknown external orders, and orders reloaded after a restart.

Status and history reads are separate venue requests. Recovery cannot replace an execution inferred by another
reconciliation before recovered fills apply, or repair its commission. It adds no pagination or retry loop.
Existing HTTP timeouts, retries, and rate-limit waits apply.

## Connection management

WebSocket disconnects trigger automatic reconnect with exponential backoff from 250 ms to 5 seconds.
The client forwards `Reconnected` before replaying active subscriptions. Order books rebuild from
snapshots. Each waits up to `book_snapshot_timeout_secs` before [recovery](#order-book-recovery) starts.
No manual intervention is required.

Hyperliquid closes a socket that subscribes to a delisted HIP-4 outcome. Replay therefore skips an outcome
once its known expiry has passed, even if a strategy still holds the subscription. The client logs a warning
for each skipped topic and stops book recovery and stream health checks for it. To request the data again,
unsubscribe and then subscribe.

Replay includes outcomes without a known expiry. An unsubscribe still queued at reconnect can run after
replay. If replay includes a delisted outcome, the venue can close the replacement socket before the
unsubscribe takes effect.

A heartbeat ping is sent every 30 seconds to keep the connection alive (Hyperliquid closes
idle connections after 60 seconds). The shared transport treats 90 seconds without any inbound
frame as a dead peer and starts the same reconnect path.

Live data and execution clients publish `SocketStateChanged` on `hyperliquid-data-streams` and
`hyperliquid-user-streams`. Both endpoints register a reconnect handle, so `reconnect_socket` can
target them without cycling the containing client.

### Execution recovery after reconnect

Resubscribing to `orderUpdates` and `userEvents` provides no snapshot, so the stream never delivers outage
events. After reconnect, the execution client waits for all pending subscription confirmations, then
reads the account's `historicalOrders` followed by `userFills` over REST.

A reconnect reuses any pending recovery window. Otherwise, it opens a window 30 seconds before the venue
time of the last delivered report, or before stream start if none has arrived. Recovery processes fills and
each venue order's latest status oldest first through the stream-update path.

The stream keeps running during the first read. Updates for orders open at the reconnect wait for it,
except fills on an order's current venue order, which apply as they arrive. Those fills still wait when the
order is a trigger order or bracket leg, has a modify or cancel pending, or already has an update waiting,
since history can trigger, resize, rebind, or close it. A fill the client cannot identify, for lack of a CLOID,
also waits if any tracked order was open, along with later updates on its venue order, since a recovered or
waiting cancel can identify it.
Held updates apply once that read finishes, even if it failed. If another reconnect happens first, its read
starts after the updates held before it apply, so history and updates keep the order they arrived in.

History can lag live state by several seconds and omit events just before reconnect. Five seconds after the
first read, a follow-up history read covers the same window through the same path, applying missed events
and skipping those already applied. Live fills apply during the first read, and all updates during the
follow-up, so recovered events can arrive after newer updates for the same order. Fills for an order already
closed by a newer update reach reconciliation as external fill reports.

- The client skips fills it already emitted and status-only `filled` updates, whose state the
  recovered fills carry. The engine deduplicates any other fill it already applied by trade ID.
- Updates for orders this client submitted resolve to their client order IDs through the venue
  CLOID. Updates for other orders reach reconciliation as external reports, as they do on the
  stream.
- A modify gives the order a new venue order ID, so an order modified while disconnected spans
  several venue orders. Recovery opens each one the client has not seen in placement order, so the
  order rebinds to each in turn with `OrderUpdated` and each one's fills apply after it. Recovery
  drops the cancels of the replaced venue orders and applies only the newest one's status.
- A modify or corrective reduce still pending against the newest venue order holds back that
  venue order's close until the venue resolves the request, as described in
  [Early cancel before the replacement](#early-cancel-before-the-replacement). A read that shows
  the close before the replacement appears therefore cannot end an order the modify replaced.
- If the venue does not confirm the subscriptions within 10 seconds, the client logs a warning
  and reads the history anyway.
- If a history request fails, the client logs an error. The recovery window
  stays pending until the follow-up history read for the latest reconnect succeeds. Later reconnects
  retry from the same window start, even when the stream delivers newer reports. Until recovery
  succeeds, in-flight checks and, when configured, open-order checks (`open_check_interval_secs`)
  are the fallback.

Each history endpoint returns only the account's 2,000 most recent records, so recovery cannot
reach events older than those.

### Stream health and recovery

The data client tracks receive freshness for order book deltas, depth-10 snapshots, and BBO
quotes:

- `stale_stream_receive_timeout_secs` sets the stale threshold.
- `stale_stream_warning_cooldown_secs` controls repeat warnings.
- A fresh BBO stream for the same instrument changes stale book warnings to relative-staleness
  warnings. BBO quotes are only a freshness reference, not order book input.

Recovery is off by default. When `stale_stream_recovery_enabled` is set:

- The first stale check always warns.
- A still-stale stream is acted on once per `stale_stream_recovery_cooldown_secs`.
- A stale compact `l2` book, including depth-only, or a stale `l2Book` stream with a delta subscription
  starts [per-book recovery](#order-book-recovery). The client resubscribes until a fresh snapshot
  arrives. The stale monitor limits this recovery to the affected book.
- A stale `l2Book` depth-only stream or BBO stream receives a targeted resubscribe. `l2Book`
  resubscribes preserve the original precision options.
- After `stale_stream_max_targeted_resubscribes` targeted resubscribes of a `l2Book` depth-only
  stream or BBO stream, the client requests a full WebSocket reconnect.
- Fresh data resets the stream's recovery ladder.

## API credentials

For both live clients, an omitted or blank `private_key` falls back to the key variable for the
selected network. If that variable is set but blank, the fallback fails validation.

- **Execution client.** Supply a signing key.
- **Data client.** For public data, omit the key and unset its variable. If the client finds
  a key, it also loads the network's optional vault address. An invalid key or vault can
  prevent even a data-only node from starting.
- **Rust node examples.** Check `.env` files for credentials. The examples load them on startup.

Pass credentials in client configuration or use these environment variables:

| Environment                     | Variables                                                                       |
| ------------------------------- | ------------------------------------------------------------------------------- |
| Mainnet                         | `HYPERLIQUID_PK`; `HYPERLIQUID_VAULT` (optional, for vault trading)             |
| Testnet                         | `HYPERLIQUID_TESTNET_PK`; `HYPERLIQUID_TESTNET_VAULT` (optional, vault trading) |
| Either, for agent (API) wallets | `HYPERLIQUID_ACCOUNT_ADDRESS` (master account address; shared by both)          |

:::tip
Store signing keys in a secret manager and supply them when the client starts. Never share private
keys or put them in logs or version control.
:::

## Agent wallets

Use an [agent wallet](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/nonces-and-api-wallets)
(also called an API wallet or API sub-key) to keep the master wallet's private key and seed phrase
outside the trading process. The master account holds the funds and owns orders placed on it.
The API wallet signs those orders on its behalf.

1. Fund the master account using [Hyperliquid's mainnet onboarding guide](https://hyperliquid.gitbook.io/hyperliquid-docs/onboarding/how-to-start-trading)
   or the [testnet funding instructions](#getting-testnet-funds).
1. Connect the master wallet to the [mainnet API page](https://app.hyperliquid.xyz/API) or the
   [testnet API page](https://app.hyperliquid-testnet.xyz/API) and generate a named API wallet.
   Save its private key in your secret manager before confirming the approval with the connected wallet.
1. Supply the API wallet key as `private_key` in the execution client config or through
   `HYPERLIQUID_PK` on mainnet or `HYPERLIQUID_TESTNET_PK` on testnet.
1. To trade on the master account, set `account_address` or `HYPERLIQUID_ACCOUNT_ADDRESS` to the
   master wallet's public address. Leave `vault_address` and the vault variable for your environment
   (`HYPERLIQUID_VAULT` or `HYPERLIQUID_TESTNET_VAULT`) unset. For a vault, follow the
   [vault address configuration](#vault-trading).

On mainnet, orders with builder attribution require the master account to
[approve the NautilusTrader builder code](#builder-fee-approval) once, even at a 0% fee.
Supply the master key as `HYPERLIQUID_PK` only in the approval command's environment. Supply the
API wallet key to the trading process. Set `include_builder_attribution=False` in Python or
`include_builder_attribution: false` in serialized config to trade without that approval.
Vault orders omit attribution automatically.

For mainnet trading on the master account, load the API wallet key into `HYPERLIQUID_PK` from your
secret manager, then export the key and master account address.

```bash
unset HYPERLIQUID_VAULT
export HYPERLIQUID_PK
export HYPERLIQUID_ACCOUNT_ADDRESS="<master_wallet_public_address>"
```

:::warning
With an API wallet key alone, REST account queries and WebSocket user subscriptions target the API
wallet's empty account. Balances and positions can appear empty even when the master account is
funded. Live orders on the master account fail to reconcile, with no `OrderStatusReport` results or
fill updates. See [#4010](https://github.com/nautechsystems/nautilus_trader/issues/4010).
:::

The execution factory uses one resolved address for REST account queries and WebSocket user subscriptions.
Signing uses the configured private key; vault trading includes `vaultAddress` in the signed payload.

`account_address` and `HYPERLIQUID_ACCOUNT_ADDRESS` accept `0x`-prefixed lowercase or EIP-55 checksummed hex.
Surrounding whitespace is trimmed and accepted addresses normalize to lowercase. Invalid addresses,
including an explicit blank `account_address`, fail before network I/O; a blank environment variable is ignored.

The execution client treats a blank `vault_address` as omitted. Clear the network's vault variable
as well to disable vault trading.

Resolution order for the execution account address used by info queries and
WebSocket subscriptions:

1. `account_address` (master account when using an agent wallet).
2. `vault_address` (vault sub-account).
3. `HYPERLIQUID_ACCOUNT_ADDRESS`.
4. `HYPERLIQUID_VAULT` or `HYPERLIQUID_TESTNET_VAULT`.
5. The address derived from the private key (the wallet itself).

:::note
`HYPERLIQUID_ACCOUNT_ADDRESS` is shared by mainnet and testnet, unlike their separate private-key variables.
One value covers both environments when the agent wallet has the same master account on each.
:::

:::tip
Email-login wallets generate different mainnet and testnet addresses. Set `account_address` explicitly
per environment in `HyperliquidExecutionClientConfig` when the master accounts differ.
:::

Use a separate API wallet for each trading process because nonces are tracked per signing key.
Generate a fresh API wallet before the existing approval expires. Hyperliquid can prune a
deregistered wallet's nonce history, so previously signed actions can replay if you approve that
address again.

Approving a wallet under the same name deregisters the old wallet. The running client keeps its
old key and loses the ability to cancel or modify orders. Keep an approved signer available to
manage any orders that remain open during rotation, then recreate the execution client with the
new key.

## Vault trading

Hyperliquid supports
[vault trading](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/exchange-endpoint#subaccounts-and-vaults), where a wallet
operates on behalf of a vault (sub-account). Orders are signed with the wallet's private key
but include the vault address in the signature payload.

To trade via a vault, set the `vault_address` in your execution client config (or set the
`HYPERLIQUID_VAULT` / `HYPERLIQUID_TESTNET_VAULT` environment variable).

:::warning
For normal vault trading, leave `account_address` and `HYPERLIQUID_ACCOUNT_ADDRESS` unset so the
vault address is used for REST queries and WebSocket user subscriptions. An explicit `account_address`
overrides any vault address for queries and subscriptions. `HYPERLIQUID_ACCOUNT_ADDRESS` overrides
a vault address set through an environment variable. Signed exchange payloads still use the
configured vault address.
:::

### Direct HTTP client

- Rust `HyperliquidHttpClient::new` creates a public client without reading credentials.
- `from_env` requires the network's key. It resolves the account to the vault or signer address
  and ignores `HYPERLIQUID_ACCOUNT_ADDRESS`. For an API wallet on a master account, use the
  constructor below with the master address.
- Rust `HyperliquidHttpClient::with_credentials` and Python `HyperliquidHttpClient(...)`
  resolve credentials as follows.
  - An omitted key falls back to the network's key variable. If both are absent, the client
    can make public requests. A blank key from either source fails validation.
  - The first nonblank value from `vault_address` or the network's vault variable selects the vault.
  - Account queries follow the [execution account precedence](#agent-wallets) when they use
    the client's resolved account.

## Funding rates

Hyperliquid perpetual futures use a fixed 1-hour funding interval. The adapter sets
`interval` to `60` (minutes) on all `FundingRateUpdate` objects.

## Rate limiting

Hyperliquid applies limits by IP address and user address. The adapter uses the fixed venue limits
from the [Hyperliquid rate limits documentation](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/rate-limits-and-user-limits).
It does not expose higher overrides.

### REST limits

#### Sharing scope

Clients in one process share a 1,200-weight-per-minute token bucket when environment, HTTP endpoint
origin, and proxy route match. `/info` and `/exchange` on one origin use the same bucket.

Separate processes, programs, proxy routes, and external HTTP clients do not share this in-memory bucket.
Leave capacity for that traffic when sharing an egress IP.

#### Request weights

| Endpoint    | Request                  | Base weight                    |
| ----------- | ------------------------ | -----------------------------: |
| `/exchange` | All actions              | `1 + floor(batch length / 40)` |
| `/info`     | `l2Book`                 |                              2 |
| `/info`     | `allMids`                |                              2 |
| `/info`     | `clearinghouseState`     |                              2 |
| `/info`     | `orderStatus`            |                              2 |
| `/info`     | `spotClearinghouseState` |                              2 |
| `/info`     | `exchangeStatus`         |                              2 |
| `/info`     | `userRole`               |                             60 |
| `/info`     | All other requests       |                             20 |

An order or cancel batch counts as one IP request. Some `/info` responses add weight based on the
number of returned items:

| Data                      | Requests                                                        | Added weight             |
| ------------------------- | --------------------------------------------------------------- | -----------------------: |
| Candles                   | `candleSnapshot`                                                | +1 per 60 returned items |
| Trades and orders         | `recentTrades`, `historicalOrders`                              | +1 per 20 returned items |
| Fills                     | `userFills`, `userFillsByTime`                                  | +1 per 20 returned items |
| Funding                   | `fundingHistory`, `userFunding`, `nonUserFundingUpdates`        | +1 per 20 returned items |
| TWAP                      | `twapHistory`, `userTwapSliceFills`, `userTwapSliceFillsByTime` | +1 per 20 returned items |
| Delegators and validators | `delegatorHistory`, `delegatorRewards`, `validatorStats`        | +1 per 20 returned items |

#### Retries

Each HTTP attempt consumes its full request weight.

| Request or response                     | Behavior                                          |
| --------------------------------------- | ------------------------------------------------- |
| Transport failure or timeout on `/info` | Retry within the info retry budget.               |
| HTTP 408, 429, or 5xx from `/info`      | Retry within the info retry budget.               |
| Retryable response with `Retry-After`   | Wait the header's seconds or until its HTTP date. |
| Retryable failure without a valid delay | Use capped full-jitter backoff.                   |
| Response failure from `/exchange`       | No retry; venue outcome may be unknown.           |

Execution-client `/info` retries, including account queries and reconciliation, use:

- `max_retries=3`: Up to three retries after the initial attempt, four attempts total. Set `0` to disable retries.
- `retry_delay_initial_ms=100` and `retry_delay_max_ms=5000`: Exponential full-jitter bounds.
  The maximum also caps the initial bound; either value at `0` disables backoff.
- A valid `Retry-After`: Takes precedence and can exceed the backoff cap.

Data and standalone HTTP clients use three retries, a 125 ms initial bound, and a 5,000 ms cap.

These settings exclude exchange actions (submit, modify, cancel, and others) and WebSocket posts.
Each signed exchange action gets a fresh nonce, so [nonce replay protection](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/nonces-and-api-wallets)
cannot make resubmission safe after a timeout or lost response. The adapter returns the error without
resubmitting. WebSocket posts retain their [pre-write retries](#post-deadlines-and-retries).

### WebSocket limits

#### Sharing scope

Clients in the same process share WebSocket limits when their environment, WebSocket endpoint
origin, and proxy route match.

#### Enforced limits

| Limit             | Maximum      | Applies to                                                       |
| ----------------- | -----------: | ---------------------------------------------------------------- |
| Outbound messages | 2,000/minute | Subscriptions, unsubscriptions, posts, and heartbeats.           |
| In-flight posts   |          100 | Simultaneous post requests.                                      |
| Connections       |           10 | Simultaneous connections.                                        |
| New connections   |    30/minute | Initial connections and reconnect attempts.                      |
| Subscriptions     |        1,000 | Active and pending subscriptions.                                |
| Unique users      |           10 | User-specific subscriptions; addresses match case-insensitively. |

#### Reconnects and releases

Automatic reconnects retain the logical connection slot and active subscription reservations.
They still consume the new-connection rate. A confirmed unsubscribe, explicit client disconnect,
or terminal handler exit releases the corresponding subscription reservations. A reconnect also
releases the reservations of topics that replay skips: unconfirmed unsubscribes and expired outcomes.

#### Post deadlines and retries

One caller deadline covers waiting for an in-flight slot, the command channel, outbound quota, an active
connection, and the response. A post is retried only when the network layer proves writing never started.
A timeout or disconnect after writing starts leaves the venue outcome unknown; the adapter returns the error
without resending.

### Address and exchange limits

Hyperliquid also enforces server-side limits that one adapter process cannot calculate reliably.

#### Action limits

Each address starts with 10,000 action requests and accrues one request per cumulative USDC traded.
Once limited, the address may send one request every 10 seconds. Subaccounts have independent
limits.

#### Cancel allowance

Cancels receive `min(action limit + 100,000, action limit * 2)` requests. A batch of `n` actions
consumes one IP request but `n` address requests.

#### Open-order limits

Each address starts with 1,000 open orders, gains one additional order per $5 million of cumulative
volume, and is capped at 5,000. Hyperliquid rejects a new reduce-only or trigger order when the
address already has at least 1,000 other open orders.

#### Congestion

During congestion, an address's prior UTC-day maker share and the asset's fee tier determine its
block-space allowance. Do not resend a cancel after Hyperliquid returns a response.

#### Enforcement boundary

Hyperliquid remains authoritative for these limits because volume, open orders, and requests can
come from other processes and clients. Venue rejections are returned to the caller.

The adapter does not use Hyperliquid's explorer API or the official EVM JSON-RPC endpoint. Their
separate weights and request limits therefore remain outside this adapter's limiter.

## Configuration

:::warning[Check each endpoint before connecting]
Both live clients default to mainnet. **Changing only `base_url_http` can still send orders to mainnet.**
Set `environment` on each client to select the network and its credential variables.
Each override takes a complete URL and changes only its own endpoint.

- `base_url_http` routes `/info` queries.
- `base_url_ws` routes `/ws` traffic, including execution order posts.
- `base_url_exchange` routes HTTP actions at `/exchange`, including scheduled cancellation.

:::

### Data client configuration options

| Option                                   | Default   | Description                                                                                          |
| ---------------------------------------- | --------- | ---------------------------------------------------------------------------------------------------- |
| `private_key`                            | `None`    | Optional EVM signing key. Omitted or blank values use the [environment](#api-credentials).           |
| `base_url_ws`                            | `None`    | WebSocket URL override.                                                                              |
| `base_url_http`                          | `None`    | HTTP info URL override.                                                                              |
| `proxy_url`                              | `None`    | Optional HTTP and WebSocket proxy.                                                                   |
| `environment`                            | `None`    | `MAINNET` or `TESTNET`; `None` resolves to `MAINNET`.                                                |
| `http_timeout_secs`                      | `60`      | REST timeout in seconds.                                                                             |
| `ws_timeout_secs`                        | `30`      | Data WebSocket connection timeout in seconds. Must be positive.                                      |
| `stale_stream_receive_timeout_secs`      | `120`     | Stale receive threshold in seconds; `0` disables stream health monitoring.                           |
| `stream_health_check_interval_secs`      | `15`      | Interval (seconds) between stream health checks. `0` disables monitoring.                            |
| `stale_stream_warning_cooldown_secs`     | `60`      | Interval (seconds) between stale warnings for the same stream.                                       |
| `stale_stream_recovery_enabled`          | `False`   | Per-book recovery for `l2` and delta streams. `l2Book` depth-only and BBO can escalate to reconnect. |
| `stale_stream_recovery_cooldown_secs`    | `120`     | Interval (seconds) between recovery actions per stream. Must be positive for recovery to run.        |
| `stale_stream_max_targeted_resubscribes` | `3`       | `l2Book` depth-only or BBO resubscribe attempts before a full WebSocket reconnect.                   |
| `book_snapshot_timeout_secs`             | `10`      | Initial, reconnect, and recovery snapshot wait in seconds; `0` disables deadlines.                   |
| `book_feed`                              | `l2Book`  | Fixed book source. `l2Book` sends snapshots. `l2` sends a snapshot and incremental updates.          |
| `update_instruments_interval_mins`       | `60`      | Interval (minutes) between instrument refreshes. `0` disables periodic refresh.                      |
| `transport_backend`                      | `Sockudo` | WebSocket transport backend.                                                                         |
| `instrument_provider`                    | `None`    | Filters for the [instrument universe](#instrument-loading). `None` applies no filters.               |

`ws_timeout_secs` covers transport setup through the WebSocket upgrade on each connection or reconnect
attempt. At startup, the data client then allows up to 10 seconds for handler initialization.
A `LiveNode` sets a separate [connection deadline](../how_to/configure_live_trading.md#core-configuration-parameters)
before connecting its clients. That deadline defaults to 60 seconds and can end either startup wait early.

For `request_instrument` and `request_instruments`, `http_timeout_secs` also bounds the entire
request, including time waiting for another instrument refresh. Failed refreshes, missing requested
instruments, timeouts, and client shutdown produce a failed completion with the original request ID.
Partial metadata loads retain their existing best-effort behavior.

Bar, trade, public trade, funding rate, and book snapshot requests also produce a failed completion
with the original request ID when their HTTP request fails or the client shuts down.
For funding rate requests, `DataEvent::RequestFailed` includes any matching rows from completed
pages within the request's time bounds and row limit.

### Execution client configuration options

| Option                          | Default           | Description                                                                                                                                |
| ------------------------------- | ----------------- | ------------------------------------------------------------------------------------------------------------------------------------------ |
| `product_types`                 | All               | Execution products: `PERP`, `SPOT`, `OUTCOME`; Python accepts `None` for all. See [Execution product scope](#execution-product-scope).     |
| `perp_dexes`                    | `None`            | Builder dexes in perp execution scope; `[]` keeps only the default dex. See [Builder dex scope](#builder-dex-scope-perp_dexes).            |
| `account_id`                    | `HYPERLIQUID-001` | Nautilus account ID.                                                                                                                       |
| `private_key`                   | `None`            | EVM key. Omitted or blank values use `HYPERLIQUID_PK` or `HYPERLIQUID_TESTNET_PK`.                                                         |
| `vault_address`                 | `None`            | Omitted or blank values use `HYPERLIQUID_VAULT` or `HYPERLIQUID_TESTNET_VAULT`.                                                            |
| `account_address`               | `None`            | Master address for agent wallets; reads `HYPERLIQUID_ACCOUNT_ADDRESS` when omitted.                                                        |
| `environment`                   | `None`            | `MAINNET` or `TESTNET`; `None` resolves to `MAINNET`.                                                                                      |
| `base_url_ws`                   | `None`            | WebSocket URL override.                                                                                                                    |
| `base_url_http`                 | `None`            | HTTP info URL override.                                                                                                                    |
| `base_url_exchange`             | `None`            | Exchange API URL override.                                                                                                                 |
| `max_retries`                   | `3`               | Read-only `/info` retries after the initial attempt; `0` disables retries.                                                                 |
| `retry_delay_initial_ms`        | `100`             | Initial full-jitter backoff bound in milliseconds for `/info` retries.                                                                     |
| `retry_delay_max_ms`            | `5,000`           | Maximum `/info` backoff bound in milliseconds; valid `Retry-After` can exceed it.                                                          |
| `http_timeout_secs`             | `60`              | REST timeout in seconds.                                                                                                                   |
| `ws_post_timeout_secs`          | `10`              | WebSocket trading request timeout in seconds.                                                                                              |
| `normalize_prices`              | `True`            | Normalize prices to the venue's decimal and significant-figure limits before submission.                                                   |
| `include_builder_attribution`   | `True`            | Zero-fee Nautilus builder attribution on eligible mainnet orders.                                                                          |
| `market_order_slippage_bps`     | `50`              | MARKET and stop-trigger slippage in bps. See [Market-order pricing](#market-order-pricing).                                                |
| `outcome_settlement_poll_secs`  | `0`               | Interval (seconds) between HIP-4 `outcomeMeta` polls (Rust only). Disabled because venue fills cover settlement.                           |
| `scheduled_cancel_timeout_secs` | `None`            | Account-wide timeout in seconds, at least 15; refreshes every third of the timeout. See [Scheduled cancellation](#scheduled-cancellation). |
| `proxy_url`                     | `None`            | Optional HTTP and WebSocket proxy.                                                                                                         |
| `transport_backend`             | `Sockudo`         | WebSocket transport backend.                                                                                                               |

:::note
Only `outcome_settlement_poll_secs` is Rust-only; Python always uses its default.
Rust and Python expose the [read-only `/info` retry settings](#retries), which exclude exchange actions
and WebSocket posts.
:::

### Live node configuration

On the node builder, register `HyperliquidDataClientConfig` with `HyperliquidDataClientFactory` and
`HyperliquidExecutionClientConfig` with `HyperliquidExecutionClientFactory`. The node supplies `TraderId`;
execution config supplies `AccountId`. See the complete `LiveNode.builder(...)` wiring in the
[Python examples](https://github.com/nautechsystems/nautilus_trader/tree/develop/examples/live/hyperliquid/).

When `environment=HyperliquidEnvironment.TESTNET`, the adapter uses
`HYPERLIQUID_TESTNET_PK` and `HYPERLIQUID_TESTNET_VAULT` instead of the mainnet environment
variables.

## Contributing

:::info
For feature requests or contributions, see the
[contributing guide](https://github.com/nautechsystems/nautilus_trader/blob/develop/CONTRIBUTING.md).
:::
