# Lighter

[Lighter](https://lighter.xyz) is a decentralized central-limit-order-book exchange for spot and
perpetual futures, with Ethereum zero-knowledge rollup settlement and off-chain matching and
sequencing. The adapter supports both Lighter and its Robinhood Chain deployment.

The `nautilus-lighter` crate provides Rust data and execution clients, typed REST and WebSocket
models, and native L2 signing. The adapter accepts ECDSA and Schnorr API keys on Lighter Core
(the `Lighter` deployment) and Robinhood Chain.

:::warning[Signing safety]
Do not create NautilusTrader instances with Python `os.fork()` or the `multiprocessing` `fork` start
method, including when it is the default. Start each instance in a fresh interpreter, for example with
the `spawn` start method. A forked child inherits runtime state that is unsafe to reuse.

Do not modify the adapter's signing path, including generation of the secret per-signature nonce.
Reusing or predicting that nonce can expose your API private key and put your funds at risk.
:::

For L2 signing benchmarks and the official Go SDK comparison, see
[`crates/adapters/lighter/benches/BENCHMARKS.md`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/lighter/benches/BENCHMARKS.md).
Compare benchmark deltas only on the same machine; absolute timings vary.

## Overview

- `LighterRawHttpClient`: low-level REST client for public and account endpoints.
- `LighterHttpClient`: domain REST client that parses instruments, trades, bars, funding, and books
  into Nautilus model types and returns typed venue order and account payloads.
- `LighterWebSocketClient`: reconnecting public market and private account streams.
- `LighterDataClient`: instruments, trades, quotes, and L2 market-by-price (MBP) books.
- `LighterExecutionClient`: Nautilus execution client for account streams, order submission,
  modification, cancellation, and reconciliation reports.
- `LighterDataClientFactory` and `LighterExecutionClientFactory`: live-node factory wiring.

The Python extension exposes configuration, deployment and environment selection, factories, and
integrator revocation. Live nodes consume the data and execution clients through Rust traits.

## Examples

Review each tester's module-level constants, such as `LIGHTER_ENVIRONMENT`, before running it. Rust and
Python testers connect immediately; these constants do not read environment variables.
For a fresh testnet account, follow [Testnet setup](#testnet-setup).

:::warning
Every execution tester submits orders by default. The Rust `lighter-exec-tester` targets Lighter Mainnet;
the other three target Lighter Testnet. Funded accounts can place real orders on either mainnet
deployment. Review the instrument, quantity, deployment, and environment, or enable `DRY_RUN` to connect
without submitting orders.
:::

Run the [Python examples](https://github.com/nautechsystems/nautilus_trader/tree/develop/examples/live/lighter/)
from the repository root:

```bash
uv run --project python --no-sync python examples/live/lighter/data_tester.py
uv run --project python --no-sync python examples/live/lighter/exec_tester.py
uv run --project python --no-sync python examples/live/lighter/binary_options_data_tester.py
uv run --project python --no-sync python examples/live/lighter/binary_options_exec_tester.py
```

Rust examples are in `crates/adapters/lighter/examples/`:

```bash
cargo run --example lighter-data-tester --package nautilus-lighter --features examples
cargo run --example lighter-exec-tester --package nautilus-lighter --features examples
cargo run --example lighter-binary-options-data-tester --package nautilus-lighter --features examples
cargo run --example lighter-binary-options-exec-tester --package nautilus-lighter --features examples
```

The binary options testers request the open markets that match their constants at startup, so they need
no market IDs. The defaults select [Verdict](https://docs.verdict.exchange/developers/) markets
on Lighter Testnet. The data testers need no credentials. Each run follows the markets it selected at
startup; restart it to select later windows.

### Emergency account cleanup

`cargo run --bin lighter-flatten --features examples -p nautilus-lighter` submits immediate account-wide cancellation,
then reads one position snapshot and submits reduce-only immediate-or-cancel (IOC) closes for its positions.

:::warning
Stop other writers for the account before running this command. Cleanup is account-wide, not
strategy-scoped, so review the active account and positions first.
:::

The command does not confirm or retry requests. Success means submission without a known error,
not a flat account. Check account state afterward and rerun if anything remains.

Each run allows at most 15 closes; cancellation occupies one slot in the 16-transaction nonce window.
Incomplete snapshots and request or submission failures return errors. The close pass times out after 15 minutes.

Set `LIGHTER_DEPLOYMENT` to `lighter` or `robinhood` and `LIGHTER_ENVIRONMENT` to `mainnet` or `testnet`.
Omitted selectors default to Lighter Mainnet and select the matching credential namespace.

## Product support

Capability matrices describe adapter support. *Not supported by Lighter* identifies a venue API limitation.
*Not currently implemented* identifies an adapter gap.

| Product type      | Data feed | Trading | Notes                                                                               |
| ----------------- | --------- | ------- | ----------------------------------------------------------------------------------- |
| Spot              | ✓         | ✓       | Spot markets; new listings use 64-bit ids from 4095.                                |
| Perpetual futures | ✓         | ✓       | Linear perpetuals; new listings use 64-bit ids from 4095.                           |
| Dated futures     | -         | -       | *Not supported by Lighter*.                                                         |
| Options           | -         | -       | *Not currently implemented*; venue API available.                                   |
| Binary options    | ✓         | ✓       | Opt-in on Lighter Core; see [Binary options](#binary-options) for scope and limits. |

### Binary options

Lighter Core binary options support opt-in event discovery, `BinaryOption` instrument mapping,
live market data, full market lifecycle tracking, and limit/market order execution.

Validation coverage differs by market and payout:

- **Native Up/Down, live on Mainnet**: Discovery, rollover, market data across reconnects, order execution,
  YES and NO positions, payouts, and recovery after restarts.
- **Verdict, live on Mainnet**: Discovery, market data, order placement, amendment, cancellation (including
  during the taker delay), batches, and open-order recovery after a restart, but not fills or payouts.
- **Verdict, live on Testnet**: Discovery, market data across reconnects, and settlement closes, including one
  at a continuous price, but not order execution.
- **Automated tests only**: Balance updates for void and continuous payouts.

#### Select markets

An event holds one or more books, and each book is one `BinaryOption`. Events with several outcomes have
one book per outcome; their prices need not sum to 1, and each book settles separately. Set
[discovery options](#binary-options-discovery-options) to select the books you trade:

| Markets                    | Environment | Filter                              |
| -------------------------- | ----------- | ----------------------------------- |
| Native Up/Down series      | Mainnet     | `tag`, for example `eth-updown-15m` |
| Verdict prediction markets | Mainnet     | `creator_account_index = 777784`    |
| Verdict prediction markets | Testnet     | `creator_account_index = 11`        |
| Known events or books      | Either      | `event_ids` or `market_ids`         |

- **Creator**: Discovery returns events from every creator unless you filter it. Verdict publishes its
  [creator account](https://docs.verdict.exchange/developers/) per environment, so confirm the Mainnet
  value in the `creators` field of its market list before trading. The operator, which can be a separate
  account, runs the event's books.
- **Up/Down windows**: The symbol ends with the window's start time in Unix seconds, for example
  `ETH-UPDOWN-15M-1797489900`. Trading opens earlier, at `activation_ns`, and books can be empty or one-sided
  until the window starts. To find the current window, compare the time with `info["event_start_at"]` and
  `info["event_end_at"]`, both in Unix milliseconds.

#### YES prices and NO exposure

Each book has one instrument, priced in YES terms between 0 and 1 USDC. Up is YES and Down is NO. To open
quantity `Q` at YES price `P` with a 1 USDC full payout:

| Position | Open with | Collateral    | Receives at final price `S` | Nautilus position |
| -------- | --------- | ------------- | --------------------------- | ----------------- |
| YES      | Buy       | `P * Q`       | `S * Q`                     | `Long` at `P`     |
| NO       | Sell      | `(1 - P) * Q` | `(1 - S) * Q`               | `Short` at `P`    |

To buy NO at 0.40, sell at 0.60. Selling more than a held YES position closes it and opens NO exposure with
the remainder. The collateral is the most that a position can lose, excluding fees.

#### Expiry and payout

Expiry and payout are separate events, and the delay between them is not fixed:

1. At `expiration_ns`, trading ends and `InstrumentStatus` reports `Close`. Positions stay open.
1. The market waits for settlement. The outcome is not final, and collateral stays locked.
1. After the venue settles the market, `InstrumentClose` carries the final YES price, and each position
   closes at that price. The payout reaches the USDC balance in a separate update. Settlement has no fee.

| Payout     | Final YES price                 | `info["outcome"]`       |
| ---------- | ------------------------------- | ----------------------- |
| Discrete   | `1` for YES/Up, `0` for NO/Down | `2` YES/Up, `1` NO/Down |
| Void       | `info["default_price"]`         | `0`                     |
| Continuous | Any price in `[0, 1]`           | `0`                     |

The instrument's `info` includes `outcome` and `settlement_price` only after the market settles. Use
`settlement_price` for payouts, because `outcome` is `0` for both void and continuous markets.

The venue can settle a market before its expiration. Subscribe to `InstrumentClose` to act on the payout
rather than on the expiration time.

#### Capabilities and behavior

- **Configuration**: Set `binary_options` with `LighterBinaryOptionsConfig` on `LighterDataClientConfig`
  or `LighterExecutionClientConfig` (disabled by default; rejected on Robinhood Chain). See
  [Binary options discovery options](#binary-options-discovery-options).
- **Discovery and mapping**: Discovery paginates `GET /api/v1/events`, filters operator identity
  separately from the event creator, and maps eligible discrete (`0`) and continuous (`1`) books with a
  `1 USDC` full payout into YES-priced Nautilus `BinaryOption` instruments. `orderBooks` and
  `orderBookDetails` skip `binary_options` and unfamiliar market types.
- **Refresh and recovery**: Listing refreshes pick up new and rolling windows and keep status- and
  close-subscribed markets refreshed after rollover or reconnect. Recovery lookups fetch inactive or
  settled instruments on data-client `request_instrument`, `subscribe_instrument_status`, and
  `subscribe_instrument_close` calls and for execution account history.
- **Market data**: Registered binary option books support L2 MBP order-book deltas, depth, and snapshots
  (including closed-book snapshots when empty), two-sided `QuoteTick` feeds (skipping empty or
  one-sided quotes rather than emitting zero prices), live `TradeTick` feeds, and paginated
  `/api/v1/trades` history (so closed books remain queryable when `recentTrades` is empty). Live and
  historical trade ticks exclude `market-settlement` rows. Contract bar requests and candle streams
  reject binary options to keep underlying oracle candles separate from contract prices.
- **Settlement refresh**: When a market with a status or close subscription reports `settled`, the data
  client requests its final price over REST. Until REST confirms the price, it retries after waits of 0.25,
  0.5, 1, 2, and 4 seconds. After that, a later update for the market can trigger one more request once 60
  seconds have passed since the last attempt.
- **Lifecycle and settlement**: `subscribe_instrument_status` and `subscribe_instrument_close` combine
  `bo_market_stats` status updates, refreshed `/api/v1/events` definitions (including
  `is_frozen` freeze and unfreeze transitions), and trading-window boundaries. See
  [Instrument status, close, and trades](#instrument-status-close-and-trades).
- **Low-level APIs**: `LighterRawHttpClient::get_events` and `LighterHttpClient::request_events` expose
  venue event payloads, REST and WebSocket models decode binary options account positions, and
  `LighterBinaryOptionMarketStatsFrame` decodes binary options market statistics from JSON with exact
  decimals and distinct unavailable (`None`) versus zero (`Some(0)`) quote prices.
- **Supported orders**: Supports `LIMIT` (`IOC`, `GTC`, `GTD`, `DAY`; `post_only` requires a
  resting `GTC`, `GTD`, or `DAY` limit) and `MARKET` (`IOC` or `GTC`, both sent as venue
  `ImmediateOrCancel`) orders, plus `LIMIT` order modifications, on registered binary option
  markets when `binary_options` is configured on `LighterExecutionClientConfig`. All prices are in
  YES terms; sells open NO exposure or reduce YES exposure. See [Order types](#order-types) for
  binary option market-order worst-price clamping.
- **Pre-sign validation**: Before signing or allocating a nonce, rejects `reduce_only`, trigger
  orders, conditional or linked orders and groups (`OTO`, `OCO`, brackets), and unsupported order
  types (such as `MARKET_TO_LIMIT`, trailing stops, and conditional types). Create and modify
  requests (including queued batch items at signing time) validate against the latest locally known
  market state (`bo_market_stats`, periodic 60-second and reconnect `/api/v1/events` refreshes on
  the execution client, and incoming instrument updates), requiring an active, unfrozen market
  within `[start_timestamp, end_timestamp)` (where `start_timestamp = 0` means open from listing),
  valid tick and size increments, limit prices strictly inside `(0, 1)` (`[1, settlement_cap - 1]`
  venue ticks), minimums, and any positive `order_quote_limit`.
- **Cancellation**: Cancellations remain enabled during freezes, after the trading window ends,
  and even if `binary_options` is unset while orders stay open. They also work
  [before acceptance](#cancel-before-acceptance), including during a taker delay.
- **Taker delays**: Applies to binary option transactions and any higher-nonce transaction sharing
  the same API key while a delayed predecessor is in flight (pure perpetual and spot traffic is
  unaffected). `ActiveDelay` selects a nonnegative integer millisecond value from event
  metadata `DelayMsOptions` (`0` is valid; missing or invalid selections default to 140 ms).
  Optional `predicted_execution_time_ms` timestamps on single and batch acknowledgements can extend
  the remaining wait (including for higher-nonce transactions already queued on the same API key),
  capped at 15 seconds. Post-only order submissions and cancellations start with zero own delay but
  inherit remaining head-of-line wait behind an earlier delayed transaction on the same API key;
  binary option modifications use the configured taker delay. Bare-rejection attribution, outcome
  probes, batch acknowledgement waits, and reconnect nonce holds (persisting until definitive
  resolution or signed transaction expiry) account for this delay so delayed responses do not
  trigger duplicate submissions or nonce regression.
- **Collateral checks**: Keeps Lighter's venue-reported USDC `AccountType::Margin` balances
  (`is_reported = true`) and sets `BinaryOption::margin_init = 0` so shared `MarginAccount` and
  `RiskEngine` initial-margin checks do not misprice NO-side sells or sum competing resting orders.
  Instead, `LighterExecutionClient` checks free USDC before nonce allocation: for full payout `F`,
  YES price `P`, and quantity `Q`, opening buys cost `P * Q`, opening sells cost `(F - P) * Q`,
  and both sides validate `min_quote_amount` and positive `order_quote_limit` against `P * Q`.
- **Resting-order reserves**: Resting orders reserve
  `max(0, sum(buy costs) - held_no_shares * F, sum(sell costs) - held_yes_shares * F)`
  independently per market. `IOC` and market orders fund at fill time: they count toward required
  collateral while in flight (using the signed worst price for market orders) and do not persist in
  the resting reserve once closed. When free USDC drops below active binary option reserves, all
  new binary option orders and modifications are denied, including closing orders, until enough
  resting orders are canceled (a closing order needs no free balance only when the account's
  aggregate reserve is zero). Because venue order, balance, and position updates arrive on separate WebSocket channels without a shared
  sequence number, rapid submissions between a fill and its subsequent `AccountState` or
  `bo_positions` frame can evaluate against the previous venue snapshot until those streams update
  (the venue sequencer remains authoritative).
- **Fill commissions**: Multiplies YES fill notional `P * Q` on both sides by Lighter's effective
  reported fee ticks plus applicable integrator fee ticks (without re-applying `(1 - P / F)`),
  preserving maker rebates and taker discounts. Direct fill parsing assigns zero trading fee to
  `market-settlement` rows.
- **Positions**: When `binary_options` is configured, startup, live `account_all_positions`
  (`bo_positions`), and mass status report binary option positions in YES terms: `sign = 1` maps to
  `PositionSide::Long`, `sign = -1` maps to `PositionSide::Short` with non-negative `size` and
  `avg_px_open = full_payout - avg_entry_price`, and the collateral ledger retains `entry_quote`.
  See [Position snapshots and updates](#position-snapshots-and-updates) for per-product coverage rules.
- **Reconciliation and settlement receipts**: Reconciliation recovers expired or previously traded
  binary option instruments, orders, and fills. Execution records owned binary option
  `market-settlement` rows as settlement receipts instead of regular fills and suppresses synthetic
  flat position reports while a market is waiting for settlement, in settlement, settled, expired,
  or has a recorded settlement receipt.
- **Startup during payout**: Startup mass status withholds fills, and orders with fills, for payout-stage
  markets without an open position, with or without `reconciliation_lookback_mins`. Settlement then replays
  them with the payout, so a fresh cache recovers the position, its close, and its realized PnL. A market
  that was flat at expiry has no payout, so a fresh cache recovers its history only when an instrument close
  subscription on the node starts its settlement.
- **Settlement and recovery**: The execution client can publish the close for a pending settlement
  without a data subscription. Settlement waits when execution history is incomplete or recovered
  fills would have to be inserted before fills already applied for the account and market, unless the
  recovered fills only reduce open positions. The client retries every 30 seconds, and a reconnect
  abandons the attempt in progress. The first
  cached close fixes the settlement price. Late fills can update orders while settled positions stay closed.
- **Fills that settlement cannot recover**: Settlement recovers missing fills when every one reduces the
  cached position that reconciliation assigns it to, is later than any reconciliation order for the market,
  and does not close the position before a fill already applied to it. This does not apply when the payout
  would be the same for a long and a short, as at a settlement price of 0.50. Otherwise, the venue must
  serve an account trade from before the market opened for trading, and every missing fill must be later than
  the applied ones. In both cases, the filled quantity of every order and the payout must match. A position
  with fills still missing stays open after the payout. A position that a recovered fill would have closed
  before it reopened stays a single position, with the same total realized PnL.
- **Fills applied only to orders**: Settlement also leaves a market's positions open when reconciliation
  applied fills to their orders but not to their positions, because closing them would omit those fills from
  realized PnL. Setting `filter_position_reports` can cause this. A later reconciliation order that corrects
  the position covers the earlier fills, unless they offset each other. Realized PnL then uses the price of
  that order. Settlement cannot detect:
  - Fills whose orders are purged from the cache.
  - Fills from before the position last opened.
  - One strategy's offsetting fills, when the order also covers another strategy's fills.
- **Payout accounting**: The adapter checks each receipt's `usd_amount` against the reconciled
  exposure and final price. USDC balances come from `account_all_assets` and `user_stats`.
- **Collateral reconciliation**: REST order queries (`query_order`, `generate_order_status_report`,
  and `generate_order_status_reports`) apply recovered binary option order terms and closures to the
  collateral ledger. Reconnect clears external reserves immediately, and the subsequent
  `subscribed/account_all_orders` snapshot prunes confirmed local resting reserves omitted from the
  snapshot while preserving in-flight delayed taker reservations and unconfirmed local creates.

## Limitations

- Native OTO, OCO, and OTOCO groups require the [supported shapes](#contingent-orders). Native groups do not
  support Nautilus OUO relationships.
- Non-contingent lists, batch modifications, and explicit batch cancellations split into WebSocket batches
  of up to 15 transactions. Native contingent lists use one grouped transaction.
- `CancelAllOrders` cancels cached open orders across strategies on the client's account, preserving each
  order's strategy and filtering by instrument and optional `order_side`. It uses per-order cancellations in
  batches of up to 15. The adapter's native cancel-all schema is account-wide. Lighter's
  [newer signer](https://docs.lighter.xyz/developers/reference/wasm-signer#signcancelallorders) adds a market filter but no
  side filter.
- Binary options support only books with a full payout of 1 USDC. Discovery skips books with any other payout.
- Binary options do not support bars, and one trade history request returns at most 50,000 trades. See
  [Historical request limits](#historical-request-limits).
- Binary option trade subscriptions can repeat recent trades after a reconnect. Use `trade_id` to discard
  repeats.
- `query_account` and position reports replay the latest cached private WebSocket state.
- Unscoped order reconciliation covers only configured or observed active markets to avoid venue-wide
  fan-out under the Standard REST quota.

## Symbology

Lighter uses 64-bit `market_index` values. Existing markets keep their range-partitioned IDs. Following
[Lighter Mainnet's September 2026 upgrade](https://t.me/lighter_api_updates/174) and
[Robinhood's later upgrade](https://t.me/lighter_api_updates/184), new spot and perpetual markets take the
next free index at or above `4095`.

Product type comes only from `market_type`. Spot and perpetual markets load from
`GET /api/v1/orderBookDetails`. Opt-in Lighter Core binary options load from `GET /api/v1/events`,
formatting each `InstrumentId` from the trimmed, uppercased venue symbol, `market_id`, `-BO`, and the
configured venue (`.LIGHTER` by default) while preserving the original venue symbol in `raw_symbol`.

| Deployment product    | Nautilus symbol format                  | Example                                      | Notes                                                                                   |
| --------------------- | --------------------------------------- | -------------------------------------------- | --------------------------------------------------------------------------------------- |
| Lighter perpetual     | `{BASE}-PERP.LIGHTER`                   | `BTC-PERP.LIGHTER`                           | Raw venue symbol `BTC`.                                                                 |
| Lighter spot          | `{BASE}/{QUOTE}-SPOT.LIGHTER`           | `ETH/USDC-SPOT.LIGHTER`                      | Raw symbol `ETH/USDC`.                                                                  |
| Lighter binary option | `{SYMBOL}-{MARKET_ID}-BO.LIGHTER`       | `ETH-UPDOWN-15M-1797489900-17815-BO.LIGHTER` | Opt-in on Core; raw symbol preserved; `market_id` disambiguates non-unique venue names. |
| Robinhood perpetual   | `{BASE}-PERP.LIGHTER_ROBINHOOD`         | `SNDK-PERP.LIGHTER_ROBINHOOD`                | Raw venue symbol `SNDK`.                                                                |
| Robinhood spot        | `{BASE}/{QUOTE}-SPOT.LIGHTER_ROBINHOOD` | `SNDK/USDG-SPOT.LIGHTER_ROBINHOOD`           | Raw symbol `SNDK/USDG`.                                                                 |

Suffixes separate perpetual (`-PERP`), spot (`-SPOT`), and binary option (`-{MARKET_ID}-BO`) listings;
outbound requests strip them and use the cached `market_index`. Spot symbols retain the venue pair.

## Deployments and environments

| Deployment | Environment | REST URL                              | WebSocket URL                              | L2 signing chain ID | Settlement | Default venue       |
| ---------- | ----------- | ------------------------------------- | ------------------------------------------ | ------------------- | ---------- | ------------------- |
| Lighter    | Mainnet     | `https://mainnet.zklighter.elliot.ai` | `wss://mainnet.zklighter.elliot.ai/stream` | 304                 | USDC       | `LIGHTER`           |
| Lighter    | Testnet     | `https://api.testnet.lighter.xyz`     | `wss://api.testnet.lighter.xyz/stream`     | 300                 | USDC       | `LIGHTER`           |
| Robinhood  | Mainnet     | `https://api.rh.lighter.xyz`          | `wss://api.rh.lighter.xyz/stream`          | 466324              | USDG       | `LIGHTER_ROBINHOOD` |
| Robinhood  | Testnet     | `https://api.rh-testnet.lighter.xyz`  | `wss://api.rh-testnet.lighter.xyz/stream`  | 300                 | USDG       | `LIGHTER_ROBINHOOD` |

These chain IDs are Lighter L2 signing-domain values, not EVM network chain IDs.

`LighterDeployment::Lighter` or `Robinhood` and `LighterEnvironment::Mainnet` or `Testnet` set the default
URLs, chain ID, settlement currency, venue, and attribution policy. Both testnets use chain ID 300;
the adapter never infers deployment behavior from that ID.

URL overrides for private gateways or local test fixtures affect only transport, preserving deployment
signing, settlement currency, and attribution. They also preserve the selected credential namespace.
Use REST and WebSocket URLs for the same deployment and environment as the credentials.
Both configs default to mainnet; set `environment` explicitly for testnet.

The data client appends `readonly=true` to its WebSocket URL. This query parameter does not prevent
authenticated order writes. Execution configs reject `readonly=true` URLs before startup; use the data
client alone when observing the market without trading. Other execution URL overrides remain unchanged.

Set `proxy_url` to an absolute `http://` or `https://` URL for both transports. Scheme-less addresses and
SOCKS proxies are rejected before startup. Proxy credentials are omitted from validation errors.

### Custom venue identity

Set `venue` on both client configs for distinct Nautilus identities across Lighter-protocol endpoints.
It scopes instruments, cache entries, message topics, socket state, and execution routing without changing
deployment protocol behavior.

The factory name remains `LIGHTER` for compatibility. `ClientId` names the client registration and accepts
custom names. For Robinhood routing by `ClientId`, register as `LIGHTER_ROBINHOOD`; both language examples
derive this from `LIGHTER_DEPLOYMENT`.

Nautilus routes account commands by issuer, so the `account_id` issuer must match the resolved venue:
`LIGHTER_RH_ALT` requires an ID such as `LIGHTER_RH_ALT-001`. Custom venues do not enable custom
chain IDs or attribution.

Execution venue names cannot contain hyphens because the first hyphen in `account_id` separates the
issuer from the account name. Use underscores, as in `LIGHTER_RH_ALT`, when pairing data and execution.

## Account and API key setup

Public data needs no account. Private streams and execution require an account index, API key index,
and private key from the same deployment and environment:

| Deployment | Environment | Account and API key page                                        | Account issuer      | Credential prefix             |
| ---------- | ----------- | --------------------------------------------------------------- | ------------------- | ----------------------------- |
| Lighter    | Mainnet     | [Lighter Mainnet](https://app.lighter.xyz/apikeys)              | `LIGHTER`           | `LIGHTER_*`                   |
| Lighter    | Testnet     | [Lighter Testnet](https://testnet.app.lighter.xyz/apikeys)      | `LIGHTER`           | `LIGHTER_TESTNET_*`           |
| Robinhood  | Mainnet     | [Robinhood Mainnet](https://robinhoodchain.lighter.xyz/apikeys) | `LIGHTER_ROBINHOOD` | `LIGHTER_ROBINHOOD_*`         |
| Robinhood  | Testnet     | [Robinhood Testnet](https://rhctestnet.lighter.xyz/apikeys)     | `LIGHTER_ROBINHOOD` | `LIGHTER_ROBINHOOD_TESTNET_*` |

Do not mix accounts or keys across rows, even between testnets with signing chain ID 300.

### Testnet setup

Fund the account on the deployment you plan to use before registering an API key.

- **Lighter Core Testnet.** Replace the example address with your wallet's public address. Call
  the faucet once per address to create the trading account and credit test USDC.

  ```bash
  LIGHTER_SETUP_L1_ADDRESS="0xYOUR_ETHEREUM_ADDRESS"

  curl -fsS --get "https://api.testnet.lighter.xyz/api/v1/faucet" \
    --data-urlencode "l1_address=${LIGHTER_SETUP_L1_ADDRESS}"
  ```

  After a successful request, allow about a minute for the account to appear in the
  [account lookup](#find-the-account-index). If the request fails, check the lookup before retrying.
  Once the account appears, [create an ECDSA key](#create-an-ecdsa-key). See
  [Lighter's faucet instructions](https://docs.lighter.xyz/developers/binary-options/deploy-tutorial#id-1.-install-and-configure).
- **Robinhood Testnet.** Connect your wallet in the [Robinhood Testnet app](https://rhctestnet.lighter.xyz).
  If you need a funded test account, ask Lighter for the Robinhood Testnet funding steps through the
  channels in its [developer guide](https://docs.lighter.xyz/developers/readme). Once the account shows
  available test USDG, use the Robinhood Testnet REST URL for the [account lookup](#find-the-account-index)
  and [create an ECDSA key](#create-an-ecdsa-key) for that account.

A Core Testnet hard reset clears accounts, balances, and keys. After a reset, repeat funding, account
lookup, and key registration. See
[Lighter's testnet environments guide](https://docs.lighter.xyz/developers/getting-started/environments#ethereum-contracts-testnet-sepolia).

Both clients default to Mainnet. Set `environment` to Testnet and select the same deployment on both
clients as shown in the [configuration example](#configuration-example). In Python, use
`LighterEnvironment.TESTNET` with `LighterDeployment.LIGHTER` or `LighterDeployment.ROBINHOOD`.
Use the matching [testnet credential variables](#api-credentials) for private streams and execution.
Check the [tester defaults](#examples) before running an example.

### Find the account index

1. Sign in to the target deployment. Select or create the trading account and intended sub-account
   before generating its API key.
1. Follow Lighter's [account-index lookup](https://docs.lighter.xyz/api/account/accountsbyl1address)
   using the REST URL for your [deployment and environment](#deployments-and-environments).
   This example uses Lighter Core Testnet.

   ```bash
   LIGHTER_SETUP_API_URL="https://api.testnet.lighter.xyz"
   LIGHTER_SETUP_L1_ADDRESS="0xYOUR_ETHEREUM_ADDRESS"

   curl -sS --get \
     "${LIGHTER_SETUP_API_URL}/api/v1/accountsByL1Address" \
     --data-urlencode "l1_address=${LIGHTER_SETUP_L1_ADDRESS}"
   ```

   Read the selected `sub_accounts` entry's `index`. A wallet can own a main account and sub-accounts,
   each with separate indexes and keys.

### Choose an API key type

Use ECDSA for new keys on Lighter Core and Robinhood Chain. The adapter also accepts legacy Schnorr
keys on both deployments.

:::warning
Migrate Schnorr keys before January 15, 2027, the deprecation date for both deployments. Lighter
leaves the cutoff time and time zone unspecified, along with how it will handle in-flight Schnorr
transactions and whether it will accept existing Schnorr-signed API auth tokens after the cutoff.
See [Lighter's deprecation announcement](https://t.me/lighter_api_updates/220).
:::

Existing read-only tokens remain valid until their own expiry. A read-only token grants only `read.*`
scopes for either one account or the master account and its subaccounts. Lighter leaves creation of
new read-only tokens with Schnorr-signed auth after the cutoff unspecified. See
[read-only authentication](https://docs.lighter.xyz/developers/integration-guides/api-keys#read-only-authentication).

If your selected account already has a registered ECDSA key, skip to
[configuration](#configure-and-verify-the-key).

Use an unused API key index in `[4, 254]` when registering a key. Lighter reserves `[0, 3]` for its
apps, and Robinhood also reserves `157`. To list occupied slots, use `api_key_index=255` in the
[key lookup below](#configure-and-verify-the-key). Registering a key at an occupied index replaces
the previous key. See
[Lighter API keys](https://docs.lighter.xyz/developers/integration-guides/api-keys).

### Create an ECDSA key

- **Web app**. Open the selected account's API key page and choose **Generate API Key**. The Core app
  defaults to ECDSA. If the app offers a key type choice, select ECDSA. Approve registration with the
  account's L1 wallet. Save the generated L2 API private key and its slot before closing the dialog.
  Lighter does not display the private key again. Use the SDK if the app offers no ECDSA registration.
- **Python SDK**. Use `lighter-sdk` 1.3.3 or later and follow the
  [Python SDK example](https://docs.lighter.xyz/developers/integration-guides/ecdsa-api-keys#python-and-go).
  Generate a key with `lighter.create_api_key()` and initialize `SignerClient` with that private key at
  the chosen slot. Call `change_api_key()` with the new public key, the slot, and the account owner's L1
  key. Use the REST URL and L2 signing chain ID for the selected
  [deployment and environment](#deployments-and-environments).
- **Smart-contract wallet or multisig**. Follow Lighter's
  [on-chain registration procedure](https://docs.lighter.xyz/developers/integration-guides/ecdsa-api-keys#on-chain-smart-contract-wallets-multi-sig).

### Migrate a Schnorr key

1. List the keys on each deployment and environment you use with `api_key_index=255` in the
   [key lookup](#configure-and-verify-the-key). A `key_type` of `0` indicates Schnorr and `1` indicates
   ECDSA. If a record omits `key_type`, verify the key locally before replacing it.
1. Register a new ECDSA key at an unused index. Reapply any key restrictions to the new slot.
   Lighter does not carry restrictions over from the old slot.
1. Wait for `/apikeys` to return the new ECDSA address at that slot. Change the private key and API key
   index together, then restart the client. The client fetches the nonce for the new slot at startup.
1. Revoke the old key after all clients using it have switched. Follow
   [Lighter's migration procedure](https://docs.lighter.xyz/developers/integration-guides/ecdsa-api-keys#switching-key-types).

### Create a Schnorr key

Before January 15, 2027, you can generate a legacy key where the web app offers the **ECDSA** toggle.
Turn it off, approve registration with the account's L1 wallet, and save the API private key with 80 hex
digits (40 bytes) and its slot. To generate a legacy key programmatically, use `lighter.create_schnorr_api_key()`.
The SDK selects the registration transaction type from the generated public key. See
[Lighter's key-type guidance](https://docs.lighter.xyz/developers/integration-guides/ecdsa-api-keys#using-the-sdks).

### Configure and verify the key

1. Set `account_index`, `api_key_index`, and `private_key` directly or through
   [environment variables](#api-credentials). Use the registered L2 API private key in hex.
   Keep the L1 wallet private key out of Nautilus configuration and environment variables.
   The wallet key has the same hex format as an ECDSA API key, so its format cannot distinguish them.
   The Nautilus `account_id` is separate from the venue index. Use the table's issuer, such as
   `LIGHTER-001` or `LIGHTER_ROBINHOOD-001`.
1. Wait for the registered key to appear at the selected account and API key index.

   ```bash
   LIGHTER_SETUP_ACCOUNT_INDEX="123456"
   LIGHTER_SETUP_API_KEY_INDEX="4"

   curl -sS --get \
     "${LIGHTER_SETUP_API_URL}/api/v1/apikeys" \
     --data-urlencode "account_index=${LIGHTER_SETUP_ACCOUNT_INDEX}" \
     --data-urlencode "api_key_index=${LIGHTER_SETUP_API_KEY_INDEX}"
   ```

The unauthenticated lookup returns public metadata. Success returns `"code": 200` and a row with the
selected indexes.

- **ECDSA**. Check for `key_type: 1` and the expected `0x` address in `public_key`, ignoring the case of
  its hex digits. Core uses `LIGHTER_L2_ECDSA_V1` and Robinhood Chain uses `LIGHTER_RH_ECDSA_V1` in both
  environments. See [Lighter's address derivation](https://docs.lighter.xyz/developers/integration-guides/ecdsa-api-keys#how-the-api-shows-ecdsa-keys)
  or use the [adapter's verification](#ecdsa-verification).
- **Schnorr**. Check for `key_type: 0` when the field is present. In the Python SDK, initialize
  `SignerClient` with the selected REST URL, L2 signing chain ID, account index, and
  `api_private_keys={api_key_index: private_key}` using your configured L2 API key. Call `check_client()`
  locally. A return value of `None` means the derived Schnorr public key matches `public_key` at that slot.

:::warning
Lighter API keys authorize trading, private account access, and some withdrawal operations. Store
the private key in a secret manager or protected environment configuration. Keep both your L1 wallet
key and L2 API private key out of repositories, logs, and support messages.
:::

## Integrator attribution

The execution client attributes create and modify transactions to NautilusTrader's
[integrator accounts](https://docs.lighter.xyz/developers/integration-guides/partner-attribution):
`723813` on Lighter Mainnet and `17725` on Robinhood Mainnet.
This covers every tier, including Standard, and every order in a list. Maker and taker integrator fees are zero.

On both mainnets, non-maker-only keys submit `ApproveIntegrator` at startup with an L2 signature and
zero maximum fees. No L1 signature is required. The [partner attribution requirements](https://docs.lighter.xyz/developers/integration-guides/partner-attribution#requirements)
allow zero-fee attribution on Standard accounts on both mainnets. Nonzero integrator fees require Plus or Advanced.

Both testnets send no integrator attributes and skip `ApproveIntegrator` at startup.

During startup on either mainnet, when account details are available, the execution client
attempts to apply the `NAUTILUS` referral code to the account's public L1 address using the
configured L2 API key. The call is best effort with a 10-second timeout, and failures do not block trading.
Selecting either mainnet opts the account into this attribution to support NautilusTrader development.
Both testnets skip referral attribution.

Lighter Mainnet's [referral program](https://docs.lighter.xyz/programs/referral-program) offers eligible
referred users a 10% trading fee discount, paid as rebates. The venue determines referral acceptance and eligibility.

Attribution follows the typed deployment and environment, regardless of custom venue names.

Maker-only keys on both mainnets cannot submit `ApproveIntegrator` and skip approval at startup.
Before trading, approve the integrator with a non-maker-only key on the same account; approval is account-scoped.

### Revoking the approval

To revoke approval on either mainnet when leaving the adapter, send `ApproveIntegrator` with
`approval_expiry = 0` and zero maximum fees. The next execution-client startup with a non-maker-only
key renews zero-fee approval on every tier of either mainnet. The commands below support Lighter only,
not Robinhood, and select Mainnet by default.

```bash
export LIGHTER_API_KEY_INDEX=5
export LIGHTER_API_SECRET=REPLACE_ME
export LIGHTER_ACCOUNT_INDEX=123456
cargo run -p nautilus-lighter --bin lighter-integrator-revoke           # Lighter Mainnet
```

The command accepts at most one argument, `mainnet` (default) or `testnet`, and rejects unknown or extra
arguments.

Script source:
[`crates/adapters/lighter/bin/integrator_revoke.rs`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/adapters/lighter/bin/integrator_revoke.rs).

```python
# Python (PyO3 binding) - reads the same env vars as the Rust bin
from nautilus_trader.adapters.lighter import revoke_lighter_integrator

print(await revoke_lighter_integrator())  # Lighter Mainnet (default)
```

- **Rust command**: Displays the action and waits for confirmation before it contacts the venue. Only Enter
  on an empty line confirms. On any other text or at the end of input, it sends nothing and exits with an
  error. Abort with `Ctrl+C` if the action is wrong.
- **Python binding**: Does not prompt. Review the active environment variables before calling it.

#### Checking the result

Both return once the venue accepts the transaction. A submitted revocation is
[not proof that the venue executed it](https://docs.lighter.xyz/developers/getting-started/core-concepts#transaction-lifecycle).
Look up the transaction hash from the output on the selected network's
[REST URL](#deployments-and-environments):

```bash
curl "https://mainnet.zklighter.elliot.ai/api/v1/tx?by=hash&value=TX_HASH"
```

The [`status`](https://docs.lighter.xyz/developers/reference/data-structures-constants-and-errors#transaction-status-mapping)
is `2` when the venue executed the transaction, `0` when it failed, and `1` or `3` while it is pending.
With status `2`, an error in the `ae` field of `event_info` also means that the revocation failed.

If the submission fails, the outcome can be unknown. The error of the Rust command names the transaction
hash and nonce. Follow
[Retrying safely](https://docs.lighter.xyz/developers/getting-started/core-concepts#retrying-safely) before
you retry.

## Data subscriptions

| Data type            | Sub.         | Snapshot | Hist. | Nautilus type       | Notes                                                                             |
| -------------------- | ------------ | -------- | ----- | ------------------- | --------------------------------------------------------------------------------- |
| Instrument metadata  | Cache replay | ✓        | -     | `InstrumentAny`     | Loaded from `orderBookDetails` and opt-in `events`.                               |
| Order book deltas    | ✓            | ✓        | -     | `OrderBookDeltas`   | `L2_MBP`; history *Not supported by Lighter*.                                     |
| Order book depth     | ✓            | -        | -     | `OrderBookDepth`    | Live top-10; REST *Not currently implemented*.                                    |
| Order book snapshots | -            | ✓        | -     | `OrderBook`         | REST snapshot; aggregates up to 250 orders per side.                              |
| Quote ticks          | ✓            | -        | -     | `QuoteTick`         | Live BBO; history *Not supported by Lighter*.                                     |
| Trade ticks          | ✓            | -        | ✓     | `TradeTick`         | WebSocket trades; `recentTrades` (perp/spot) or `trades` (binary options).        |
| Bars                 | ✓            | -        | ✓     | `Bar`               | Perp and spot candle stream and REST history; rejected for binary options.        |
| Mark prices          | ✓            | -        | -     | `MarkPriceUpdate`   | Perp market stats stream.                                                         |
| Index prices         | ✓            | -        | -     | `IndexPriceUpdate`  | Market and spot stats streams.                                                    |
| Funding rates        | ✓            | -        | ✓     | `FundingRateUpdate` | Current estimates and REST hourly history.                                        |
| Instrument status    | REST / WS    | ✓        | -     | `InstrumentStatus`  | `orderBookDetails` (perp/spot) and `bo_market_stats` + `events` (binary options). |
| Instrument close     | ✓            | -        | -     | `InstrumentClose`   | Binary options final settlement; held when an execution close barrier is active.  |

### Order book data

Book-delta and depth subscriptions reject types other than `BookType::L2_MBP` before subscribing.

Only `subscribed/order_book` initializes the WebSocket book. Until it arrives, the adapter drops
`update/order_book` frames and emits no book data because incrementals omit unchanged levels.

Depth and deltas share the WebSocket `order_book` stream. Each accepted snapshot or incremental
update produces a refreshed top-10 depth view.

### Bars

Bars require `EXTERNAL` aggregation and `LAST` prices. The adapter does not expose the venue's
`mark_price_candle` stream.

Bar subscriptions use `candle/{market_id}/{resolution}`, with open-candle updates batched every 500 ms
when trades occur. The adapter emits one closed-period `Bar` only when the candle start timestamp
advances. Reconnect and unsubscribe clear the in-progress cache.

REST and WebSocket support `1m`, `5m`, `15m`, `30m`, `1h`, `4h`, `12h`, and `1d`. For weekly bars, aggregate
shorter periods: subscriptions reject `1w` locally. REST requests accept it, but Lighter Mainnet returns
`20001 invalid param`, and the [REST schema](https://docs.lighter.xyz/api/candlesticks/candles) omits it.

REST history includes completed bars whose close falls within the inclusive request bounds.
Each bar stores the candle open in `ts_event` and the exact close in `ts_init`.

REST history skips gap rows with missing, null, or nonpositive OHLC values. Later valid rows still load.

Set `LighterCandlesQuery.merge_mark_price` to `true` to merge mark-price samples into REST trade candles.
`LighterCandle` keeps optional uppercase `O`, `H`, `L`, and `C` fields for unadjusted prices that differ
from lowercase OHLC. Nautilus bar history uses lowercase OHLC and leaves the option unset.

### Instrument status, close, and trades

- **Instrument status**: For perpetual and spot instruments, `subscribe_instrument_status` replays cached
  `orderBookDetails` status or fetches a REST snapshot. For binary options, `subscribe_instrument_status`
  and `subscribe_instrument_close` share the `bo_market_stats/{market_id}` status stream,
  refreshed `/api/v1/events` definitions (including `is_frozen`), and trading-window boundaries to map
  pre-open (`PreOpen`), active trading (`Trading`), freeze/unfreeze (`Pause` / `Trading`), window expiry
  and `waiting-for-settlement` (`Close`), `in-settlement` (`PostClose`), and `settled`
  (`NotAvailableForTrading`). Unknown venue statuses emit no `InstrumentStatus` and log a warning.
  Because `bo_market_stats` omits `is_frozen`, freeze and unfreeze transitions update on `/api/v1/events`
  refreshes (`update_instruments_interval_mins`, reconnect, and explicit instrument requests); lower
  `update_instruments_interval_mins` for tighter refresh cadence on short-lived windows.
- **Instrument close**: `subscribe_instrument_close` applies to binary options only and rejects other
  instruments. Final `InstrumentClose` emits only after REST confirms `settled` with an in-range
  `settlement_price` (never from window expiry or a provisional `outcome` alone). Data-only nodes and
  channels without a binary-options-enabled execution client publish `InstrumentClose` immediately upon
  REST confirmation. On a shared execution channel, each registered execution client must reconcile
  terminal orders and native fills, verify settlement receipts against its exposure, and authorize
  the same final YES price before the close can publish.
- **Trades**: Trade subscriptions use the public WebSocket stream and exclude `market-settlement` rows.
  Perpetual and spot trade history fetches up to 100 recent trades from public `/api/v1/recentTrades`
  without credentials or pagination. Binary option trade history always paginates public `/api/v1/trades`
  with `type=trade` (also filtering `market-settlement` locally) so open and closed books remain queryable
  even when `recentTrades` is empty. Both history paths filter the fetched trades to the inclusive request
  bounds and use venue trade time for both `ts_event` and `ts_init`.

See [Funding rates](#funding-rates) for live and historical funding semantics.

### Data request results

While the data event receiver is open, the data client completes each accepted request for instruments, book
snapshots, trades, bars, or funding rates exactly once, with its original request ID:

- **Success**: The client emits a response. An empty bars or funding rates response means that no rows matched. For
  perpetual and spot trades, it means that no recent trade matched, because the request covers recent trades only.
- **Failure**: The client emits `DataRequestFailed` with the reason. This includes a venue error, and a
  `request_instrument` call for an unlisted instrument or for a binary option while `binary_options` is unset.
- **Shutdown**: Stopping, disconnecting, resetting, or disposing of the client cancels pending requests. Each
  one completes with `DataRequestFailed` and without data. If the result of a request is already complete at that
  moment, the client can still deliver the response instead.

The client refuses a request it cannot start, such as a bar request for an instrument it has not loaded, or any
new request between shutdown and reconnection. The data engine completes a refused request as failed.

A failure other than a cancellation can carry data:

- **Bars and funding rates**: The failure includes any rows from completed pages, oldest first and within the
  request `limit`. No page is missing between these rows, only the end of the range. To continue a request that
  set `start`, move `start` to just after the `ts_init` of the last row, and subtract the received rows from any
  `limit`. A repeat of the whole range delivers the same rows again.
- **Trades, instruments, and book snapshots**: The failure includes no data. Binary option trade pages arrive
  newest first, so a partial result would lack the older trades. When binary option discovery fails,
  `request_instruments` publishes no definitions.

### Unsupported data requests

`request_quotes` is not implemented: the adapter's REST endpoints provide no timestamped quote snapshot
or history suitable for `QuoteTick`. Subscribe to WebSocket `ticker` for live best bid and offer data.

`request_book_depth` is not implemented: REST books lack the venue timestamp for `OrderBookDepth.ts_event`.
Use `subscribe_book_depth` for live depth or `request_book_snapshot` for a REST `OrderBook` snapshot.

## Order book recovery

### Sequence validation

Each incremental update's `begin_nonce` must match the previous book's `nonce`. A mismatch suppresses
book output and starts an unsubscribe/subscribe replacement.

The venue's `offset` is not a continuity counter: it can skip values and change across servers on
reconnect. See the [Lighter order book contract](https://docs.lighter.xyz/api/websocket#order-book).

### Snapshot requirements

After an initial or replacement subscription write completes, the adapter waits up to
`book_snapshot_timeout_secs` (default 10 seconds) for a typed `subscribed/order_book` snapshot.
Set `0` to disable the deadline.

A missing snapshot starts or retries recovery, even after `Already Subscribed` or a control acknowledgement.
Control acknowledgements release subscription slots but do not complete recovery.

Output resumes only when a matching snapshot replaces cached levels. An empty snapshot clears the book.

### Retry limits and reconnects

Each recovery episode makes up to eight replacement attempts within 180 seconds, with exponential backoff and jitter.
It then retries with exponential backoff in [1 minute, 15 minutes] until accepting a snapshot.
Replacement unsubscribe and subscribe writes use the same connection.

Reconnect retires obsolete subscription generations but preserves recovery and its remaining budget.
If recovery exhausted that budget and is waiting, it retries immediately on the new connection.

### Consumers and persistent failures

Deltas and depth share a recovery episode for each market:

- Removing one consumer preserves the other.
- Removing the final consumer cancels pending writes and snapshot waits.
- Shutdown cancels all owned work.

Recovery never ends in a failed state. Rejected replacements and subscriptions replayed after reconnect keep
retrying at the growing interval. A late snapshot still restores the book.

A venue rejection attributed to the book (`30012`, `23001`, or `30005`) fails a waiting initial
subscribe call, even during recovery. The adapter keeps subscribing only if another consumer remains. Later
subscriptions start afresh, and other markets recover independently.

See [Order book recovery ownership](../developer_guide/adapters.md#order-book-recovery-ownership)
for the shared recovery machinery and adapter responsibilities.

### Live recovery validation

`lighter-book-stress` checks synchronization and recovery on six Lighter mainnet perpetual books without
submitting orders. It checks the stream contract, including nonce increases within each snapshot episode,
and compares the best 20 levels against an independent feed reconstruction.

From the repository root, run:

```bash
CARGO_BUILD_JOBS=16 bash scripts/strip-adapter-env.bash \
  cargo test -p nautilus-lighter --features examples --test lighter-book-stress -- --timeout 10 --rounds 12
```

`--scenario` selects the run:

- `churn` (default): checks recovery without reconnects, then rotates nonce gaps, dropped and
  delayed snapshots, rejected replacements, reconnects, and a restart during recovery.
- `initial`: drops each book's first snapshot, in a fresh session per round.
- `boundaries`: rejects every attempt in the retry budget, then checks the retry ceiling, a
  reconnect that ends the ceiling wait, unsubscribe during recovery, and shutdown during a reconnect.

`--timeout` sets the snapshot timeout in seconds (`0` disables deadlines), and
`--rounds` sets the number of rounds (12 by default).

The harness requires the mainnet WebSocket stream and the public `orderBooks` and `orderBookDetails`
APIs. See [Stress harnesses](../developer_guide/spec_data_testing.md#stress-harnesses) for the shared
flags and output format.

## Order capabilities

The capability tables in this section cover perpetuals and spot; see
[Binary options](#binary-options) for binary option order support and validation.

### Order identification

Lighter uses a numeric venue order index and caller-supplied `client_order_index`. The adapter derives a
positive 31-bit index from Nautilus `ClientOrderId` and probes forward on collision. Lighter reserves zero for
orders without a client index.

**Live queries**: use the venue order ID for active and terminal history. Before that ID is known,
the derived client index can query only active orders. Assigning the caller's client order ID requires
a registered binding to the selected index. Otherwise, reports use an exact venue binding's client
order ID or the unique venue order ID as an external client order ID. Duplicate active matches fail as ambiguous.

**Restart recovery**: probed indexes cannot be re-derived. Before translating order and fill reports,
reconciliation restores the actual client index through the cache's venue-order-ID mapping. The order
must be in scope, and the cache must retain that mapping. Open cached orders return to active tracking;
terminal orders use bounded replay tracking.

Recovery never infers a client order ID from the integer alone. Without a recoverable binding, reports use
the unique venue order ID as an external client order ID.

### Order types

| Order type             | Perpetuals | Spot | Notes                                                   |
| ---------------------- | ---------- | ---- | ------------------------------------------------------- |
| `MARKET`               | ✓          | ✓    | Cap derived from cached far-side quote + slippage.      |
| `LIMIT`                | ✓          | ✓    | Requires a limit price.                                 |
| `STOP_MARKET`          | ✓          | -    | Perp only; cap derived from `trigger_price` + slippage. |
| `STOP_LIMIT`           | ✓          | -    | Perp only; maps to Lighter stop-loss limit orders.      |
| `MARKET_IF_TOUCHED`    | ✓          | -    | Perp only; cap derived from `trigger_price` + slippage. |
| `LIMIT_IF_TOUCHED`     | ✓          | -    | Perp only; maps to Lighter take-profit limit orders.    |
| `MARKET_TO_LIMIT`      | -          | -    | *Not supported by Lighter*.                             |
| `TRAILING_STOP_MARKET` | -          | -    | *Not supported by Lighter*.                             |
| `TRAILING_STOP_LIMIT`  | -          | -    | *Not supported by Lighter*.                             |
| `TWAP`                 | -          | -    | *Not currently implemented*; no Nautilus mapping.       |

Conditional orders require `trigger_price`. The adapter rejects missing triggers, triggers that
truncate to `0` ticks at instrument price precision, and all spot and binary option conditional
orders.

Lighter requires a worst-acceptable `price` for market-style orders. The cap starts from:

- `MARKET`: cached ask for buys, bid for sells. Without a cached `QuoteTick`, the order is denied.
  For binary options, the reference quote must lie strictly inside `(0, 1)` in YES price units;
  after slippage and rounding, the worst price clamps to `[1, settlement_cap - 1]` venue ticks.
- `STOP_MARKET` and `MARKET_IF_TOUCHED`: `trigger_price`.

`market_order_slippage_bps` (default 50 bps) adjusts the cap before rounding to instrument price precision:
up for buys, down for sells. Override it with `SubmitOrder.params["market_order_slippage_bps"]`.
The same key in `SubmitOrderList.params` applies to each order. For `STOP_MARKET` and
`MARKET_IF_TOUCHED` amendments, set it in `ModifyOrder.params`.
The config default and present overrides must be integers in `[0, 10_000)` bps. Invalid config defaults
fail client construction. Floats, strings, negative values, `null`, and out-of-range overrides cause
local denial before signing or dispatch. An absent override uses the config value.

### Contingent orders

| Feature                  | Perpetuals | Spot | Notes                                                      |
| ------------------------ | ---------- | ---- | ---------------------------------------------------------- |
| Stop-loss market         | ✓          | -    | `STOP_MARKET` maps to Lighter `STOP_LOSS`.                 |
| Stop-loss limit          | ✓          | -    | `STOP_LIMIT` maps to Lighter `STOP_LOSS_LIMIT`.            |
| Take-profit market       | ✓          | -    | `MARKET_IF_TOUCHED` maps to Lighter `TAKE_PROFIT`.         |
| Take-profit limit        | ✓          | -    | `LIMIT_IF_TOUCHED` maps to `TAKE_PROFIT_LIMIT`.            |
| Trigger price            | ✓          | -    | Required for every supported conditional order.            |
| Trigger source selection | -          | -    | *Not supported by Lighter*; mark-price triggers only.      |
| Grouped order lists      | ✓          | -    | Native OTO, OCO, and OTOCO groups.                         |
| OCO / OTO orders         | ✓          | -    | Same-market groups with SL/TP children.                    |
| Bracket orders           | ✓          | -    | OTO parent with OCO-linked conditional exits.              |
| `CreateGroupedOrders`    | ✓          | -    | One signed transaction and nonce for every leg in a group. |

Use `submit_order_list` for native groups. Lighter's
[`CreateGroupedOrders`](https://docs.lighter.xyz/developers/integration-guides/signing-transactions#stop-loss-and-take-profit)
relationships map to Nautilus as follows:

| Lighter grouping | Venue code | Nautilus parent | Nautilus children or siblings                                      |
| ---------------- | ---------- | --------------- | ------------------------------------------------------------------ |
| OTO              | 1          | `OTO`           | One child referencing the parent, with no sibling contingency.     |
| OCO              | 2          | None            | Two reciprocally linked `OCO` siblings.                            |
| OTOCO            | 3          | `OTO`           | Two children referencing the parent, reciprocally linked as `OCO`. |

Nautilus has no separate OTOCO type. OTO and OCO relationships require explicit mapping because the venue
and Nautilus numeric codes differ.

#### Group requirements

- All legs use one perpetual instrument, strategy, and order-list ID, with unique client order IDs.
- An OTO parent uses `MARKET` or `LIMIT`. Its children oppose the parent, use `reduce_only`, and
  request the same quantity as the parent.
- OCO siblings use `reduce_only` and share the same side and quantity. The pair contains one stop-loss
  (`STOP_MARKET` or `STOP_LIMIT`) and one take-profit (`MARKET_IF_TOUCHED` or `LIMIT_IF_TOUCHED`).

| Group leg                             | Venue expiry                                       |
| ------------------------------------- | -------------------------------------------------- |
| `MARKET` parent or `IOC` limit parent | `0`                                                |
| Other `LIMIT` parent                  | Same expiry as the children                        |
| Conditional child or OCO sibling      | Shared nonzero expiry for all children or siblings |

Default 28-day expiries share one timestamp. `DAY` and native `GTD` legs keep their own deadlines.
The adapter denies groups with different nonzero expiries, such as a `DAY` limit entry with
`GTC` bracket exits.

A `DAY` bracket's untriggered exits expire at UTC midnight, even if its position remains open.

The wire shapes follow the [Go SDK validation](https://github.com/elliottech/lighter-go/blob/9d38261d1a4cc5c7211b383ba07a4d6e41604708/types/txtypes/create_grouped_orders.go).
The adapter also requires reduce-only OTO children and matching requested quantities to preserve Nautilus exit semantics.

For a native bracket, select `OCO` exits and a conditional take-profit. The default `OrderFactory.bracket`
uses `OUO` exits and a plain `LIMIT` take-profit, so the adapter rejects it. It does not replace quantity
updates with cancellation or convert resting limits to triggered take-profits.

For `ExecTester`, set `enable_brackets=True`, `bracket_contingency_type=ContingencyType.OCO`, and
`bracket_tp_order_type=OrderType.MARKET_IF_TOUCHED`. The Lighter execution tester examples select
these exit types; enable brackets to test them.

#### Child activation and sizing

Parent execution activates and sizes OTO/OTOCO children. Until then, their wire base amount is zero,
but reports for Nautilus-submitted held children retain the requested quantity. Venue quantity changes
emit `OrderUpdated`.

Held children cannot be modified at zero venue quantity. The adapter provides neither full-fill
release control nor independent pro rata sizing.

#### Cancellation behavior

Lighter OCO cancels the sibling when an SL/TP order **triggers**, even if unfilled. Nautilus OCO requests
peer cancellation on fill or cancellation. The adapter preserves venue timing without recreating the sibling.
Event ordering can delay cancellation delivery. See
[Native child fills and position reconciliation](#native-child-fills-and-position-reconciliation).

`cancel_order` on a live Nautilus OCO leg also requests cancellation of its live peer. These are two independent
transactions that can succeed or fail separately: Lighter's single-order cancellation leaves the peer open.

The target leg can be canceled [before acceptance](#cancel-before-acceptance) once its group is sent. Its peer
needs a known venue binding or retained grouped submission index. `batch_cancel_orders` also includes live OCO
peers, submitting each selected order once.

:::warning
Keep `StrategyConfig.manage_contingent_orders = false` (the default) for native groups. Enabling
local contingency management can resize children independently of the venue or cancel a triggered,
unfilled exit when the venue cancels its OCO peer.
:::

#### Trigger events and relationship recovery

Conditional orders use
[mark-price triggers](https://docs.lighter.xyz/trading/order-types-and-matching#trigger-conditions).
Conditional limits emit `OrderTriggered`. Market-style conditionals fill without an intermediate `TRIGGERED`
state, following Nautilus semantics.

Local order context or cached venue bindings preserve Nautilus client, parent, and linked IDs after Lighter
clears parent links on activation. A fresh client restores cached ownership before its first private-stream
order or fill.

Triggered conditional limits retain their Nautilus type and last known trigger price. External
ones without a recoverable trigger price report as working `LIMIT` orders.

After triggering, price and quantity modifications send zero trigger price. Changing it again is unsupported.

### Order options

| Option           | Perpetuals | Spot | Notes                                                                     |
| ---------------- | ---------- | ---- | ------------------------------------------------------------------------- |
| `post_only`      | ✓          | ✓    | Maps to Lighter's post-only time-in-force.                                |
| `reduce_only`    | ✓          | -    | Passed through to `CreateOrder`; use only to reduce an existing position. |
| `quote_quantity` | -          | -    | *Not supported by Lighter*; submit base quantity instead.                 |
| `display_qty`    | -          | -    | *Not supported by Lighter*; no iceberg display quantity field.            |

### Adapter order params

| Param                                      | Perpetuals | Spot | Notes                                                |
| ------------------------------------------ | ---------- | ---- | ---------------------------------------------------- |
| `market_order_slippage_bps`                | ✓          | ✓    | Overrides the config default for market-style caps.  |
| `self_trade_behavior_mode`                 | ✓          | ✓    | Selects the action on self-trade.                    |
| `self_trade_equality_mode`                 | ✓          | ✓    | Selects the account scope for self-trade prevention. |
| `post_only` through `SubmitOrder.params`   | -          | -    | *Not currently implemented*; use the order flag.     |
| `reduce_only` through `SubmitOrder.params` | -          | -    | *Not currently implemented*; use the order flag.     |

#### Self-trade prevention

Self-trade params accept case-insensitive strings on `SubmitOrder` and `SubmitOrderList`:

- `self_trade_behavior_mode`: `expire_maker` (default), `expire_taker`, `cancel_both`, or `reduce`.
- `self_trade_equality_mode`: `account_index` (default) or `master_account_index`. Master-account equality
  also prevents matches between subaccounts of the same master account.

The adapter sends both defaults explicitly. Each native group uses one pair for all legs.
Unknown names, non-string values, and `reduce` with `master_account_index` deny the order before
submission. Non-default modes require zero integrator fees, which the adapter uses.

Robinhood Mainnet can still reject non-default modes with `21159` (nonzero fees), even with zero integrator
fees. Use the default modes unless the venue permits the requested settings for the account.
A rejection that echoes the request ID rejects that request's orders. Rejections with neither a request
ID nor a transaction hash can leave concurrent or batched submissions unresolved. Restart and reconcile
venue state before managing affected orders again.

**Reduction**: `reduce` nets overlapping quantities without a fill. Working-order quantities and
reports show the remainder plus actual fills; price-only amendments preserve this quantity.

**Amendments**: modify requests omit the self-trade modes. For perpetual limit orders amended to take
a resting order from the same account, price-only and combined price/quantity changes use
`expire_maker`, regardless of the submitted behavior. These cases remain unverified:

- Quantity-only changes and amended maker behavior.
- Equality-scope persistence.
- Spot and conditional amendments.

### Time in force

| Time in force  | Perpetuals | Spot | Notes                                                                         |
| -------------- | ---------- | ---- | ----------------------------------------------------------------------------- |
| `GTC`          | ✓          | ✓    | Limit-style uses `GoodTillTime`; market-style uses `IOC`.                     |
| `DAY`          | ✓          | ✓    | Limit and conditional orders only. Expiry is the next UTC midnight.           |
| `GTD`          | ✓          | ✓    | Limit and conditional orders only; see [GTD policy](#gtd-policy).             |
| `IOC`          | ✓          | ✓    | Plain `MARKET`/`LIMIT` use expiry `0`; conditional limit uses trigger expiry. |
| `FOK`          | -          | -    | *Not supported by Lighter*.                                                   |
| `AT_THE_OPEN`  | -          | -    | *Not supported by Lighter*.                                                   |
| `AT_THE_CLOSE` | -          | -    | *Not supported by Lighter*.                                                   |

`MARKET`, `STOP_MARKET`, and `MARKET_IF_TOUCHED` use venue `ImmediateOrCancel` because Lighter rejects
market-style `GoodTillTime`. Nautilus time-in-force support and expiry depend on order type:

- Plain `MARKET` accepts only Nautilus `GTC` or `IOC` and uses `OrderExpiry = 0`.
- Conditional market orders retain positive expiry until triggering. The adapter rejects Nautilus
  `IOC` for them because Lighter reserves IOC for post-trigger execution.
- Conditional limit orders accept Nautilus `IOC`: the trigger rests with positive expiry, then
  the child executes as `ImmediateOrCancel`.

Without an explicit GTD expiry, limit-style `GTC` and `GTD`, conditional `GTC`, and conditional
limit-style `IOC` use now plus 28 days. Lighter rejected `-1` in these paths with `21711 invalid expiry`.

The adapter sets the native `DAY` expiry even when `use_gtd = false`. It denies an order when less
than five minutes and one second remain to its deadline at preparation or signing.
Reports map `DAY` orders with venue `GoodTillTime` or `PostOnly` to `GTD` with `expire_time`.
Reports with venue `ImmediateOrCancel` show `IOC` and omit `expire_time`, including for
conditional market orders with a trigger expiry.

#### GTD policy

With `use_gtd = true` (default), the strategy's `expire_time` sets venue order expiry.
The adapter accepts lifetimes in `[5 minutes + 1 second, 30 days]` when it prepares the order.
The extra second allows for signing and transport. If your caller sets expiry in whole minutes,
use at least six minutes; an expiry exactly five minutes ahead is denied.

For shorter lifetimes, set `use_gtd = false` only with `manage_gtd_expiry = true` on the submitting strategy.
The local GTD manager requests cancellation at strategy expiry; without it, orders can rest until the
28-day venue fallback.

Limit-style orders keep wire time-in-force `GoodTillTime`: Lighter has no `GoodTillCancel`, so
`use_gtd = false` changes their expiry rather than their wire time-in-force.

Local management skips the native 5-minute minimum but rejects expiries beyond 28 days, when the venue
would expire first. Use native GTD for longer lifetimes. Venue cancellation latency still delays removal.

### Execution instructions

| Instruction           | Perpetuals | Spot | Notes                                                     |
| --------------------- | ---------- | ---- | --------------------------------------------------------- |
| `post_only`           | ✓          | ✓    | Overrides the TIF and sends Lighter `PostOnly`.           |
| `reduce_only`         | ✓          | -    | Position-reducing flag for existing derivative positions. |
| Self-trade prevention | ✓          | ✓    | Behavior and account scope set through order params.      |

Use `post_only` on limit-style orders. The adapter does not synthesize maker-only market orders.
For binary options, `post_only` requires a resting `LIMIT` time in force (`GTC`, `GTD`, or `DAY`);
`LIMIT` `IOC` with `post_only` is denied pre-sign.

The adapter maps Lighter's `canceled-post-only` status to `OrderCanceled` after acceptance or fills,
otherwise to `OrderRejected` with `due_post_only=true`.

Lighter Mainnet testing confirms `reduce_only=true` closes perpetual positions. Lighter can drop invalid
reduce-only opens without an order report. See [Outcome recovery](#outcome-recovery).

### Advanced order features

| Feature            | Perpetuals | Spot | Notes                                                       |
| ------------------ | ---------- | ---- | ----------------------------------------------------------- |
| Order modification | ✓          | ✓    | Modify quantity, price, and trigger price on a live order.  |
| Bracket orders     | ✓          | -    | Native OTO parent with OCO-linked SL/TP exits.              |
| Iceberg orders     | -          | -    | *Not supported by Lighter*.                                 |
| Trailing stops     | -          | -    | *Not supported by Lighter*.                                 |
| Pegged orders      | -          | -    | *Not supported by Lighter*; no native pegged API type.      |
| TWAP orders        | -          | -    | *Not currently implemented*; no Nautilus mapping.           |
| Chase limit orders | -          | -    | *Not currently implemented*.                                |
| Atomic baskets     | -          | -    | *Not currently implemented*.                                |
| Leverage update    | ✓          | -    | Perp only; submits a signed `UpdateLeverage` tx.            |
| Native cancel-all  | ✓          | ✓    | Explicit account-wide cancellation through the Rust client. |
| Dead man's switch  | ✓          | ✓    | Automatic renewal or manual scheduling; see caveats below.  |

Venue
[chase limit orders and atomic baskets](https://docs.lighter.xyz/trading/order-types-and-matching#advanced-orders)
are not exposed. Ordinary transaction batches execute each child independently.

### Account-wide cancellation

Lighter's [`CancelAllOrders`](https://docs.lighter.xyz/developers/reference/wasm-signer#signcancelallorders) transaction
type 16 supports immediate and scheduled account-wide cancellation. The Rust execution client exposes
`LighterExecutionClient::cancel_all_orders_account()` for immediate cancellation and
`LighterExecutionClient::schedule_cancel(time)` to arm, replace, or revoke a schedule.
These methods require access to the concrete Rust execution client; `ExecutionClient` commands and
Python do not expose them.
`lighter-flatten` also uses immediate native account-wide cancellation.

The generic `CancelAllOrders` command retains its instrument and side filters and uses per-order
cancellations.

For low-level signing, set `CancelAllOrdersTxInfo.cancel_all_market_index` to scope an immediate
cancellation to one market. `None` and `255` select all markets. Both scheduled modes require
an all-market selector.

A direct execution-client `CancelOrder` for a cached terminal order still sends the venue-ID request.
A venue rejection emits `OrderCancelRejected` with the command ID and preserves the cached terminal state.
An acknowledgement keeps the command pending until transaction and order recovery resolve it.
Strategy cancellation methods filter closed orders before adapter dispatch.

:::warning
Account-wide cancellation affects **all open orders on the account**, across markets and strategies,
including orders absent from the local cache. It does not close positions. Use a dedicated account
when other applications also trade on Lighter.
:::

#### Manual scheduling

Use `schedule_cancel(time)` with:

- `Some(time)` to arm or replace a deadline: a Unix timestamp in milliseconds, five minutes to
  fifteen days after the local clock. Allow headroom for rate limiting, latency, and clock skew;
  the venue can reject delayed requests.
- `None` to revoke the deadline.

Manual calls do not start renewal. Disconnect and process exit preserve the last deadline.

#### Automatic renewal

Set `scheduled_cancel_timeout_secs` on either deployment:

```python
from nautilus_trader.adapters.lighter import LighterExecutionClientConfig
from nautilus_trader.model import AccountId

exec_config = LighterExecutionClientConfig(
    account_id=AccountId("LIGHTER-001"),
    scheduled_cancel_timeout_secs=600,
)
```

Use this config with `LighterExecutionClientFactory` and the [API credentials](#api-credentials).
The default `None` leaves the venue schedule untouched, including deadlines from earlier sessions.
Manual revocation requires the Rust client.

The timeout must be in `[420, 1_295_940]` seconds. These bounds allow for clock skew and request delays
within Lighter's deadline window. Keep the host clock synchronized.

- **Startup**: after the execution WebSocket, nonce, and [account streams](#account-stream-readiness)
  are ready, startup waits up to 30 seconds for the arming transaction to execute. Failure fails
  `connect()` and tears down the local connection; an in-flight request can still take effect.
- **Renewal**: runs every `min((timeout - 300) // 3, 60)` seconds while connected and the
  [nonce is ready](#nonce-recovery). Failures are logged and retried. Outages or sustained quota
  contention can let the deadline expire; a timed-out renewal can still submit to preserve ordering.
- **Lifecycle**: reconnect resumes renewal. Stop, reset, and disconnect stop renewal without revoking
  the deadline. Avoid manual schedule changes while renewal is enabled: renewal replaces them.

Automatic arming and renewal confirm execution without reading back the account schedule.

On mainnet, startup integrator approval also spends a transaction token. When approval is submitted,
`sendtx_quota_per_min=1` leaves the next token 60 seconds away, exceeding the 30-second arming deadline.
Budget approval, arming, renewal, and trading together.

#### Confirmation and unknown outcomes

Cancellation events come from venue order updates. After **any scheduled deadline**, manual or
automatic, venue reads can still list resting orders. Treat them as closed only when an order update
or later read reports cancellation. Autonomous sweeping and matching safety after expiry are not proven.

`cancel_all_orders_account()` and `schedule_cancel(time)` use the ordered execution WebSocket.
They return a transaction hash after a lookup confirms **acceptance**. Acceptance does not prove
cancellation or that a schedule was armed, replaced, or revoked. Confirm transaction execution and the
venue's account schedule before relying on a manual call.

- Transport errors, lookup failures, and confirmation timeouts can leave outcomes unknown.
  Check the transaction and venue order state before retrying.
- Dropping or timing out a manual call's future does not stop submission, even while waiting for
  rate-limit quota. A timed-out revocation can still revoke the schedule.
- Shutdown can discard unsent requests; in-flight requests can have unknown outcomes.

### Order operations

| Operation           | Perpetuals | Spot | Notes                                                        |
| ------------------- | ---------- | ---- | ------------------------------------------------------------ |
| Submit order        | ✓          | ✓    | Sends a signed `L2CreateOrder` transaction over WebSocket.   |
| Submit order list   | ✓          | ✓    | Independent batches; native contingent groups on perps only. |
| Modify order        | ✓          | ✓    | Sends a signed `ModifyOrder`; reports may restate accepts.   |
| Batch modify orders | ✓          | ✓    | WebSocket batches of up to 15 signed modify transactions.    |
| Cancel order        | ✓          | ✓    | Sends a signed `L2CancelOrder` transaction.                  |
| Cancel all orders   | ✓          | ✓    | Cancels cached orders by instrument and optional side.       |
| Set leverage        | ✓          | -    | Perp only; submits a signed `UpdateLeverage` tx.             |
| Batch cancel orders | ✓          | ✓    | WebSocket batches of up to 15 signed cancel transactions.    |
| Query order         | ✓          | ✓    | Requires credentials and REST lookup.                        |
| Query account       | ✓          | ✓    | Replays the latest private WebSocket account state.          |
| Mass status         | ✓          | ✓    | Bounded to account-active markets from WS and REST reports.  |

#### Order lists and batch operations

Non-contingent `SubmitOrderList`, `BatchModifyOrders`, and `BatchCancelOrders` use WebSocket
`jsonapi/sendtxbatch`. Each child has its own signed transaction and order events. Execution is neither
atomic nor contingent on other children.

Local validation emits `OrderDenied` for invalid submit children and `OrderModifyDenied` for invalid modify
children; supported siblings continue.
For repeated cancel targets, the last command owns the wire request. Other commands receive
`OrderCancelDenied` with their command IDs.
Batches hold up to 15 transactions: 31 supported children normally produce 15, 15, and 1.
Concurrent nonce allocation or recovery can shrink batches.

Each batch uses a separate rate-limiter token and acknowledgement. Rejection affects only its children.

The adapter waits up to 10 seconds (plus the largest expected taker delay in the chunk, capped at
15 seconds, up to 25 seconds total) for each chunk's acknowledgements before signing the next.
On timeout, dispatch continues, retaining unacknowledged entries for reconciliation.

`CancelAllOrders` uses this path and preserves the side filter. Splitting commands does not raise
venue [active-order limits](#active-and-pending-order-limits).

A contingent list requires exactly one supported group of two or three perpetual orders, sharing one
`CreateGroupedOrders` transaction and nonce. Any invalid leg denies the entire group.

The adapter sends at most 15 transactions per batch. Lighter's
[WebSocket reference](https://docs.lighter.xyz/api/websocket#send-batch-tx) allows up to 50 per message.

#### Nonce allocation and transaction admission

Each batch uses one account, one API key, and consecutive nonces. Lighter's
[nonce contract](https://docs.lighter.xyz/developers/getting-started/core-concepts#nonce) requires nonce order with `skip_nonce=0`.

The local window permits 16 unconfirmed allocations per key, never out-of-order venue transactions.
Unsigned children wait for capacity or nonce recovery without being discarded. Shutdown stops dispatch
and drops queued work.

Batch responses correlate by request ID and signed transaction hash. A single `sendTx` request ID
carries its signed transaction hash, which correlates rejections: the venue echoes the request ID in
them, but not the hash.

Acknowledgement confirms transaction admission, not order acceptance, modification, or cancellation:

- Pre-admission rejection fails the batch without consuming nonces. Invalid-nonce responses also refresh
  the nonce baseline.
- After admission, transactions can succeed or fail independently. Application failures consume the nonce;
  sequencer rejection before application can leave it unconsumed, invalidating later nonces on that key.

See [nonce consumption](https://docs.lighter.xyz/developers/getting-started/core-concepts#when-a-rejected-transaction-consumes-its-nonce).

On ambiguous delivery, the adapter retains pending state for reconciliation and does not resend the batch.
A later cancellation replaces an earlier recovery probe after transport accepts its frame or delivery
becomes ambiguous. A local refusal preserves the earlier probe.

#### Cancel before acceptance

You can request cancellation before `OrderAccepted`, including during a taker delay. Until the venue order ID
is known, the adapter targets the order's client order index. The cancel uses the same API key as the create
and normally takes a higher nonce, so the create executes first. The outcome depends on the order:

- **Resting order**: Emits `OrderAccepted`, then `OrderCanceled`. `OrderAccepted` moves the order from
  `PENDING_CANCEL` to `ACCEPTED` even though the cancel is still pending. If the WebSocket update that
  confirms acceptance also shows a reduced quantity or a triggered conditional limit, the adapter next emits
  `OrderUpdated`, `OrderTriggered`, or both in that order.
- **Resting order, status query first**: If an order status query reports the cancellation before the
  WebSocket reports the order, `OrderCanceled` can arrive without an earlier `OrderAccepted`.
- **Refused cancel**: Emits `OrderCancelRejected`, which can arrive before `OrderAccepted`.
  The refusal does not close the order.
- **Child of a native group**: Emits only `OrderCanceled`, without a venue order ID, when the venue creates and
  cancels the child before reporting it open.
- **Create ends first**: Emits the order's own outcome, such as `OrderRejected` or an IOC `OrderCanceled`. If
  the venue then refuses the late cancel, the strategy receives no `OrderCancelRejected`, because the order is
  already closed.
- **Unsent or untracked order**: Receives `OrderCancelDenied` if the client has neither a venue order ID nor a
  client order index for it, or if the order is an OCO leg whose group is not yet sent. Before
  `OrderSubmitted`, cancel-all omits an order without a client order index and emits no denial for it.

#### Modification confirmation

Wait for `OrderUpdated`, `OrderModifyDenied`, or `OrderModifyRejected` before modifying an order again.
Only one modification per order can remain unresolved; a second receives `OrderModifyDenied` without
resolving the first.

A modification receives `OrderModifyDenied` until the venue order ID is known. Pending cancellation denies
modification. During pending modification, cancellation remains available but its outcome waits for
modification resolution.

Matching `account_tx` failures emit `OrderModifyRejected`. Executed results emit `OrderUpdated` once the
current WebSocket order shape matches. A `sendTx` or `sendTxBatch` acknowledgement alone does not confirm
execution. Unresolved modifications use bounded REST transaction and order lookups starting two
seconds after submission (plus any remaining expected taker delay or `predicted_execution_time_ms`
headroom); see [outcome recovery](#outcome-recovery).

Set `order_version` in `ModifyOrder.params` to enable version checks. Omit it to submit a
versionless modification.

- Use an integer in `[1, 281474976710655]`.
- The adapter emits `OrderModifyDenied` for invalid values and versions at or below the latest
  observed version, including versions restored during reconciliation.
- Lighter can reject a stale version if its order state has advanced.

When a WebSocket or REST order update includes a version, it must report the requested version or
higher to confirm a versioned modification.

While an amend is pending, affected WebSocket order updates and fills wait for the amend outcome
or terminal recovery. HTTP reports that could apply the amend or fills wait for those events to
reach the cache.

| Request                                      | Behavior while modification is pending                     |
| -------------------------------------------- | ---------------------------------------------------------- |
| Single-order status lookup and `query_order` | Can return an unchanged working report as `PendingUpdate`. |
| Bulk order reports and mass status           | Withhold the order and mark the result incomplete.         |

- **Amend outcome unknown.** After transaction retries end, a terminal row can release held events if
  it matches the bound venue order and last confirmed terms, and real trades cover its reported fills.
- **Amend confirmed or rejected.** The adapter publishes the outcome before fills. Once the cache applies
  the outcome, reconciliation can supply missing trades. Even after retries end, the adapter denies new
  amends and cancels on a confirmed terminal order and keeps tracking it until real trades cover its fills.

For fully filled orders, targeted trade recovery applies venue quantity reductions before the closing
fill. Orders with inferred fills follow the regular terminal reconciliation rules.

Reports can lag by several seconds. Position reconciliation withholds affected instruments until their
execution events reach the cache.

#### Native child fills and position reconciliation

Native OTO/OTOCO child fills wait until a terminal venue order and complete real trade coverage establish
the effective quantity. The adapter then:

1. Publishes the effective quantity.
1. Releases real fills.
1. Reconciles terminal status.

For an unfilled child, the adapter can publish the terminal status from the venue order record alone.
If an earlier order report or buffered update records fills, the adapter still queries trades.

Resting children publish trigger events once their modification resolves.

An unresolved child fill or modification holds later fills and terminal events for the same strategy and
instrument. Fills release by venue event time, breaking ties by arrival order. HTTP reports that could apply
these changes wait for the cache to catch up.

Cached fills and position accounting can lag until the child closes and trade coverage is complete.
During this delay:

- Position queries fail for a scope containing an affected instrument.
- Mass status omits affected position reports and synthetic flat reports and remains incomplete.
- Venue position snapshots remain available on the private stream.

#### Outcome recovery

**Lighter requires the default `RetainUnresolved` policy for the whole node.** `LiveNode` rejects
`ResolveLocally` at build time because a local timeout could close an order before Lighter recovers
[fills held during an amend](#modification-confirmation).

With `RetainUnresolved`, an amend or cancel timeout restores an accepted order's prior status so
late fills and venue updates can apply. This follows the
[adapter policy](../developer_guide/adapters.md#submission-recovery-policy) of keeping venue-specific
recovery in the adapter.

Order updates and transaction lookups resolve creates and cancels. REST recovery waits for any
remaining expected taker delay (including `predicted_execution_time_ms` headroom) before making up
to three lookups at two-second intervals while the command, including an amend, remains current.
Each lookup checks the transaction hash, type, account, API key, and original submission nonce.

[Unresolved submissions](../concepts/execution/reconciliation.md#submission-recovery) stay `SUBMITTED`
after retries. If any remain at [shutdown](../concepts/live.md#submission-recovery-at-shutdown),
`LiveNode` stops and returns an error listing their client order IDs.

After an execution WebSocket reconnect, the adapter looks up `CreateOrder` transactions that received
no `sendTx` response by their signed hashes. A confirmed failure emits `OrderRejected`. If an executed
transaction's receipt identifies the order, the adapter emits `OrderAccepted` with the venue order ID.
For post-only creates, the receipt supplies the venue order ID and the usual order updates determine
acceptance. Grouped creates, subsequent order status, and fills recover through the usual execution paths.

The adapter also rejects an unanswered create after reconnect when a transaction update or receipt
confirms that a different order transaction executed with the same account, API key, and signed nonce.
If every leg of a group is still unresolved, the adapter rejects the legs together.

While the WebSocket stays connected, `query_order` checks the signed transaction hash of an unanswered
market or IOC limit order without a venue order ID. It uses the receipt to find the exact terminal
order and recover its outcome. If the terminal row or a fully filled order's trade history is still
incomplete, the order stays in `SUBMITTED` for a later query.
If an acknowledgement arrives after nonce recovery releases the transaction's nonce, the adapter
uses its receipt probe to identify the order. If the probe exhausts its retries, later reports stay
deferred until the venue order ID is known, for example from a private account update.

Resolved or superseded cancels stop their probes, including requests waiting for REST quota.
When a cancel transaction executes, recovery retries missing or nonterminal order status within the same three lookups.

A modification proven not sent emits `OrderModifyDenied`; an authoritative venue refusal
emits `OrderModifyRejected`. Both resolve only the matching command.
A nonce consumed by a venue-refused transaction is not rolled back.

Delayed outcomes cannot clear a newer modification or reject one already confirmed by recovery.

:::warning
An unconfirmed modification can remain unresolved for the rest of the session after bounded lookups.
It holds later order events and fills and denies further modifications. The adapter neither assumes success
nor resends it. Restart and reconcile venue state before managing that order again.
:::

Modification probes retain their original submission identity across reconnects. Cancellation probes stop when
their connection changes; the pending cancel keeps its submission identity for reconciliation.

Cancellation recovery includes orders outside `PendingCancel`, such as `CancelAllOrders` targets.
Attributable failures proven not sent emit `OrderCancelDenied`. Authoritative venue refusals emit
`OrderCancelRejected`, including for cancel-all targets. An implicit OCO peer has no command of its
own and receives no independent denial or rejection.

#### Terminal events and missing fills

Cancellation and expiry events wait until **real fills cover the venue's cumulative filled quantity**.
Events with no missing fills publish immediately.

Recovery fetches the order's trades and skips fills already published.

- **Normal operation**: starts two seconds after the event begins waiting, with at most three
  attempts and a two-second timeout per attempt. Interrupted requests count toward this limit.
  Reconnect starts recovery immediately.
- **Shutdown**: first stops tasks that produce order events, then retries waiting events within
  their remaining attempts for up to seven seconds. If those tasks do not stop, shutdown fails;
  events stay withheld until a later shutdown completes.

For ordinary cancellations and expiries, reconciliation withholds order, fill, and instrument
position reports during recovery. At the retry or shutdown limit, the adapter logs the missing
quantity and publishes the terminal event without synthesizing fills. Reconciliation must recover
the missing fills.
[Terminal events held during an amend](#modification-confirmation) still require full trade coverage.

Targeted and bulk status collection can return cancellation and expiry reports before real fills
arrive, so native reconciliation can fetch companion fills. Other statuses, direct event publication,
and startup mass status retain the real-fill coverage check. Filled-order collection fetches missing
trades; direct order queries also start recovery for missed terminal frames.

Unresolved modifications and deferred fills retain their existing holds. Native child fills also
retain their holds unless the order has inferred fills.

**Inferred or unverifiable fills**:

Inferred fills do not count as real coverage. The adapter does not replace them with real trades.

If a cached order has active inferred fills or unverifiable fill history:

- The adapter withholds all further trades and order and fill reports for that order to prevent
  double-counting. It does not queue live trades.
- Terminal recovery still exhausts its bounded attempts, including for native child orders,
  subject to the other holds above.
- The order's reports stay withheld while inferred fills remain active or its history is unverifiable.
  Position reconciliation stays incomplete while the order is open, its history is unverifiable,
  or other execution holds remain.

After a verifiable order closes and its pending events drain, native reconciliation can correct the
**net position** from venue evidence. It may create synthetic position adjustments; these do not
recover the original trade IDs or fees.

#### Leverage updates and signing validation

Call `LighterExecutionClient::update_leverage(instrument_id, initial_margin_fraction, margin_mode)`.
The margin fraction uses venue ticks (1e-4 fraction): `500` is 5% initial margin (20x leverage),
and `1000` is 10% (10x).

`UpdateLeverage`, `CancelAllOrders`, modify orders with integrator attributes, conditional create
orders, and `CreateGroupedOrders` are byte-pinned against the compiled `lighter-go` v1.0.12 signer.
Create, cancel, modify, grouped orders, and leverage updates include market IDs above 16 and 32 bits.
Versioned modifications and market-filtered immediate cancellations have additional vectors from
the signer distributed with `lighter-sdk` 1.3.2.

`TxInfoJson` returns an error when transaction attributes violate the same restrictions checked
before signing.

### Order querying and reconciliation

| Feature              | Perpetuals | Spot | Notes                                                                 |
| -------------------- | ---------- | ---- | --------------------------------------------------------------------- |
| Query open orders    | ✓          | ✓    | REST `accountActiveOrders` scoped by market.                          |
| Targeted lookup      | ✓          | ✓    | REST `accountOrders` with active/inactive fallback.                   |
| Query order history  | ✓          | ✓    | REST `accountInactiveOrders` with cursor pagination.                  |
| Order status updates | ✓          | ✓    | Private WebSocket order streams plus status reports.                  |
| Trade history        | ✓          | ✓    | REST `trades`; credentials are required for account history.          |
| Fill reports         | ✓          | ✓    | REST and private WebSocket trade payloads.                            |
| Position reports     | ✓          | -    | Perpetuals and opt-in binary options; replays cached position stream. |
| Account state        | ✓          | ✓    | Replays the cached merged account state snapshot.                     |
| Mass status          | ✓          | ✓    | Combines orders, fills, and cached positions.                         |

- **Targeted lookup**: with a client order ID, the adapter queries `accountOrders` first. If the request
  fails or finds no match, it queries `accountActiveOrders`, then paginated `accountInactiveOrders` only
  when the venue order ID is known. A direct response with no match adds one request before fallback;
  a failed request can also use the shared REST retry policy.
- **`accountOrders` query**: the raw `LighterAccountOrdersQuery` takes 1 to 20 client-order indexes (the
  venue limit); targeted lookups send one. Invalid counts are rejected before any HTTP request.
- **`trades` filters**: the raw `LighterTradesQuery` also accepts `integrator_account_index` and
  `order_index_str` (Lighter Core, per [API update 184](https://t.me/lighter_api_updates/184)). The venue
  gives `order_index_str` precedence over `order_index`; use it for indexes above `i64::MAX`.
- **Unmapped orders**: orders whose venue type, status, or time in force has no Nautilus equivalent
  produce no order status report; the adapter logs the failure. This includes literal `Unknown`
  time in force and unrecognized values.
- **Report collection**: WebSocket and REST processing continue with other orders. Bulk REST order
  report generation fails as incomplete; mass status retains the collected reports.
- **Fill reports**: order classification does not affect fill report mapping.
- **Wire order versions**: `LighterOrder` retains `order_version` and `LighterTrade` retains
  `ask_order_version` and `bid_order_version` when Lighter supplies them.

**Raw REST queries**

- **Trades.** `LighterTradesQuery.market_types` sends `market_type` as `all` or a comma-separated list
  of `perp`, `spot`, and `bo` (binary options). The default sort key is `trade_id`. The endpoint accepts
  only descending sort. [Trades API](https://docs.lighter.xyz/api/orders/trades)
- **Trade exclusions.** Pass a decimal order ID string in `skip_ask_order_id` or `skip_bid_order_id`
  to request exclusion of that order's fills on the corresponding side. The client forwards the IDs
  and returns the venue's trades. Lighter Core mainnet tests returned the same trades with or without
  the IDs, including with aggregation.
- **Active and inactive orders.** `market_type` accepts `all`, `perp`, or `spot`. Lighter Core mainnet
  also accepts `bo` through `LighterOrderMarketType::BinaryOptions`.
- **Accounts.** Pass `next_cursor` as `cursor` in the next `LighterAccountQuery`. `active_only` hides
  market rows with saved leverage and margin settings and no open position. `LighterAccountDetail`
  exposes account identity, status, and optional binary options positions. [Accounts API](https://docs.lighter.xyz/api/account/account)

Authenticated inactive-order and fill pagination rejects repeated cursors and stops after 1,000 pages.
Fill reconciliation is repeatable across calls and suppresses fills already emitted by WebSocket.

Historical reports bind mapped client indexes only to matching venue order IDs, preventing reused
indexes from merging unrelated lifecycles.

Bulk order reports, mass status, and order reports emitted by `QueryOrder` or WebSocket omit
[unactivated children](#child-activation-and-sizing) without a matching local order binding when
Lighter reports a parent ID and a status of `canceled` or `canceled-child`. Both the order quantity
and the filled quantity must be zero. `GenerateOrderStatusReport` can return a plain `canceled`
child. Live targeted reconciliation applies that response only if the requested order is still
in the cache.

#### Report completeness

Bounded mass status rounds the lookback start down to a whole second so that fills pair with Lighter's
whole-second order updates. Orders, fills, and the reported `lookback_start` use this boundary, which
can extend the window by less than one second. Separate inactive-order and fill queries keep the requested start and end,
both inclusive.

A complete result requires:

- All required order, fill, and position sources to succeed.
- Every fill in the window to map to its order.

Held events, unresolved modifications, or updates awaiting cache application make withheld order, fill,
and position sources incomplete.

History failure alone does not veto available active orders or explicit position reports.
Bounded historical fills without an in-scope position report follow the engine's
[order-only projection](../concepts/execution/reconciliation.md#order-only-fill-projection) rules.

The [`trades` reference](https://docs.lighter.xyz/api/orders/trades) does not guarantee history depth.
Pagination walks back from the newest trade; only a trade older than the lookback start proves coverage:

- Trade older than the lookback start: the report set stays complete.
- Cursor exhausted first: the adapter logs the uncovered span and marks the report set incomplete.
- No retained trades: the adapter treats the report set as complete.

Cursor exhaustion cannot distinguish truncation from no older trades. Young accounts can report incomplete
with nothing missing. Choose a lookback the venue can serve.

For older fills, the venue's [historical data exports](https://docs.lighter.xyz/developers/integration-guides/historical-data)
provide [all available account trade history](https://t.me/lighter_api_updates/190) when you omit
`start_timestamp` and `end_timestamp`. The adapter does not read the `export` endpoint.

#### Startup position checks

When `reconciliation_instrument_ids` names specific instruments, Lighter limits startup order
queries to those instruments and filters account-wide trade history and position snapshots to
match. An empty list removes the explicit instrument filter, keeping REST order sweeps bounded to
account-active perpetual, spot, and opt-in binary option markets (see
[Binary options](#binary-options)).

When an external order's WebSocket status arrives before its trades, Lighter keeps the order details
and applies the trades before the status. A status can advance the cumulative filled quantity once
native trades account for that quantity.

Startup mass status can include queued WebSocket trades when matching order reports and the venue
position confirm their effect. Other queued trades stay on the live stream, and mass status marks
the reports incomplete. It retains unrelated REST orders and fills. It can also reuse an earlier
snapshot when the venue evidence establishes the position before the queued trades. For a perpetual, this
reuse also needs current [coverage](#position-snapshots-and-updates).

The adapter waits briefly when a new REST-only fill lacks matching order or position evidence.
It also waits for missing trades when a REST `Filled` report describes an external order accepted
within covered trade history or when a new `PartiallyFilled` report advances a cached working
order. If a queued trade matches a canceled or expired order, the adapter waits for native fills
to account for the order's cumulative filled quantity. The adapter checks an older external order's
trade history for missing fills outside the lookback when the order reaches `Filled` during startup
or a queued trade matches a `PartiallyFilled` report.
Mass-status collection fails if the evidence is still incomplete when the wait expires.

Without queued trade evidence, an older order that remains partially filled or ends canceled can
still be underfilled when earlier trades fall outside the lookback.

Opening a position at strategy startup can briefly warn `cached=0, venue=N` if `account_all_positions`
arrives milliseconds before its fill is processed. Applying the fill resolves the mismatch without
generating reconciliation orders.

## Account and position management

Execution clients authenticate and subscribe to six private streams:

- `account_all_orders`: order status reports.
- `account_all_trades`: fill reports.
- `account_all_positions`: initial position snapshot and live updates.
- `account_all_assets`: per-asset balance snapshots (spot balance plus perp collateral).
- `account_tx`: transaction execution status and application results.
- `user_stats`: perp-account margin rollup (collateral and available balance).

The adapter emits merged `account_all_assets` and `user_stats` state only after both first frames arrive.

`LighterWsFrame` preserves optional `transaction_time` integers on `account_all_positions` and
`account_all_assets` frames, including zero. The field uses
[venue microseconds](https://docs.lighter.xyz/developers/reference/timestamps).
It is available through `NautilusWsMessage::Raw` only without an execution context; trading nodes do
not expose it in typed account or position reports. Frames are processed in receive order without
timestamp filtering or deduplication, and report timestamps remain unchanged.

`GET /api/v1/tx` and `account_tx` retain optional receipt timestamps. `queued_at` and `executed_at`
use milliseconds. `transaction_time` uses microseconds. [Transaction API](https://docs.lighter.xyz/api/transactions/tx)

`NautilusWsMessage::Raw` carries each frame as received, including its `subscribed/` or `update/`
type and fields the adapter does not model.

Construction allows missing credentials, but `connect()` requires `private_key`, `account_index`, and
`api_key_index`. Private streams and nonce refresh are mandatory.

### Account balances

Each asset's `total` is `balance + margin_balance`. Settlement-currency free balance is the lesser of
`total - locked_balance` and `max(user_stats.available_balance, 0)`. The remainder is `locked`, including
margin in use and any funds outside the venue's reported availability.

An account-wide `MarginBalance` reports `initial = max(collateral - available_balance, 0)`. See
[margin accounts](../concepts/accounting.md#margin-accounts) for initialization and risk checks.

Classic mode keeps spot and perpetual funds separate. Risk checks for both products use this single free
balance, so a Classic spot order can be denied even when separate spot funds would cover it.

### Position snapshots and updates

Perpetuals use one net position per market. Spot balances use account asset state. The authoritative
`subscribed/account_all_positions` snapshot:

- Flattens omitted markets and zero-`position` rows. An empty `positions` map flattens the perpetual
  cache without affecting cached binary option positions.
- Retains cached positions for unmapped or unparsable rows to prevent false flat reports.

Reconnect invalidates snapshot market coverage, and only a new `subscribed/account_all_positions`
snapshot restores it. A market with an unmapped or malformed row also lacks coverage until a later
snapshot covers it or an update brings a valid row. Bounded reconciliation reports an absent touched
market as flat only with current coverage. While a market lacks coverage:

- **Position queries** fail when their scope includes the market.
- **Mass status** omits a cached perpetual position, logs a warning, and remains incomplete. Markets with
  coverage are still reported.
- **Historical fills** in a startup lookback follow the
  [order-only projection](../concepts/execution/reconciliation.md#order-only-fill-projection) rules.

Missing coverage alone does not delay startup. If a snapshot arrives during the startup queries and shows
a changed position, startup fails unless [trade evidence](#startup-position-checks) explains the change
or the node's cached position already matches. Restart the node to connect with a new snapshot.

:::warning
When startup omits a perpetual position, the node can start with a missing or incorrect position. A later
fill that reduces the venue position can then open a position on the opposite side in the node. The node
keeps it until a position check corrects it, because a later venue snapshot only logs the difference.

To correct the position, set `position_check_interval_secs` on `LiveExecutionEngineConfig`.
[Position checks](../concepts/execution/reconciliation_runtime.md#position-checks) are disabled by default
and need complete account coverage. A correction without matching fills also needs
`generate_missing_orders`, which is enabled by default. A recent fill that cannot be applied delays it
until `position_check_threshold_ms` has passed.
:::

Incremental `update/account_all_positions` frames replace nonzero positions, flatten explicit zeros,
and retain omitted markets. Empty updates retain all positions.

Snapshots and updates decode `bo_positions` separately from `positions` and track snapshot coverage
independently per product. In `subscribed/account_all_positions` snapshots, an omitted `bo_positions`
field preserves prior binary option coverage (leaving it incomplete after connect or reconnect)
without affecting perpetual coverage, and a valid empty map establishes flat binary option coverage.
In incremental `update/account_all_positions` frames, an omitted `bo_positions` field or empty map
leaves cached binary option positions and coverage unchanged. On either frame, a null or invalid
collection decodes as `Malformed` and invalidates binary option coverage only. In a single-market
`account_market` frame, a null `bo_position` decodes as `Positions(None)`.

| Feature                 | Perpetuals | Spot | Notes                                                        |
| ----------------------- | ---------- | ---- | ------------------------------------------------------------ |
| Account balances        | ✓          | ✓    | Merged assets + `user_stats`, replayed from cache on query.  |
| Position state          | ✓          | -    | Perpetuals and opt-in binary options; snapshot plus updates. |
| Netting positions       | ✓          | -    | One Nautilus position per perpetual or binary option market. |
| Cross margin            | ✓          | -    | Passed through `LighterPositionMarginMode::Cross`.           |
| Isolated margin         | ✓          | -    | Passed through `LighterPositionMarginMode::Isolated`.        |
| Leverage updates        | ✓          | -    | Signed `UpdateLeverage` transaction.                         |
| Spot margin / borrowing | -          | -    | *Not currently implemented*; no borrowing workflow.          |
| Collateral-mode changes | -          | -    | *Not currently implemented*; configure with venue tools.     |
| Deposits / withdrawals  | -          | -    | *Not currently implemented*; use venue tools or APIs.        |

Lighter's [multi-asset margin](https://docs.lighter.xyz/trading/multi-asset-margin) lets Unified Trading
Accounts use supported collateral assets for perpetual and spot trading. The adapter exposes neither
spot borrowing nor collateral-mode changes. Its settlement currency remains USDC on Lighter and USDG on
Robinhood; the spot-margin row describes an adapter gap.

## Liquidation and ADL handling

| Event or field              | Support | Notes                                                       |
| --------------------------- | ------- | ----------------------------------------------------------- |
| Public liquidation trades   | ✓       | Emitted as `TradeTick`; liquidation classification is lost. |
| Account liquidation trades  | ✓       | Normal fill path; liquidation classification is lost.       |
| Account deleverage trades   | ✓       | Normal fill path; deleverage classification is lost.        |
| Liquidation price reporting | ✓       | Position reports include the venue-reported value.          |
| ADL event stream            | -       | *Not currently implemented*; no notification subscription.  |

`PositionStatusReport.liquidation_price` preserves the venue's decimal value, including zero.
Synthetic flat reports leave it unset.

For the public [trade stream](https://docs.lighter.xyz/api/websocket#trade), the adapter
merges `trades` and `liquidation_trades` into `TradeTick` values. Strategies cannot distinguish
liquidations from ordinary trades in these ticks.

Account liquidation and deleverage trades use the normal fill path: `OrderFilled` for tracked orders
or `FillReport` for reconciliation. Neither type preserves the venue's trade classification.
The adapter does not subscribe to the authenticated
[`notification` stream](https://docs.lighter.xyz/api/websocket#notification) for liquidation
and deleverage alerts.

## Funding rates

Perpetual `market_stats` emits `MarkPriceUpdate`, `IndexPriceUpdate`, and `FundingRateUpdate`.
Funding fields differ:

- `current_funding_rate`: upcoming estimate used in live updates.
- `funding_rate` and `funding_timestamp`: last completed payment.

Live funding updates use `interval=60` because Lighter funds hourly. Market stats provide no future settlement
time, leaving `next_funding_ns` unset. Spot `spot_market_stats` emits `IndexPriceUpdate`.

The adapter converts live and historical funding rates from Lighter percentages to Nautilus fractions.

Historical funding requests use public `/api/v1/fundings`, not account-specific `positionFunding`:

- `1h` resolution sets `interval=60`.
- `direction=long` stays positive. `short` becomes negative.
- `request_funding_rates` applies inclusive request bounds to settlement times. Each row uses its settlement
  time for both `ts_event` and `ts_init`.
- Pagination covers the requested range up to the adapter's [page cap](#historical-request-limits),
  subject to an explicit `limit`.

## Account tiers

Account tiers set latency, rate limits, and fees. Standard is the default tier on both deployments.
Lighter uses both Premium and Advanced for the same tier. At debug level, the execution client
logs a tier label derived from the numeric `account_type` in `GET /api/v1/account`, including
unrecognized codes.

- Use authenticated [`accountLimits`](https://docs.lighter.xyz/api/account/accountlimits) for the
  account's current tier and maker and taker fee ticks.
- Use [`feeTiers`](https://docs.lighter.xyz/api/binary-options/feetiers) for Core's public spot and
  perpetual schedules.

One tick is 0.01 bps (a fractional rate of 0.000001). For simulations, set the fractional fee rates
in `MakerTakerFeeModel` for the period being simulated. The model uses the same schedule throughout
the run. Live commissions use the reported fill fee ticks.

All tiers on both mainnets use [zero-fee integrator attribution](#integrator-attribution).
Quotas never rise automatically, and local overrides do not grant higher venue limits.

### Lighter Mainnet

[Lighter account types](https://docs.lighter.xyz/developers/reference/account-types) and
[rate limits](https://docs.lighter.xyz/developers/reference/rate-limits) describe the tier rules.
Plus charges 0.5 bps on both sides before the
[December 13, 2026 upgrade at 13:00 UTC](https://t.me/lighter_announcements/505).
The table shows the [Plus fee schedule after the upgrade](https://t.me/lighter_api_updates/211).

| Tier             | Maker / taker latency | Cancel latency | REST limit per minute | `sendTx` / `sendTxBatch` per minute | Maker / taker fees              |
| ---------------- | --------------------- | -------------- | --------------------- | ----------------------------------- | ------------------------------- |
| Standard         | 0 ms / 300 ms         | 300 ms         | 60 requests           | Shared 60 requests with REST        | 0 / 0                           |
| Premium/Advanced | 0 ms / 140 ms         | 0 ms           | 24,000 weighted       | [4,000, 72,000] requests            | [0.28, 0.40] / [1.96, 2.80] bps |
| Plus             | 0 ms / 300 ms         | 300 ms         | 24,000 weighted       | 4,000 requests                      | 0.4 / 1 bps after the upgrade   |
| Builder          | -                     | -              | 240,000 weighted      | Standard limits                     | -                               |

Premium limits and fee discounts scale with staked LIT, including fee credits. The maximum
72,000-request transaction quota requires the 500,000-LIT tier. Standard and Plus modifications have
300 ms latency. The zero maker delay applies to post-only orders.

### Robinhood Mainnet

See Lighter's [Robinhood Chain account tiers](https://docs.lighter.xyz/developers/robinhood-chain/overview#account-tiers)
and [rate limits](https://docs.lighter.xyz/developers/reference/rate-limits).

| Tier             | Maker / taker latency | Cancel latency | Subaccount cap | REST limit per minute | `sendTx` / `sendTxBatch` per minute | Maker / taker fees              |
| ---------------- | --------------------- | -------------- | -------------- | --------------------- | ----------------------------------- | ------------------------------- |
| Standard         | 0 ms / 300 ms         | 300 ms         | 4              | 60 requests           | Shared 60 requests with REST        | 0 / 0                           |
| Premium/Advanced | 0 ms / 140 ms         | 0 ms           | 64             | 24,000 weighted       | [4,000, 24,000] requests            | [0.84, 1.20] / [2.45, 3.50] bps |
| Plus             | 0 ms / 300 ms         | 300 ms         | 16             | 120,000 weighted      | 8,000 requests                      | 1.5 / 1.5 bps                   |
| Builder          | -                     | -              | -              | 150,000 weighted      | 25,000 requests                     | -                               |

Standard and Plus amendments have a 300 ms delay. The zero maker delay applies to post-only orders.
Earlier transactions on the same API key can add
[queue time](https://docs.lighter.xyz/developers/getting-started/core-concepts#use-separate-api-keys-for-independent-workloads).

Existing subaccounts above the cap remain usable. Lighter blocks
[new subaccount creation](https://t.me/lighter_api_updates/210) while the count is at or above the tier cap.

Premium tiers depend on 14-day trading volume, with the best tier above $500 million. The Plus fee
is 1.5 bps for all order types from
[October 4, 2026, at 11:00 UTC](https://t.me/lighter_api_updates/183). Standard native TWAP orders cost
1 bp on both mainnets; **the adapter does not implement native TWAP**.

## Rate limiting

Lighter limits IP and L1 addresses. Data and execution clients have separate REST limiters with Standard
defaults; budget combined traffic within venue limits.

Higher [tiers](#account-tiers) require explicit local quotas:

- `rest_quota_per_min`: reads per minute on both clients; default 60.
- `sendtx_quota_per_min`: transaction requests per minute on execution clients; default 60 in a separate
  bucket, independent of `rest_quota_per_min`.

Overrides change only local pacing. Public data remains unauthenticated and does not gain account-level
venue limits through higher local quotas.

### Request buckets and REST budgets

HTTP and WebSocket share one venue transaction bucket per L1 address. WebSocket `sendTxBatch` counts once
for up to 15 adapter transactions.

Standard accounts share 60 requests/minute across reads and transactions; Plus and Premium use separate
venue buckets. Local buckets are separate on every tier, so Standard users must budget combined traffic,
including nonce and reconciliation reads.

The REST limiter spends one token per call, ignoring venue weights. Set `rest_quota_per_min` for the
endpoint mix. Lighter Mainnet's 24,000-weight Premium or Plus budget permits these individual endpoint
budgets, **before other traffic**:

- 40 `/api/v1/recentTrades` calls/minute (weight 600).
- 120 `/api/v1/trades` calls/minute (weight 200).
- 240 `/api/v1/accountActiveOrders` or `/api/v1/accountOrders` calls/minute (weight 100).
- 200 `/api/v1/exchangeMetrics` calls/minute (weight 120).

The [weight reductions](https://t.me/lighter_api_updates/177) increase these budgets from 40 to 120 for
`trades`, 80 to 240 for active or targeted order lookup, and 80 to 200 for `exchangeMetrics`.
`recentTrades` remains weight 600. The adapter queries active orders once per selected market;
reserve budget for inactive-order pages, fills, and nonce reads before increasing local quotas.

The default stays 60 calls/minute because Standard limits are unchanged and the limiter does not
weight mixed requests. Standard accounts also inherit a lower weighted endpoint ceiling when it is
stricter than 60 calls/minute. For example, weight-3,000 endpoints permit only eight calls/minute.

### Transaction type limits

The default transaction-type limit is 40 requests/minute, with type-specific exceptions, separate from
tier `sendTx`/`sendTxBatch` limits.

Amending on every quote drift hit Lighter Mainnet `code=23000` (`Too Many Requests`) after roughly
40 modifications in a minute. Modifications also spend
[volume quota](#volume-quota-and-no-fill-quoting).

For transaction-heavy quoting, set `sendtx_quota_per_min` to 40 or lower; this also paces creates and cancels.
Batches spend one token for up to 15 transactions, so the setting does not cap child counts in order lists
or batch modifications. Confirm deployment transaction-type limits for batched children.

Local quotas allow bursts, not strict rolling-minute ceilings. A quota of 30 permits an initial 30-request
burst and replenishes at 30/minute, potentially exceeding a venue limit of 40 in 60 seconds. Leave headroom
for bursts and other clients sharing the L1 address.

For bounded Standard testing, 15 transaction requests and 5 REST calls/minute leave room for
independent account checks.

A `23000` response that echoes a `sendTx` or `sendTxBatch` request ID rejects the named request.
A rejected submission rejects the new order. A rejected amendment or cancellation leaves the working
order live and able to fill.
Uncorrelated WebSocket `23000` responses log without rejecting an order or batch because they can concern
non-transaction traffic. Reconcile pending outcomes; do not resend blindly.

### Shared adapter limiters

One execution limiter enforces `sendtx_quota_per_min` across WebSocket `sendTx`/`sendTxBatch` trading,
including account-wide cancellation and schedule control, and startup HTTP `sendTx` integrator approval.
Raw calls use it when configured, falling back to the raw client's REST limiter otherwise.
HTTP `sendTx` and `sendTxBatch` responses expose optional `remaining_send_tx`, the transactions still
available in the venue's rolling minute (Lighter Core, per
[`sendTx`](https://docs.lighter.xyz/api/transactions/sendtx)). Premium accounts return it; the adapter does
not use it for pacing, which still uses `sendtx_quota_per_min`.

The tier limits below apply to [Lighter Mainnet](https://docs.lighter.xyz/developers/reference/rate-limits).
For Robinhood quotas, use its [account-tier table](#robinhood-mainnet).

| Scope                                | Venue limit              | Adapter behavior                                     |
| ------------------------------------ | ------------------------ | ---------------------------------------------------- |
| REST, standard account               | 60 req/min               | Default; set `rest_quota_per_min` to override.       |
| REST, premium account                | 24,000 weighted req/min  | Local override required; venue attribution applies.  |
| REST, plus account                   | 24,000 weighted req/min  | Local override required; venue attribution applies.  |
| REST, builder account                | 240,000 weighted req/min | Local override required; venue attribution applies.  |
| `sendTx` / `sendTxBatch`, standard   | 60 req/min               | Shared with REST reads; includes HTTP and WebSocket. |
| `sendTx` / `sendTxBatch`, premium    | [4,000, 72,000] req/min  | Set `sendtx_quota_per_min` (scales with staked LIT). |
| `sendTx` / `sendTxBatch`, plus       | 4,000 req/min            | Set `sendtx_quota_per_min` to use it.                |
| Default transaction type limit       | 40 req/min               | Applies to tx types not covered by volume quota.     |
| `L2UpdateLeverage` transaction limit | 40 req/min               | Relevant to `update_leverage`.                       |

### Active and pending order limits

Order limits apply per account and per market within that account.

**Lighter Mainnet** ([source](https://docs.lighter.xyz/developers/reference/rate-limits#orders)):

| Account tier | Active per account | Active per market | Pending per account | Pending per market |
| ------------ | ------------------ | ----------------- | ------------------- | ------------------ |
| Standard     | 250                | 30                | 50                  | 10                 |
| Plus         | 750                | 250               | 500                 | 100                |
| Premium      | 1,500              | 1,000             | 1,000               | 100                |

**Robinhood Mainnet** ([source](https://docs.lighter.xyz/developers/reference/rate-limits#orders-1)):

| Account tier | Active per account | Active per market | Pending per account | Pending per market |
| ------------ | ------------------ | ----------------- | ------------------- | ------------------ |
| Standard     | 1,000              | 1,000             | 200                 | 16                 |
| Plus         | 1,000              | 1,000             | 200                 | 16                 |
| Premium      | 1,000              | 1,000             | 2,000               | 160                |

Active orders rest on the book. Venue-pending orders include untriggered take-profit, stop-loss, and TWAP,
not Nautilus `PendingCancel` or unacknowledged requests. The adapter does not pre-count these orders;
leave room for existing orders. Local quotas do not raise venue caps.

### Endpoint weights

Common REST weights differ by deployment. The adapter charges one REST token per HTTP call;
`sendTx` and `sendTxBatch` use the transaction limiter, while `nextNonce` uses REST.

| Endpoint group                                                  | Lighter Mainnet | Robinhood Mainnet |
| --------------------------------------------------------------- | --------------- | ----------------- |
| `sendTx`, `sendTxBatch`, `nextNonce`                            | 6               | 6                 |
| `accountInactiveOrders`, `accountActiveOrders`, `accountOrders` | 100             | 100               |
| `exchangeMetrics`                                               | 120             | 120               |
| `apikeys`                                                       | 150             | 150               |
| `account`                                                       | 300             | 150               |
| `trades`                                                        | 200             | 600               |
| `recentTrades`                                                  | 600             | 600               |
| Endpoints without an explicit venue weight                      | 300             | 300               |

Check the [Lighter](https://docs.lighter.xyz/developers/reference/rate-limits#weights) or
[Robinhood](https://docs.lighter.xyz/developers/reference/rate-limits#weights-2) reference for other named endpoints.

### Transport limits

| Endpoint or transport              | Limit               | Notes                                                                         |
| ---------------------------------- | ------------------- | ----------------------------------------------------------------------------- |
| `/api/v1/trades`                   | 100 rows            | Adapter paginates reconciliation and binary option trade history at this cap. |
| `/api/v1/accountInactiveOrders`    | 100 rows            | Adapter follows `next_cursor` at this cap.                                    |
| `/api/v1/orderBookOrders`          | 250 orders per side | Adapter aggregates these orders into L2 price levels.                         |
| `/api/v1/candles`                  | 500 rows            | Adapter caps REST bar pages at this venue maximum.                            |
| `/api/v1/fundings`                 | 750 rows            | Venue cap; adapter requests 100 rows per page.                                |
| WebSocket `sendTxBatch` batch size | 15 txs              | Adapter cap per request; larger commands split into batches.                  |
| WebSocket keepalive                | 2 minutes           | Adapter sends heartbeats every 30 seconds.                                    |
| WebSocket outbound command queue   | Not capped          | Paced before writes; no queue-depth cap.                                      |

### WebSocket limits

[Lighter Core mainnet](https://docs.lighter.xyz/developers/reference/rate-limits#websocket-limits)
shares these limits across connections from the same IP.

| Core mainnet tier                    | Connections | Subscriptions | Unique accounts | Client messages per minute |
| ------------------------------------ | ----------- | ------------- | --------------- | -------------------------- |
| Default                              | 50          | 1,000         | 200             | 200                        |
| Premium/Advanced (1,000+ staked LIT) | 255         | 5,000         | 5,000           | 1,000                      |
| Builder                              | 255         | 10,000        | 10,000          | 10,000                     |

Unauthenticated connections, Standard and Plus accounts, and Premium/Advanced accounts below the
staking threshold use the default tier. Higher limits require [connection authentication](#private-authentication)
and a qualifying master account. The adapter uses the default tier. All tiers allow 1,000 subscriptions
per connection and 50 in-flight messages per IP.
[Robinhood Chain](https://docs.lighter.xyz/developers/reference/rate-limits#websocket-limits-1) has
separate limits.

Subscriptions, authentication messages, and JSON pings count toward the client-message budget.
The adapter sends WebSocket ping frames for heartbeats, which are exempt. `sendTx` and `sendTxBatch`
use the transaction budget and are exempt from the client-message and in-flight limits. Opening a
WebSocket consumes REST quota (`GET /stream`, weight 90).

The adapter shares a control-message limiter within each process across clients with identical
WebSocket URLs. It allows a burst of 50 messages and refills at 200 per minute. The default data URL
includes `readonly=true`, so it uses a separate limiter from execution. Budget combined traffic
across clients and processes sharing an IP, including room for reconnects.

Each socket admits up to 35 unacknowledged subscribe requests. Budget the venue's 50 in-flight messages
across all sockets on the IP. A message-rate (`30009`) or in-flight (`30010`) rejection triggers
[book recovery](#retry-limits-and-reconnects) for pending books. Other pending subscriptions retry up
to five times before the current attempt fails. A failed replay keeps its subscription intent for
the next reconnect.

- **Subscription count**: Each client opens one WebSocket connection, and each channel for each market is one
  subscription. A binary option market with book, quote, trade, and status subscriptions uses four.
- **Testnet cap**: Lighter publishes no Testnet limit. In live validation, Testnet accepted 100 subscriptions
  per connection.
- **Subscription-limit rejection (`23001`)**: Fails the rejected subscribe calls, and the data client logs each
  error. Accepted subscriptions keep running. Unsubscribe from other channels before subscribing again, or
  split the markets across clients within the limits for your IP.
- **Invalid-channel rejection (`30005`)**: Fails subscribe calls for channels that Lighter does not serve, such
  as those of a delisted market, and the data client logs each error. Accepted subscriptions keep running.
  Lighter still accepts subscriptions for some inactive markets, so the outcome depends on its answer and not
  on the market status.
- **Rejection attribution**: Lighter does not name the channel in a `23001` or `30005` rejection. The adapter
  waits for the answers to the other subscribes in flight before it fails the rejected one. If both codes
  arrive during that wait, the error can name both. If a rejection arrives after its subscribe was retried,
  canceled, or timed out, the adapter can fail a different pending subscribe with that code, even when its
  channel is valid. Subscribe to that channel again. The adapter retries pending subscribes itself when Lighter
  reports a rate limit, or when a canceled subscribe leaves it unclear which one was rejected.
- **Unanswered subscribes**: A subscribe that Lighter never answers can leave a subscribe rejected with `23001`
  or `30005` waiting until the connection resets. For books, that wait applies only with
  `book_snapshot_timeout_secs = 0`. If Lighter accepted the unanswered subscribe, unsubscribing from its
  channel also ends the wait.

### Historical request limits

Bar, funding, and binary option trade history cap at 500 REST pages: up to 250,000 bars, 49,500 hourly
funding intervals, or 50,000 binary option trades. Completion on the final page succeeds, as does an
explicit-`start` bar or funding request satisfying its explicit `limit`.

Uncovered bar or funding ranges return `LighterHttpError::HistoryIncomplete` without retry. Exhausted or
stalled binary option trade pagination returns `LighterHttpError::Parse`. The data client completes either
request as failed; see [Data request results](#data-request-results) for the rows that a failure includes.
Narrow the range to continue. For binary option trades, use a later `start`: an earlier `end` does not reduce
the number of pages.

## Volume quota and no-fill quoting

Separate from transport limits, [volume quota](https://docs.lighter.xyz/developers/reference/volume-quota)
applies only to Plus and Premium accounts, shared across sub-accounts under one L1 address:

- `L2CreateOrder`, `L2CancelAllOrders`, `L2ModifyOrder`, and `L2CreateGroupedOrders` spend it. Each eligible
  batched transaction spends separately. Single-order cancellation does not.
- Completed trading volume and the free allowance replenish it.

The adapter does not inspect remaining quota; consult venue documentation for current rules and figures.

No-fill quote refreshes can exhaust quota despite WebSocket and `sendTx` pacing. For live tests, use slower
one-sided quoting, wider refresh thresholds, testnet, or a bounded strategy with enough fills to replenish quota.

## Connection management

### Heartbeats and reconnects

The WebSocket client sends heartbeats every 30 seconds and reconnects with exponential backoff in
[250 milliseconds, 30 seconds]. It reconnects after 90 seconds without inbound frames, even if the socket
stays open. Pongs refresh this window without market data.

Venue `shutdown` notices request immediate reconnect through the shared WebSocket client; older-connection
notices are ignored. Normal subscription replay, [nonce recovery](#nonce-recovery), and
[account stream readiness](#account-stream-readiness) apply.

The old stream stops before its replacement is ready. Fresh snapshots restore stream state.
An external order status that increases the filled quantity waits for matching trades.
A trade missed during reconnect can leave the cached order underfilled or open.
Set `open_check_interval_secs` to enable
[periodic open-order checks](../concepts/execution/reconciliation.md#order-consistency-checks) and recover
terminal order updates missed during the gap. In open-only mode, the checks skip missing orders whose
last update falls outside `open_check_lookback_mins`, which defaults to 60 minutes. Subsequent server
closes, including `1012`, use the same reconnect path.

### Private authentication

The adapter authenticates private channel subscriptions after the WebSocket opens. It leaves the
connection unauthenticated. Lighter uses [connection authentication](https://docs.lighter.xyz/api/websocket#connection)
for higher limits. Keep auth tokens out of `base_url_ws` because Rust config debug output includes the
full URL and its query parameters.

Private auth tokens last at most 8 hours. The adapter mints 7-hour tokens and rotates and resubscribes
every 6 hours. Transparent reconnect mints a fresh token and resubscribes account streams after tracked
subscriptions start replaying.

### Nonce recovery

Automatic WebSocket reconnect and invalid-nonce recovery fetch a baseline from `GET /api/v1/nextNonce`.
While the venue nonce overlaps an unanswered transaction or an acknowledged delayed transaction
whose outcome remains unresolved, single commands that sign transactions are denied and batch
commands wait. Recovery resumes when the venue nonce advances, a matching receipt confirms a failed
create or account-wide cancellation, or the signed transaction expires. Expiry recovery waits for a
clock margin before reading the venue nonce again. Keep the execution host clock synchronized.

Within a session:

- Admission acknowledgements and applied transaction updates advance the local nonce window.
- A definitive rejection or pre-handoff failure rolls back its nonce only while its transaction holds
  the most recent allocation.
- Stale state triggers a `GET /api/v1/nextNonce` resync.

Use one execution writer per API key, including maintenance tools. Nonce tracking is local to the
execution session. After stopping the client, reconcile outstanding transactions before reusing
the same API key.

### Account stream readiness

`LighterExecutionClient::connect()` clears position and account caches, then waits up to 30 seconds for the
five [account snapshot streams](#account-and-position-management) to become ready. The `account_tx`
subscription does not require an initial transaction update.

Only `subscribed/account_all_positions` satisfies position readiness; live updates do not.
REST account payloads are never a fallback.

Transparent reconnects and auth rotations do not re-enter `connect()`. Cached positions persist until
the next `subscribed/account_all_positions` applies snapshot replacement rules, but a reconnect
invalidates their [coverage](#position-snapshots-and-updates). Live updates merge without evicting
omitted markets.

## API credentials

Signing requires three credentials:

- Account index: numeric Lighter account identifier.
- API key index: numeric API key slot. Use an unreserved index in `[4, 254]`. Robinhood also reserves `157`.
  Do not use `[0, 3]` or `255`. `255` is an `apikeys` query sentinel, not a signing key.
- API private key: registered L2 API private key in hex, with or without a `0x` prefix. The adapter
  accepts secp256k1 ECDSA keys with 64 hex digits (32 bytes) and ECgFp5 Schnorr keys with 80 hex
  digits (40 bytes) on mainnet and testnet for both deployments.

Config values take precedence. Missing fields or empty or whitespace-only private keys fall back to the
environment variable for the selected `deployment` and `environment`.

| Deployment | Environment | API key index                             | API private key                        | Account index                             |
| ---------- | ----------- | ----------------------------------------- | -------------------------------------- | ----------------------------------------- |
| Lighter    | Mainnet     | `LIGHTER_API_KEY_INDEX`                   | `LIGHTER_API_SECRET`                   | `LIGHTER_ACCOUNT_INDEX`                   |
| Lighter    | Testnet     | `LIGHTER_TESTNET_API_KEY_INDEX`           | `LIGHTER_TESTNET_API_SECRET`           | `LIGHTER_TESTNET_ACCOUNT_INDEX`           |
| Robinhood  | Mainnet     | `LIGHTER_ROBINHOOD_API_KEY_INDEX`         | `LIGHTER_ROBINHOOD_API_SECRET`         | `LIGHTER_ROBINHOOD_ACCOUNT_INDEX`         |
| Robinhood  | Testnet     | `LIGHTER_ROBINHOOD_TESTNET_API_KEY_INDEX` | `LIGHTER_ROBINHOOD_TESTNET_API_SECRET` | `LIGHTER_ROBINHOOD_TESTNET_ACCOUNT_INDEX` |

Separate namespaces let one process target multiple deployments without sharing credentials.

Execution rejects incomplete credentials. All data subscriptions and REST requests for instruments,
books, trades, bars, and funding use public endpoints without credentials.
The data config accepts credential fields for compatibility, but the client does not parse or use them.
Malformed credentials do not prevent public data startup. The Rust `has_credentials()` methods on both configs
and the data client check field presence, including environment fallback; they do not validate credentials.

### ECDSA verification

The execution client verifies that `/apikeys` lists the configured account and slot with `key_type: 1`
and the address derived for the selected deployment. It checks at startup and before authenticated
reports requested while disconnected. A missing or mismatched slot stops the operation before
authentication. [Emergency account cleanup](#emergency-account-cleanup) and the Core-only integrator
revocation and trade probe tools also verify the key before use.

For direct Rust HTTP calls, use `Credential::resolve_for_deployment` to select the deployment and
environment. Pass the corresponding REST URL to `LighterHttpClient::new`. The HTTP client defaults to
a Core URL when you omit the URL. `Credential::new` and `Credential::resolve` use the Core address domain.
Call `client.verify_ecdsa_api_key(Some(&credential)).await?` before creating an auth token or signing a
transaction.

### ECDSA signing format

Transactions use EIP-191 over the raw 40-byte transaction hash, which includes the L2 signing chain
ID. Auth tokens use EIP-191 over the ASCII `deadline:account_index:api_key_index` message.
Both use compact 64-byte low-S `r || s` signatures without a recovery byte. Auth tokens encode the
signature as hex without `0x`. See
[Lighter's signing specification](https://docs.lighter.xyz/developers/integration-guides/ecdsa-api-keys#signing-without-the-sdk).

## Configuration

### Data client configuration options

| Option                             | Default   | Description                                                                            |
| ---------------------------------- | --------- | -------------------------------------------------------------------------------------- |
| `environment`                      | `Mainnet` | `LighterEnvironment::Mainnet` or `Testnet`.                                            |
| `deployment`                       | `Lighter` | `LighterDeployment::Lighter` or `Robinhood`.                                           |
| `venue`                            | `None`    | Optional Nautilus venue override; defaults from `deployment`.                          |
| `account_index`                    | `None`    | Accepted for compatibility; public data calls ignore it.                               |
| `api_key_index`                    | `None`    | Accepted for compatibility; public data calls ignore it.                               |
| `private_key`                      | `None`    | Accepted for compatibility; public data calls ignore it.                               |
| `base_url_http`                    | `None`    | Optional REST URL override.                                                            |
| `base_url_ws`                      | `None`    | Optional WebSocket URL override.                                                       |
| `proxy_url`                        | `None`    | Optional proxy URL for HTTP and WebSocket.                                             |
| `http_timeout_secs`                | `60`      | HTTP request timeout in seconds.                                                       |
| `ws_timeout_secs`                  | `30`      | WebSocket connection and reconnection timeout.                                         |
| `update_instruments_interval_mins` | `60`      | Interval (minutes) between metadata refreshes. `0` disables it.                        |
| `book_snapshot_timeout_secs`       | `10`      | Initial, reconnect, and recovery snapshot wait.                                        |
| `rest_quota_per_min`               | `None`    | REST quota override; unset or 0 keeps 60 req/min.                                      |
| `transport_backend`                | Default   | WebSocket transport backend.                                                           |
| `binary_options`                   | `None`    | Opt-in `LighterBinaryOptionsConfig` for Lighter Core discovery; rejected on Robinhood. |

### Execution client configuration options

| Option                          | Default             | Description                                                                                                                                         |
| ------------------------------- | ------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------- |
| `environment`                   | `Mainnet`           | `LighterEnvironment::Mainnet` or `Testnet`.                                                                                                         |
| `deployment`                    | `Lighter`           | `LighterDeployment::Lighter` or `Robinhood`.                                                                                                        |
| `venue`                         | `None`              | Optional Nautilus venue override; defaults from `deployment`.                                                                                       |
| `account_id`                    | Rust: `LIGHTER-001` | Nautilus account ID; required in Python; issuer must match the resolved venue.                                                                      |
| `account_index`                 | `None`              | Lighter account index.                                                                                                                              |
| `api_key_index`                 | `None`              | Lighter API key slot.                                                                                                                               |
| `private_key`                   | `None`              | Hex private key for auth and L2 transaction signing.                                                                                                |
| `base_url_http`                 | `None`              | Optional REST URL override.                                                                                                                         |
| `base_url_ws`                   | `None`              | Optional WebSocket URL override.                                                                                                                    |
| `proxy_url`                     | `None`              | Optional proxy URL for HTTP and WebSocket.                                                                                                          |
| `http_timeout_secs`             | `60`                | HTTP request timeout in seconds.                                                                                                                    |
| `ws_timeout_secs`               | `30`                | WebSocket connection and reconnection timeout.                                                                                                      |
| `market_order_slippage_bps`     | `50`                | Slippage cap (bps) for `MARKET` / `STOP_MARKET` / `MIT`.                                                                                            |
| `rest_quota_per_min`            | `None`              | REST quota override; unset or 0 keeps 60 req/min.                                                                                                   |
| `sendtx_quota_per_min`          | `None`              | Transaction quota override; unset or 0 keeps 60 req/min.                                                                                            |
| `transport_backend`             | Default             | WebSocket transport backend.                                                                                                                        |
| `use_gtd`                       | `true`              | Use venue-native GTD; false requires strategy `manage_gtd_expiry`. See [GTD policy](#gtd-policy).                                                   |
| `scheduled_cancel_timeout_secs` | `None`              | Automatic account-wide cancellation timeout in seconds; `None` leaves the venue schedule untouched. See [cancellation](#account-wide-cancellation). |
| `binary_options`                | `None`              | Opt-in `LighterBinaryOptionsConfig` for Lighter Core discovery, execution, and history recovery; rejected on Robinhood.                             |

### Binary options discovery options

Configure `LighterBinaryOptionsConfig` on `LighterDataClientConfig` or `LighterExecutionClientConfig`
to discover binary options on Lighter Core. Leaving `binary_options` unset makes no requests to
`/api/v1/events`.

| Option                   | Default      | Description                                                                            |
| ------------------------ | ------------ | -------------------------------------------------------------------------------------- |
| `creator_account_index`  | `None`       | Optional event creator account index sent to `GET /api/v1/events`.                     |
| `operator_account_index` | `None`       | Optional book operator account index filtered client-side separately from creator.     |
| `market_deployer`        | `None`       | Optional book `market_deployer` label filtered client-side.                            |
| `tag`                    | `None`       | Optional event series or category tag sent to `GET /api/v1/events`.                    |
| `event_kind`             | `None`       | Optional `LighterEventKind::OneOff` or `Recurrent` filter.                             |
| `event_ids`              | `[]`         | Optional positive event IDs to look up; mutually exclusive with `market_ids`.          |
| `market_ids`             | `[]`         | Optional positive market IDs to look up; mutually exclusive with `event_ids`.          |
| `active`                 | `Some(true)` | Active-event filter for discovery; set `None` to include inactive and settled markets. |

Validation requires unique IDs in `[1, i64::MAX]` for `event_ids` and `market_ids`, account indices in
`[0, i64::MAX]`, and non-blank `tag` and `market_deployer` values when set.

Recovery lookups (data-client `request_instrument`, `subscribe_instrument_status`,
`subscribe_instrument_close`, lifecycle-subscribed rollover or reconnect refreshes, and batched
execution account history recovery) query directly by `market_ids` without `active` or other discovery
filters so settled, expired, or out-of-filter instruments remain recoverable.
`LighterHttpClient::request_instrument` continues querying `orderBookDetails`. Include markets with
unfilled open orders in `LighterBinaryOptionsConfig` so the execution client loads and publishes them
during `connect` before execution queries and live dispatch.

### Configuration example

This example configures spot and perpetual markets on both testnets. For mainnet, set `Mainnet` on
both clients for that deployment and use the corresponding mainnet credentials.

```rust
use nautilus_lighter::{
    common::enums::{LighterDeployment, LighterEnvironment},
    config::{LighterDataClientConfig, LighterExecutionClientConfig},
};
use nautilus_model::identifiers::AccountId;

let data_config = LighterDataClientConfig::builder()
    .environment(LighterEnvironment::Testnet)
    .deployment(LighterDeployment::Lighter)
    .build();

let exec_config = LighterExecutionClientConfig::builder()
    .environment(LighterEnvironment::Testnet)
    .deployment(LighterDeployment::Lighter)
    .account_id(AccountId::from("LIGHTER-001"))
    .build();

let robinhood_data_config = LighterDataClientConfig::builder()
    .environment(LighterEnvironment::Testnet)
    .deployment(LighterDeployment::Robinhood)
    .build();

let robinhood_exec_config = LighterExecutionClientConfig::builder()
    .environment(LighterEnvironment::Testnet)
    .deployment(LighterDeployment::Robinhood)
    .account_id(AccountId::from("LIGHTER_ROBINHOOD-001"))
    .build();
```

For binary options, pass the same `binary_options` filter to both clients. This example discovers
Verdict markets on Lighter Core Testnet. To use it for Verdict on Mainnet, set both clients to
`Mainnet`, use Core Mainnet credentials, and use the Mainnet creator account index from
[market selection](#select-markets).

```rust
use nautilus_lighter::{
    common::enums::LighterEnvironment,
    config::{LighterBinaryOptionsConfig, LighterDataClientConfig, LighterExecutionClientConfig},
};

let binary_options = LighterBinaryOptionsConfig::builder()
    .creator_account_index(11) // Verdict on Lighter Testnet
    .build();

let data_config = LighterDataClientConfig::builder()
    .environment(LighterEnvironment::Testnet)
    .binary_options(binary_options.clone())
    .build();

let exec_config = LighterExecutionClientConfig::builder()
    .environment(LighterEnvironment::Testnet)
    .binary_options(binary_options)
    .build();
```

These execution configs use their deployment and environment's [credential variables](#api-credentials).
Explicit credential fields override them.

Set `LiveExecutionEngineConfig.reconciliation_instrument_ids` to
[scope reconciliation](#startup-position-checks) and `reconciliation_lookback_mins` to bound
inactive-order and fill replay in startup mass status.

## Official documentation

- [Get started](https://docs.lighter.xyz/developers/readme)
- [Binary options overview](https://docs.lighter.xyz/developers/binary-options/overview)
- [Verdict developers](https://docs.verdict.exchange/developers/)
- [Verdict market resolution](https://docs.verdict.exchange/markets/how-markets-resolve/)
- [Trading and signing](https://docs.lighter.xyz/developers/integration-guides/signing-transactions)
- [Core concepts and nonces](https://docs.lighter.xyz/developers/getting-started/core-concepts)
- [Environments and endpoints](https://docs.lighter.xyz/developers/getting-started/environments)
- [Lighter on Robinhood Chain](https://docs.lighter.xyz/developers/robinhood-chain/overview)
- [API keys](https://docs.lighter.xyz/developers/integration-guides/api-keys)
- [ECDSA API keys](https://docs.lighter.xyz/developers/integration-guides/ecdsa-api-keys)
- [Account types](https://docs.lighter.xyz/developers/reference/account-types)
- [Rate limits](https://docs.lighter.xyz/developers/reference/rate-limits)
- [Volume quota](https://docs.lighter.xyz/developers/reference/volume-quota)
- [Historical data and exports](https://docs.lighter.xyz/developers/integration-guides/historical-data)
- [Data structures, constants, and errors](https://docs.lighter.xyz/developers/reference/data-structures-constants-and-errors)
- [REST OpenAPI](https://raw.githubusercontent.com/elliottech/lighter-python/main/openapi.json)
- [WebSocket reference](https://docs.lighter.xyz/api/websocket)

## Deterministic simulation testing

Run the Rust tests for the [adapter DST contract](../concepts/dst.md#adapter-dst-contract) from
the repository root. The tests start local peers and supply synthetic credentials.

```bash
RUSTFLAGS="--cfg madsim -Dwarnings" MADSIM_TEST_SEED=42 cargo nextest run --locked \
  -p nautilus-lighter --lib --test integration --no-default-features --features simulation \
  --cargo-profile nextest -E 'test(dst::)' --retries 0
```

To compare runs in fresh processes, add `--no-capture` and run the command twice with the same
seed. Compare the `DST_TRACE` and `DST_DOMAIN` lines for each integration test.

### Custom simulations

- Point `base_url_http` and `base_url_ws` at local `http://` and `ws://` peers.
  Select `TransportBackend::Tungstenite`. The default client configurations select Sockudo.
- With `simulation` and `cfg(madsim)`, the adapter ignores credential environment
  variables. It accepts only account index `1234`, API key index `5`, and a key with every byte set
  to `0x01` (40 bytes for Schnorr or 32 for ECDSA). Never fund these keys.
- Run Schnorr signing inside Madsim so the signer can draw seeded nonces.

### Tested scope

The `check-dst-conventions` hook covers the adapter's Rust source except Python bindings and signing
test fixtures. The tests use a simulated clock and scripted peers.

- Market data tests check quotes, trades, book snapshots and deltas, gap recovery, resubscription,
  instrument refresh, and shutdown.
- Instrument requests retry after a transient error and report a correlated failure when the peer
  closes every HTTP connection before responding.
- History tests check the default time windows for candles and funding rates.
- Private account tests check replay and balance ordering. Authenticated HTTP retries reuse the
  original authorization header.
- Perpetual order tests check startup, limit order rejection, acceptance, fills, duplicate trades,
  stale updates, and repeated shutdown. The modify test submits three orders with consecutive
  nonces, then modifies and cancels the first order using the next two nonces. While the modify
  is pending, the client holds cancellations for the other two orders. It publishes the order
  update first, then the cancellations in client order ID order.
- If the peer disconnects before acknowledging a submission, the client looks up the original
  transaction hash after reconnecting. A missing receipt leaves the order unresolved without
  resubmission or rejection.
- Binary option tests check market statistics ordering and the settlement refresh cooldown.

### Limits

These tests do not establish deterministic market or conditional orders, resolution of late
receipts, engine reconciliation, or end-to-end binary option settlement. The comparison excludes
live venue state, TCP, TLS, WebSocket handshake keys, and operating system scheduling.

## Contributing

:::info
To contribute to the Lighter adapter or request a feature, see the
[contributing guide](https://github.com/nautechsystems/nautilus_trader/blob/develop/CONTRIBUTING.md).
:::
