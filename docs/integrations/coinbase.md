# Coinbase

Coinbase was founded in 2012 and is one of the largest US-regulated cryptocurrency exchanges. Its Advanced
Trade API offers spot, perpetual-style futures, and dated futures trading. This adapter supports live
market data and order execution. Each execution client scopes submissions and reconciliation reports
to spot (Cash) or CFM derivatives (Margin). See [Execution scope](#execution-scope) for the connection limit.

## Overview

The Coinbase adapter is implemented in Rust and exposed to Python through configurations,
factories, enums, and constants.

Components:

- `CoinbaseRawHttpClient`: Low-level REST client owning transport, JWT signing, and rate limits.
- `CoinbaseHttpClient`: Domain REST client parsing venue responses into Nautilus types.
- `CoinbaseWebSocketClient`: Low-level WebSocket connectivity with JWT subscribe auth.
- `CoinbaseInstrumentProvider`: Instrument parsing and loading.
- `CoinbaseDataClient`: Market data feed manager.
- `CoinbaseDataClientFactory`: Data client factory.
- `CoinbaseExecutionClient`: Execution client (spot or CFM derivatives; REST orders + WS streams).
- `CoinbaseExecutionClientFactory`: Execution client factory. Spot vs CFM derivatives is selected by
  `account_type` on the config.

Python surface available from `nautilus_trader.adapters.coinbase`:

- `CoinbaseDataClientConfig`, `CoinbaseExecutionClientConfig`
- `CoinbaseDataClientFactory`, `CoinbaseExecutionClientFactory`
- `CoinbaseEnvironment`, `CoinbaseMarginType`
- `COINBASE`, `COINBASE_CLIENT_ID`, and `COINBASE_VENUE`

## Examples

:::warning[The execution examples trade with real funds by default]
To connect without placing orders or sending shutdown cancellations or closes, set `DRY_RUN = True`
in Python or `DRY_RUN = true` in Rust before you run the example.

Both testers target live `BTC-USDC` and claim external orders for that instrument.

- **Python** (`exec_tester.py`) bypasses the risk engine, submits a market IOC buy on the first quote,
  and maintains post-only limit buys.
- **Rust** (`node_exec_tester.rs`) quotes both sides with post-only limit orders.
- **On stop**, both testers request [cancel-all](#cancellation) for the instrument, which can affect
  other strategies. Without waiting for cancellations, they submit market orders to close cached
  positions for that instrument under the tester's strategy ID. These can include exposure from
  [claimed external orders](../concepts/execution/reconciliation.md#order-ownership-and-tags).

:::

- [Python examples](https://github.com/nautechsystems/nautilus_trader/tree/develop/examples/live/coinbase/)
- [Rust examples](https://github.com/nautechsystems/nautilus_trader/tree/develop/crates/adapters/coinbase/examples/)

## Coinbase documentation

Coinbase provides documentation for the Advanced Trade API:

- [REST API reference](https://docs.cdp.coinbase.com/api-reference/advanced-trade-api/rest-api/introduction)
- [Order management guide](https://docs.cdp.coinbase.com/coinbase-app/advanced-trade-apis/guides/orders)
- [WebSocket endpoints](https://docs.cdp.coinbase.com/coinbase-app/advanced-trade-apis/websocket/websocket-endpoints)
- [API key authentication](https://docs.cdp.coinbase.com/coinbase-app/authentication-authorization/api-key-authentication)
- [Rate limiting](https://docs.cdp.coinbase.com/coinbase-app/api-architecture/rate-limiting)

Read the Coinbase documentation with this NautilusTrader integration guide.

:::info
This adapter targets the Coinbase Advanced Trade API. The separate
[Coinbase International Exchange (INTX)](https://international.coinbase.com) venue is not covered. Its adapter
was removed in NautilusTrader 1.224.0.
:::

## Products

A product is an umbrella term for a group of related instrument types.

The following product types are supported:

| Product Type        | Supported | Notes                                             |
| ------------------- | --------- | ------------------------------------------------- |
| Spot                | ✓         | USD, USDC, and USDT-quoted spot pairs.            |
| Perpetual contracts | ✓         | USD-margined perpetual-style futures.             |
| Futures contracts   | ✓         | Dated delivery futures (nano BTC, nano ETH, etc). |

## Symbology

Coinbase uses the venue's native `product_id` field directly as the Nautilus
symbol. The instrument ID is `{product_id}.COINBASE`.

| Product      | Format                          | Examples                           |
| ------------ | ------------------------------- | ---------------------------------- |
| Spot         | `{base}-{quote}`                | `BTC-USD`, `ETH-USDC`, `SOL-USDT`. |
| Perpetual    | `{contract_code}-{ddMMMyy}-CDE` | `BIP-20DEC30-CDE` (BTC PERP).      |
| Dated future | `{contract_code}-{ddMMMyy}-CDE` | `BIT-24APR26-CDE` (BTC Apr 2026).  |

The `-CDE` suffix denotes Coinbase Derivatives Exchange. Coinbase can return a far-future `contract_expiry`
for a perpetual-style future such as `BIP-20DEC30-CDE`. The date in the product ID does not
establish the contract's expiry or final settlement date. Check the
[contract specifications](https://help.coinbase.com/en/derivatives/perpetual-style-futures/contract-specifications)
for the product you trade.

Coinbase can mark both dated and perpetual-style futures as `EXPIRING`. The adapter uses ongoing
funding to distinguish them. It classifies a supported futures product as `CryptoPerpetual` if
`future_product_details.contract_expiry_type` is `PERPETUAL` or `future_product_details.funding_rate`
is nonempty, even when the expiry type is `EXPIRING`. It also checks `display_name` for `PERP` or
`Perpetual` as a fallback. Otherwise, it uses `CryptoFuture`.

Examples of full Nautilus instrument IDs:

- `BTC-USD.COINBASE` (spot Bitcoin/USD).
- `ETH-USDC.COINBASE` (spot Ether/USDC).
- `BIP-20DEC30-CDE.COINBASE` (BTC perpetual-style future).
- `BIT-24APR26-CDE.COINBASE` (BTC dated future, Apr 2026).

### Aliased products (USDC and USD)

Coinbase consolidates USDC- and USD-quoted versions of the same pair into one matching-engine book.
`GET /market/products` exposes this relationship through `alias` and `alias_to`:

```text
BTC-USD :  alias=""        alias_to=["BTC-USDC"]   # canonical
BTC-USDC:  alias="BTC-USD" alias_to=[]             # alias of BTC-USD
```

Coinbase reports the canonical product ID in WebSocket updates for aliased products.
The adapter records the `product_id -> alias` map at instrument bootstrap.

- The adapter subscribes with the canonical product ID and emits updates under the requested
  instrument ID. Instrument bootstrap resolves the canonical ID for queued `level2`, `ticker`,
  and `market_trades` subscriptions before the WebSocket opens.
- The `ticker`, `market_trades`, and [`candles`](#bars) channels each use one subscription per
  canonical product until the last instrument subscribed to that product and channel unsubscribes.
  The adapter applies each subscribed instrument's price and size precision to its updates.
- Orders are submitted on the caller's `product_id`. Unfilled working updates restore that ID from
  submit-time metadata. Updates with fills and terminal reports use the product IDs from REST order
  details and fill history. Fill commissions use that instrument's quote currency. An alias-side order
  remains associated with its submitted instrument.

You can use `BTC-USDC.COINBASE` for both market data and execution without subscribing to `BTC-USD` yourself.
The shared book does not tell you which wallet Coinbase debits or credits. Check product eligibility,
available balances in the [key's portfolio](#checking-the-keys-portfolio), and the settlement details
for your trades.

## Environments

The `environment` field in your client configuration selects the Coinbase endpoints.

| Environment | `environment` value           | REST base URL                      |
| ----------- | ----------------------------- | ---------------------------------- |
| Live        | `CoinbaseEnvironment.LIVE`    | `https://api.coinbase.com`         |
| Sandbox     | `CoinbaseEnvironment.SANDBOX` | `https://api-sandbox.coinbase.com` |

### Live (production)

The default environment for live trading with real funds.

```python
config = CoinbaseExecutionClientConfig(
    api_key="YOUR_API_KEY",
    api_secret="YOUR_API_SECRET",
    # environment=CoinbaseEnvironment.LIVE (default)
)
```

Environment variables: `COINBASE_API_KEY`, `COINBASE_API_SECRET`.

### Sandbox

Use Coinbase's static REST sandbox to check response formats without credentials.
It provides predefined responses and no live market data. This request returns JSON
with an `accounts` array.

```bash
curl --fail --silent --show-error https://api-sandbox.coinbase.com/api/v3/brokerage/accounts
```

The [sandbox endpoint list](https://docs.cdp.coinbase.com/coinbase-app/advanced-trade-apis/sandbox)
includes selected account, order, and portfolio routes. On some routes, the `X-Sandbox`
request header selects a predefined response.

:::warning[Node startup requires services outside the static sandbox]

- Both clients normally use `GET /market/products` to load instruments.
- The data client connects to the market data WebSocket.
- The execution client uses `GET /time` and subscribes to `user` on the authenticated WebSocket.
  For CFM it also uses `GET /cfm/balance_summary` and subscribes to `futures_balance_summary`.
  When startup reconciliation is enabled, it also reads `GET /cfm/positions` for CFM.

Use HTTP and WebSocket mocks to test node startup locally. Configure the execution client with
a test key name and a P-256 private key in PEM format so it can sign requests and subscriptions.
:::

## Authentication

For signed REST requests and authenticated WebSocket subscriptions, the adapter uses an
ES256 JWT signed with your EC private key. It resolves credentials from environment
variables or config fields.

### Creating an API key

Coinbase has several key types. The adapter requires a **Coinbase App Secret
API key** with the **ECDSA** signature algorithm (not Ed25519).

<Steps>
<Step>
Go to the CDP portal API keys page:
[portal.cdp.coinbase.com/projects/api-keys](https://portal.cdp.coinbase.com/projects/api-keys).
</Step>
<Step>
Select the **Secret API Keys** tab and click **Create API key**.
</Step>
<Step>
Enter a nickname (e.g. `nautilus-trading`).
</Step>
<Step>
Expand **API restrictions**, select the portfolio you intend to trade in, and set permissions
to **View** and **Trade**.
</Step>
<Step>
Expand **Advanced Settings** and change the signature algorithm from Ed25519
to **ECDSA**. This step is required: Ed25519 keys do not work with the
Advanced Trade API.
</Step>
<Step>
Click **Create API key**. Save the key name and private key from the modal.
The key name looks like `organizations/{org_id}/apiKeys/{key_id}`. The
private key is a PEM-encoded EC key (SEC1 format).
</Step>
</Steps>

:::warning
Coinbase no longer auto-downloads the key file. Copy the values from the
creation modal or click the download button before closing it. You cannot
retrieve the private key afterward.
:::

:::info
Do not use expired legacy Coinbase App API keys. Create a CDP API key and select the ECDSA algorithm. The
adapter signs requests with ES256. See Coinbase's
[legacy key migration guide](https://docs.cdp.coinbase.com/coinbase-app/authentication-authorization/legacy-keys).
:::

For full details see the Coinbase
[API key authentication guide](https://docs.cdp.coinbase.com/coinbase-app/authentication-authorization/api-key-authentication).

### Environment variables

| Variable              | Description                                           |
| --------------------- | ----------------------------------------------------- |
| `COINBASE_API_KEY`    | Key name (`organizations/{org_id}/apiKeys/{key_id}`). |
| `COINBASE_API_SECRET` | PEM-encoded EC private key (full multi-line string).  |

Example:

```bash
export COINBASE_API_KEY="organizations/abc-123/apiKeys/def-456"
export COINBASE_API_SECRET="$(cat ~/path/to/cdp_api_key.pem)"
```

:::tip
We recommend using environment variables to manage your credentials.
:::

### JWT lifetime

Coinbase JWTs expire after 120 seconds. Per the
[WebSocket overview](https://docs.cdp.coinbase.com/coinbase-app/advanced-trade-apis/websocket/websocket-overview),
a different JWT must be generated for each authenticated WebSocket message (i.e. for each subscribe). The
adapter regenerates a fresh JWT for every signed REST request and for every authenticated subscribe message.
No manual rotation is required.

## Portfolios

A Coinbase account holds one or more **portfolios**. Each portfolio has its own wallets (USD, USDC, BTC,
etc.), balances, and order scope. Every account has a `DEFAULT` portfolio. Users can create additional
`CONSUMER` portfolios to segregate strategies, risk, or tax lots.

Each CDP key is scoped to the portfolio selected at creation. To trade in a
different portfolio, use a [dedicated CDP key for that portfolio](https://docs.cdp.coinbase.com/coinbase-app/advanced-trade-apis/guides/portfolios#api-keys).

### Checking the key's portfolio

Use the credentials you plan to configure for execution. Send each GET request to
`https://api.coinbase.com` with the `/api/v3/brokerage` path prefix. Generate a JWT for
each method and path and pass it in the `Authorization: Bearer <token>` header.
See [Coinbase's JWT instructions](https://docs.cdp.coinbase.com/coinbase-app/authentication-authorization/api-key-authentication#generating-a-jwt).

1. Read `portfolio_uuid` from [`GET /key_permissions`](https://docs.cdp.coinbase.com/api-reference/advanced-trade-api/rest-api/data-api/get-api-key-permissions).
   Check that `can_view` and `can_trade` are true.
1. Match that UUID to the intended portfolio's `uuid` and name in
   [`GET /portfolios`](https://docs.cdp.coinbase.com/api-reference/advanced-trade-api/rest-api/portfolios/list-portfolios).
1. Check the currency wallets and available balances from
   [`GET /accounts`](https://docs.cdp.coinbase.com/api-reference/advanced-trade-api/rest-api/accounts/list-accounts).
   Each wallet's `retail_portfolio_id` should match the key's `portfolio_uuid`. If `has_next`
   is true, use `cursor` to continue to the next page.

### Legacy `retail_portfolio_id` field

Leave `retail_portfolio_id` unset for CDP keys. Coinbase's
[Create Order reference](https://docs.cdp.coinbase.com/api-reference/advanced-trade-api/rest-api/orders/create-order)
documents the key's permissioned portfolio as the default and marks the field deprecated and
applicable only to legacy keys. The adapter omits the field from create-order requests when unset
and forwards the supplied value when configured.

### Creating a new portfolio

Most users do not need to create a portfolio. The account's default works without additional setup. Create one
on [coinbase.com/portfolios](https://www.coinbase.com/portfolios) only if you want to:

- Segregate API-driven trading from manual retail activity.
- Isolate risk or P&L between strategies.
- Work around a restricted default (e.g. a Vault).

After creating a portfolio, create a CDP key for it and fund the wallets you need before
submitting orders. You can transfer funds from the default portfolio on coinbase.com.

### Troubleshooting `account is not available`

| Symptom                                            | What to check                                                                   | Action                                                                             |
| -------------------------------------------------- | ------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------- |
| A spot buy is rejected.                            | Available balance in the quote currency wallet.                                 | Fund that wallet or use a matching product, such as `BTC-USDC` when you hold USDC. |
| A spot sell is rejected.                           | Available balance in the base currency wallet.                                  | Fund that wallet, such as BTC for a sell on `BTC-USDC`.                            |
| Orders fail across products or after key rotation. | The [configured key's permissions and portfolio](#checking-the-keys-portfolio). | Use a key with View and Trade permissions for the intended portfolio.              |
| A quote currency is restricted in your region.     | Product eligibility for your Coinbase account.                                  | Use a supported quote currency, such as USDC, AUD, or EUR, where available.        |

## Market data

The data client uses unsigned public REST requests and public market data WebSocket
channels, including when credentials are configured. The spot and US derivatives WebSocket
channels do not publish derivatives index prices or funding rates.

| Nautilus subscription | Source                            | Notes                                                                       |
| --------------------- | --------------------------------- | --------------------------------------------------------------------------- |
| Book deltas           | `level2` channel                  | `L2_MBP` only; other book types are rejected.                               |
| Quotes                | `ticker` channel                  | Top-of-book from the venue's ticker payload.                                |
| Trades                | `market_trades` channel           | Also available as a REST request. See [Trades](#trades).                    |
| Bars                  | `candles` channel                 | `5-MINUTE-LAST-EXTERNAL` only. See [Bars](#bars).                           |
| Instrument status     | `status` channel                  | See [Instrument status](#instrument-status).                                |
| Index prices          | REST `/market/products/{id}` poll | Derivatives only, at `derivatives_poll_interval_secs`.                      |
| Funding rates         | REST `/market/products/{id}` poll | Perpetuals only; see [Funding rates](#funding-rates).                       |
| Mark prices           | *Not supported by Coinbase*       | The subscription is rejected rather than synthesized from settlement price. |

A `heartbeats` subscription is always sent on connect and replayed on every
reconnect. It satisfies the venue's five-second subscribe deadline and keeps
the connection alive when the subscribed product topics are quiet.

### REST data requests

The data client completes each accepted REST data request once with its original request ID.
When an instrument list, historical trade, or historical bar request fails with usable rows,
`DataEvent::RequestFailed` carries them in its `response` field. A successful request for one of
these collections returns an empty collection when no rows match. See the
[request completion contract](../developer_guide/adapters.md#request-completion).

### Order book recovery

Coinbase numbers sequenced WebSocket messages with one `sequence_num` across all channels and
products on a connection. A skip, repeat, or backward step signals a gap. Because `level2` events
carry no per-book sequence, a gap stops output from all synced books. The adapter drops `level2`
envelopes whose `sequence_num` is at or below the highest seen on that connection.

Because a duplicate subscribe returns no fresh snapshot, the adapter unsubscribes and resubscribes
each affected product on the same connection. The book resumes when it accepts a snapshot after
both writes succeed. The adapter continues to process frames for other books during recovery.

For the first `level2` subscribe attempt for a canonical product on a connection, the adapter can
retain a snapshot and consecutive updates that arrive before the write completes. The buffer has
a size limit. The adapter publishes retained data after the write succeeds. A discarded snapshot
candidate can start recovery for that book. Snapshots that arrive after confirmation follow the
usual acceptance path.

On reconnect, the adapter resets sequence tracking and replays retained subscriptions, including
pending subscribe requests, to get fresh snapshots. A pending initial snapshot wait continues, and
a running recovery retains its [retry budget](../developer_guide/adapters.md#recovery-state-and-retry-budgets).

An explicit data client reset clears `level2` subscriptions. Subscribe again to receive book data.

`book_snapshot_timeout_secs` bounds initial, post-reconnect, and replacement snapshot waits.
An initial or post-reconnect timeout can start recovery. A replacement timeout ends that attempt.
Set the timeout to `0` to disable snapshot deadlines. Stream events can still start recovery.

### Live recovery validation

`coinbase-book-stress` checks public `level2` data without credentials or orders. It validates the
`DOGE-USD`, `LINK-USD`, and `BCH-USD` books against the book stream contract and a book rebuilt from the
raw relayed frames, compared through depth 20 at each envelope timestamp. Every frame the relay drops,
holds, or rewrites is a sequence gap for all three books, so each fault exercises recovery of every book.

The public WebSocket feed and the public product REST API must be reachable. From the repository root, run:

```bash
CARGO_BUILD_JOBS=4 bash scripts/strip-adapter-env.bash \
  cargo test -p nautilus-coinbase --features examples --test coinbase-book-stress -- \
  --timeout 10 --rounds 18
```

| `--scenario` | Options        | Checks                                                                                                                                    |
| ------------ | -------------- | ----------------------------------------------------------------------------------------------------------------------------------------- |
| `churn`      | Default        | Dropped updates, missing recovery snapshots, held obsolete frames, reconnects during recovery, resubscribes, and repeated `sequence_num`. |
| `initial`    | `--timeout 10` | Drops every initial snapshot, then runs `churn`.                                                                                          |
| `disabled`   | `--timeout 0`  | Gap recovery, reconnects, resubscribes, and repeated `sequence_num` with snapshot deadlines disabled.                                     |
| `edges`      | `--timeout 10` | Exhausted eight-attempt budget, late snapshot acceptance at the retry ceiling, and retry after a rejected subscribe.                      |

- `--timeout` sets the snapshot timeout in seconds. `0` disables deadlines.
- `--rounds` sets churn or disabled rounds (default `18`). `edges` runs once.

Every scenario checks bounded shutdown with a recovery running. See
[Stress harnesses](../developer_guide/spec_data_testing.md#stress-harnesses) for shared flags and output.

### Trades

Historical trade requests accept either or both of `start` and `end`. Omit both to request the
latest trades. The adapter filters trades to the original inclusive bounds and returns them in
ascending timestamp order.

Coinbase accepts only whole-second bounds. The adapter rounds fractional `start` down and
fractional `end` up for the REST request. Coinbase applies `limit` (100 by default in the adapter)
to that range, so filtering can leave fewer trades within the original bounds. See
[Coinbase's public market trades endpoint](https://docs.cdp.coinbase.com/api-reference/advanced-trade-api/rest-api/public/get-public-market-trades).

### Bars

- **Live subscriptions (WebSocket).** The `candles` channel groups trades into fixed five-minute
  buckets and takes no granularity parameter. Subscribe with a `5-MINUTE-LAST-EXTERNAL` bar type
  such as `BTC-USD.COINBASE-5-MINUTE-LAST-EXTERNAL`. The adapter rejects other bar types. See
  [Coinbase WebSocket candles](https://docs.cdp.coinbase.com/api-reference/advanced-trade-api/websocket/candles).
- **Historical requests (REST).** The adapter uses
  [Coinbase's public product candles endpoint](https://docs.cdp.coinbase.com/api-reference/advanced-trade-api/rest-api/public/get-public-product-candles).
  - **Bar types.** Request `LAST` bars with `EXTERNAL` aggregation at 1m, 5m, 15m, 30m, 1h, 2h,
    4h, 6h, or 1d. For 4h, use a standard `4-HOUR-LAST-EXTERNAL` bar type. The adapter rejects
    unsupported bar types before sending a REST request.
  - **Timestamps.** Each bar uses the candle open time for `ts_event` and the exact close time for
    `ts_init`.
  - **Bounds and ordering.** Inclusive `start` and `end` bounds apply to `ts_init`. The adapter
    caps the upper bound at request time to exclude candles still in progress. It returns bars in
    ascending `ts_init` order and keeps the newest matching bars when you set `limit`.

### Funding rates

The adapter polls the public REST `/market/products/{id}` endpoint at `derivatives_poll_interval_secs`
(default 15 s). It emits a [`FundingRateUpdate`](../concepts/data/funding_rate_update.md) when
`funding_rate` in the `future_product_details` payload parses as a decimal.

The update can include two optional fields.

- `interval` comes from `funding_interval` in minutes. For example, `"3600s"` becomes 60.
- `next_funding_ns` is set only when `funding_time` parses as an RFC 3339 timestamp strictly
  later than the update's `ts_event` (poll time).

Coinbase Advanced Trade does not publish `funding_rate` on the WebSocket `ticker` channel, so REST
polling is the only live source. Historical funding rate requests are not implemented.

### Instrument status

`subscribe_instrument_status` subscribes to the Coinbase WebSocket `status` channel for the requested
product. The adapter shares the subscription between instrument aliases that use the same Coinbase
product ID. It emits `InstrumentStatus` events with these actions:

- `MarketStatusAction::Trading` for `online`.
- `Halt` for `offline`.
- `Close` for `delisted`.

The adapter skips products with an unset or unsupported status. It drops each product subscription
when its last instrument unsubscribes.

## Orders capability

The tables describe how the adapter handles orders. Coinbase determines whether it accepts
each request for the product and account.

### Execution scope

`CoinbaseExecutionClientFactory` produces a single `CoinbaseExecutionClient`
type. The product family is selected by the `account_type` field on
`CoinbaseExecutionClientConfig`:

| `account_type`        | Bootstrap instruments                         | Account state source                                                                                   |
| --------------------- | --------------------------------------------- | ------------------------------------------------------------------------------------------------------ |
| `AccountType::Cash`   | `CoinbaseProductType::Spot` only.             | `/accounts` REST endpoint.                                                                             |
| `AccountType::Margin` | `CoinbaseProductType::Future` (perp + dated). | CFM `balance_summary` REST + `futures_balance_summary` WS, plus position reports from `cfm/positions`. |

Other account types are rejected at factory creation. OMS is always
`Netting` because the venue does not expose hedge mode.

:::warning[One execution client per Coinbase user]
Coinbase documents a limit of one connection per user for the
[`user` channel](https://docs.cdp.coinbase.com/api-reference/advanced-trade-api/websocket/user).
Each execution client opens its own connection and subscribes to all products. Run only one
execution client at a time for the same Coinbase user, even across Cash and Margin accounts.
:::

If a node registers multiple Coinbase execution clients for **different users**, give each client
distinct `account_id` and `client_id` values. The node requires an explicit `COINBASE` venue route or
a default client even if you pass the intended `client_id` on every submission.
[Local routing](../concepts/live.md#execution-client-routing) does not change the Coinbase limit.

`submit_order` denies orders until the execution cache contains the instrument.

- **Initial load.** The Margin client requests the futures catalog with `product_type=FUTURE` and
  loads supported crypto contracts. Both Cash and Margin clients reuse initialized caches on reconnect.
- **Live updates.** A running execution client accepts new and updated definitions for its product
  family. When [periodic refresh](#data-client-configuration-options) is enabled, the data client
  polls `/market/products` without a product type filter. The result can differ from the futures
  catalog. It publishes new instruments and updates when tracked fields such as price or size increments change.

### Order types

The matrix lists order types as exposed through the Nautilus model. The
right column shows the corresponding `order_configuration` keys the adapter
emits. Coinbase order types not in this table (TWAP, Bracket, Scaled, SOR
LIMIT IOC) are documented under [Advanced order features](#advanced-order-features)
and noted there as *Not currently implemented* by the adapter.

| Order Type             | Spot | Perpetual | Future | Wire shape                                                      |
| ---------------------- | ---- | --------- | ------ | --------------------------------------------------------------- |
| `MARKET`               | ✓    | ✓         | ✓      | `market_market_ioc` (all products); `market_market_fok` (perps) |
| `LIMIT`                | ✓    | ✓         | ✓      | `limit_limit_gtc` / `limit_limit_gtd` / `limit_limit_fok`       |
| `STOP_LIMIT`           | ✓    | ✓         | ✓      | `stop_limit_stop_limit_gtc` / `stop_limit_stop_limit_gtd`       |
| `STOP_MARKET`          | -    | -         | -      | *Not supported by Coinbase*.                                    |
| `MARKET_IF_TOUCHED`    | -    | -         | -      | *Not supported by Coinbase*.                                    |
| `LIMIT_IF_TOUCHED`     | -    | -         | -      | *Not supported by Coinbase*.                                    |
| `TRAILING_STOP_MARKET` | -    | -         | -      | *Not supported by Coinbase*.                                    |

### Execution instructions

| Instruction   | Spot | Perpetual | Future | Notes                                                                         |
| ------------- | ---- | --------- | ------ | ----------------------------------------------------------------------------- |
| `post_only`   | ✓    | ✓         | ✓      | LIMIT GTC and LIMIT GTD only.                                                 |
| `reduce_only` | -    | -         | -      | *Not supported by Coinbase*; see [Derivatives trading](#derivatives-trading). |

After checking [quantity units](#quantity-units), the execution client runs the following checks in order.
On the first failure, it emits `OrderDenied` without emitting `OrderSubmitted` or sending an HTTP request.

1. **Post-only.** The client denies post-only `LIMIT FOK` and `STOP_LIMIT` orders with `UNSUPPORTED_POST_ONLY`.
1. **Display quantity.** Any `display_qty` value, including zero or the full order quantity, causes
   `VALIDATION_FAILED: Coinbase does not support display quantities`.
1. **Stop trigger.** Coinbase triggers [stop orders](https://docs.cdp.coinbase.com/coinbase-app/advanced-trade-apis/guides/orders#stop-orders)
   on the last trade price. For `STOP_LIMIT`, use `TriggerType.DEFAULT` or `TriggerType.LAST_PRICE`.
   Other trigger types cause `VALIDATION_FAILED: Coinbase does not support trigger type {trigger_type}`.

**Direct Rust calls.** The `http::client::build_order_configuration` function returns an error for
unsupported `post_only = true` combinations, including `MARKET` orders. `CoinbaseHttpClient::submit_order`
returns that error without sending a request. Neither function accepts a display quantity or a trigger type.

### Time in force

The adapter validates the order type, reduce-only flag, and instrument before it checks time in
force. For a time-in-force value outside this matrix, the adapter emits `OrderDenied` with reason
`UNSUPPORTED_TIME_IN_FORCE: {time_in_force}` and stops submission.

| Order type   | GTC | GTD | IOC | FOK | Notes                                                                                                                                           |
| ------------ | --- | --- | --- | --- | ----------------------------------------------------------------------------------------------------------------------------------------------- |
| `MARKET`     | ✓   | -   | ✓   | (✓) | GTC is mapped to IOC; explicit IOC is honored. FOK builds `market_market_fok`, which Coinbase documents as perpetuals-only and rejects on spot. |
| `LIMIT`      | ✓   | ✓   | -   | ✓   | GTD requires `expire_time`. LIMIT IOC *not currently implemented* (see [SOR LIMIT IOC](#advanced-order-features)).                              |
| `STOP_LIMIT` | ✓   | ✓   | -   | -   | Requires `trigger_price`.                                                                                                                       |

### Advanced order features

| Feature            | Spot | Perpetual | Future | Notes                                                                                         |
| ------------------ | ---- | --------- | ------ | --------------------------------------------------------------------------------------------- |
| Order Modification | (✓)  | (✓)       | (✓)    | The client sends REST [edit requests](#order-modification). Check eligibility for your order. |
| Bracket Orders     | -    | -         | -      | *Not currently implemented*. Venue exposes `trigger_bracket_gtc` / `trigger_bracket_gtd`.     |
| OCO Orders         | -    | -         | -      | *Not supported by Coinbase* as a distinct order type.                                         |
| Iceberg Orders     | -    | -         | -      | *Not supported by Coinbase*.                                                                  |
| TWAP Orders        | -    | -         | -      | *Not currently implemented*. Venue exposes `twap_limit_gtd`.                                  |
| Scaled Orders      | -    | -         | -      | *Not currently implemented*. Venue exposes `scaled_limit_gtc`.                                |
| SOR LIMIT IOC      | -    | -         | -      | *Not currently implemented*. Venue exposes `sor_limit_ioc` for smart-order-routed LIMIT IOC.  |

See the [Create Order reference](https://docs.cdp.coinbase.com/api-reference/advanced-trade-api/rest-api/orders/create-order)
and [Edit Order reference](https://docs.cdp.coinbase.com/api-reference/advanced-trade-api/rest-api/orders/edit-order)
for the underlying venue specification.

### Position controls (derivatives)

| Control       | Adapter behavior                                             |
| ------------- | ------------------------------------------------------------ |
| Leverage      | Sends `leverage` when you set `default_leverage`.            |
| Margin type   | Sends `margin_type` when you set `default_margin_type`.      |
| Position mode | Uses one-way netting. The client does not expose hedge mode. |

On each submission, the Margin client sends the fields you configure. The Cash client omits both.
For `CoinbaseMarginType`, use `Cross` or `Isolated` in Rust and `CROSS` or `ISOLATED` in Python.
The Create Order schema lists defaults of `1.0` and `CROSS` and describes `MarginType` for INTX
perpetuals. Do not assume these fields let you select leverage or isolated margin for CFM contracts.
Check Coinbase's [US derivatives margin requirements](https://help.coinbase.com/en/coinbase/derivatives/us-derivatives-leverage-margin)
for the contract and side.

### Batch operations

The client sends one `Create Order` request per individual order that passes local checks.

| Operation    | Notes                                                                                                                                         |
| ------------ | --------------------------------------------------------------------------------------------------------------------------------------------- |
| Batch Submit | Not supported. `submit_order_list` emits `OrderDenied` (`UNSUPPORTED_ORDER_LIST`) for each order and sends no `Create Order` requests.        |
| Batch Modify | Not supported. Each edit is one `Edit Order` request.                                                                                         |
| Batch Cancel | `POST /api/v3/brokerage/orders/batch_cancel` accepts an `order_ids` array. No documented max size; per-order success/failure in the response. |

### Order querying

| Feature              | Spot | Perpetual | Future | Notes                                       |
| -------------------- | ---- | --------- | ------ | ------------------------------------------- |
| Query open orders    | ✓    | ✓         | ✓      | Active orders within the query scope.       |
| Query order history  | ✓    | ✓         | ✓      | Historical order data with cursor paging.   |
| Order status updates | ✓    | ✓         | ✓      | Real-time state changes via `user` channel. |
| Trade history        | ✓    | ✓         | ✓      | Execution and fill reports.                 |

The adapter omits `order_placement_source` from
[List Orders](https://docs.cdp.coinbase.com/api-reference/advanced-trade-api/rest-api/orders/list-orders).
Coinbase defaults to `RETAIL_ADVANCED`. Even after the client reads every page, orders from other
placement sources can be absent. This limit also applies to [cancel-all](#cancellation), the
[cleanup binary](#diagnostic-binaries), and [recovery scans](#recovery-scans).

If Coinbase returns `has_next: true` with an empty `cursor`, both cancellation scans stop with
the orders collected so far. The same early stop affects lookups by client order ID alone and
the order history reads of [recovery scans](#recovery-scans).

Within that scope, bulk order reports include working and in-flight orders regardless of when they
were created. The creation-time window applies only to closed orders. For open-only and time-bounded
checks, the client queries each active status separately to avoid Coinbase rejecting combined active
status filters. An order that changes status during the scan can fall between those requests.

Direct bulk reports and unbounded mass status fail if any page of a required order or fill query
fails. The adapter rejects a page that requires a valid proof token (`proof_token_required: true`),
even if the page is empty. See [Bounded mass status](#bounded-mass-status) for partial history.

Reports show `BRACKET` and `TAKE_PROFIT_STOP_LOSS` orders as `LIMIT`.

#### Unrecognized order and fill values

When Coinbase returns a value that the adapter does not recognize, the result depends on the field:

- **Trigger status and order placement source.** The adapter ignores the value.
- **Fill liquidity indicator.** The adapter keeps the fill and sets its liquidity side to
  `NO_LIQUIDITY_SIDE`, as for `UNKNOWN_LIQUIDITY_INDICATOR`.
- **Order status, order type, and time in force.** The adapter rejects the whole REST response or
  `user` channel message, including its valid orders. A rejected REST response counts as a failed
  query for bulk reports, [bounded mass status](#bounded-mass-status), and
  [live recovery](#user-websocket-channel).

#### Invalid IDs

An ID is invalid if it is empty, contains only whitespace, or contains a non-ASCII character. A trade ID
is also invalid if it is longer than 36 characters or contains a NUL byte.

- **Client order ID.** The adapter reports the order without the invalid ID and, unless the ID is empty,
  logs a warning with the venue order ID. If the execution engine creates an external order from the
  report, it uses the venue order ID as the client order ID.
- **Venue order ID or trade ID.** The adapter logs a warning and skips the order, fill, or streamed trade.
  A skipped order or fill in the report window makes [mass status](#bounded-mass-status) incomplete. The
  request fails instead for:
  - Execution client order reports that include a nonterminal order with an invalid ID.
  - An order requested by ID.
  - Execution client fill reports for one instrument or order.
  - Historical trades. The failure includes any valid trades.

### Spot trading limitations

- MARKET FOK is not accepted on spot. Coinbase documents `market_market_fok` as perpetuals-only and rejects it
  with `UNSUPPORTED_ORDER_CONFIGURATION`.

### Derivatives trading

The Margin client submits Coinbase Financial Markets (CFM) orders through the same `POST /orders`
endpoint as spot. The futures catalog uses `product_venue: "FCM"` (Futures Commission Merchant)
for these products. See [Position controls](#position-controls-derivatives) for the optional order fields.
Margin balances update from both the REST `cfm/balance_summary` endpoint (connect-time snapshot,
`query_account`, and on WebSocket reconnect) and the authenticated `futures_balance_summary` WebSocket
channel. Position reports come from the REST `cfm/positions` endpoints.

Coinbase's Advanced Trade API does not document a `reduce_only` field on the create-order schema.
The execution client rejects reduce-only orders before transport instead of submitting them without
the instruction.

The adapter logs a warning for these conditions:

- A REST order status report describes a forced-close order.
- The CFM balance summary reports a liquidation buffer below 20% of the liquidation threshold.

Coinbase does not flag auto-deleveraging separately from liquidation, so both surface through the same
warning. The user channel carries no equivalent warning, so forced closes are visible from reconciliation
rather than from the live stream.

## Execution client behavior

This section documents how `CoinbaseExecutionClient` translates Nautilus
order commands and Coinbase venue events into Nautilus execution events.

### Order submission

`submit_order` builds the Coinbase `order_configuration` shape directly from
Nautilus order fields:

- `MARKET` IOC and GTC (the Nautilus default) -> `market_market_ioc`. FOK -> `market_market_fok`.
  Strategies that require strict backtest/live parity should construct `MarketOrder` with `Ioc`
  explicitly. For `DAY`, the adapter emits `OrderDenied` with reason `UNSUPPORTED_TIME_IN_FORCE: DAY`
  before an `OrderSubmitted` event or HTTP request. `MarketOrder` rejects `GTD` at construction.
- `LIMIT` GTC -> `limit_limit_gtc`, GTD -> `limit_limit_gtd` (requires
  `expire_time`), FOK -> `limit_limit_fok`.
- `STOP_LIMIT` GTC -> `stop_limit_stop_limit_gtc`, GTD ->
  `stop_limit_stop_limit_gtd`. Stop direction is derived from the order
  side (`Buy` -> `STOP_DIRECTION_STOP_UP`, `Sell` -> `STOP_DIRECTION_STOP_DOWN`).
- For `STOP_MARKET`, `MARKET_TO_LIMIT`, `MARKET_IF_TOUCHED`, `LIMIT_IF_TOUCHED`, and trailing-stop
  variants, the adapter emits `OrderDenied` with `UNSUPPORTED_ORDER_TYPE` and stops submission
  before an `OrderSubmitted` event or HTTP request.

Use a unique `client_order_id` for each order. If you reuse one,
[Create Order](https://docs.cdp.coinbase.com/api-reference/advanced-trade-api/rest-api/orders/create-order)
returns the existing order instead of creating a new one.

The execution client does not retry Create Order. It decodes the order response only for HTTP 2xx.
For a `success=true` response, it emits `OrderAccepted` only when all three checks pass.

- `success_response` matches the submitted `client_order_id`, REST `product_id`, and `side` exactly.
- `success_response.order_id` supplies a nonempty venue order ID that works as a single literal path
  segment in Get Order. This excludes `.`, `..`, and IDs that contain `%` or need URL encoding.
  The client also excludes `batch` and `fills`, which select List Orders and List Fills.
- Any nonempty top-level `order_id` matches `success_response.order_id`.

The client emits `OrderAccepted` at most once per execution event queue, even if a user-channel
update or REST query confirms the order before the submit response. The event's `causation_id`
carries the ID of the submit command or order status report that first confirmed the order.
When a scan confirms a missed close for an unfilled `Submitted` order without a venue order ID,
acceptance uses the submit command ID if the latest cached event is `OrderSubmitted` and carries
that ID. Otherwise it uses the confirming report ID.

**HTTP refusal.** For HTTP 400, 401, or 403, the client removes the submit metadata and emits `OrderRejected`.

**Unknown outcome.** The client leaves the order in flight if any identity check fails or it encounters
a transport error, timeout, or response decode failure. This also applies to all other non-2xx responses,
including HTTP 408, 409, 429 (rate limit), and 5xx.

Coinbase may have received the order. A user channel update or reconciliation can resolve the outcome.
The client retains the submit metadata for later user channel updates.
Live recovery removes it after successfully processing a closed REST order report with the same `client_order_id`.
Otherwise, the metadata can remain in memory for the lifetime of the client.

For a `success=false` response, the client emits `OrderRejected` with the formatted venue failure
reason. `OrderRejected.due_post_only` is `true` only if both conditions hold:

- The order was submitted as post-only.
- The response carries `INVALID_LIMIT_PRICE_POST_ONLY` or `PREVIEW_INVALID_LIMIT_PRICE_POST_ONLY`.

Coinbase also returns these codes for some orders that are not post-only, such as an unfilled `LIMIT FOK`
order, where the flag stays `false`. A strategy can react to a `true` flag by quoting again at the new top
of book.

#### Quantity units

The adapter sends quantities as `base_size` by default. Only `MARKET` buys accept a quote amount
(`quote_size`). Set `quote_quantity=True` on the Nautilus order factory to specify how much to spend.

Use base units for `MARKET` sells and for `LIMIT` and `STOP_LIMIT` orders on either side.
If you specify a quote amount for any of these orders, neither client sends an HTTP request.

- The execution client checks quantity units after validating the time in force. It emits
  `OrderDenied` with reason `UNSUPPORTED_QUOTE_QUANTITY` and skips `OrderSubmitted`.
- Direct Rust calls to `CoinbaseHttpClient::submit_order` with `is_quote_quantity = true` return an error.

### Order modification

`modify_order` requires a venue order ID and at least one of `price`, `quantity`, or `trigger_price`.
Otherwise the client emits `OrderModifyDenied` without sending a request.

Coinbase's [Edit Order schema](https://docs.cdp.coinbase.com/api-reference/advanced-trade-api/rest-api/orders/edit-order)
requires `price` and `size`. The client posts an `EditOrderRequest` to `/orders/edit` using the requested
values. It fills in missing price or quantity from the cached order when available. For a price-only edit, the
client uses the cached quantity. It sends a supplied `trigger_price` as `stop_price`.

If a request omits `size`, Coinbase can treat it as zero and reject the edit with
`INVALID_EDITED_SIZE` or `CANNOT_EDIT_TO_BELOW_FILLED_SIZE`.

Plan edits only for eligible open GTC orders (`LIMIT` and some `STOP_LIMIT` configurations).
Confirm eligibility with Coinbase first. Possible rejections include `CANNOT_EDIT_FUTURES_ORDER`.
If you must cancel and replace an order, confirm that the original can no longer fill and account
for any fills before you submit the replacement.

Venue edit failures emit `OrderModifyRejected` with the typed `EditOrderResponse`
reason (preferring `edit_failure_reason`, falling back to `preview_failure_reason`).
HTTP failures with unknown venue outcome leave the order in `PENDING_UPDATE` until
an update, query result, or reconciliation resolves it.

### Cancellation

The client uses [Cancel Orders](https://docs.cdp.coinbase.com/api-reference/advanced-trade-api/rest-api/orders/cancel-order)
for all three commands. The commands can return before the REST calls finish. Coinbase's per-order
`success: true` confirms submission of the cancellation request.
Check the order's final status and fills before assuming it stopped trading.

**Explicit IDs.** `cancel_order` targets one venue order ID. `batch_cancel_orders` uses the supplied
venue order IDs. Neither command lists orders. A missing venue ID causes `OrderCancelDenied` for
that order. The batch continues with the other IDs.

**Cancel-all.** `cancel_all_orders` can cancel other strategies' orders for the requested instrument.
It queries [order history](#order-querying) without a strategy or `OPEN` filter.

- The scan can include `PENDING`, `QUEUED`, and `EDIT_QUEUED` orders. The client selects reports
  with status `Accepted`, `Triggered`, `PendingUpdate`, or `PartiallyFilled` and applies the
  requested side, if any.
- If the scan fails, the client logs the error and sends no cancellations or per-order rejections.
  The HTTP client skips orders it cannot map to instruments or parse into reports.

For batch cancel and cancel-all, each request contains at most 100 IDs. The client sends
repeated venue order IDs in separate requests to correlate each response with its command UUID.

**Responses.** For all three commands, the client matches results by venue order ID within each
HTTP request.

- **Refusal.** If one or more results match and all report `success: false`, the client emits one
  `OrderCancelRejected` for that order when it knows the client order ID. If Coinbase explicitly
  rejects the entire request, the client emits one rejection for each order with a known client order ID.
- **Unknown outcome.** If no result matches, matching results disagree on `success`, or an HTTP
  failure leaves the outcome unknown, an order in `PENDING_CANCEL` stays pending until a venue
  update or reconciliation resolves it.

### User WebSocket channel

`CoinbaseExecutionClient` subscribes to the `user` channel with no `product_ids` filter and a fresh JWT.
Updates with a nonzero cumulative filled quantity or a terminal status queue the order for recovery,
except for terminal updates that meet the [skip conditions](#applied-orders). Recovery fetches REST order
details for each queued order and its complete fill history if it has reported or discovered fills.
Recovery retains discovered trade IDs across failed reads and empty scans. It waits until REST reaches
every pending user-channel target, includes every discovered trade, and each order's unique fill
quantities sum exactly to its REST filled quantity. An [applied order](#applied-orders) that the current
scan skips does not hold recovery pending, unless another scan then records a new trade for it. For an
order not yet tracked from the Nautilus cache, recovery publishes an accepted (or rejected) order status
with zero filled quantity before the real fill reports, then its final REST status after those fills. The
preceding status establishes order context without
inferring fills. Within one batch, recovery publishes individual fills across orders in trade-time order.
Known orders use native cancellation, expiry, and rejection events once the cache contains the recovered
filled quantity. Known submitted orders receive native acceptance from user-channel or REST order evidence
without waiting for fill history.

Fills retain Coinbase's `trade_id`, per-trade price, commission, liquidity side, and trade timestamp.
Quote-sized fills are converted to base quantity using the fill price. Terminal reports use the original
REST order quantity even when the user channel zeroes `leaves_quantity`.

**REST report time.** The client sets the last update time (`ts_last`) to the latest valid timestamp
from `last_fill_time` and the accepted edits (`replace_accept_timestamp` in `edit_history`). It ignores
edit times at the Unix epoch or before a known creation time. If neither source provides a valid time,
the client uses the acceptance time (`ts_accepted`). This is the order creation time or, if missing or
invalid, the report initialization time (`ts_init`).

**Reconciled amendments.** The execution engine uses this REST time for `OrderUpdated` when it
reconciles an amendment.

**Cancellation and expiry.** Coinbase REST orders do not say when a cancellation or expiry occurred.
`OrderCanceled`, `OrderExpired`, and the final report of a canceled or expired external order take
their event time as follows:

- **User-channel update.** The client uses the first valid `timestamp` from a non-snapshot message that
  reports the status, or the REST time when that is later. This includes a close that polling or
  `query_order` finds while the message waits for processing.
- **No such message yet.** The client uses the REST time. Without fills, this is the time of the latest
  accepted edit or the acceptance time, not the time of the close. Snapshots and messages without a
  valid `timestamp` do not supply a time.
- **Execution engine requests.** Startup reconciliation and open-order checks always use the REST time.

When recovery corrects the quantity of a canceled or expired order, `OrderUpdated` carries the same time.
When recovered fills total the cached quantity and recovery corrects a missed size increase, both
events use the latest venue time from the order, the recovered trades, and the first valid close update.

Live fill delivery waits for REST visibility. Incomplete or failed reads during
[full recovery](#recovery-scans) hold the batch pending for retry while connected. Polling continues
even after an empty scan, so delayed fills from closed orders, missed closes, and pending queries
do not require another WebSocket update. Polls have no attempt
limit and run at intervals of `retry_delay_max_ms`. Each HTTP request uses the existing retry policy.
Recovery publication is serialized across queries and user updates. A changed target or a REST state
older than a previously published recovery leaves the batch pending. A slow, failing, or incomplete
read delays all processing on the user channel, including acceptances, amendments, reconnect account
refreshes, and futures balance updates. Those messages queue until the read completes.

The client does not read `stop_price`, `post_only`, or `end_time` from user-channel
updates, and the channel has no trigger type field. For `GTD` limit orders, the channel sends
`0001-01-01T00:00:00Z` as `end_time`. The source of these values and the limit price depends on
who submitted the order.

- **Own orders.** The client uses its submission and modification metadata. For `LIMIT` and
  `STOP_LIMIT` orders, a valid positive `limit_price` that differs from the metadata prevents a
  non-snapshot update from changing either the limit price or the trigger price. Otherwise,
  the client uses both prices from the metadata.
  When the only frame with the new price arrives before the HTTP edit response, the client waits
  for another frame or reconciliation. Reconciliation can refresh the metadata if it still matches
  the previous order price and no update command remains pending.
  - A non-snapshot update produces `OrderUpdated` when the reported quantity, resolved limit
    price, or trigger price from the metadata differs from the cached order. If the engine has yet
    to apply an `OrderUpdated` event, the client compares against the latest such event instead.
    On cancellation or expiry, the client retains the current quantity if `leaves_quantity` is zero.
  - The client skips amendments with a venue timestamp older than the last recorded amendment
    timestamp or a lower cumulative fill quantity. Snapshots and fill recovery preserve cached
    limit and trigger prices.
- **External orders.** On an unfilled, non-terminal update for a limit or stop order, the client reads the
  order over REST. It caches the result, so later updates need no further read.
- **Unavailable values.** If that read fails, or returns an external `GTD` order without a usable `end_time`,
  the client logs a warning and publishes no order status report for that update. It reads the order again on
  the next unfilled, non-terminal update.

**Base quantity.** For an open order, recovery publishes `OrderUpdated` before the fill reports when
the complete fill total exceeds the order size or a terminal `Filled` report confirms a different size.
Recovery uses the quantity from the latest `OrderUpdated` awaiting application, or the cached order
quantity if no such event is pending.

- **Missed increases.** When the fill total equals the cached size, a partial fill can look final.
  Recovery can publish the larger REST size before the fills if the matching report shows a partial
  fill, pending cancellation, cancellation, or expiry. If an `OPEN` report shows no size left,
  recovery can still use a larger accepted edit that it tracked for this order. Both reports must
  have valid edit times, and the larger edit must be newer.
- **Eligibility.** This correction requires a valid accepted edit time unless the order is an unclaimed
  external order. Recovery excludes orders reconstructed from fills alone. It does not start a correction
  after it marks the order closed or while it holds submission or modification metadata, because a native
  amendment can still be in the execution queue.
- **Amendments.** Newer cached amendments block the correction. Recovery also skips this correction
  for pending update or cancel commands, pending quantity increases, or voided fills.
- **Edit times.** While an order stays open, recovery tracks accepted edits separately from the
  timestamps on its own quantity corrections, which can reflect a later trade. A new client without
  this history uses the cached event time, so it can miss an increase accepted before that event.
- **Source report.** The correction sets `OrderUpdated.causation_id` to the ID of the report that supplied
  the size. For eligible orders whose fills exceed the cached size, recovery also sets this ID when a
  `PartiallyFilled` report confirms a size above the fill total. A working `CANCEL_QUEUED` or
  `EDIT_QUEUED` report also qualifies if it confirms that larger size with an accepted edit time.
  For `EDIT_QUEUED`, the fills must also exceed any queued size. Recovery rechecks pending commands,
  pending quantity increases, and voided fills before it attaches the ID.

When a tracked quote-sized market order closes with fills, recovery uses the terminal REST report
to publish an `OrderUpdated` with the base quantity and clear the quote-quantity flag before
publishing fill reports. Recovery suppresses repeat updates for that quantity even while the first
update waits for the engine.

After earlier recovery fills the cached order, a matching terminal REST report can still revise
the base quantity if it confirms a greater filled quantity. Recovery uses the venue order ID to
match the order when REST omits the client order ID. The quantity update leaves the order `Filled`.
The order model declines new trades after a normal `Filled` transition.

Order statuses `PENDING`, `QUEUED`, and `OPEN` map to `OrderStatus::Accepted`.

`OrderStatusReport.cancel_reason` carries the reason that Coinbase gives for three statuses. Reports with
any other status carry none:

- **Canceled or expired.** The REST `cancel_message` or the user-channel `cancel_reason`, such as
  `User requested cancel` or `Order expired`.
- **Rejected.** The REST `reject_message`, or the REST `reject_reason` when the message has no usable value.
  For the user channel, its reject reason.

Blank values and `REJECT_REASON_UNSPECIFIED` set no reason. Events use the reason as follows:

- **Reconciled reports.** `OrderCanceled` takes the reason when there is one. `OrderRejected` takes it, or
  `UNKNOWN` when there is none. `OrderExpired` has no reason field.
- **Orders the adapter tracks.** The adapter emits `OrderCanceled` without a reason. It tracks every
  cached order for its account, including an external order that it saw open before the cancellation.

On reconnect, the client refreshes account state.

#### Recovery scans

Recovery scans run throughout the connection. They use the venue timestamp recorded before the first
connection as their cutoff, with no fixed lookback window. Each scan checks order history and fills for
instruments in the execution cache.

- **Orders with fills.** The client pages through [order history](#order-querying). It selects reports with
  positive filled quantity and a last fill time at or after the cutoff. A missing or unparsable last
  fill time falls back to the report's acceptance time. If the creation time is also unavailable,
  the client uses the report initialization time (`ts_init`) and requires full recovery.
- **Missed closes.** For the three cases below, history shows a cancellation or expiry while the
  cached order remains nonterminal. The order must have a valid creation time at or after the cutoff,
  or Coinbase must have reported it open since the first connection. Order history, mass status
  reports, the user channel, and `query_order` can supply this evidence.
  - **Unfilled with a venue ID.** The client queues the order for full recovery.
  - **Older partial fill.** The venue order ID, filled quantity, and any reported client order ID
    must match the cache. Get Order must confirm the listed close, filled size, and a valid last
    fill time before the cutoff.
  - **Unfilled `Submitted` without a venue ID.** The client matches the client order ID and checks that the
    venue order ID does not belong to another order. Get Order must confirm the listed close, an
    explicit zero filled size, a fill count of zero, and no valid last fill time. The client
    publishes acceptance before the close.
- **Fills.** The client reads fills since the cutoff. It requests 500 fills per page and follows
  every continuation cursor. If an observed fill's order is absent from the selected reports,
  the client requests that order by venue ID. It logs a warning and skips a fill with an
  [invalid ID](#invalid-ids).

**Separate confirmations.** The client confirms closes separately for older partial fills and
unfilled `Submitted` orders without a venue ID. It checks the account, instrument, side, and order
type against the cache. List Orders and Get Order must agree on the client order ID, including
whether it is present. A valid last fill time must parse, follow the Unix epoch, and fall at or
after any known creation time. Separate confirmations do not replay fills. A user update,
`query_order`, or a discovered trade can trigger full recovery instead.

**Startup.** [Startup reconciliation](../concepts/execution/reconciliation_startup.md) can recover an
earlier close when mass status includes the terminal status. Once the client sets the cutoff, a
nonterminal order in a mass status report counts as open evidence before the engine applies the report.
For an older order without open evidence or recent fills, scans cannot distinguish a close before
connection from one during startup. The cached order can stay open if reconciliation misses the
close or you disable it.

**Queued updates.** Before publishing a cancellation or expiry for a tracked order, recovery checks
for queued user updates for that order. An amendment still in transit at this check can arrive too late.

- **Full recovery** can publish the close after processing the first of a series of consecutive close
  updates at the end of the order's queue.
- **Separate confirmation** waits for all queued user updates for the order.

**Repeated events.** The client suppresses duplicate cancellation and expiry events and skips repeat
close confirmations. Full recovery can still [reread the order](#applied-orders). If the client restarts
with a replacement execution event queue, it can resend an acceptance, cancellation, or expiry the
engine has yet to apply.

**Pending recovery.**

- **Full recovery.** If a fill skipped for an invalid ID counts toward a queued order's filled
  quantity, the whole batch stays pending. If a queued update delays a close with fills to publish,
  recovery defers every order in the batch with fills to publish until the next scan to preserve trade order.
- **Separate confirmations.** A discovery or full recovery error skips all separate confirmations
  for that scan. If an individual confirmation fails, the client still attempts the others.

Pending targets and published recovery state survive disconnects of the same client instance.
See [Rate limiting](#rate-limiting) for the cost of these reads.

#### Applied orders

A scan does not queue an applied order that has no pending target. An order is applied when recovery has
published its closed state and the cached order is closed, contains every discovered trade, and has at
least the scanned filled quantity.

For orders with fills selected for full recovery, a scan repeats the order and fill history reads when:

- The cached order is open, or recovery has not yet published its closed state. An order that startup
  reconciliation closed is thus read until one recovery succeeds.
- The cached order lacks a discovered trade or has less than the scanned filled quantity. This
  includes orders with inferred fills whose venue trades the scan discovers and orders with a
  fill the engine voided.
- The engine did not apply the published reports, for example because it filtered them or the instrument
  was missing from its cache.

After a successful lookup, `query_order` queues its target even for an applied order. A terminal
user-channel update skips queueing only when all of these conditions hold.

- **Order report.** The terminal status, explicit cumulative filled quantity, and average fill price
  match the last published REST report for the same venue order ID.
- **Creation time.** The REST report has a valid creation time at or after the discovery cutoff.
- **Trade history.** Recovery still holds the published trade IDs for the order, even if the set is
  empty. It keeps these sets for up to 10,000 closed orders, evicting the oldest entry first. After
  eviction, a terminal update queues the order again. Eviction does not change polling.
- **Engine state.** The cached order is closed and has at least the published filled quantity. It
  contains every trade ID from that recovery and every trade ID that discovery has retained for the order.
- **Pending work.** The order has no pending target, and no other recovery holds the publication lock.

Connect the client before you call `query_order`. The first connection sets a later cutoff than an earlier
query uses. After a recovery succeeds, scans can miss a fill that precedes the cutoff and reaches the trade
history late. `LiveNode` connects clients before strategies start.

### Fill deduplication

For venue-reported fills, live updates, startup reconciliation, and reconnect recovery use the same
trade IDs. The execution engine uses those IDs for fill deduplication. Recovery deduplicates each
order's response and sorts fills across the complete batch by trade timestamp before publication.
This preserves individual partial fills when a user-channel update combines executions or several
orders fill during a disconnect.
Live recovery publishes each fill separately after order context is established. Known-order recovery
uses fill reports and native lifecycle events without replaying REST price or trigger terms or treating
a lower cumulative fill total as a fill correction.

After reading a tracked order's full trade history, recovery can omit matching trades before the
cutoff from publication. It checks that the order has no voided fills, the fill scan found no
pre-cutoff trade IDs for that order, and a valid last fill time agrees with the trades about
whether any fill reached the cutoff.

- **Venue fills.** Recovery matches pre-cutoff trades in order by venue order ID, trade ID,
  quantity, price, timestamp, and commission.
- **Inferred fills.** A reconciliation fill without commission can cover all remaining pre-cutoff
  trades for the same venue order at or before its timestamp. Their total quantity and
  quantity-weighted average price must match the cached fill at its precision.
- **First difference.** Recovery publishes the first unmatched trade and all later trades.
  It always includes trades at or after the cutoff.
- **Full replay.** If every trade on a `Filled` report predates the cutoff and matches a cached
  venue fill, recovery replays all trades and the engine deduplicates by trade ID.

### Bounded mass status

The historical List Orders and List Fills queries share the declared `lookback_start`. List Orders
filters by order creation time and List Fills by trade time. The [active-order queries](#order-querying)
omit date filters.

- A recent fill brings its matching older closed order into the report. If the order report is
  missing, or if a matching order report lacks a side, the client attempts one Get Order lookup per
  venue order ID per batch. Lookups follow the client's retry policy and count toward the startup
  reconciliation timeout.
- A failed or incomplete history query or a required historical record that cannot be mapped makes
  the window incomplete. The client keeps available reports.
- A fill makes the window incomplete if its quantity is zero, it lacks a matching order with a
  known side, or it contradicts the order's instrument or side. The client withholds fills in the
  last case. For orders created within the window, a venue fill count above the number of distinct
  nonzero fills makes the window incomplete. When a terminal order in that window reports a fill
  count, a shortfall in its reported filled quantity also makes the window incomplete.
- For the same venue order ID and trade ID, equivalent copies count once within a batch. The client
  compares decoded prices, commissions, and sizes in the same units before rounding, along with
  parsed fill reports. It ignores generated report IDs and initialization timestamps. Conflicting
  copies fail the request.
- Errors in active-order coverage, position collection, or fill commission decoding or construction
  also fail the request. A failed mass-status request prevents startup from completing.

See [Bounded history safety](../concepts/execution/reconciliation_startup.md#bounded-history-safety)
for how reconciliation applies these reports.

### Position reconciliation

For Cash (spot) accounts the client returns no position reports. Periodic position checks retain
cached spot positions when reports omit them. For Margin accounts position reports come
from the REST `cfm/positions` (list) and `cfm/positions/{product_id}` (single) endpoints.
After a successful bulk position check, the engine can infer flatness from a Margin client's omission
only for futures in that client's execution cache.

When enabled, startup reconciliation requests REST order and fill history as part of mass status.
Runtime open-order and position checks use separate optional intervals in `LiveExecutionEngineConfig`.

- An open-order check (`generate_order_status_reports`) can trigger a targeted REST query
  (`generate_order_status_report`) and a lookup for missing fills (`generate_fill_reports`).
- If a position check finds a discrepancy, the engine can also request REST fill history to resolve it.

The adapter also polls for [fills and missed closes](#recovery-scans) independently of these checks.

Cash reports cover spot instruments. Margin reports cover supported CFM derivatives. The client drops
out-of-scope records with a debug log and resolves in-scope instruments from its execution cache.
Startup reconciliation also filters by `reconciliation_instrument_ids` when configured. During
periodic checks, the manager applies these IDs after report collection. A missing instrument in the
client's product scope can fail a periodic report request before the manager applies the filter.
When an in-scope instrument is missing, the outcome depends on the report.

- **Nonterminal order or position.** The client returns an error.
- **Closed order or fill in bulk history.** The client logs a warning, skips that record, and marks
  bounded mass status incomplete.
- **Targeted lookup for a closed order or fill.** The client returns an error because an empty result
  signals a successful lookup with no matching record.

## Rate limiting

Coinbase publishes the following limits for the Advanced Trade APIs:

| Surface                        | Limit                                                                               | Source                               |
| ------------------------------ | ----------------------------------------------------------------------------------- | ------------------------------------ |
| WebSocket connections          | 8 per second per IP address                                                         | Advanced Trade WebSocket Rate Limits |
| WebSocket unauthenticated msgs | 8 per second per IP address                                                         | Advanced Trade WebSocket Rate Limits |
| WebSocket subscribe deadline   | First subscribe message must arrive within 5 s of connect or the server disconnects | Advanced Trade WebSocket Overview    |
| Authenticated WebSocket JWT    | 120 s; a fresh JWT must be generated for every authenticated subscribe message      | Advanced Trade WebSocket Overview    |
| REST per-key quota             | 10,000 requests per hour per API key (Coinbase App general policy)                  | Coinbase App Rate Limiting           |

Within a process, market data and user clients share one budget for all direct WebSocket connections
and one for each proxy host and port. Each budget spaces initial connection and reconnection attempts
at least 125 ms apart. If multiple processes or routes share an outbound IP address, coordinate their
attempts to stay within Coinbase's WebSocket connection limit.

When the REST limit is exceeded, Coinbase returns HTTP `429` with this body:

```json
{
  "errors": [
    {
      "id": "rate_limit_exceeded",
      "message": "Too many requests"
    }
  ]
}
```

The counts below assume every listed product is cached and exclude HTTP retries. Each page of
fills or orders costs one request.

- **Discovery.** Each scan reads fills since the first connection and
  [order history](#order-querying).
- **Venue ID lookups.** Each scan makes one request for every order that has discovered fills but no
  selected order history report. This includes applied orders.
- **Order reads.** Recovery requests order details for each queued order. If the order has reported
  or discovered fills, recovery requests each page of its fill history.
  Scans do not queue [applied orders](#applied-orders).
- **Separate confirmations.** Each close confirmation costs one Get Order request.

When each query fits on one page, a successful scan without venue ID lookups costs two requests with
nothing queued and no missed close to confirm. With exactly one order to recover, the total is
three requests for a separate confirmation or a queued order without fills, and four for a queued
order with fills.

Before its scan, `query_order` uses one Get Order request with a venue order ID. With only a client
order ID, it can read multiple List Orders pages.

A user update triggers a scan if it queues an order for recovery or drains the order's update
queue while a cancellation or expiry remains pending. Draining the queue alone does not trigger
a scan for a separate confirmation, which can wait for the next poll.

For terminal updates that meet the [skip conditions](#applied-orders), the cost depends on pending work.

- **No requests.** Recovery has no outstanding work.
- **Another scan.** Orders or discovered trades await recovery, or discovery failed. Only a successful
  discovery that starts after the failure clears that retry. The scan can still look up the same order
  or discover a new trade for it.

The default five-second interval corresponds to 720 polls per hour before delays. At that interval,
six orders that each need one Get Order request and one List Fills page on every poll yield at least
10,080 requests per hour, before delays or other traffic. This exceeds the general Coinbase App quota above.

Raise `retry_delay_max_ms` to reduce this REST usage. A longer interval also increases the maximum HTTP
retry delay. It does not bound the fills and order history that each scan pages through, which can grow
for the lifetime of the client instance.

The adapter also throttles all REST traffic client-side at 30 requests per second. It limits subscribe and
unsubscribe messages to 8 per second. Thus, it shapes bursts before they reach the venue.

:::info
Coinbase's current Advanced Trade documentation publishes WebSocket limits but
no Advanced Trade-specific REST quota (per-second ceilings, per-portfolio
limits), so the Coinbase App per-hour quota above is the most specific
documented value. References:
[WebSocket rate limits](https://docs.cdp.coinbase.com/coinbase-app/advanced-trade-apis/websocket/websocket-rate-limits),
[WebSocket overview](https://docs.cdp.coinbase.com/coinbase-app/advanced-trade-apis/websocket/websocket-overview),
[Coinbase App rate limiting](https://docs.cdp.coinbase.com/coinbase-app/api-architecture/rate-limiting).
:::

## Reconnect and resubscribe

The WebSocket client uses exponential backoff with a base of 250ms and a cap of 30s on reconnect. Retained
subscriptions are replayed automatically after the handshake completes. Coinbase disconnects a client that
sends no subscribe message within 5 seconds of connecting. Thus, replay always includes `heartbeats`. The
client marks this topic before the first replay and keeps it for its lifetime.

For authenticated channels (`user`, and `futures_balance_summary` on Margin clients), the adapter generates a
fresh JWT for every subscribe message, as Coinbase requires a different JWT for each authenticated WebSocket
message. If credentials are absent or JWT construction fails, the adapter skips topics that require
authentication instead of sending them unsigned. The failure appears as an error on the client's message
stream. Once a subscription is accepted the data flow continues for the lifetime of the WebSocket connection
without further authentication.

If a prior user WebSocket is still active or reconnecting when the execution client connects again, it closes
that connection. It rebuilds the inner client instead of reusing the existing state machine. This guarantees a
fresh command channel, output channel, and shutdown signal even when the previous session's `Disconnect`
command lost a race with the shutdown signal.

## Configuration

### Data client configuration options

| Option                             | Default   | Description                                                                     |
| ---------------------------------- | --------- | ------------------------------------------------------------------------------- |
| `api_key`                          | `None`    | Optional for public market data. Falls back to `COINBASE_API_KEY`.              |
| `api_secret`                       | `None`    | Optional for public market data. Falls back to `COINBASE_API_SECRET`.           |
| `base_url_rest`                    | `None`    | Override for the REST base URL.                                                 |
| `base_url_ws`                      | `None`    | Override for the WebSocket market data URL.                                     |
| `proxy_url`                        | `None`    | Optional proxy URL for HTTP and WebSocket transports.                           |
| `environment`                      | `Live`    | `Live` or `Sandbox`.                                                            |
| `http_timeout_secs`                | `10`      | Timeout for each HTTP attempt (at least 1 second).                              |
| `ws_timeout_secs`                  | `30`      | Market-data WebSocket connection timeout (positive seconds).                    |
| `update_instruments_interval_mins` | `60`      | Interval (minutes) between instrument refreshes. `0` disables periodic refresh. |
| `derivatives_poll_interval_secs`   | `15`      | Interval (seconds) to poll REST for `IndexPriceUpdate` and `FundingRateUpdate`. |
| `book_snapshot_timeout_secs`       | `10`      | Initial, reconnect, and recovery snapshot wait; `0` disables the deadlines.     |
| `transport_backend`                | `Sockudo` | WebSocket transport backend.                                                    |

`ws_timeout_secs` limits the initial WebSocket dial and each reconnect dial, including the handshake.
It also limits how long a subscription command waits for an active connection during a reconnect.

### Execution client configuration options

| Option                   | Default        | Description                                                                                          |
| ------------------------ | -------------- | ---------------------------------------------------------------------------------------------------- |
| `account_id`             | `COINBASE-001` | Nautilus account identifier.                                                                         |
| `api_key`                | `None`         | Falls back to `COINBASE_API_KEY` env var.                                                            |
| `api_secret`             | `None`         | Falls back to `COINBASE_API_SECRET` env var.                                                         |
| `base_url_rest`          | `None`         | Override for the REST base URL.                                                                      |
| `base_url_ws`            | `None`         | Override for the user data WebSocket URL.                                                            |
| `proxy_url`              | `None`         | Optional proxy URL for HTTP and WebSocket transports.                                                |
| `environment`            | `Live`         | `Live` or `Sandbox`.                                                                                 |
| `http_timeout_secs`      | `10`           | Timeout for each HTTP attempt (at least 1 second).                                                   |
| `max_retries`            | `3`            | Adapter retry limit for HTTP GET and DELETE requests. Set to `0` to disable these retries.           |
| `retry_delay_initial_ms` | `100`          | Initial retry delay (at least 1 ms).                                                                 |
| `retry_delay_max_ms`     | `5,000`        | HTTP retry cap and recovery polling interval (milliseconds). See the bounds below.                   |
| `account_type`           | `Cash`         | `Cash` for spot or `Margin` for CFM derivatives. See [Execution scope](#execution-scope).            |
| `default_margin_type`    | `None`         | Optional margin type sent on Margin orders. See [Position controls](#position-controls-derivatives). |
| `default_leverage`       | `None`         | Optional leverage sent on Margin orders. See [Position controls](#position-controls-derivatives).    |
| `retail_portfolio_id`    | `None`         | Legacy order field. Leave unset for CDP keys. See [Portfolios](#portfolios).                         |
| `transport_backend`      | `Sockudo`      | WebSocket transport backend.                                                                         |

`retry_delay_max_ms` must be at least `retry_delay_initial_ms` and at most 18,446,744,073,709 ms.
The execution client validates both delays at construction, including when `max_retries` is `0`.

Configurations are constructed from the adapter's public Python module:

```python
from nautilus_trader.adapters.coinbase import CoinbaseDataClientConfig
from nautilus_trader.adapters.coinbase import CoinbaseEnvironment
from nautilus_trader.adapters.coinbase import CoinbaseExecutionClientConfig
from nautilus_trader.model import AccountId

data_config = CoinbaseDataClientConfig(
    environment=CoinbaseEnvironment.LIVE,
)

exec_config = CoinbaseExecutionClientConfig(
    account_id=AccountId("COINBASE-001"),
    api_key="YOUR_COINBASE_API_KEY",
    api_secret="YOUR_COINBASE_API_SECRET",
    environment=CoinbaseEnvironment.LIVE,
)
```

The current Python examples show how to pair these configs with
`CoinbaseDataClientFactory` and `CoinbaseExecutionClientFactory` in `LiveNode.builder(...)`.

## Known limitations

### Venue-side

- OCO orders are not exposed as a distinct order type.
- Trailing stop, MARKET_IF_TOUCHED, LIMIT_IF_TOUCHED, and iceberg orders are
  not supported by Coinbase.
- Mark prices are not published on REST or WebSocket, so mark price
  subscriptions are rejected.
- Live candles use fixed five-minute buckets. See [Bars](#bars).
- Batch submit and batch modify are not available. Only batch cancel is.
- The [sandbox](#sandbox) returns static REST responses for a limited set of endpoints.
- The user-channel WebSocket reports cumulative per-order state without per-trade IDs. Live fill delivery
  therefore requires REST order and fill reads.

### Adapter-side

- **One product family per client.** The [execution scope](#execution-scope) limits submissions
  and reconciliation reports. Do not rely on it to restrict edits or [cancellations](#cancellation)
  to a product family.
- **Position reports are always empty for Cash accounts.** Coinbase spot has
  no positions. Derivatives (CFM) position reports come from `cfm/positions`
  and appear only on Margin clients.
- **External orders need a REST lookup.** The client reads prices, trigger type, post-only flag,
  and expiry for external limit or stop orders from `/orders/historical/{venue_order_id}`.
  It caches these values until a closed REST status is published.
  The lookup adds latency.
  The metadata supplies external order status reports; known orders use native lifecycle events.
  See [User WebSocket channel](#user-websocket-channel) for amendments and live recovery.
- **MARKET orders default to IOC.** A `MarketOrder` constructed with the Nautilus default `TimeInForce::Gtc`
  is mapped to `market_market_ioc` at the venue. Explicit `TimeInForce::Ioc` is honored. `TimeInForce::Fok`
  routes to `market_market_fok`, which Coinbase documents as perpetuals-only and rejects at runtime on spot
  with `UNSUPPORTED_ORDER_CONFIGURATION`. See [Time in force](#time-in-force) for supported values.
- **Historical funding rate requests are not implemented.** Funding rates
  are available only as live updates from the derivatives REST poll.

## Diagnostic binaries

Three binaries assist with connectivity checks, live verification, and
account hygiene:

- `coinbase-http-public` requests spot instruments, a product book, and
  recent trades without credentials. Use it to confirm connectivity before
  configuring an API key.
- `coinbase-http-private` lists portfolios, prints wallet balances, runs
  `/orders/preview` for `BTC-USD` and `BTC-USDC`, and surfaces per-product
  gating flags. Run it with `cargo run --bin coinbase-http-private --features examples --package nautilus-coinbase`
  when you need order previews.
- `coinbase-cancel-all-open` sends live cancellation requests. Use it between test runs only
  if you intend to cancel any resting orders the scan finds.

The two authenticated binaries read `COINBASE_API_KEY` and
`COINBASE_API_SECRET` from the environment.

:::warning[The cleanup binary can cancel unrelated orders and leave others open]

- **Scope.** `coinbase-cancel-all-open` scans the authenticated key's [order history](#order-querying)
  without an instrument or strategy filter. It loads spot instruments first but can look up other products.
- **Limit.** The binary selects at most 100 `OPEN` orders before skipping orders it cannot map or parse.
  It excludes `PENDING`, `QUEUED`, and `EDIT_QUEUED` orders.
- **Successful exit.** The binary logs individual cancellation failures and can still exit successfully.
  It does not confirm closure or close positions.
- **Failed exit.** If the scan fails, the binary sends no cancellations. If the batch request fails,
  Coinbase may already have received it. Check the outcome before retrying.

Before treating the account as flat, independently check Coinbase for remaining orders across
products and placement sources. Check recent fills, spot wallet balances, and open derivatives positions.
:::

## Contributing

:::info
For additional features or to contribute to the Coinbase adapter, please see
our [contributing guide](https://github.com/nautechsystems/nautilus_trader/blob/develop/CONTRIBUTING.md).
:::
