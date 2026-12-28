# Derive

Derive (formerly Lyra) is a decentralized derivatives venue offering European-style options,
cash-settled perpetual swaps, and ERC-20 spot trading. Each trading subaccount belongs to the
user's EOA or multisig.

The v3 API batches operations for settlement on Ethereum. Orders match off chain and settle on chain, pairing
orderbook execution with self-custody. Orders use EIP-712 typed-data signatures from a session key scoped to a
subaccount. This keeps the signing key separate from the wallet owner. Users can rotate or revoke access
without moving funds.

## Overview

The Derive adapter is implemented in Rust under `crates/adapters/derive`. It exposes:

- `DeriveHttpClient`: Low-level REST connectivity to `api.derive.xyz/v3` (mainnet) or
  `testnet.api.derive.xyz/v3` (testnet).
- `DeriveWebSocketClient`: JSON-RPC WebSocket transport with subscription tracking, reconnect, and signed order entry.
- `DeriveInstrumentProvider`: Per-currency instrument fetch and caching.
- `DeriveDataClient`: Live market data client.
- `DeriveDataClientFactory`: Data client factory for the live node builder.
- `DeriveExecutionClient`: Live execution client for signed order, cancel, query, and report flows.
- `DeriveExecutionClientFactory`: Execution client factory for the live node builder.

Execution flows use EIP-712 typed-data signing against the venue's per-action module contracts.

Python surface available from `nautilus_trader.adapters.derive`:

- `DeriveDataClientConfig`, `DeriveExecutionClientConfig`
- `DeriveDataClientFactory`, `DeriveExecutionClientFactory`
- `DeriveEnvironment`
- `DERIVE`, `DERIVE_CLIENT_ID`, and `DERIVE_VENUE`

## Examples

- [Python examples](https://github.com/nautechsystems/nautilus_trader/tree/develop/examples/live/derive/)
- [Rust examples](https://github.com/nautechsystems/nautilus_trader/tree/develop/crates/adapters/derive/examples/)

## Derive documentation

Derive publishes API documentation at [docs.derive.xyz](https://docs.derive.xyz). Refer to it
alongside this guide for additional details.

### V3 deployment and migration

Derive's [migration completion announcement](https://x.com/DeriveXYZ/status/2107605164131852434)
announces completion of the v3 migration on October 6, 2026. The
[migration proposal](https://forums.derive.xyz/t/dip-launch-derive-v3/322) describes winding
down Derive Chain afterward. These sources do not specify an exact v2 API retirement date
or establish that v2 remains available as a fallback.

Verify the migrated owner, funded subaccount, and session-key permissions before starting execution. V3 uses
the ultimate owner EOA or Ethereum multisig as `wallet_address`, replacing the intermediate Derive Wallet. The
migration proposal splits standard-margin subaccounts by risk universe. Thus, confirm the v3 `subaccount_id`.
Do not assume the v2 ID selects the intended balances and positions. Portfolio-margin subaccounts migrate one
to one.

Migrated v2 admin keys receive trading, same-owner transfer, withdrawal, and liquidation scopes,
with expiry capped to 28 days after genesis, the v3 launch state. They do not receive `admin`,
`set_session_key`, or different-owner transfer permissions. V2 read-only and account keys migrate
without protocol scopes and cannot trade.
Check the key's current expiry, scopes, and permitted subaccounts through `private/session_keys`.
The owner must provision a scoped v3 key when the migrated key does not meet execution requirements:
an EOA calls `private/set_session_key`, and a contract owner submits the on-chain Set Session Key
action. See [Testnet onboarding](#testnet-onboarding) and [Mainnet onboarding](#mainnet-onboarding).

## Products

| Product type           | Supported | Notes                                                                                    |
| ---------------------- | --------- | ---------------------------------------------------------------------------------------- |
| ERC-20 spot            | ✓         | USDC-quoted `CurrencyPair`; see [Spot behavior](#spot-behavior) for live v3 limitations. |
| Perpetual swaps        | ✓         | Cash-settled in USDC, with per-currency listings such as `ETH-PERP`.                     |
| Options (calls / puts) | ✓         | European-style options using `{CURRENCY}-{EXPIRY}-{STRIKE}-{C\|P}`.                      |

### Real-world assets

Derive documents options and perpetuals on `NVDA`, `US100`, `US500`, and `WTI`.
Testnet also lists options and perpetuals on `ANT` and `XAUT`. Check `public/get_all_instruments`
for listings on your selected network. Add the underlying symbols to `DeriveDataClientConfig.currencies`.
For example, adding `NVDA` loads `NVDA-PERP.DERIVE` and the NVDA option chain.
The adapter uses `CryptoPerpetual` and `CryptoOption`, both with asset class `CRYPTOCURRENCY`.
Use native symbols or underlying codes to select these markets in NautilusTrader.
[Derive RWA contracts](https://docs.derive.xyz/rwa-assets)
[Derive instrument listings](https://docs.derive.xyz/api-reference/market-data/publicget_all_instruments)

To trade RWA derivatives, set `DeriveExecutionClientConfig.subaccount_id` to a funded subaccount
in the RWA risk universe. Use `public/get_risk_universes` to find a Standard Margin (`SM`) or
Portfolio Margin (`PM2`) manager that lists the perpetual symbol or option family, such as
`NVDA-OPTION`. Confirm the funded account's `manager_id` and `risk_universe_id` through
`private/get_subaccount`. The adapter preserves the instrument's `risk_universe_id` in its `info` metadata.
Check `private/session_keys` for an active key authorized for that subaccount and for orderbook
trading in the intended products.
[Derive managers and risk universes](https://docs.derive.xyz/trading/managers-and-risk-universes)

Select an RWA manager when you deposit to a new subaccount. Check the destination manager's
`collaterals` list in `public/get_risk_universes` before depositing or transferring an asset.
If you hold an eligible asset in another subaccount under the same wallet, `private/transfer_spot`
can create and fund the destination. Set `new_subaccount_manager` to the manager ID and
`to_subaccount_id` to `0`. Derive requires permission to create a subaccount and applies a minimum
transfer amount. Set the signed `max_fee_usd` to cover the sequencer fee.
[Derive same-owner transfers](https://docs.derive.xyz/trading/transfers-withdrawals)

## Symbology

Derive instruments use the native venue symbol with the venue suffix `.DERIVE`:

- Spot: `ETH-USDC.DERIVE` (base currency, quote currency).
- Perpetual: `ETH-PERP.DERIVE`, `BTC-PERP.DERIVE`.
- Option: `ETH-20260626-3000-C.DERIVE` (currency, expiry, strike, kind).

The first hyphen-separated segment of the symbol is the underlying currency. Instrument discovery
paginates `public/get_all_instruments` by product type and filters by `currencies` when set.
Subscribing to a new currency triggers a lazy REST fetch when `auto_load_missing_instruments`
is enabled (the default).

With `include_expired`, the provider merges the separate live and expired option listings by instrument
name. It keeps the live definition when both listings contain the same option near expiry. Perpetual and
spot listings ignore this setting. For the latest settlement price on an expired option, request that
instrument directly. Settlement prices in the paginated listing can lag.
[Derive instrument listing](https://docs.derive.xyz/api-reference/market-data/publicget_all_instruments)

The adapter uses the venue's `instrument_type` (`perp`, `option`, `erc20`) to identify the product.
Spot, perpetuals, and options all use the same Trade-module signing path.

### Spot behavior

:::warning
V3 testnet supports submitting and canceling passive `ETH-USDC` limit orders. Public spot trade frames,
tracked fill commissions, and restart reconciliation remain unverified on live v3.
:::

Use `minimum_amount` from the current instrument definition to size a spot order. Closing a spot balance
at a bounded price requires executable liquidity within that bound.

- **Sparse trades**: public spot trade channels (`trades.erc20.ETH`, `trades.ETH-USDC`) subscribe
  successfully but can be low-volume, so expect sparse trade frames.
- **Empty books**: the venue still broadcasts ticker and order book frames with a zeroed top of book. The
  adapter emits no quote when either side has zero price or size. See [Quotes](#quotes). Trade frames are
  match-driven and independent of book state, so a trade that empties the book still emits an event.
- **Standard Margin** applies risk-based haircuts to base asset balances, with separate factors for assets
  held and assets borrowed. [Derive Standard Margin](https://docs.derive.xyz/standard-margin)

## Environments

Configure the environment with the `DeriveEnvironment` enum on either client config.

| Environment | Config                       | REST                                | WebSocket                            |
| ----------- | ---------------------------- | ----------------------------------- | ------------------------------------ |
| Mainnet     | `DeriveEnvironment::Mainnet` | `https://api.derive.xyz/v3`         | `wss://api.derive.xyz/v3/ws`         |
| Testnet     | `DeriveEnvironment::Testnet` | `https://testnet.api.derive.xyz/v3` | `wss://testnet.api.derive.xyz/v3/ws` |

:::warning
Testnet uses Ethereum Sepolia with its own session keys and balances. **Mainnet and testnet API
keys are not interchangeable.**
:::

Public market data (book, ticker, trades) does not require credentials.

When upgrading from v2, replace the old Derive Wallet address in `wallet_address` or the wallet
environment variable with the owner's EOA or multisig address. See
[V3 deployment and migration](#v3-deployment-and-migration).

The EIP-712 domain separators, Action typehash, and Trade module addresses for both networks are shipped in
`crates/adapters/derive/src/common/consts.rs` and tracked against Derive's
[v3 action-signing reference](https://docs.derive.xyz/authentication/action-signing). Mainnet uses Ethereum
chain 1, and testnet uses Sepolia chain 11155111. Both use the same Trade module address. The owner is the EOA
or multisig. The session key supplies the signer address. `DeriveExecutionClientConfig::domain_separator`,
`action_typehash`, and `trade_module_address` accept per-instance overrides that take precedence over the
shipped values.

Order, trigger-order, and replace requests sign the seven-word Trade ABI with 1e18 fixed-point scaling.
Financial inputs must fit 12 fractional digits, including trailing zeros. Excess precision raises an error
instead of truncating the signed value. The request sends the same decimal values used to build the signature.

- **Nonce allocation.** Action nonces use UNIX nanoseconds and travel as decimal strings in requests
  and responses. Client instances in the same process share a monotonic stream per wallet and
  subaccount, regardless of wallet lettercase.
- **Clock rollback.** The allocator advances the last nonce only while it remains within one hour of
  local time.
- **Order window.** The adapter checks nonces against [local time minus 90 days, local time plus 1 hour].
  Derive's action-signing reference specifies a five-minute tolerance on either side of server time
  when placing an order. Its migration reference gives a wider window. Keep the host clock synchronized.
  [Derive action signing](https://docs.derive.xyz/authentication/action-signing#nonce-and-expiry)
  [Derive migration reference](https://docs.derive.xyz/migrating/breaking-changes)
- **Other time units.** Login timestamps use milliseconds, and signature expiry uses seconds.

### Switch an existing deployment to v3

1. Stop submitting orders and reconcile existing orders, fills, balances, and positions.
1. Verify the v3 owner address, funded subaccount, session-key expiry and scopes, and environment.
1. Connect with the v3 defaults and confirm public market data and authenticated account reads.
1. Validate minimum-size execution with explicit price, fee, and exposure bounds on testnet and
   mainnet before enabling the strategy.

If account reads or signing fail, stop execution and check the owner, subaccount, key permissions,
and signing constants against the selected environment. Reconcile venue state after reconnecting
before resuming orders. Changing only the URL to v2 is not a recovery procedure: this adapter uses
v3 request schemas, nanosecond nonces, and v3 signatures. It does not support the v2 API.

V2 trigger and TWAP orders did not carry over to v3. Check venue state before recreating intended
trigger orders. This adapter does not submit TWAP orders.

## Testnet onboarding

Steps to reach a position where the execution client can submit a signed order:

1. **Sign in to the testnet dashboard.** Open
   [testnet.app.derive.xyz](https://testnet.app.derive.xyz/) and connect the owner EOA or multisig.
1. **Copy the owner wallet address.** Use your EOA or multisig address as `wallet_address`. The client sends
   it in the `X-DeriveWallet` header. V3 has no separate Derive Wallet address.
1. **Fund a subaccount.** Follow Derive's [deposit guide](https://docs.derive.xyz/getting-started/depositing)
   to mint test collateral and deposit on Sepolia. The first deposit creates the funded trading subaccount
   and a fallback subaccount. Copy the funded trading subaccount's integer ID as `subaccount_id`. Orders
   require enough collateral to cover their margin.
1. **Generate a session key.** Follow Derive's
   [session-key guide](https://docs.derive.xyz/authentication/session-keys) to register a key with protocol
   scope `trade:orderbook:all`, or narrower product scopes, restricted to the funded subaccount. The separate
   off-chain `account_info` capability does not grant trading. Choose an expiry and verify the record through
   `private/session_keys`. Copy the raw secp256k1 private key as `session_key`. It stays local and is redacted
   from `Debug` output.

1. **Set the environment variables.** Export the three values the client reads in testnet
   mode (or pass them on `DeriveExecutionClientConfig`, where the config field wins):

   ```bash
   export DERIVE_TESTNET_WALLET_ADDRESS="0x..."  # owner EOA or multisig
   export DERIVE_TESTNET_SESSION_PRIVATE_KEY="0x..."  # secp256k1 session-key private key
   export DERIVE_TESTNET_SUBACCOUNT_ID="12345"  # integer subaccount id
   ```

EOA owners register keys through `private/set_session_key`. A multisig or contract owner must
first fund the account, then submit the Set Session Key action from the owner contract on Sepolia
or Ethereum. An on-chain registration is ignored when the account does not exist. Follow the
venue's [multisig guide](https://docs.derive.xyz/authentication/contract-owned-accounts).

To retire a key through the API, re-register it with an earlier expiry. Derive documents a minimum
cooldown of [5, 15] minutes. Contract owners can delete a key with an on-chain Set Session Key action
that sets expiry to `0`. [Derive session keys](https://docs.derive.xyz/authentication/session-keys)
[Derive contract-owned accounts](https://docs.derive.xyz/authentication/contract-owned-accounts)

### Minimum funding

Funding must cover the venue's initial-margin requirement and pending-order reservations.
Order acceptance also depends on the venue's price, quantity, and execution rules.
For passive orders, use the instrument's `minimum_amount` to estimate the smallest viable order.
Use the venue's margin figures to size funding for that order. For options,
`public/get_instrument` provides contract details. Use the account health and order quote
endpoints below to estimate margin.

For a fill round-trip, cover the venue's margin requirement, fees, and a bounded price move. Use current
executable quotes, the smallest viable quantity, `max_fee_per_contract`, and a limit price or bounded
`market_order_slippage_bps`. Close observed perpetual or option exposure with a reduce-only market or
`IOC`/`FOK` order. Close spot exposure with an opposite-side order. Confirm no open orders or positions
remain.

For order-size limits and taker exceptions, see [Instrument loading](#instrument-loading).

### Check account health

Use `private/get_subaccount` after funding to confirm `initial_margin` stays positive once the
intended exposure's initial margin is applied. Both health fields include collateral credit
and position mark-to-market value after the venue's risk charges:

| Venue field          | Meaning                              | Consequence when negative                                                 |
| -------------------- | ------------------------------------ | ------------------------------------------------------------------------- |
| `initial_margin`     | Signed net initial-margin health     | Venue rejects risk-increasing orders that would make this value negative. |
| `maintenance_margin` | Signed net maintenance-margin health | Subaccount is exposed to liquidation.                                     |

The adapter's `query_account` command emits this snapshot as an `AccountState` event so the strategy layer can
inspect current health. These net-health values exclude pending open-order reservations. For the mapping,
see [Account state](#account-state).

To estimate pre- and post-order initial-margin health, call Derive's `private/order_quote` directly with a
signed order payload and account authentication. Derive validates the parameters at submission, including
the [fee cap](#order-signing-and-pricing).
[Derive order preview](https://docs.derive.xyz/api-reference/orderbook/privateorder_quote)

## Mainnet onboarding

Mainnet onboarding mirrors testnet against the production dashboard. Use real funds.

1. **Sign in to the mainnet dashboard.** Open [app.derive.xyz](https://app.derive.xyz/) and connect
   the owner's EOA or multisig wallet.
1. **Copy the owner wallet address.** Use the EOA or multisig address as `wallet_address`. The client uses it
   for authentication and as the signed action's owner.
1. **Fund or pick a subaccount.** Follow Derive's
   [deposit guide](https://docs.derive.xyz/getting-started/depositing) to deposit USDC or supported collateral
   on Ethereum. A first deposit creates the funded trading subaccount and a fallback subaccount. Copy the
   funded trading subaccount's integer ID as `subaccount_id`. Confirm via `private/get_subaccount` that the
   deposit appears in the collateral balances. The adapter's `query_account` exposes modeled rows in
   `AccountState.info.collaterals`.

   Check `net_initial_margin` and `net_maintenance_margin` in the emitted metadata as described in
   [Check account health](#check-account-health). Positive net health alone does not prove that an order can
   be accepted.
1. **Generate a mainnet session key.** Follow Derive's
   [session-key guide](https://docs.derive.xyz/authentication/session-keys) to register a key with protocol
   scope `trade:orderbook:all`, or narrower product scopes, restricted to the subaccount. Verify its scopes
   and expiry through `private/session_keys`. Contract owners use the on-chain registration described in
   [Testnet onboarding](#testnet-onboarding), on Ethereum for mainnet. Copy the raw secp256k1 private key.
   Prefer short-lived keys for exploratory runs. See [Testnet onboarding](#testnet-onboarding) for key
   retirement.
1. **Set the environment variables.** Export the three mainnet values (or pass them on
   `DeriveExecutionClientConfig`, where the config field wins):

   ```bash
   export DERIVE_WALLET_ADDRESS="0x..."  # owner EOA or multisig
   export DERIVE_SESSION_PRIVATE_KEY="0x..."  # secp256k1 session-key private key
   export DERIVE_SUBACCOUNT_ID="12345"  # integer subaccount id
   ```

### Select the example network

:::warning
**The Rust `node_exec_tester` example defaults to mainnet with `DRY_RUN` disabled.** Both Rust and Python
examples select the network with `DERIVE_ENVIRONMENT` in the source file. Check it before every run.
Set it to testnet to use test funds. Enable `DRY_RUN` in the execution example to connect without
submitting orders.
:::

Production deployments select the network via `DeriveDataClientConfig::environment` /
`DeriveExecutionClientConfig::environment`.

## Referral code attribution

Every signed order, replace, and trigger order carries the hard-coded NautilusTrader referral
code. Derive funds the referral program from its own revenue, so attribution adds no trading cost,
needs no approval, and is not configurable. This helps us gauge real usage of the integration
and prioritize ongoing maintenance.

## Market data

| Capability                     | Supported | Notes                                                                   |
| ------------------------------ | --------- | ----------------------------------------------------------------------- |
| Request instrument (REST)      | ✓         | `public/get_instrument`; loads one instrument into the local cache.     |
| Request all instruments (REST) | ✓         | Paginated `public/get_all_instruments`, optionally scoped by currency.  |
| Instrument subscription        | -         | *Not supported.* Configure `currencies` for periodic REST refresh.      |
| Order book deltas (L2_MBP)     | ✓         | Channel: `orderbook.{instrument}.{group}.{depth}`.                      |
| Order book depth (L2_MBP)      | ✓         | Same order book channel with `depth=10`.                                |
| Order book at interval         | -         | *Not supported.* Maintain interval books from deltas locally.           |
| Order book snapshot (REST)     | -         | *Not supported.* The venue has no book snapshot endpoint.               |
| Historical book deltas (REST)  | -         | *Not supported.* The venue has no historical book endpoint.             |
| Quotes (`ticker_slim`)         | ✓         | Channel: `ticker_slim.{instrument}.{interval}`.                         |
| Quote snapshot (REST)          | ✓         | `public/get_ticker`, up to one `QuoteTick` per instrument request.      |
| Historical quotes (REST)       | -         | *Not supported.* The venue exposes ticker snapshots only.               |
| Trades                         | ✓         | Channel: `trades.{instrument_type}.{currency}`.                         |
| Historical trades (REST)       | ✓         | Chronological and deduplicated; `limit` retains the newest trades.      |
| Bars / OHLC (REST)             | ✓         | Closed minute, hour, day, and week bars stamped at bucket close.        |
| Bars / OHLC (WS)               | -         | *Not supported.* The venue has no candle subscription channel.          |
| Mark price stream              | ✓         | Derived from `ticker_slim`; shares the quote subscription.              |
| Index price stream             | ✓         | Derived from `ticker_slim`; shares the quote subscription.              |
| Funding rate stream            | ✓         | Derived from the funding rate field on perp tickers.                    |
| Funding rate history (REST)    | ✓         | Chronological for perpetuals; `limit` retains the newest valid rows.    |
| Instrument status              | -         | *Not supported.* The instrument definition carries `is_active`.         |
| Instrument close               | -         | *Not supported.* The venue publishes option settlement over REST only.  |
| Option greeks                  | ✓         | Derived from `option_pricing` on option tickers.                        |
| Option chain                   | ✓         | Aggregated from quotes and greeks; `public/get_ticker` locates the ATM. |

### Quotes

`request_quotes` fetches the current ticker. The response is empty if the snapshot timestamp is
before `start` or after `end`, when set. The adapter emits `DataEvent::RequestFailed` if the
ticker cannot be fetched or parsed, or if shutdown cancels an accepted request.

WebSocket tickers report complete snapshots for perpetuals, options, and spot. If either side has
zero price or size, the adapter clears that instrument's internal quote state and emits no
`QuoteTick` (logged at DEBUG). Quotes resume when a snapshot supplies both sides with nonzero
prices and sizes.

The last published quote remains in the Nautilus cache with its original timestamps. Suppressing
quote output does not withdraw that cached quote. For decoded tickers, other subscribed fields, including mark
and index prices, funding rates, and option greeks, continue to emit independently.

### Instrument loading

`request_instrument` calls `public/get_instrument` for the requested `InstrumentId` and
caches the returned definition before emitting the response. The cached instrument carries
the precision and increment fields used by later quote, trade, book, and bar parsing.

The quantity fields map as follows for perpetuals, options, and spot:

| Derive field     | Nautilus field           | Handling                                                |
| ---------------- | ------------------------ | ------------------------------------------------------- |
| `minimum_amount` | `info["minimum_amount"]` | Retained as venue metadata; `min_quantity` stays unset. |
| `amount_step`    | `size_increment`         | Order quantity increment.                               |
| `maximum_amount` | `max_quantity`           | Maximum order quantity.                                 |

:::warning
Derive can fill taker orders below `minimum_amount`, while orders that would rest on the book
can be rejected with `11012: Invalid amount`. **Derive decides whether a sub-minimum order is valid.**
:::

Option instruments carry `exercise_style` `EUROPEAN` and `settlement_type` `CASH`. Derive definitions have
neither field; the values follow the [Derive product specification](https://docs.derive.xyz/supported-products).

Instrument loading treats venue error `12001` as an empty result for the affected product type. Thus, a
missing perp, option, or spot listing for a currency does not block its other products. Rows that fail to
parse into domain instruments are logged and skipped while valid rows continue to load. Malformed response
fields fail that currency's fetch. A fetch error during initial loading also fails the connection.

### Historical data

| Data          | REST endpoint                       |
| ------------- | ----------------------------------- |
| Trades        | `public/get_trade_history`          |
| Bars          | `public/get_tradingview_chart_data` |
| Funding rates | `public/get_funding_rate_history`   |

Null or empty required candle values or historical funding rates fail the request with a logged
error and no data response. A malformed candle page also discards previously fetched pages in that
request. Subsequent valid requests continue normally.

#### Trade direction and deduplication

Public REST history and WebSocket trades can return maker and taker rows under the same
`trade_id`. Each row's `direction` is that participant's side. The adapter uses the taker's
side as the aggressor direction and inverts a maker row's direction. For maker/taker pairs,
the result is independent of row order.
Live v3 maker WebSocket row mapping remains unverified.
For rows with an absent `liquidity_role`, the adapter treats `direction` as the taker's side.
It maps an unrecognized role to `AggressorSide::NoAggressor` and logs a warning
with the trade and instrument identifiers.

Historical trade requests emit one `TradeTick` per trade ID within the request. The live feed suppresses
paired rows and reconnect replays while their IDs remain in a cache of the latest 4,096 trades. Automatic
reconnect retains this cache. Explicit disconnect or reset clears it.

#### Bar requirements and time bounds

- **Aggregation and price**: bars require `EXTERNAL` aggregation and `PriceType::Last`, since
  Derive candles are trade-based.
- **Periods** include 1, 5, 15, and 30 minutes, 1, 4, and 8 hours, 1 day, and 1 week. The adapter
  rejects other periods before sending the request.
- **Time bounds**: the bar `end` bound selects buckets by their start time at the venue. Responses
  omit any bucket whose close is after the request time, including the still-forming bucket
  returned by the venue.

### Order book feeds

Derive exposes book deltas and depth snapshots through the same
`orderbook.{instrument}.{group}.{depth}` channel family. `subscribe_book_deltas` publishes
snapshot deltas as `OrderBookDeltas`, while `subscribe_book_depth` fixes `depth=10` and
publishes `OrderBookDepth` snapshots.

Each grouped [book update](https://docs.derive.xyz/subscriptions) is a full snapshot.
Delta and depth consumers with matching channel arguments share a subscription and recovery state.
The channel stays active until its last consumer unsubscribes.

The feed has no change ID, so the adapter uses its millisecond timestamp as the output sequence:

- The adapter accepts only timestamps strictly newer than the last accepted timestamp, including across reconnects.
- An advancing empty snapshot clears the book and counts as an update.

Derive documents no timestamp ordering guarantee. `publish_id` can restart after resubscription.

## Execution

Derive uses the configured session key for authenticated execution:

- Order submission and replacement requests carry locally generated EIP-712 signatures.
- The live execution client sends order writes over the authenticated WebSocket and receives
  account, order, trade, and balance updates through private channels.
- Report generation, account refreshes, and instrument lookups use REST.

Order, fill, and position report collection runs on runtime workers. Order and fill results finalize
on the core thread against current order bindings and fill delivery state. A change to an observed
binding during collection fails the request, and fills already delivered are excluded. When the requested
scope has a pending replacement or unresolved binding, order and fill reports collect inline. Startup
mass-status collection remains inline.

### Fills and settlement

The adapter ingests live and historical fills using `trade_id` and `order_id` as execution identities.
Quantity, price, and fee decode as `Decimal`. Commission rounds to USDC's Nautilus precision.

Order status and private fill reports use the optional order label as `client_order_id` when it is a valid
Nautilus identifier. The adapter omits unrepresentable labels with a warning and retains venue identities and
financial values. Reconciliation can resolve these fills by venue order ID.

Null, empty, or missing required financial values fail decoding. Private trade arrays skip malformed rows with
a warning. Invalid financial wire values reject a public WebSocket frame or public REST page. Unrepresentable
required trade or order IDs fail per-row parsing. The adapter warns and continues with the remaining rows.

Settlement metadata does not gate a fill. `batch_status` and the Ethereum L1 batch `tx_hash`
can be null when execution first arrives. The adapter also accepts absent `op_uuid` metadata,
although the private-trade schema requires it. Published batch stages and their matching
`Error` states describe settlement progress or failure of a batch stage. The adapter does not
reverse or void a fill when a batch stage reports an error.
See the venue's [API changelog](https://docs.derive.xyz/changelog).

Private self-trade ID uniqueness and whether `trade_fee` includes a nonzero external order
`extra_fee` remain unverified. Private fills deduplicate by `trade_id`, so complete self-trade
accounting depends on the venue assigning distinct IDs to both legs. The adapter does not submit
`extra_fee`.

Trade channels have no settlement-status filter: the adapter subscribes to
`trades.{instrument_type}.{currency}` and `{subaccount_id}.trades`. Fill-report queries skip IDs
already in the live emitted-trade cache and deduplicate repeated IDs within a page and across
pages of the same query. Querying a trade does not record it as emitted. Core reconciliation uses
persisted order trade IDs to reject repeated fill application after replay or restart.

Live dispatch constructs the fill report and commission before changing order state. A commission conversion
failure leaves the trade unprocessed so a replay can retry it. The adapter records the trade ID as emitted
only after delivery succeeds. Failed delivery retains the native trade record.

For a tracked order, a native fill can establish its first venue binding before an acknowledgement arrives.
The adapter emits `OrderAccepted` before `OrderFilled`. A fill whose side conflicts with the tracked order
remains deferred, including after that order reaches a terminal state.

Private order and trade updates can arrive before REST reflects the order state, fill, or position.
Settlement progress does not trigger extra history polling in the adapter.

:::note
`DeriveHttpClient` also exposes HTTP order-entry methods for tooling and tests.
:::

Perpetuals, options, and ERC-20 spot pairs all use the Derive Trade module. Spot has no
separate signing path, and reconciliation treats spot instruments like other instrument
classes except for the reduce-only guard described below.

The adapter supports ordinary `private/order` requests: `LIMIT` and `MARKET` orders with
`GTC`, `IOC`, or `FOK` time-in-force values. It also supports Derive trigger orders for the
Nautilus-native stop and if-touched order types listed below. Unsupported Nautilus order
types are denied locally with `OrderDenied` before submission, so they cannot fill at the venue.

:::warning
**Market orders require a cached quote before submission.** Without one, the adapter emits
`OrderDenied` and never signs.
:::

The adapter prices a market order from the cached quote at submission; pricing makes no venue
request. It applies `market_order_slippage_bps` above the ask for a buy or below the bid for a
sell, then rounds the limit price up for a buy or down for a sell to the instrument's price
increment. A sell bound below one increment signs at one increment. An order that waits for
matching quota signs this bound from submission. If the bound is not positive, the adapter emits
`OrderRejected` and sends nothing.

For an option priced at 200 price increments or less, such as 20 USDC at a 0.1 increment, the
default 50 bps bound is at most one increment beyond the touch. If the best price moves further
before the order matches, Derive rejects it with `11009`, and a close on stop leaves the position
open. The cached quote refreshes once per ticker interval, 1000 ms by default, and keeps its last
two-sided value while either side of the book is empty. To close options on a thin book, raise
`market_order_slippage_bps` or submit a reduce-only `IOC` limit order. A ticker interval of 100 ms
shortens the lag only while both sides are quoted, and only when the first ticker feed for the
instrument requests it (see [Shared ticker subscription](#shared-ticker-subscription)).

A ticker with an empty side does not remove the last published quote from the cache (see
[Quotes](#quotes)). A market order on that side still signs its bound from that quote. While the
side stays empty at the venue, the order does not fill.

### Replacing regular orders

Derive implements regular order modification as cancel-replace. The adapter keeps one client order
identity across the native venue order IDs and emits `OrderUpdated` before routing child fills.
Commands use the current venue binding while delayed fills retain their original venue order IDs.

Replacement quantity is the requested gross quantity less all proven prior fills. For example,
replacing an order that has filled `0.3` with a gross target of `1.5` signs a child amount of `1.2`.
The request also sets `expected_filled_amount` to the observed current-leg fill ceiling. Derive's
[replace guard](https://docs.derive.xyz/trading/order-types#replace-atomic-cancel-+-replace) rejects
the replace when the target's filled amount moves past that value. Logical
order reports include cumulative fills, a quantity-weighted average when all required native
averages are available, and the earliest native creation timestamp as the acceptance time.

### Startup reconciliation

Set execution-client `load_ids` to restrict reconciliation to specific instrument IDs. `None` or an empty
list includes every Derive instrument. Bulk-load their currencies through data-client `currencies`.
Continuous reconciliation preserves excluded positions when the snapshot omits them and skips
targeted status queries for this client's orders on excluded instruments.
`reconciliation_instrument_ids` can apply a further filter at the engine level.

1. **Load the portfolio.** The execution client publishes account state and loads the instrument definitions
   required by the in-scope native portfolio and this client's cached active orders, including owned orders
   outside `load_ids`. It emits each definition the engine cache lacks before private streaming starts, without
   waiting for the cache. `LiveNode::run()` applies emitted definitions after every execution client connects
   and before startup reconciliation.
1. **Restore active orders.** The client restores owned order context from cached order events, including known
   venue IDs and processed trade IDs. It then verifies those orders against native open orders and history for
   their instruments. Historical metadata gaps do not prevent this binding check.
1. **Refresh after subscription.** Once the venue confirms the private subscriptions, the client refreshes
   account state and required instrument definitions before processing stream updates. This closes the interval
   between the initial portfolio snapshot and subscription confirmation.

#### Report scope

- **Excluded records.** The adapter logs them at debug level. They do not make history incomplete.
- **Missing active metadata.** An included active order or position with missing metadata fails the request.
- **Missing historical metadata.** The adapter logs a warning. Direct report requests fail.
  Mass-status requests follow the [snapshot coverage](#snapshot-coverage) rules.

Report generation does not fetch missing definitions. A single-order query fails if the venue returns an excluded
record. Private WebSocket streams remain subaccount-wide.

#### Replacement bindings

When `private/get_order` returns `11006` for a known venue ID, the adapter searches paginated
`private/get_order_history` for that exact ID. It does not infer an unproved replacement binding
from an order label. An unresolved successor blocks startup or report generation. The adapter also
denies individual cancels and modifies and returns an error for batch cancel and `cancel_all_orders`
before transmission.

While the process retains a replacement's signing nonce and target, a native REST row can resolve
it using the same parent-ID and nonce checks as a WebSocket row. Replacement history reads start
one hour before the retained nonce timestamp, allowing for the venue's accepted future nonce window.
An absent successor does not prove that the replacement failed. After a process restart, cached
`PendingUpdate` events do not retain enough evidence to resolve an ambiguous replacement automatically.

If an unresolved replacement prevents startup, follow these steps.

1. Stop the trading node and preserve its cache and order event history.
1. Inspect the subaccount's native orders, trades, and positions through the venue's account tools. Match
   owned orders by their native IDs and replacement ancestry. A matching label alone does not establish
   ownership of a successor.
1. Resolve the outstanding venue orders and reconcile the cached order state against confirmed native records
   before resuming trading. The adapter provides no automatic cache repair for this case. Clearing
   `PendingUpdate` alone does not establish the replacement's outcome.

| Order status query                         | Result                                  |
| ------------------------------------------ | --------------------------------------- |
| Open-only request                          | Active orders                           |
| Request for a known replaced leg           | Current logical order                   |
| Single-order or bulk query, uncached chain | Native reports for the replacement legs |

Mass status retains native replacement legs and fills.

- **Startup restoration.** For an uncached replacement chain, startup reconciliation restores the proven live
  successor with cumulative fills and native venue order IDs. Recovered successors support queries, modification,
  and cancellation. Reconnect snapshots leave uncached replacement reports native and do not reconstruct chains.
- **History extension.** When an uncached chain starts before a bounded lookback, mass status extends the full
  history window to the chain's first leg.
- **Fill companions.** Mass status fetches companions missing from history and open orders by exact venue ID,
  including uncached orders, and retains them outside the lookback window.
- **Order identity.** Cached legs retain identity and replacement checks. Uncached orders and fills with reused
  labels outside one replacement chain omit client order IDs. The check uses history and open-order ancestry.
  Active open orders keep their IDs.
- **Engine filters and timeouts.** Startup validates all labeled uncached chains on in-scope instruments before
  engine filters apply, including other bots' chains. Invalid chains can prevent startup. Long chains extend
  history reads and can exceed the reconciliation timeout.

**Do not let another process replace orders adopted by this node.** Startup registers all adopted open orders
for tracking. An external replacement without a local pending modify leaves the binding unresolved. It blocks
reports and commands until the native state is reconciled and the node restarts.

#### Snapshot coverage

- **Active orders.** Every mass-status request reads both resting orders and pending trigger orders. The request
  fails if either read fails, or if an included active order cannot be parsed or mapped, even when only order
  history returns that order.
- **Bounded startup and on-demand snapshots.** The adapter retains valid reports and marks coverage incomplete
  if order history, fill, or position retrieval fails, historical rows or metadata are missing, or an uncached
  companion remains unavailable after fallback. Failed order history skips companion lookups. Fill history that
  the adapter cannot decode still fails the request.
- **Reconnect snapshots and unbounded mass-status requests.** The request fails if a source fails, records are
  lost, or a fill has no matching order report. It stops at the first fill companion unavailable after fallback
  and retains the venue error as the cause. It accepts retained historical rows with inferred precision.
- **Uncached replacement chains at startup.** Recovery requires complete order, fill, and position sources, with
  native fills matching each previous leg and the cumulative filled quantity. Otherwise the request fails.
- **Identity and companion errors.** Contradictory identities or invalid replacement ancestry fail requests,
  including bounded snapshots. Conflicting order history rows only make a bounded snapshot incomplete, unless
  order history also returns an active order. With history available, unavailable cached companions or lookup
  errors other than `11006` also fail requests.
- **Pagination changes.** If the venue changes a private history's record or page count during pagination,
  the adapter discards the scan and restarts it at most twice. Further count changes fail that scan. Only a
  bounded startup or on-demand snapshot can continue after its order history scan fails.

### Margin model selection

Set `DeriveExecutionClientConfig.subaccount_id` to an existing Standard Margin (`SM`) or Portfolio Margin
(`PM2`) subaccount. Each subaccount is bound to the manager chosen at creation and its risk universe. The
adapter reads those identities from `private/get_subaccount`. The same account query, order, position-report,
and reconnect paths serve both models. Configure data-client currencies for the products supported by that
manager.

Create or fund subaccounts through the venue's account tools before connecting. The adapter does
not change their margin model or reproduce the venue's portfolio risk engine. See Derive's
[managers and risk universes](https://docs.derive.xyz/trading/managers-and-risk-universes)
for supported collateral and instruments.

The default native risk engine checks per-instrument initial margin against free balance in the
required currency. The adapter retains venue perpetual margin rates, when present, in instrument metadata
under `perp_details.srm_perp_margin_requirements`. Those rates do not populate Nautilus instrument margin
fields. The risk engine does not use Derive's PM2 net-health metadata for order admission or portfolio
sizing. With collateral in another currency, Nautilus can deny an order even when Derive reports positive
PM2 health. Live behavior with cross-currency collateral and nonzero maintenance-margin credits (`mm_credits`)
remains unverified.
[Derive instrument definition](https://docs.derive.xyz/api-reference/market-data/publicget_instrument)

### Account state

Derive holds margin at the subaccount level. `AccountState` separates collateral balances,
margin requirements, and net account health.

#### Collateral balances

- `total` is the collateral `amount` (for example USDC or ETH), rounded to the registered currency precision.
- `locked` is zero. The adapter keeps pending vault-deposit holds in metadata.
- `free` equals the rounded `total`.
- `AccountState.info.collaterals` preserves a subset of each collateral row, with exact decimal strings.
- `collaterals[].initial_margin` is USD credit contributed by that collateral, not locked funds.

#### Margin requirements

The adapter emits one account-wide `MarginBalance`:

| Nautilus field | Derived USD requirement                                           |
| -------------- | ----------------------------------------------------------------- |
| `initial`      | `positions_value - positions_initial_margin - open_orders_margin` |
| `maintenance`  | `positions_value - positions_maintenance_margin`                  |

The source `positions_*_margin` fields are signed health contributions that include position
mark-to-market value. Subtracting them from `positions_value` extracts the corresponding risk
requirement. `open_orders_margin` is a signed deduction for pending order reservations, so it
increases the extracted initial requirement. The adapter uses subaccount aggregates, which
retain venue portfolio offsets, and emits no per-instrument margin balances.

The emitted requirements round to native USD precision (two decimal places, with ties rounded to even). The
subaccount's `currency` array does not determine their denomination. Modeled source values remain in
`AccountState.info`. The adapter does not calculate collateral haircuts or apply another adjustment for
`mm_credits`.

:::warning
`net_initial_margin` and `net_maintenance_margin` in `AccountState.info` report current net health, including
position mark-to-market value. They exclude pending open-order reservations. Use the venue's order quote for
pre/post initial-margin health. Actual order acceptance determines whether an additional order can execute.
:::

#### Account metadata

`AccountState.info` carries account identities, signed net health, and exact risk values:

- `net_initial_margin` and `net_maintenance_margin` carry net health.
- `positions_value` carries the aggregate position mark-to-market value.
- `positions_initial_margin` and `positions_maintenance_margin` carry signed position-health contributions.
- `open_orders_margin` carries the signed initial-health deduction for pending order reservations.
- `margin_type` and `manager_id` identify the margin model. `risk_universe_id` identifies its risk universe.
- `currency` preserves the venue's currency array.
- `collaterals` preserves a subset of each collateral row, with exact decimal strings.
- `mm_credits` carries maintenance-margin credits from risk-universe loss socialization.
- `projected_margin_change` preserves the projected change in `net_maintenance_margin` one minute
  after the next option expiry.
- `vault_deposit_holds` preserves pending reservations, including native amounts and target vault IDs.
- `is_under_liquidation` carries liquidation status.

Modeled decimals are JSON strings, exact within `Decimal` range and its maximum scale of 28. Source values
beyond that scale round during decoding. Native balances can also round amounts smaller than their currency's
precision to zero. Use the collateral metadata when that precision matters. The venue does not specify whether
pending vault holds are included in collateral amounts, so the adapter neither subtracts them from nor adds
them to balances.

A snapshot marked `failed_to_fetch` or missing required fields emits no `AccountState`, fails initial
connection, and skips post-reconnect mass status. Invalid nested rows, including positions outside native
`Quantity` precision or range, fail the whole account snapshot. Position-report requests additionally require
amounts to fit the cached instrument's size precision. A position conversion failure rejects the whole mass
status, including its order and fill reports. This preserves cached positions instead of treating a missing
position report as flat.

Position reports preserve the venue's average entry price. For perpetuals and options, this price includes opening fees
and can differ from the average reconstructed from real fill prices. The adapter uses
[`AvgPxReconciliation::OpeningOnly`](../concepts/execution/reconciliation.md#reported-entry-averages) for
perpetuals and options: a matching position quantity does not require the fill-derived average to equal the reported
average. Real fill prices, quantities, and commissions remain intact. Nautilus keeps commissions out of the
position's average entry price and deducts them from realized PnL. Spot positions retain the default
average-price reconciliation.

When fill history is absent, recovery opens a synthetic position at the reported average,
rounded to the instrument's price precision. With partial history, synthetic recovery can
produce an approximate cost basis. Set the reconciliation lookback to cover the current
position's opening fills when exact fill-based accounting is required.

### Conditional orders

Derive trigger orders use `private/order` with trigger fields. The venue assigns the order id
and stores them with `order_status=untriggered` until its
trigger worker submits the signed child order. Reconciliation therefore reads both
`private/get_open_orders` and `private/get_trigger_orders`.

Live v3 trigger firing and missed-update recovery with delayed history or position views remain
unverified. A successful reconnect or restart does not establish those cases.

#### Signature expiry

API v3 accepts order signatures with lifetimes in [10 seconds, 120 days]. MMP orders have a 15-minute maximum.
The adapter signs trigger orders with a fixed 31-day expiry and leaves their MMP flag disabled.
`signature_expiry_secs` controls ordinary orders and replacements. It must exceed 10 seconds to allow signing
latency, with a maximum of 120 days, or 900 seconds when `cancel_on_disconnect=True`.
See [action signing](https://docs.derive.xyz/authentication/action-signing).

The signing session key must remain valid through the signature expiry. Before submitting a trigger,
check the key's expiry through [`private/session_keys`](https://docs.derive.xyz/api-reference/session-keys/privatesession_keys)
and register or renew a key with more than 31 days remaining. Changing `signature_expiry_secs` does not
shorten trigger signatures. When Derive rejects a submission with error `14038` and reports both expiries,
the adapter's `OrderRejected` reason and log identify them in UNIX seconds and ask for a key valid through
the signature expiry.

#### Supported types

| Nautilus order type | Supported | Derive `order_type` | Derive `trigger_type` | Notes                          |
| ------------------- | --------- | ------------------- | --------------------- | ------------------------------ |
| `StopMarket`        | ✓         | `market`            | `stoploss`            | Uses trigger price as bound.   |
| `StopLimit`         | ✓         | `limit`             | `stoploss`            | Sends limit and trigger price. |
| `MarketIfTouched`   | ✓         | `market`            | `takeprofit`          | Uses trigger price as bound.   |
| `LimitIfTouched`    | ✓         | `limit`             | `takeprofit`          | Sends limit and trigger price. |
| `MarketToLimit`     | -         | -                   | -                     | *Not supported by Derive*.     |
| Trailing stops      | -         | -                   | -                     | *Not supported by Derive*.     |
| TWAP / algo / RFQ   | -         | -                   | -                     | *Not exposed by this adapter*. |

The adapter maps Nautilus `TriggerType::Default` and `TriggerType::MarkPrice` to Derive
`trigger_price_type=mark`. Derive's error-code reference states that index and last-trade trigger price types
are unsupported. Thus, the adapter denies `IndexPrice`, `LastPrice`, `BidAsk`, and other trigger price types
locally with `OrderDenied` before submission.

#### Updating a trigger

Derive error `11054` states that trigger orders cannot replace or be replaced. The adapter therefore denies
Nautilus modify requests for trigger orders with an `OrderModifyDenied` event. Cancel and resubmit for
trigger updates.

#### Trigger price offsets

Derive validates the trigger price side and rejects a trigger that does not sit beyond the current price in
the expected direction with error `11051`. The trigger price is fixed when the order is signed. Thus, a tight
offset on a fast-moving or high-priced instrument can drift onto the wrong side before venue receipt.

:::warning
Size the trigger offset to comfortably exceed expected price movement during submission
(for `ETH-PERP`, tens of dollars rather than a few cents). A too-tight offset produces
spurious `11051` rejections.
:::

### Cancel on disconnect

Set `cancel_on_disconnect=True` to enable
[cancel-on-disconnect (COD)](https://docs.derive.xyz/trading/cancel-on-disconnect) for resting GTC and
post-only limit orders, including replacements.
The session key needs `trade:all` (`Trade(All)`) across all subaccounts. Onboarding keys restricted to
`trade:orderbook:all` do not qualify.

```python
from decimal import Decimal

from nautilus_trader.adapters.derive import DeriveEnvironment
from nautilus_trader.adapters.derive import DeriveExecutionClientConfig

exec_config = DeriveExecutionClientConfig(
    environment=DeriveEnvironment.TESTNET,
    max_fee_per_contract=Decimal("1000"),
    cancel_on_disconnect=True,
)
```

With this option enabled:

- **Startup**: the client enables wallet-wide COD and waits up to
  `cancel_on_disconnect_confirmation_timeout_secs` (30 seconds by default) for confirmation.
  It then authenticates a fresh execution connection before becoming ready. Setup or login failure
  closes the connections and fails startup. The wallet setting persists if Derive applied it.
  Set the node connection timeout, which defaults to 60 seconds, to cover confirmation and regular startup.
- **Orders**: eligible submissions and replacements carry `mmp: true`. Signature expiry must be at most
  900 seconds; the default is 600. IOC, FOK, market, and trigger orders keep their existing MMP flags.
  MMP tags also apply any existing MMP thresholds and freeze rules; the adapter does not configure or reset MMP.
- **Lifecycle**: the wallet setting persists and applies at login. Automatic reconnect uses that setting
  without toggling it, and shutdown never disables it. Coordinate clients sharing the wallet; existing
  connections and orders do not gain protection retroactively.

The default, `False`, leaves the stored wallet setting and order MMP flags unchanged.

:::warning
COD cancels only the dropped connection's `mmp: true` orders and RFQ quotes, including on graceful server shutdown. Non-MMP, trigger, and algo orders
remain outside its protection. Retain explicit cancellation and shutdown procedures.
:::

For manual control, use the low-level Rust `DeriveWebSocketClient::set_cancel_on_disconnect(enabled)`.
Only `"ok"` confirms success; venue errors and malformed responses propagate. A timeout, lost reply, or
malformed reply leaves the stored setting uncertain. Coordinate other clients and reassert the intended value:

1. Wait until `private/get_account` reports the acknowledged `cancel_on_disconnect` value within your deadline.
   Account reads can lag the acknowledgement.
1. Call `disconnect()` then `connect()` on each affected client. A change does not affect existing connections.

Low-level order conversion leaves MMP disabled. Set `mmp: Some(true)` on eligible payloads sent through
`execution_handle().submit_order` and sign with a [lifetime of at most 15 minutes](#signature-expiry).

### Individual cancellation

For a known venue order ID or an in-flight local submit or replacement, `cancel_order` uses
the authenticated session active when the command arrives. During a local write, it waits up to
`ws_timeout_secs` (10 seconds by default) for the current venue order ID. For a regular submit,
it checks the signed nonce against an authenticated WebSocket or REST order record. Once the
binding is proved, normal rate limits and the full venue response timeout apply.

- If the order becomes terminal before enqueue, the adapter sends neither a cancel nor an event.
- If the wait expires or the venue order ID or session changes before enqueue, the adapter emits
  `OrderCancelDenied`.
- If an earlier submit ends ambiguously and its venue order ID remains unproved, the adapter denies
  an individual cancel immediately.
- While the adapter tracks an individual or deferred batch cancel as pending, it denies another
  individual or batch cancel for the same nonterminal order with `OrderCancelDenied`. Batch cancels
  must first pass the [bulk cancellation checks](#bulk-cancellation).

When a regular order has no venue order ID and can use the fallback, the adapter cancels by label
on the instrument in the command. The same label on another instrument is outside that request.

See [Order rejection semantics](#order-rejection-semantics) for responses after enqueue.

### Bulk cancellation

#### Selection and routing

Derive supports both multi-order cancellation methods exposed by `Strategy`.

| Strategy method          | Supported | Parameters                                                            | Notes                                      |
| ------------------------ | --------- | --------------------------------------------------------------------- | ------------------------------------------ |
| `cancel_orders(...)`     | ✓         | `client_order_ids`, `client_id`, `params`                             | All orders must use the same instrument.   |
| `cancel_all_orders(...)` | ✓         | `instrument_id`, `order_side`, `client_id`, `strategy_only`, `params` | Defaults to the calling strategy's orders. |

The Derive execution client applies these methods as follows:

- **Explicit orders**: `cancel_orders` cancels each requested regular or trigger order. A pending or
  unresolved replacement for any listed order fails the whole batch before transmission. For an
  in-flight local submit, it waits for the current venue order ID
  as described in [Individual cancellation](#individual-cancellation). Without an active local write or a
  venue order ID, it can cancel a regular order by label.
- **Strategy-only**: `cancel_all_orders` with `strategy_only=True` expands cached matches into
  individual cancels.
- **Side-filtered**: `cancel_all_orders` with `strategy_only=False` and a Buy or Sell filter selects
  open regular and trigger orders from the cache for the configured execution client, account,
  exact instrument, and side, then cancels each match. It never widens to both sides.
- **Both sides**: `cancel_all_orders` with `strategy_only=False` and no side filter selects matching
  open triggers from the same execution client, account, and instrument scope and cancels them
  individually, then sends `private/cancel_by_instrument` for regular orders. It never sends
  `private/cancel_all`.

`cancel_all_orders` selects eligible orders from the cache without refreshing venue state. For each selected
order, the execution client's current venue binding takes precedence over the cached ID. Pending triggers use
`private/cancel_trigger_order`. Individual cancellation of an activated trigger uses `private/cancel`.
Both-sides mode leaves already activated triggers to `private/cancel_by_instrument`. The client checks
activation again after pacing and routes a trigger that activated during the wait through `private/cancel`
before enqueueing the request.

#### Failure handling

With `strategy_only=False`, `cancel_all_orders` fails closed if a selected order has neither a current binding
nor a cached venue order ID. The whole command logs a warning, sends no cancellation request, and emits no
order event.

`private/cancel_by_instrument` cancels regular open orders only. A successful request with
`cancelled_orders == 0` is an expected no-op and logs at debug level.

A failed trigger cancellation logs a warning but does not suppress the regular instrument cancellation. A
failed bulk request has no per-order outcome to emit. Private channel updates and later reconciliation remain
responsible for observed order state.

### Execution instructions

| Instruction   | Supported | Derive value  | Notes                                                       |
| ------------- | --------- | ------------- | ----------------------------------------------------------- |
| `post_only`   | ✓         | `post_only`   | Requires `GTC`; rejects if the order would take liquidity.  |
| `reduce_only` | ✓         | `reduce_only` | Perps and options, market or `IOC`/`FOK` only; spot denied. |
| `display_qty` | -         | -             | *Not supported by Derive*.                                  |

The adapter does not support iceberg instructions. Orders with `display_qty` set receive
`OrderDenied` before submission, including conditional orders. If any leg sets `display_qty`,
the adapter denies every leg before submitting any leg. Existing orders with `display_qty`
can still be canceled; modifying them is rejected.

Specify order quantity in base units for spot or contracts for derivatives. The adapter denies
orders specified in quote currency.

### Time in force

Derive documents `gtc`, `post_only`, `fok`, and `ioc` as its `time_in_force` values. Nautilus
values with no Derive equivalent are denied locally with `OrderDenied` before submission. Derive
exposes post-only as a `time_in_force` value, so `post_only` cannot combine with `IOC` or `FOK`.

| Time in force  | Supported | Derive value | Notes                      |
| -------------- | --------- | ------------ | -------------------------- |
| `GTC`          | ✓         | `gtc`        | Good Till Canceled.        |
| `IOC`          | ✓         | `ioc`        | Immediate or Cancel.       |
| `FOK`          | ✓         | `fok`        | Fill or Kill.              |
| `GTD`          | -         | -            | *Not supported by Derive*. |
| `DAY`          | -         | -            | *Not supported by Derive*. |
| `AT_THE_OPEN`  | -         | -            | *Not supported by Derive*. |
| `AT_THE_CLOSE` | -         | -            | *Not supported by Derive*. |

Derive expires a resting order five seconds before the earlier of its signature expiry and the
time its nonce reaches 120 days old. After that cutoff, cancel and replace requests return `11006`
and a replace submits no new order. The adapter reports `Expired` when it receives the venue's
expired status. Market orders never rest.
[Derive time in force](https://docs.derive.xyz/trading/order-types#time-in-force)

For a market order, or a passive IOC or FOK limit, with no liquidity within its limit price, Derive
returns `11009: Zero liquidity for market or IOC/FOK order`. The order follows the event sequence
`OrderInitialized` -> `OrderSubmitted` -> `OrderRejected`. It ends in `Rejected` with zero filled
quantity and the venue's rejection reason. [Derive error codes](https://docs.derive.xyz/error-codes)

### Spot reduce-only orders

Derive spot trades change asset balances. To reduce a spot balance, submit an order on the opposite
side. The adapter denies reduce-only orders for cached spot instruments with `OrderDenied`. For spot
instruments loaded during submission, it emits `OrderRejected`.

Reduce-only orders for perpetuals and options still reach the venue, where the outcome
depends on the subaccount's position state. The `derive-flatten` bin closes derivative
positions only and never spot, since flattening a spot balance would dump the base asset
into a different quote.

#### Reduce-only time-in-force limits

Derive only honors `reduce_only` on market orders or non-resting limits (`IOC`/`FOK`). A
resting `GTC` or post-only limit with `reduce_only` is denied locally before submission.
Direct venue submissions fail with `11024 Reduce only not supported with this time in force`.

:::warning
If any leg fails local list prevalidation, the adapter denies every leg before submitting any leg.
Lists containing an order with a contingency type (`OTO`, `OCO`, or `OUO`), a parent order ID, or
nonempty linked order IDs are denied in full, even when each leg's order terms are valid.

Removing `reduce_only` from a `GTC` take-profit does not avoid this denial. Use
[local order emulation](../concepts/orders/emulated.md), or submit orders individually and manage
their activation, sibling cancellation, and quantity updates in the strategy. Independent unlinked
lists remain supported.
:::

### Order rejection semantics

The adapter sends each state-changing write (`submit_order`, `modify_order`, `cancel_order`) at most
once over the WebSocket.

If the private WebSocket session is unavailable, the adapter can reject commands before sending them
with `WebSocket execution session is unavailable`.

If a timeout, reconnect, or disconnect ends a queued request before the adapter starts to write it, the
adapter can prove it stayed local. It emits `OrderRejected` for a tracked submit after `OrderSubmitted`, `OrderModifyDenied`
for a pending modification, or `OrderCancelDenied` for a per-order cancel, including cancels in explicit batches.
A modify or cancel denial settles the command and leaves the order subject to venue updates.

#### Definitive failures

The adapter emits `OrderRejected`, `OrderModifyRejected`, or `OrderCancelRejected` for definitive venue
failures. Only `OrderRejected` terminates the order; modify and cancel rejections preserve it:

- Signed-action rejections such as invalid params, insufficient margin, or unknown orders.
- Venue business codes such as `11009 Zero liquidity`.
- Post-only crossing rejections (`11008 Post only order cannot cross the market`), reported
  as `OrderRejected` with `due_post_only=true`.
- Rate-limit responses (`-32000 Rate limit exceeded`), where the gateway rejects the request
  before the matching engine sees it.
- A scoped `private/cancel_by_label` response with `cancelled_orders == 0`, which means
  no open order matched the client order ID label on the requested instrument.

An unscoped `private/cancel_by_label` response with `cancelled_orders == -1` acknowledges the request.
A positive count confirms how many orders the venue canceled. The adapter waits for a private order update
or reconciliation to confirm the state of each order. An unexpected `-1` on a scoped request also leaves
the outcome unresolved. `query_order` uses the shared order-status lookup for reconciliation.

#### Post-only classification

For post-only orders that reach the venue, Derive rejects a crossing order with JSON-RPC `11008` and message
`Post only order cannot cross the market`. The adapter marks that terminal rejection with
`due_post_only=true`. If a WebSocket/order-report rejection carries the same reason, the tracked order path
applies the same classification. Local denials for unsupported post-only IOC/FOK combinations are
`OrderDenied` events without `due_post_only`, because they do not represent a venue crossing rejection.

Strategy-facing rejection reasons strip markup and control characters, normalize whitespace,
and contain at most 256 characters. JSON-RPC reasons retain the native error code and message
without the exception prefix or structured diagnostic payload, except for recognized
[session-key expiry errors](#signature-expiry). Order command logs redact other diagnostic details.

#### Ambiguous outcomes

For ambiguous write outcomes, the adapter emits no terminal event and lets WebSocket
reconciliation or later status reports settle the state. The ambiguous set is deliberately
narrow:

- `-32603`, a generic JSON-RPC internal error.
- `9000` and `9001`, confirmation timeouts that require querying order state before resubmission.
- A response that cannot be decoded (the action may have been processed).
- A successful response whose venue order ID cannot be represented. The adapter retains the known command
  identity and pending replacement state for reconciliation. If that ID remains unrepresentable, status and
  fill reports cannot track the venue order. Inspect venue state using the logged command identity.
- Timeouts, reconnects, disconnects, and transport errors after the adapter starts to write a request, when
  delivery stays unconfirmed.

This distinction protects both sides of the order lifecycle. A false terminal rejection can make the engine
treat a live order as rejected. A false ambiguous outcome can leave an unplaced order hanging in `Submitted`
forever because no WebSocket frame will arrive.

## Rate limiting

### Budget scopes and refill

Derive v3 applies [two tiers of rate limits](https://docs.derive.xyz/rate-limits).

- **Request budgets** use fixed five-second windows. Authenticated HTTP and WebSocket clients on the same
  API host share wallet budgets across session keys and subaccounts.
- **Instrument order budgets** refill continuously. Capacity equals five seconds of the configured refill
  rate. An exhausted bucket gains one token after one second at the default rate. A request window boundary
  does not replenish its entire capacity.

Public requests, including WebSocket login, share a separate process-local budget per API host.
This conservatively assumes one source IP, so clients behind separate proxies still share that allowance.
Clients in separate processes must coordinate their combined traffic. Custom URLs with different API hosts
use separate limiter state.

Request windows align to the creation of the shared limiter because the venue's window phase is not
observable. Bursts on either side of a local boundary can arrive within one venue window, especially when
transport queues delay departure. The venue rejects excess traffic with `-32000 Rate limit exceeded`. The
adapter surfaces this as a definitive rejection (see [order rejection semantics](#order-rejection-semantics)).

### Request buckets

The table gives reference defaults and the adapter's label-cancel allowance. Deployment values and negotiated
allowances can differ. Call `public/getRateLimits` over an authenticated WebSocket to read the wallet's live
request budgets. Public calls return the IP allowance. On testnet, HTTP calls have returned the public IP
allowance even with authentication headers. The endpoint does not report instrument budgets.

| Bucket                             | Scope                 | Reference allowance             |
| ---------------------------------- | --------------------- | ------------------------------- |
| Matching                           | Wallet                | 5 requests per 5-second window  |
| Non-matching, authenticated        | Wallet                | 25 requests per 5-second window |
| Public requests                    | IP                    | 25 requests per 5-second window |
| `private/cancel_all`               | Wallet and method     | 5 requests per 5-second window  |
| `private/cancel_by_label` endpoint | Wallet and method     | Adapter: 50 requests per window |
| Instrument orders, perpetuals/spot | Wallet and instrument | 1 token/second, capacity 5      |
| Instrument orders, options         | Wallet and instrument | 1 token/second, capacity 5      |

The venue also limits concurrent WebSocket connections per IP. Its published reference is four
connections, but deployment values differ.

Derive has a separate wallet budget named `proven` for account mutations such as transfers, withdrawals,
and session key changes. The adapter has no separate local bucket for those calls.
[Derive rate limit classes](https://docs.derive.xyz/rate-limits)

The [integrator reference](https://docs.derive.xyz/integrators/trading/rate-limits) publishes 10 TPS for
unscoped label cancellation. The canonical reference does not give a numeric endpoint allowance. The adapter
retains 10 TPS for its label-cancel endpoint budget.

#### Matching write allocation

The adapter charges the following local budgets.

| Operation                                                         | Budgets charged         |
| ----------------------------------------------------------------- | ----------------------- |
| Order, replace, cancel, cancel-by-nonce, and cancel-by-instrument | Matching and instrument |
| Scoped `cancel_by_label`                                          | Matching and instrument |
| Unscoped `cancel_by_label`                                        | Endpoint only           |
| `cancel_all`                                                      | Endpoint only           |
| `cancel_trigger_order` and trigger-order reads                    | Non-matching            |

Per-instrument configuration applies to perpetuals, spot, and options independently of the wallet matching
allowance. Raw HTTP requests with `instrument_name` in the body also consume instrument credit. Trigger
creation uses `private/order` and reserves matching quota before signing.

The first explicit wallet and instrument settings apply to the shared limiter. A later constructor
with unset options preserves them. The limiter ignores conflicting explicit settings and logs a
warning. Shared budget debt survives reconnects and client recreation.

### Signing and venue responses

HTTP authentication headers and WebSocket login timestamps are signed after pacing waits.
The execution client reserves WebSocket order creation and replacement quota before generating
nonces and EIP-712 signatures. Held reservations occupy instrument capacity until dispatch, and
an abandoned reservation refunds its unused request and instrument credit.

Reserved WebSocket dispatch does not wait again after signing. If a reservation crosses a
request-window boundary, the adapter charges the current request window immediately. If that window is full, it returns a
definitive local throttling error before enqueueing the write. Instrument credit is charged once.

HTTP order methods and direct WebSocket signed-order methods accept already-signed bodies.
Callers must account for pacing delays within those signatures' validity periods.

Venue throttling is a definitive rejection. Writes with unconfirmed delivery require reconciliation.

## WebSocket recovery

The data and execution clients reconnect automatically after a peer close, transport error, or heartbeat
timeout. The adapter sends protocol Ping frames every 30 seconds and treats 60 seconds without any inbound
frame as a dead connection. The selected transport can report a missed Pong sooner.

1. **Reconnect the transport.** The transport retries with exponential backoff and jitter. If another
   disconnect occurs, recovery follows the latest connection.
1. **Restore subscriptions.** Credentialed sessions log in again. Every session then replays its confirmed
   and pending subscriptions in channel order. The client skips pending and acknowledged unsubscriptions.
1. **Reconcile execution state.** After login and subscription recovery succeed, the execution client
   captures owned order context and open position instruments on the runner thread. It refreshes account
   state, then generates mass status for orders, fills, and positions. If account refresh fails, the client
   logs the error and skips the snapshot.

### Reconnect snapshots

- **Lookback.** Reconnect reuses `LiveExecutionEngineConfig.reconciliation_lookback_mins`, counted back from
  the reconnect snapshot time. An unset lookback requests unbounded history. If startup reconciliation
  is disabled, the first on-demand mass-status request sets the lookback for later reconnects.
- **Gap coverage.** A gap can start before disconnect detection. To cover it, the client extends the window
  back to the start of the affected private session when needed, with a 60-second overlap. If a snapshot fails
  or has incomplete coverage, the client retains the window and retries on the next reconnect. A newer
  recovered session supersedes an older collection.
- **Flat positions.** If the venue positions request succeeds, an in-scope instrument with a cached open
  position can be reported as flat even if its history falls outside the lookback.
- **Missing fill companions.** If the venue's direct order lookup cannot find the exact order, the adapter
  can search the instrument's older order history.

### Timeouts and replay limits

- **Custom hosts.** Process the runner's time-event messages to refresh cached order and position context on
  reconnect. Without a time-event sender, the client retains its initial context and refuses reconciliation
  after terminal binding eviction.
- **Operation timeout.** `ws_timeout_secs` sets the deadline for individual WebSocket operations and reconnect
  cache refresh. The initial private subscription deadline includes waiting for session recovery. After the
  subscribed account refresh, startup requires an authenticated session on the current socket within
  `ws_timeout_secs`. Heartbeat detection and reconnect backoff use separate timing.
- **State-changing requests.** The adapter sends them at most once. See
  [Order rejection semantics](#order-rejection-semantics).
- **Execution session recovery.** After three retryable failures on one connection or a recovery request
  timeout, the execution client replaces the socket and keeps retrying. The delay between attempts to replace the
  socket uses exponential backoff with jitter and a 30-second cap. The client stops the session and reports
  itself disconnected on a non-retryable login or subscription error.
- **Data and standalone sessions.** The data client and standalone `DeriveWebSocketClient` instances stop the
  session after up to three failed recovery attempts.

### Order book recovery

Order books recover independently of session recovery. Recovery starts after:

- `book_snapshot_timeout_secs` (default `10` seconds) without an initial or post-reconnect snapshot.
- `book_stale_threshold_secs` (default `120` seconds) without receiving an advancing snapshot.

Set either option to `0` to disable that timer. Choose the stale threshold for the expected update frequency:
duplicate timestamps do not refresh freshness. Advancing empty snapshots do.

Null or empty required prices or amounts cause decoding to fail and start recovery. These snapshots
publish no deltas or depth, do not refresh freshness or advance the accepted timestamp, and cannot
complete recovery.

Recovery unsubscribes and resubscribes the affected channel, accepting snapshots only after its
subscription acknowledgement. It follows the
[shared retry budget and ceiling](../developer_guide/adapters.md#recovery-state-and-retry-budgets)
until a snapshot is accepted or the channel is removed.

- Reconnects preserve the recovery episode and its budget.
- The last consumer's unsubscribe or client shutdown cancels recovery and pending writes.
- With snapshot deadlines disabled, the initial retry budget remains capped at 180 seconds and each
  later attempt at 60 seconds. `ws_timeout_secs` still bounds each RPC.

:::warning
Derive notifications have no subscription generation. The adapter rejects obsolete locally queued frames
and non-increasing timestamps, but cannot identify an earlier subscription's delayed notification if its
timestamp exceeds the last accepted timestamp.
:::

### Live recovery validation

`derive-book-stress` checks public Derive testnet data without submitting orders. It validates depth-10
`ETH-PERP` and `ETH-USDC` books against the book stream contract and an independent reconstruction of each
relayed venue snapshot, including empty spot snapshots.

The testnet WebSocket stream and public instrument REST API must be reachable. From the repository root, run:

```bash
CARGO_BUILD_JOBS=4 bash scripts/strip-adapter-env.bash \
  cargo test -p nautilus-derive --features examples --test derive-book-stress -- \
  --scenario initial --timeout 2 --rounds 60
```

| `--scenario` | Options       | Checks                                                                                                |
| ------------ | ------------- | ----------------------------------------------------------------------------------------------------- |
| `churn`      | Default       | Stale books, delayed frames, reconnects during recovery, unsubscribe/resubscribe, and bad timestamps. |
| `initial`    | `--timeout 2` | Drops both initial snapshots, then runs `churn`.                                                      |
| `disabled`   | `--timeout 0` | Quiet books across forced reconnects with both timers disabled.                                       |
| `edges`      | `--timeout 1` | Exhausted eight-attempt budget, late snapshot acceptance, and retry after permanent rejection.        |

- `--timeout` sets the snapshot timeout in seconds. `0` disables deadlines. The stale threshold is four
  seconds except in `disabled`, which disables both timers.
- `--rounds` sets churn or disabled rounds (default `20`). `edges` runs once.

Every scenario checks bounded shutdown. All except `disabled` start shutdown during recovery. See
[Stress harnesses](../developer_guide/spec_data_testing.md#stress-harnesses) for shared flags and output.

## Deterministic simulation testing

The Rust adapter supports `simulation` with `cfg(madsim)` through the shared clock, task, retry,
and transport seams. Configure controlled `http://` and `ws://` endpoints and select
`TransportBackend::Tungstenite`. Fixed synthetic credentials support private local-peer tests.

The audited runtime slices cover these paths:

- Public single-instrument lookup (`public/get_instrument`) through domain construction.
- Public ticker subscriptions through complete quote construction.
- Book and trade subscription requests.
- Private login and cancel requests.
- Reconnect subscription replay, command/frame scheduling, and shutdown.

The integration tests in `crates/adapters/derive/tests/integration/dst.rs` pin wire bytes, login signatures,
and domain fields, including the ticker interval. They emit `DST_TRACE` and `DST_DOMAIN` records for
downstream comparison across fresh processes with equal seeds, configuration, and peer scripts.
`cargo-test-sim` runs the in-repository assertions. Fresh-process comparison stays in the downstream DST
harness, as specified by the [adapter DST contract](../concepts/dst.md#adapter-dst-contract).

The static gate covers these production paths under `crates/adapters/derive/src/`:

- `book/recovery.rs` and `book/sync.rs`.
- `common/parse.rs`, `common/rate_limit.rs`, `config.rs`, `data.rs`, `execution.rs`, and `providers.rs`.
- `http/client.rs`, `http/models.rs`, `http/query.rs`, and `http/parse.rs`.
- `signing/encoding.rs`, `signing/nonce.rs`, `signing/auth.rs`, `signing/eip712.rs`, and
  `signing/modules/trade.rs`.
- `websocket/client.rs`, `websocket/dispatch.rs`, `websocket/handler.rs`, `websocket/messages.rs`,
  and `websocket/parse.rs`.

Constants, enums, errors, endpoint defaults, module declarations, construction-only factories, retry
classifiers, credential and signing-context resolution, and the WebSocket context container stay outside the
static path list. These files introduce no independent async, clock, or randomness boundary. Credential
resolution uses supplied configuration or declared environment inputs. Python and FFI, TLS, live venue state,
full data/execution-client lifecycles, signed order submission and replacement, trigger firing, and other
unaudited runtime slices remain outside this simulation claim. Static coverage does not establish runtime
proof for those slices.

## Subscription parameters

Pass these keys in the subscription's `params` argument as strings or nonnegative integers.

| Key        | Subscriptions                                   | Default | Allowed                |
| ---------- | ----------------------------------------------- | ------- | ---------------------- |
| `group`    | `subscribe_book_deltas`, `subscribe_book_depth` | `1`     | `1`, `10`, `100`       |
| `depth`    | `subscribe_book_deltas`                         | `10`    | `1`, `10`, `20`, `100` |
| `interval` | [Ticker feeds](#shared-ticker-subscription)     | `1000`  | `100`, `1000`          |

For `subscribe_book_deltas`, an explicit command depth takes precedence over `params["depth"]`.
`subscribe_book_depth` always uses 10 levels. When the adapter reads a parameter, it uses the default
for a missing value or a value of a different type. Strings and nonnegative integers outside the listed
values fail validation.

### Shared ticker subscription

Quotes, mark prices, index prices, funding rates, and option greeks are all derived from the
same `ticker_slim.{instrument}.{interval}` WebSocket subscription. The adapter reference-counts
the underlying WS subscribe call:

- The first feed subscribed for an instrument opens the channel.
- The last unsubscribe closes it.

:::note
**The first subscription's `interval` wins.** Later feeds share the existing channel and their
`interval` values are ignored.
:::

#### Ticker fields

The adapter subscribes to the compact `ticker_slim` feed. Its decoder also accepts the legacy full ticker
shape. Derive rejects subscriptions to the legacy `ticker` channel.
[Derive WebSocket subscriptions](https://docs.derive.xyz/subscriptions)

| Compact keys       | Presence                  | Feed behavior                             |
| ------------------ | ------------------------- | ----------------------------------------- |
| `M`, `I`           | Required                  | Supply mark and index price events.       |
| `f`                | Optional; perpetuals only | Supplies funding-rate events.             |
| `option_pricing`   | Optional; options only    | Supplies option greeks.                   |
| `b`, `B`, `a`, `A` | Required                  | Supply best bid and ask prices and sizes. |

Null or empty required mark/index prices reject the whole WebSocket ticker frame, including its
quote, funding rate, and greeks. Missing required fields also reject the frame. The adapter logs a
warning. On REST, a malformed `public/get_ticker` response completes a quote request with
`DataEvent::RequestFailed` and makes the option-chain reference price unavailable. Subsequent valid
updates and requests continue normally. Zero (`0` or `"0"`) remains valid, and null optional fields
produce no corresponding event.

#### Instrument class restrictions

Funding rates are only meaningful for perpetuals, and option greeks only for options. The adapter accepts a
subscription to the wrong feed for an instrument's class (e.g. funding rates for an option). The WebSocket
subscription opens, but the parser returns no events for that feed. In compact frames, Derive sends `f`
as null for non-perpetuals. `option_pricing` is absent or null for non-options. Verify the instrument
class before subscribing to derivative-specific feeds.

## Configuration

### Endpoint selection and deadlines

Explicit REST and WebSocket URLs override the defaults for the selected environment. Execution rejects
overrides that name the other Derive environment's official host. Use matching deployments for both
transports when supplying custom gateways. REST gateway query parameters are preserved on RPC requests.

Set `proxy_url` to a full HTTP or HTTPS proxy URL to use it for both transports. When unset,
REST honors the system proxy settings and WebSocket connects directly.

- Set positive values for HTTP, WebSocket, and cancel-on-disconnect confirmation deadlines.
- `http_timeout_secs` bounds the transport request. Retryable REST reads also have a 60-second
  attempt deadline that includes pacing, and a 180-second total retry budget.
- `max_retries=0` sends at most one read attempt. Set a positive initial delay and a maximum
  at least as large. `Retry-After` can exceed the configured backoff maximum. If the server delay
  exceeds the remaining retry budget, the client returns the original error.

### Data client configuration options

Class/struct: `DeriveDataClientConfig`.

| Option                             | Default   | Description                                                                                 |
| ---------------------------------- | --------- | ------------------------------------------------------------------------------------------- |
| `base_url_rest`                    | `None`    | Override for the REST base URL.                                                             |
| `base_url_ws`                      | `None`    | Override for the WebSocket base URL.                                                        |
| `proxy_url`                        | `None`    | Optional proxy URL for HTTP and WebSocket transports.                                       |
| `environment`                      | `Mainnet` | Network selector (`MAINNET` or `TESTNET` in Python).                                        |
| `http_timeout_secs`                | `10`      | REST request timeout in seconds.                                                            |
| `ws_timeout_secs`                  | `None`    | Per-operation WebSocket timeout (login, subscribe, read, write) in seconds. Unset uses 10s. |
| `ws_connect_timeout_secs`          | `15`      | WebSocket handshake timeout per connection attempt, in seconds.                             |
| `max_retries`                      | `3`       | Retries for idempotent REST reads.                                                          |
| `retry_delay_initial_ms`           | `100`     | Initial REST retry delay in milliseconds.                                                   |
| `retry_delay_max_ms`               | `5,000`   | Maximum REST retry backoff in milliseconds.                                                 |
| `book_snapshot_timeout_secs`       | `10`      | Snapshot wait in seconds; `0` disables deadlines.                                           |
| `book_stale_threshold_secs`        | `120`     | Seconds without an advancing snapshot before recovery; `0` disables this timer.             |
| `update_instruments_interval_mins` | `60`      | Interval (minutes) between instrument refreshes. `0` disables periodic refresh.             |
| `currencies`                       | `[]`      | Currencies to bulk-load on connect and refresh. Empty lazy-loads on demand.                 |
| `include_expired`                  | `false`   | Merge live and expired option listings from `public/get_all_instruments`.                   |
| `auto_load_missing_instruments`    | `true`    | Lazy-load an unknown instrument before sending a subscribe request.                         |
| `transport_backend`                | `Sockudo` | WebSocket transport backend (`Sockudo` or `Tungstenite`).                                   |

The data client refreshes instrument definitions for configured currencies after each refresh interval
and publishes new or changed definitions. Subscribe to the funding rate stream for current rates.
A failed refresh leaves cached definitions available and retries at the next interval. Empty `currencies`
disables periodic refresh. An explicit `request_instruments` with empty `currencies` fetches
every listed spot, perpetual, and option instrument. Blank currency entries are invalid.

:::warning
**`auto_load_missing_instruments` covers subscribe commands only.** Before requesting quotes,
trades, bars, or funding rates, bulk-load the instrument's currency or subscribe first.
:::

- `request_quotes`, `request_trades`, `request_bars`, and `request_funding_rates` fail when the
  instrument is not already cached.
- `request_instrument` is the exception: it always fetches `public/get_instrument`.
- Option-chain subscriptions require a cached option from the series to fetch the initial reference price.

### Execution client configuration options

Class/struct: `DeriveExecutionClientConfig`.

#### Account, credentials, and instrument scope

| Option           | Default      | Description                                                      |
| ---------------- | ------------ | ---------------------------------------------------------------- |
| `account_id`     | `DERIVE-001` | Nautilus account identifier.                                     |
| `wallet_address` | `None`       | Owner EOA or multisig address. Falls back to env vars below.     |
| `session_key`    | `None`       | secp256k1 session-key private key. Falls back to env vars below. |
| `subaccount_id`  | `None`       | Derive subaccount id. Falls back to env vars below.              |
| `load_ids`       | `None`       | Reconciliation instrument IDs. `None` or empty includes all.     |

#### Connectivity and retries

| Option                    | Default   | Description                                                                                 |
| ------------------------- | --------- | ------------------------------------------------------------------------------------------- |
| `base_url_rest`           | `None`    | Override for the REST base URL.                                                             |
| `base_url_ws`             | `None`    | Override for the WebSocket base URL.                                                        |
| `proxy_url`               | `None`    | Optional proxy URL for HTTP and WebSocket transports.                                       |
| `environment`             | `Mainnet` | Network selector (`MAINNET` or `TESTNET` in Python).                                        |
| `http_timeout_secs`       | `10`      | REST request timeout in seconds.                                                            |
| `ws_timeout_secs`         | `None`    | Per-operation WebSocket timeout (login, subscribe, read, write) in seconds. Unset uses 10s. |
| `ws_connect_timeout_secs` | `15`      | WebSocket handshake timeout per connection attempt, in seconds.                             |
| `transport_backend`       | `Sockudo` | WebSocket transport backend (`Sockudo` or `Tungstenite`).                                   |
| `max_retries`             | `3`       | Retry attempts for idempotent REST reads. Order writes are sent at most once.               |
| `retry_delay_initial_ms`  | `100`     | Initial REST retry delay in milliseconds.                                                   |
| `retry_delay_max_ms`      | `5,000`   | Maximum REST retry backoff in milliseconds.                                                 |

The adapter always enables `nautilus-network/transport-sockudo`. Set `transport_backend`
to `Tungstenite` to select the alternative backend.

#### Order signing and pricing

:::warning
`max_fee_per_contract` is required. Use a positive value with at most 12 fractional digits.
The execution client rejects an invalid fee cap during construction.
:::

| Option                                           | Default  | Description                                                                         |
| ------------------------------------------------ | -------- | ----------------------------------------------------------------------------------- |
| `max_fee_per_contract`                           | Required | Positive per-contract USDC fee cap signed into each order.                          |
| `domain_separator`                               | `None`   | Optional EIP-712 domain separator override.                                         |
| `action_typehash`                                | `None`   | Optional EIP-712 action typehash override.                                          |
| `trade_module_address`                           | `None`   | Optional Trade module contract address override.                                    |
| `signature_expiry_secs`                          | `600`    | Order/replace TTL; see [signature expiry](#signature-expiry). Triggers use 31 days. |
| `market_order_slippage_bps`                      | `50`     | Slippage bound for market-order limit prices. Use [0, 10000) basis points.          |
| `cancel_on_disconnect`                           | `False`  | Protect resting limit orders; see [cancel on disconnect](#cancel-on-disconnect).    |
| `cancel_on_disconnect_confirmation_timeout_secs` | `30`     | REST confirmation deadline after enabling cancel-on-disconnect, in seconds.         |

Set `max_fee_per_contract` for the intended instruments and order sizes. For a crossing order,
the cap must exceed the resting-order fee bound plus the flat taker fee divided by fill size.
The flat fee can contribute a large share of the per-contract cap for small option orders.
Derive rejects a cap below its required minimum with `11023: Max fee order param is too low`.
Allow for price moves when sizing the cap for a resting order. Derive can cancel the order with
`signed_max_fee_too_low` if the required fee rises above the signed cap.
Calculate the cap for the instrument, price, and size using
[Derive's fee rules](https://docs.derive.xyz/integrators/trading/trading-fees#setting-max_fee-on-orders).

#### Matching request limits

Both limits default to **1 request per second** when unset. Set positive negotiated values independently:
the wallet allowance uses fixed windows, and instrument credit refills continuously. Clients for
the same wallet on the same API host share the first explicit settings. Verify live request budgets
before raising the wallet allowance. Instrument budgets are not discoverable with `public/getRateLimits`.

| Option                                            | Default | Description                                         |
| ------------------------------------------------- | ------- | --------------------------------------------------- |
| `max_matching_requests_per_second`                | `None`  | Wallet matching requests per second.                |
| `max_per_instrument_matching_requests_per_second` | `None`  | Per-wallet/instrument token refill rate per second. |

#### Credential environment variables

Explicit credentials take precedence per field. An unset field falls back to its environment
variable for the selected network. An explicit blank wallet address or session key fails validation.

| Field            | Mainnet variable             | Testnet variable                     |
| ---------------- | ---------------------------- | ------------------------------------ |
| `wallet_address` | `DERIVE_WALLET_ADDRESS`      | `DERIVE_TESTNET_WALLET_ADDRESS`      |
| `session_key`    | `DERIVE_SESSION_PRIVATE_KEY` | `DERIVE_TESTNET_SESSION_PRIVATE_KEY` |
| `subaccount_id`  | `DERIVE_SUBACCOUNT_ID`       | `DERIVE_TESTNET_SUBACCOUNT_ID`       |

The session key is the secp256k1 private key registered on the wallet for API signing. The
`session_key` field is redacted in `Debug` output and Python `repr`.

### Python live node

Python nodes use `LiveNode.builder(...)` and pass concrete factory instances. The node supplies the
trader identifier, while `DeriveExecutionClientConfig` supplies the account identifier.

```python
from decimal import Decimal

from nautilus_trader.adapters.derive import DeriveDataClientConfig
from nautilus_trader.adapters.derive import DeriveDataClientFactory
from nautilus_trader.adapters.derive import DeriveEnvironment
from nautilus_trader.adapters.derive import DeriveExecutionClientConfig
from nautilus_trader.adapters.derive import DeriveExecutionClientFactory
from nautilus_trader.common import Environment
from nautilus_trader.live import LiveNode
from nautilus_trader.model import AccountId
from nautilus_trader.model import TraderId

trader_id = TraderId("TESTER-001")

data_config = DeriveDataClientConfig(
    environment=DeriveEnvironment.TESTNET,
    currencies=["ETH", "BTC"],
)

exec_config = DeriveExecutionClientConfig(
    account_id=AccountId("DERIVE-001"),
    environment=DeriveEnvironment.TESTNET,
    max_fee_per_contract=Decimal("1000"),
)

node = (
    LiveNode.builder("DERIVE-001", trader_id, Environment.LIVE)
    .add_data_client(None, DeriveDataClientFactory(), data_config)
    .add_exec_client(None, DeriveExecutionClientFactory(), exec_config)
    .build()
)
```

### Rust data client

```rust
use nautilus_derive::{
    common::enums::DeriveEnvironment,
    config::DeriveDataClientConfig,
};

let config = DeriveDataClientConfig {
    environment: DeriveEnvironment::Testnet,
    currencies: vec!["ETH".to_string(), "BTC".to_string()],
    ..Default::default()
};
```

### Rust execution client

```rust
use nautilus_derive::{
    common::enums::DeriveEnvironment,
    config::DeriveExecutionClientConfig,
};
use rust_decimal::Decimal;

let config = DeriveExecutionClientConfig {
    wallet_address: Some("0x...".to_string()),
    session_key: Some("0x...".into()),
    subaccount_id: Some(1),
    environment: DeriveEnvironment::Testnet,
    max_fee_per_contract: Some(Decimal::from(1000)),
    ..Default::default()
};
```

## Known limitations

- The venue does not push instrument status, instrument close, or candle subscriptions. The instrument
  definition carries `is_active` and the scheduled activation/deactivation timestamps, and bars are REST-only.
- The book snapshot REST endpoint and historical book deltas / historical quote endpoints
  are not exposed by the venue. See the capabilities table above.
