# Bybit

Founded in 2018, Bybit is one of the largest cryptocurrency exchanges in terms
of daily trading volume and open interest of crypto assets and crypto
derivative products.

NautilusTrader provides Bybit integration for live market data and execution. The adapter is
implemented in Rust and exposed to Python through the same public configurations, factories, and
data types.

## Examples

- [Python examples](https://github.com/nautechsystems/nautilus_trader/tree/develop/examples/live/bybit/)
- [Rust examples](https://github.com/nautechsystems/nautilus_trader/tree/develop/crates/adapters/bybit/examples/)

## Overview

This guide assumes a trader is setting up for both live market data feeds and trade execution.
The Bybit adapter includes multiple components, which can be used together or separately depending
on the use case.

- `BybitDataClientConfig` and `BybitExecutionClientConfig`: Live client configuration.
- `BybitDataClientFactory` and `BybitExecutionClientFactory`: Trading node client factories.
- `BybitDataClient`: A market data feed manager, built by the data client factory.
- `BybitExecutionClient`: An account management and trade execution gateway, built by the execution
  client factory.
- `BybitHttpClient`: Low-level HTTP API connectivity.
- `BybitWebSocketClient`: Low-level WebSocket API connectivity for Rust callers.
- `BybitLiquidation`: Custom data for public liquidations on linear and inverse contracts, see
  [Liquidations](#liquidations).
- `BybitMarginBorrowResult`, `BybitMarginRepayResult`, `BybitMarginStatusResult`: Custom data
  for manual spot margin operations, see [Manual margin operations](#manual-margin-operations).
- `BYBIT`, `BYBIT_CLIENT_ID`, `BYBIT_VENUE`: Public identifiers.
- `BybitMarginAction`: Names the manual margin `query_account` actions; params take its spelling
  as a string.
- `BybitEnvironment`, `BybitProductType`, `BybitMarginMode`, `BybitPositionIdx`,
  `BybitPositionMode`: Public enums used by the configurations and order params.

:::note
Most users configure a live trading node as shown below. They do not need to use the lower-level components
directly.
:::

## Bybit documentation

Read the [Bybit help center](https://www.bybit.com/en/help-center) with this NautilusTrader integration guide.

## Products

A product is an umbrella term for a group of related instrument types.

:::note
Product is also referred to as `category` in the Bybit v5 API.
:::

The following product types are supported on Bybit:

| Product Type                | Supported | Notes                                     |
| --------------------------- | --------- | ----------------------------------------- |
| Spot cryptocurrencies       | ✓         | Native spot markets with margin support.  |
| Linear perpetual contracts  | ✓         | USDT/USDC margined perpetual swaps.       |
| Linear futures contracts    | ✓         | Delivery-settled linear futures.          |
| Inverse perpetual contracts | ✓         | Coin-margined perpetual swaps.            |
| Inverse futures contracts   | ✓         | Coin-margined delivery futures.           |
| Option contracts            | ✓         | European options settled in USDT or USDC. |

## Symbology

To distinguish between different product types on Bybit, Nautilus uses specific product category suffixes for symbols:

- `-SPOT`: Spot cryptocurrencies
- `-LINEAR`: Perpetual and futures contracts
- `-INVERSE`: Inverse perpetual and inverse futures contracts
- `-OPTION`: Option contracts

These suffixes must be appended to the Bybit raw symbol string to identify the specific product type
for the instrument ID. For example:

- The Ether/Tether spot currency pair is identified with `-SPOT`, such as `ETHUSDT-SPOT`.
- The BTCUSDT perpetual futures contract is identified with `-LINEAR`, such as `BTCUSDT-LINEAR`.
- The BTCUSD inverse perpetual futures contract is identified with `-INVERSE`, such as `BTCUSD-INVERSE`.
- A BTC USDT-settled put option: `BTC-27MAR26-70000-P-USDT-OPTION`.
- A ETH USDC-settled call option: `ETH-28FEB25-2800-C-OPTION`.

Bybit's option symbols include the settlement currency for USDT-settled
contracts (e.g. `BTC-27MAR26-70000-P-USDT`) but omit it for USDC-settled
contracts (e.g. `ETH-28FEB25-2800-C`). The adapter appends `-OPTION` to
whatever symbol the API returns.

For public WebSocket subscriptions and unsubscriptions, the data client selects the product socket
from the suffix in the instrument's symbol. Routing works even when the cache lacks the instrument
definition. The client rejects subscriptions for unconfigured products locally.

## Instrument loading

The data and execution clients load all instruments for their configured `product_types` when they
connect. The default is `LINEAR`. Include each product type required by your subscriptions or
orders.

When Bybit provides a `tags` array for a linear or inverse instrument, the adapter exposes it
as `instrument.info["tags"]`. The metadata preserves tag values, their order, and empty arrays.
When the data client accepts a definition with changed tags, it publishes an instrument update.

## Market data requests

Recent trade requests return a sample of up to 60 trades for Spot and 1,000 for other products.
NautilusTrader applies any requested time bounds to that sample.
[Bybit recent trades](https://bybit-exchange.github.io/docs/v5/market/recent-trade)

Historical bar requests require the `LAST` price type. The adapter rejects unsupported price types
before sending a request to Bybit. The [Bybit trade kline endpoint](https://bybit-exchange.github.io/docs/v5/market/kline)
returns aggregated candles over a time range for Spot, Linear, and Inverse.

The data client and the HTTP client return completed bars in chronological order and keep the
most recent matches when you set a `limit`.

- The **data client** selects bars by close time (`ts_init`), including bars that close exactly
  at `start` or `end`.
- **Direct HTTP requests** through `BybitHttpClient.request_bars` send `start` and `end` to Bybit
  as millisecond bounds on candle open times. A bar can therefore close after `end`.
- **Historical timestamps** use the close time for `ts_init`. A historical monthly bar closes at
  midnight UTC on the first day of the next month. To use the open time for `ts_event` only,
  set `bars_timestamp_on_close=False` on the data client or pass `timestamp_on_close=False`
  to the HTTP method.

The data client completes an accepted request with its original ID. Failed instrument list,
trade, bar, and funding rate requests can include validated rows in the failure response.

## Reconciliation

`BybitExecutionClientConfig.load_ids` limits reconciliation to the listed instrument IDs.
It does not limit instrument loading or order submission. Instrument loading still follows
`product_types`. `None` or an empty list includes every configured product type. IDs must use the
`BYBIT` venue, an uppercase symbol, and a configured product-type suffix.

Uncached instruments follow the
[instrument availability](../concepts/execution/reconciliation.md#instrument-availability) rules.
Bybit uses the execution client's `load_ids` for this scope.

- A closed order or fill with an uncached in-scope instrument fails direct report requests.
- Bybit's ordinary history omits `Cancelled`, `Rejected`, and `Deactivated`. The adapter requests
  those statuses separately on Mainnet and Testnet. See the [Demo limitations](#demo-trading).
  The ordinary pass retrieves filled and partially filled orders and covers seven days by default.
  The three terminal statuses have 24-hour retention and share a 10,000-order cap per query.
  See [Bybit order history](https://bybit-exchange.github.io/docs/v5/order/order-list).
- With `reconciliation_lookback_mins`, mass status records one cutoff at millisecond precision
  for order and fill history, marks missing historical fill instruments or unlinked fills incomplete,
  and keeps open orders of any age. With a lookback longer than seven days, the fill query returns only
  the first seven days after the cutoff, so recent fills can be absent.
- Mass status preserves successful order reports and marks history incomplete when an order-history
  pass fails, a terminal-status query reaches its cap, or the cutoff is at least 24 hours old when
  collection finishes. A missing historical order instrument also marks history incomplete.
- Periodic order checks keep valid reports when history is incomplete and use targeted queries for
  missing orders. If a targeted query finds no match, it leaves the order unresolved when history
  is incomplete or the cached submission time is unknown or at least 24 hours old.
- Without `reconciliation_lookback_mins`, incomplete order history sets the cutoff to the earliest
  closed order or fill in the reports. Fills for instruments without a position report, such as
  spot pairs, then update order state but not positions.
- With a non-empty `load_ids`, bulk option fill queries request each base coin in the scope.
  Unscoped queries use Bybit's [BTC default](https://bybit-exchange.github.io/docs/v5/order/execution),
  so bounded mass status marks the entire report incomplete when `OPTION` is configured.
- An active order parse error or a commission construction error fails the request.
  A parse error for an identifiable historical order marks mass status incomplete.

See [Reconciliation reports](#reconciliation-reports) for report collection and order status mapping.

## Environments

Bybit provides three trading environments. Configure the appropriate
environment with the `environment` enum on your client configuration.

| Environment | Config                     | Description                                                      |
| ----------- | -------------------------- | ---------------------------------------------------------------- |
| **Mainnet** | `BybitEnvironment.MAINNET` | Production trading with real funds.                              |
| **Demo**    | `BybitEnvironment.DEMO`    | Practice trading with simulated funds on mainnet infrastructure. |
| **Testnet** | `BybitEnvironment.TESTNET` | Separate test network for development and integration testing.   |

### Mainnet (Production)

The default environment for live trading with real funds.

```python
from nautilus_trader.adapters.bybit import BybitEnvironment
from nautilus_trader.adapters.bybit import BybitExecutionClientConfig

config = BybitExecutionClientConfig(
    api_key="YOUR_API_KEY",
    api_secret="YOUR_API_SECRET",
    environment=BybitEnvironment.MAINNET,
)
```

Environment variables: `BYBIT_API_KEY`, `BYBIT_API_SECRET`

### Demo trading

Demo trading uses Bybit's mainnet infrastructure with simulated funds.
Create demo API keys from the
[Bybit demo trading page](https://www.bybit.com/en/demo-trading).

```python
from nautilus_trader.adapters.bybit import BybitEnvironment
from nautilus_trader.adapters.bybit import BybitExecutionClientConfig

config = BybitExecutionClientConfig(
    api_key="YOUR_DEMO_API_KEY",
    api_secret="YOUR_DEMO_API_SECRET",
    environment=BybitEnvironment.DEMO,
)
```

Environment variables: `BYBIT_DEMO_API_KEY`, `BYBIT_DEMO_API_SECRET`

:::warning
**Demo environment limitations**:

- Bybit Demo supports order entry over REST only. NautilusTrader ignores `base_url_ws_trade` in
  Demo and sends order operations over REST, including order lists, batch modifies, and batch
  cancels as individual requests. See [Demo Trading Service](https://bybit-exchange.github.io/docs/v5/demo#domain).
- The `execution.fast` private channel is **not supported**. Setting `use_ws_execution_fast=True` in demo mode is rejected; use the standard execution stream.
- Native TP/SL and option params (`order_iv`, `mmp`) on new orders work in demo via the HTTP create-order endpoint.
- The custom TP/SL trigger prices `tp_trigger_price` and `sl_trigger_price` are not supported in demo (orders
  setting them are denied). The create-order endpoint cannot carry them.
- Demo private streams use `wss://stream-demo.bybit.com`, but public market data uses Bybit's mainnet public stream `wss://stream.bybit.com`.
- Terminal order history for `Cancelled`, `Rejected`, and `Deactivated` is unavailable in demo mode.
  Mass status retains available open-order and ordinary-history reports and marks order history incomplete.
  The [recent closed-order cache](https://bybit-exchange.github.io/docs/v5/order/open-order) has limited
  coverage and clears when Bybit restarts. Targeted lookups return matching reports when available.
  A miss returns an incomplete-history error and leaves the order unresolved.

:::

### Testnet

A separate test network for development and integration testing.

```python
from nautilus_trader.adapters.bybit import BybitEnvironment
from nautilus_trader.adapters.bybit import BybitExecutionClientConfig

config = BybitExecutionClientConfig(
    api_key="YOUR_TESTNET_API_KEY",
    api_secret="YOUR_TESTNET_API_SECRET",
    environment=BybitEnvironment.TESTNET,
)
```

Environment variables: `BYBIT_TESTNET_API_KEY`, `BYBIT_TESTNET_API_SECRET`

:::note
Testnet supports all trading features including the WebSocket Trade API.
It uses completely separate infrastructure from mainnet, so market data
and liquidity differ significantly from production.
:::

When `environment=BybitEnvironment.TESTNET`, the adapter resolves Bybit's
documented testnet endpoints automatically:

- REST API: `https://api-testnet.bybit.com`
- Public WebSocket: `wss://stream-testnet.bybit.com/v5/public/{spot|linear|inverse|option}`
- Private WebSocket: `wss://stream-testnet.bybit.com/v5/private`
- Trade WebSocket: `wss://stream-testnet.bybit.com/v5/trade`

### Testnet setup

To set up a Bybit testnet account and credentials:

1. Open [testnet.bybit.com](https://testnet.bybit.com) in a desktop browser.
2. Create a separate testnet account or sign in to your existing testnet account.
3. Request test coins from **Assets -> Assets Overview -> Request Test Coins**
   so the account has balances for testing.
4. Open **API Management** at
   [testnet.bybit.com/app/user/api-management](https://testnet.bybit.com/app/user/api-management).
5. Click **Create New Key**.
6. Select the required permissions for your use case.
7. Complete the 2FA prompt and copy the API key and secret.
8. Export the credentials in your shell:

   ```bash
   export BYBIT_TESTNET_API_KEY="YOUR_TESTNET_API_KEY"
   export BYBIT_TESTNET_API_SECRET="YOUR_TESTNET_API_SECRET"
   ```

Bybit's current testnet guidance also notes:

- API keys are created on the website, not in the mobile app.
- New users may be unable to create API keys for the first 48 hours after
  registration.
- Testnet is separate from mainnet. Do not deposit real funds into a testnet
  account.
- Bybit currently documents testnet account setup through a desktop browser.

### Endpoint overrides

The adapter checks overrides in use before connecting. On recognized Bybit hosts, each
endpoint must match the selected environment, transport, and WebSocket route (public,
private, or trade). Use the exact WebSocket path for the route. Set `base_url_http` to the
REST origin without an endpoint path, query, or fragment. The data client ignores
`base_url_ws_private`. Demo execution ignores `base_url_ws_trade`.

- For an official `base_url_ws_public` override, configure one product and use its public
  route. An empty `product_types` list selects Linear. Demo uses `stream.bybit.com` for
  its official public stream and keeps [Demo endpoints](#demo-trading) for REST and
  private WebSockets.
- With no public override, the adapter uses the default WebSocket URL for each product.
- The adapter uses the same public override URL for every configured product on a custom gateway.
  The gateway must serve each product. The adapter passes custom URLs through without inferring
  their environment or products.

### Japan API endpoints

Set `base_url_http` to the Japan REST origin for the selected `BybitEnvironment`. Use credentials
issued for the same registration site and environment as the configured endpoints.
See [Bybit REST integration guidance](https://bybit-exchange.github.io/docs/v5/guide#authentication).

Bybit lists `stream.manepa.jp` as the regional mainnet WebSocket hostname for Japan. The examples
pair that hostname with the published V5 paths, including `/v5/trade` for order entry. See the
[WebSocket endpoints](https://bybit-exchange.github.io/docs/v5/ws/connect#websocket-endpoints).

Public REST validation covers unsigned linear `BTCUSDT` instrument lookups on both Japan hosts.
Japan WebSocket connectivity and authenticated REST access remain unverified. Before enabling a
client that uses the regional WebSocket hostname, verify that the hostname resolves and the
required endpoints are reachable from your deployment.

Run the public-data example with `BYBIT_API_KEY` and `BYBIT_API_SECRET` unset.

```python
from nautilus_trader.adapters.bybit import BybitDataClientConfig
from nautilus_trader.adapters.bybit import BybitEnvironment
from nautilus_trader.adapters.bybit import BybitExecutionClientConfig
from nautilus_trader.adapters.bybit import BybitProductType

data_config = BybitDataClientConfig(
    product_types=[BybitProductType.LINEAR],
    environment=BybitEnvironment.MAINNET,
    base_url_http="https://api.manepa.jp",
    base_url_ws_public="wss://stream.manepa.jp/v5/public/linear",
)

exec_config = BybitExecutionClientConfig(
    product_types=[BybitProductType.LINEAR],
    environment=BybitEnvironment.MAINNET,
    api_key="YOUR_JAPAN_MAINNET_API_KEY",
    api_secret="YOUR_JAPAN_MAINNET_API_SECRET",
    base_url_http="https://api.manepa.jp",
    base_url_ws_private="wss://stream.manepa.jp/v5/private",
    base_url_ws_trade="wss://stream.manepa.jp/v5/trade",
)
```

For Japan testnet REST, use `BybitEnvironment.TESTNET` with
`base_url_http="https://api-testnet.manepa.jp"`. Bybit's regional WebSocket hostname list covers
mainnet only. With a REST override alone, the adapter uses the [global testnet WebSocket URLs](#testnet)
on `stream-testnet.bybit.com`. Confirm the WebSocket endpoints for your account before connecting
with Japan testnet credentials.

### Flatten command environment

The `bybit-flatten` binary in `nautilus-bybit` closes open Linear and Inverse positions with
reduce-only market orders. It attempts to cancel working orders on those symbols first.

Set `BYBIT_DEMO=true` for Demo or `BYBIT_TESTNET=true` for Testnet. The command selects Mainnet
when each selector is unset or `false`. It rejects invalid values or two `true` selectors before
connecting to Bybit. It also stops if it finds an `.env` file that it cannot load.

## API key compliance permissions

The Rust HTTP client preserves `permissions.Compliance` in API key information responses and
master key update requests and responses. An omitted response category stays absent. An empty
list indicates no grant. See [Bybit API key information](https://bybit-exchange.github.io/docs/v5/user/apikey-info).

Bybit grants `ComplianceAppeal` only to Bybit Global master accounts with read-write keys
(`readOnly=0`). Subaccounts, other Bybit sites, OAuth keys, and TaxAPI keys are ineligible.
The update applies to the calling key and requires Account Transfer, Subaccount Transfer, or
Withdrawal permission.
See [Bybit master key update](https://bybit-exchange.github.io/docs/v5/user/modify-master-apikey).

- To leave permissions unchanged, omit the `permissions` object.
- To retain the grant while changing other permission categories, include the current `Compliance`
  list. An unset `compliance` field is omitted from the request.
- To grant the permission, send `"Compliance": ["ComplianceAppeal"]` in `permissions`.
- To revoke the grant, send `"Compliance": []` in `permissions`. Revoke it before switching the
  key to read-only.

## Quotes and order books

For SPOT, LINEAR, and INVERSE products, quote subscriptions use Bybit's depth-1 order book
snapshots. This feed provides best bid/ask prices and sizes at a documented 10 ms push frequency.
OPTION quotes use the ticker feed. See the [Bybit order book specification](https://bybit-exchange.github.io/docs/v5/websocket/public/orderbook).

Book delta subscriptions for SPOT, LINEAR, and INVERSE support depths 1, 50, 200, and 1000 and default
to 50. OPTION subscriptions support depths 25 and 100 and default to 25.

Quotes and depth-1 book subscriptions share one WebSocket topic. Unsubscribing from one leaves the topic
active while the other is still subscribed. A deeper book subscription uses its own topic alongside the
depth-1 quote feed, so adding book deltas does not change the quote source. Book deltas only come from the
requested depth. Subscribe to one book depth per instrument. Unsubscribe from the existing book before
selecting another depth.

## Order book recovery

### Sequence validation

Each delta must carry the update ID `u` that follows the book's last accepted frame. Any other delta
suppresses book output and requests recovery. So does a delta that reaches a book before its first snapshot.
For example, an update sent before a quick resubscribe can reach the new subscription. A request starts
recovery only when neither a running recovery nor a snapshot deadline already owns the book.

Every snapshot replaces the book, as the
[Bybit order book contract](https://bybit-exchange.github.io/docs/v5/websocket/public/orderbook) requires. The
venue sends one after each subscribe and after a service restart, which can reset `u` to 1, and pushes only
snapshots at depth 1. A replacement snapshot can carry an update ID below the book's last delta, since the
venue serves it from an earlier state. Deltas then continue from it. A snapshot that arrives while the book's
subscription or replacement write is still in flight is discarded.

### Snapshot deadlines

Initial and recovery subscriptions wait up to `book_snapshot_timeout_secs` (default **10 seconds**)
for a snapshot after the subscription write completes. Books on a reconnected socket wait the same
time from the reconnect. A missing snapshot starts or retries recovery.

Set `book_snapshot_timeout_secs` to `0` to disable snapshot deadlines. A gap still starts recovery,
but a recovery attempt whose snapshot never arrives then waits until the 180-second retry budget
ends.

A depth-1 book shares its topic with quotes. When quotes already hold the topic, subscribing the book
sends nothing, and the next depth-1 snapshot synchronizes it.

### Retry limits and reconnects

Recovery unsubscribes and resubscribes the book's topic on the same connection, and the venue answers with a
fresh snapshot. Each recovery episode makes **up to eight attempts within 180 seconds**, with exponential
backoff and jitter. It then retries until it accepts a snapshot. The retry interval doubles from one minute to
fifteen minutes. Recovery never ends in a failed state. Unsubscribe and shutdown cancel it.

Recovering a depth-1 book also pauses quotes on the shared topic until the replacement snapshot
arrives. A venue rejection of a replacement subscription is logged, and the attempt retries once
its snapshot deadline passes.

For OPTION books, the adapter sends the replacement subscription after Bybit confirms removal. A
rejection ends the attempt. If the removal request goes unacknowledged for 10 seconds, the adapter
requests a reconnect.

A reconnect resynchronizes every book on the reconnected product type's socket from the snapshot of its
replayed subscription. It keeps a running recovery with its remaining budget. A recovery waiting between
attempts after its budget retries at once on the new connection.

If the client cannot queue the initial subscription, it logs an error and releases the book instead of
recovering it. For example, the subscription can exceed the option connection's topic limit. A queued initial
subscription whose write fails starts recovery at once.

See [Order book recovery ownership](../developer_guide/adapters.md#order-book-recovery-ownership)
for the shared recovery machinery and adapter responsibilities.

### Live recovery validation

The `bybit-book-stress` harness is a development tool for changes to book synchronization and recovery. It
connects to Bybit mainnet public market data and submits no orders. It checks six linear books at the default
depth of 50 against:

- The book stream contract, including rising sequences within each snapshot episode.
- A reference book of the best 50 levels, rebuilt from the frames the proxy relays.

A separate public connection, outside the proxy, compares that reference book at the same cross sequence
(`seq`). A session fails unless every book has at least one such comparison.

From the repository root, run:

```bash
CARGO_BUILD_JOBS=16 bash scripts/strip-adapter-env.bash \
  cargo test -p nautilus-bybit --features examples --test bybit-book-stress -- --timeout 10 --rounds 21
```

`--scenario` selects the run:

- `churn` (default): checks recovery without reconnects, then rotates update ID gaps, dropped and
  delayed snapshots, reconnects cut before their snapshots, unsubscribe during recovery, a restart
  during recovery, and a 40-second traffic freeze.
- `initial`: drops each book's first snapshot, once per round in a fresh session.
- `turnover`: unsubscribes and resubscribes books during recovery.
- `boundaries`: probes replacement cuts, retry exhaustion into the retry ceiling, and shutdown
  during a reconnect. With a nonzero timeout, it also rejects a replacement and a replayed
  subscription.

`--timeout` sets the snapshot timeout in seconds, where `0` disables snapshot deadlines. `--rounds` sets the
number of rounds (21 by default) for `churn`, `initial`, and `turnover`. `boundaries` runs its sequence once.

The harness requires the mainnet linear WebSocket stream and the public `instruments-info` REST API.
See [Stress harnesses](../developer_guide/spec_data_testing.md#stress-harnesses) for the shared
flags and output format.

## Orders capability

Bybit offers a flexible combination of trigger types, enabling a broader range of Nautilus orders.
All the order types listed below can be used as *either* entries or exits.

### Order types

| Order Type             | Spot | Linear | Inverse | Option | Notes                                  |
| ---------------------- | ---- | ------ | ------- | ------ | -------------------------------------- |
| `MARKET`               | ✓    | ✓      | ✓       | ✓      | Quote quantity: Spot only.             |
| `LIMIT`                | ✓    | ✓      | ✓       | ✓      |                                        |
| `STOP_MARKET`          | ✓    | ✓      | ✓       | -      | *Not supported for Options*.           |
| `STOP_LIMIT`           | ✓    | ✓      | ✓       | -      | *Not supported for Options*.           |
| `MARKET_IF_TOUCHED`    | ✓    | ✓      | ✓       | -      | *Not supported for Options*.           |
| `LIMIT_IF_TOUCHED`     | ✓    | ✓      | ✓       | -      | *Not supported for Options*.           |
| `TRAILING_STOP_MARKET` | -    | -      | -       | -      | See [Trailing stops](#trailing-stops). |

At submission, the adapter denies an unsupported order type locally with an `UNSUPPORTED_ORDER_TYPE` reason.
It does not send the order to the venue.

The adapter sets `orderFilter=StopOrder` for Spot stop and if-touched orders in both
[single](https://bybit-exchange.github.io/docs/v5/order/create-order) and
[batch](https://bybit-exchange.github.io/docs/v5/order/batch-place) requests.
While these orders wait for the trigger, you can amend the trigger price or cancel the orders
individually or in a batch.

### Execution instructions

| Instruction   | Spot | Linear | Inverse | Option | Notes                                                             |
| ------------- | ---- | ------ | ------- | ------ | ----------------------------------------------------------------- |
| `post_only`   | ✓    | ✓      | ✓       | ✓      | Limit order types only; sent as Bybit's `PostOnly` time in force. |
| `reduce_only` | -    | ✓      | ✓       | ✓      | *Not supported for Spot*.                                         |

### Time in force

| Time in force | Spot | Linear | Inverse | Option | Notes                            |
| ------------- | ---- | ------ | ------- | ------ | -------------------------------- |
| `GTC`         | ✓    | ✓      | ✓       | ✓      | Good Till Canceled.              |
| `GTD`         | -    | -      | -       | -      | No native expiry; sent as `GTC`. |
| `FOK`         | ✓    | ✓      | ✓       | ✓      | Fill or Kill.                    |
| `IOC`         | ✓    | ✓      | ✓       | ✓      | Immediate or Cancel.             |

Other time in force values (`DAY`, `AT_THE_OPEN`, and `AT_THE_CLOSE`) produce `OrderDenied` with an
`UNSUPPORTED_TIME_IN_FORCE` reason before HTTP or WebSocket submission. This also applies to market and
post-only orders. An unsupported TIF in an order list denies every leg before submission.

### Advanced order features

| Feature            | Spot | Linear | Inverse | Option | Notes                                        |
| ------------------ | ---- | ------ | ------- | ------ | -------------------------------------------- |
| Order Modification | ✓    | ✓      | ✓       | ✓      | Price and quantity modification.             |
| Bracket/OCO Orders | -    | -      | -       | -      | See [Contingent orders](#contingent-orders). |
| Iceberg Orders     | -    | -      | -       | -      | Not implemented.                             |

Conditional orders also support trigger-price amendments.

### Batch operations

| Operation    | Spot | Linear | Inverse | Option | Notes                                     |
| ------------ | ---- | ------ | ------- | ------ | ----------------------------------------- |
| Batch Submit | ✓    | ✓      | ✓       | ✓      | Submit multiple orders in single request. |
| Batch Modify | ✓    | ✓      | ✓       | ✓      | Modify multiple orders in single request. |
| Batch Cancel | ✓    | ✓      | ✓       | ✓      | Cancel multiple orders in single request. |

Batch submit, batch modify, and batch cancel use the trade WebSocket on mainnet and testnet. In demo
mode the adapter falls back to individual HTTP requests, because the demo environment has no trade WebSocket.

The adapter sends up to 10 orders per batch for Spot, Linear, and Inverse. Each order consumes one
unit of UID quota. This is the Spot batch maximum and fits the default Linear and Inverse quotas.
Bybit's [batch rate-limit rules](https://bybit-exchange.github.io/docs/v5/rate-limit#instructions-for-batch-endpoints)
describe quota consumption. Its [REST batch-place reference](https://bybit-exchange.github.io/docs/v5/order/batch-place)
lists a payload maximum of 20 for Linear and Inverse.

Option batches consume one unit of UID quota per request. The trade WebSocket and REST each allow
up to five Option orders per batch, per the [Bybit changelog](https://bybit-exchange.github.io/docs/changelog/v5#2026-08-25).

The adapter's HTTP batch-cancel method accepts up to 10 Spot orders or 20 Linear, Inverse, or Option
orders per call. It splits them into requests within the batch limits above.

### Cancel-all orders

For venue-wide cancel-all (`strategy_only=False`) without an `order_side` filter, the adapter updates
cached orders only after the venue confirms cancellation. Fills use the execution stream and
reconciliation.

- **Spot requests** cover waiting stops first and active orders second.
  A stop can trigger or fill between requests. If the first request fails, the adapter still attempts
  the second while time remains.
- The **`http_timeout_secs` deadline** applies to all cancel requests, history reads, and individual checks.
  The first Spot request can use up to half the remaining time.
- **Confirmation checks** run after successful requests and even after a Spot request fails.
  The adapter reads the first page of filtered terminal history on Mainnet and Testnet, then the
  first page of ordinary history in every environment. It applies confirmations as each page arrives,
  then checks unresolved orders individually, including after a history read fails.
- **Unconfirmed orders** stay open locally until a later update or reconciliation confirms closure.
  If an individual check fails, the adapter continues checking the other orders. It waits
  `retry_delay_initial_ms` between polling rounds.

Direct HTTP cancel-all returns an order history snapshot after Bybit accepts the cancel requests.
The call returns an error if either Spot request fails, even if the other succeeds. A history error
can also occur after Bybit accepts the requests. The snapshot may omit recent cancellations.
Use order updates or query the order to confirm its status.

With an `order_side` filter, the adapter uses batch cancel for matching orders.
See [Cancel-all routing](../concepts/execution/index.md#cancel-all-routing) for command routing.

### Reconciliation reports

With `LiveNode`, a runtime worker collects order reports for open-order and targeted order checks,
position reports for position checks, and fill reports when targeted order or position checks need
them. The node accepts an order collection before finalization updates order identities on the core
thread. If an order collection expires or is canceled, Bybit retains the existing identities
needed for pending cancel and amend rejections. Startup mass status and direct asynchronous order
report methods collect and finalize in one call.

Bulk Spot order reports deduplicate waiting stops by venue order ID and include the trigger price
and `ACCEPTED` status.

For Spot rows with `stopOrderType` set to `Stop`, reports distinguish stops from if-touched
orders using venue direction, verified local identity, or the placement price.

- **Venue direction.** A nonzero `triggerDirection` from Bybit takes precedence.
- **Verified local identity.** When direction is zero, reconciliation reports keep the locally submitted
  order's type if both order IDs, account, instrument, side, and market or limit kind match.
  `QueryOrder` commands and Demo single-order cancel confirmations also require a current venue
  binding in the adapter. The trigger must be positive and representable at the instrument's
  price precision. This also covers amendments across the last market price at placement.
- **Placement price.** When no verified local identity applies, the adapter compares the trigger
  with the last market price at placement and uses the order side. Both prices must be positive
  and distinct. Spot REST reports use `basePrice` when `lastPriceOnCreated` is empty.
- **Amended terms.** A verified order keeps its type even if the last amendment has yet to reach the
  local cache. For working reports, a dated venue snapshot can establish that reported prices
  are stale. After tracking clears, finalization can use the dated snapshot recorded before
  collection. The adapter omits the stale prices and keeps the confirmed quantity when that
  quantity agrees with the reported status and fills. On restart, a report supplies a venue
  timestamp for cached amended terms only if they match. A cached reconciliation update can
  supply the venue timestamp for the terms it confirmed.
- **Validation failures.** Conflicting identity can invalidate a report when direction is zero.
  An invalid active row fails bulk reconciliation and
  mass status. If a historical row fails finalization, the adapter uses an independently valid
  duplicate for the same order when available. Bulk reconciliation skips other invalid historical
  rows and mass status marks the history incomplete. An exact lookup surfaces a historical row's
  error if no valid row matches.

HTTP order reports keep a venue `rejectReason` on `cancel_reason`, except `EC_NoError`. When a
rejected order has an empty `rejectReason`, the reason is `venue omitted rejectReason` rather than
`UNKNOWN`. Bybit reports a post-only order that would take liquidity as `Cancelled` with
`EC_PostOnlyWillTakeLiquidity`; reconciliation emits `OrderRejected` with `due_post_only=true`.

Bybit can return an empty `price` for closed IV-priced option orders. See
[External order creation](../concepts/execution/reconciliation.md#external-order-creation) for how
reconciliation handles the unknown price.

### Position management

| Feature          | Spot | Linear | Inverse | Option | Notes                                                       |
| ---------------- | ---- | ------ | ------- | ------ | ----------------------------------------------------------- |
| Query positions  | -    | ✓      | ✓       | ✓      | Real-time position updates.                                 |
| Position mode    | -    | ✓      | ✓       | -      | One-Way only for Options.                                   |
| Leverage control | -    | ✓      | ✓       | -      | Not applicable for Options.                                 |
| Margin mode      | -    | ✓      | ✓       | ✓      | `ISOLATED_MARGIN`, `REGULAR_MARGIN`, or `PORTFOLIO_MARGIN`. |

At startup, the execution client requests any configured `margin_mode`, then reads and logs the
effective mode from `/v5/account/info`. Leave `margin_mode` unset to keep the account's current mode.
Startup fails if the switch request fails, even when the account already uses the configured mode.
It also fails if the client cannot read the mode or the effective mode differs from the configured
mode. For a rejected switch, the client logs Bybit's error code and any reason codes and messages
Bybit returns.

Bybit Demo supports portfolio margin with simulated funds. To switch a Unified Trading Account to
`PORTFOLIO_MARGIN`, use one-way position mode and clear any hedge-mode orders or positions. Bybit
requires an account initial margin rate of at most 100% after the switch. Inverse contracts require
their settlement asset to be enabled as collateral. See
[Bybit's margin mode requirements](https://www.bybit.com/en/help-center/article/Differences-Between-the-Margin-Modes-Under-the-Unified-Trading-Account).

The Rust execution config exposes the `futures_leverages` and `position_mode` maps. The Python
constructor leaves both unset. Use Nautilus symbols such as `BTCUSDT-LINEAR` as keys. At startup,
the adapter attempts these settings for Linear and Inverse entries. It uses the same leverage for
both sides and logs rejected leverage and position mode requests without failing startup.

In `PORTFOLIO_MARGIN`, the client logs a warning and skips configured `futures_leverages`.
Bybit's [REST position endpoint](https://bybit-exchange.github.io/docs/v5/position)
returns empty strings for position-level leverage, initial and maintenance margin, and liquidation price.
Monitor the account maintenance margin rate for liquidation risk.

#### Portfolio margin account state

In portfolio margin mode, Bybit reports margin only at account level. The adapter detects the mode when every
coin in the wallet data has an empty `totalPositionMM`, whether or not `margin_mode` is set.

- **Margins**: One account-wide USD `MarginBalance` carries `totalInitialMargin` and `totalMaintenanceMargin`
  without rounding to cents. The adapter omits it when both values are zero.
- **Balances**: `AccountBalance.locked` comes from Bybit's per-coin `locked` field, the amount reserved for
  Spot open orders.
- **Metadata**: `AccountState.info` carries the USD available balance (`total_available_balance`) and the
  account initial and maintenance margin rates (`account_im_rate`, `account_mm_rate`) as decimal strings.
- **Freshness**: Unrealized PnL changes alone do not trigger a Bybit wallet update, so margin can lag price
  moves. Send `query_account` without an `action` to emit a fresh `AccountState` from REST.

In other margin modes, the adapter reports margin per coin, in that coin's currency.

Configure [spot hedging](https://bybit-exchange.github.io/docs/v5/account/set-spot-hedge) on the Bybit account
in `PORTFOLIO_MARGIN` mode. When enabled, Bybit includes eligible spot holdings in its portfolio risk
calculation. The adapter reports the resulting account-wide margin totals.

Use Bybit's [account info endpoint](https://bybit-exchange.github.io/docs/v5/account/account-info) to check
`spotHedgingStatus` and its [wallet balance endpoint](https://bybit-exchange.github.io/docs/v5/account/wallet-balance)
to check `spotHedgingQty` for each coin.

#### Hedge mode (BothSides)

Enable hedge mode for the instrument at Bybit before passing `position_idx` through order `params`.
Use `1` for the long side or `2` for the short side. In one-way mode, use `0` or omit the parameter
when no Rust `position_mode` entry supplies a different default. See Bybit's contract and account
requirements in [Switch Position Mode](https://bybit-exchange.github.io/docs/v5/position/position-mode)
and the order parameters in [Place Order](https://bybit-exchange.github.io/docs/v5/order/create-order#request-parameters).

Without an explicit `position_idx`, the adapter derives it from the Rust `position_mode` entry when
present, even if the switch request failed. Confirm the venue's position mode before relying on
the derived index.

Orders and reports with `positionIdx=0` (one-way / Merged Single mode) carry no venue position ID. For
hedge-mode indexes `1` and `2`, the adapter maps reports to venue position IDs ending in `-LONG` and `-SHORT`.
If Bybit execution messages omit `positionIdx`, fills carry the same ID.

In hedge mode, `positionIdx` identifies the affected position, not the trade direction. Thus, a reduce-only
sell resolves to the long index. A reduce-only buy resolves to the short index.

To override, pass `position_idx` via `params`:

```python
params = {"position_idx": 1}  # 0 one-way, 1 long, 2 short
```

### Risk events

| Feature              | Spot | Linear | Inverse | Option | Notes                                                 |
| -------------------- | ---- | ------ | ------- | ------ | ----------------------------------------------------- |
| Liquidation handling | -    | ✓      | ✓       | ✓      | Takeover fills flagged as exchange-generated.         |
| ADL handling         | -    | ✓      | ✓       | ✓      | Auto-deleveraging fills flagged and logged.           |
| ADL rank warnings    | -    | ✓      | ✓       | ✓      | Position reports logged when `adlRankIndicator >= 4`. |

Bybit emits venue-initiated fills with `execType` set to:

- `AdlTrade`: Auto-deleveraging execution. An opposing profitable position was
  selected to close the undercollateralised counterparty after the insurance
  fund could not cover the loss.
- `BustTrade`: Liquidation takeover. The liquidation engine seized the
  position after margin was exhausted.
- `Delivery`: USDC futures delivery.
- `Settle`: Inverse futures settlement.
- `ForwardSplitSettle`: Forward stock split fractional share settlement.
- `ReverseSplitSettle`: Reverse stock split fractional share settlement.
- `Dividend`: Dividend distribution.

The venue previously issued `CorporateAction` for stock splits and reverse splits. The adapter
still accepts it in execution history recorded before its replacement by the settle and dividend
types above.

The adapter flags each as exchange-generated and logs a warning containing the execution ID, symbol, side,
quantity, and price. Fills flow through the normal `FillReport` path. Because these orders carry an empty
`orderLinkId`, the execution engine treats them as external. It assigns them through the instrument's active
external order claim, configured initially with `external_order_instrument_ids`. Without a claim, it assigns
them to the `EXTERNAL` strategy.

Execution types the adapter does not recognize are handled as `UNKNOWN` rather than rejected, so
future venue additions still flow through the fill path instead of being dropped.

Funding settlements use `execType=Funding`, but they are balance adjustments rather than fills. The adapter
ignores them in historical fill reports and standard private `execution` messages. Thus, it emits neither a
`FillReport` nor an `OrderFilled` event. It does not change local position quantity. During reconciliation,
funding records do not count toward the requested fill-report limit.

Bybit also publishes an ADL ranking on position updates via the
`adlRankIndicator` field. The range is 0 (flat / no position) to 5 (next to
deleverage). The adapter logs a warning whenever an open position carries a
rank of 4 or higher so you can react before the venue force-closes.

Upstream references:

- [V5 `execType` values](https://bybit-exchange.github.io/docs/v5/enum#exectype)
- [V5 `createType` values](https://bybit-exchange.github.io/docs/v5/enum#createtype)
- [Liquidation mechanism](https://www.bybit.com/en/help-center/article/Liquidation-Process-Derivatives-Trading)
- [Auto-Deleveraging mechanism](https://www.bybit.com/en/help-center/article/Auto-Deleveraging-ADL-Derivatives-Trading)

### Order querying

| Feature              | Spot | Linear | Inverse | Option | Notes                          |
| -------------------- | ---- | ------ | ------- | ------ | ------------------------------ |
| Query open orders    | ✓    | ✓      | ✓       | ✓      | List all active orders.        |
| Query order history  | ✓    | ✓      | ✓       | ✓      | Historical order data.         |
| Order status updates | ✓    | ✓      | ✓       | ✓      | Real-time order state changes. |
| Trade history        | ✓    | ✓      | ✓       | ✓      | Execution and fill reports.    |

### Contingent orders

| Feature            | Spot | Linear | Inverse | Option | Notes                                              |
| ------------------ | ---- | ------ | ------- | ------ | -------------------------------------------------- |
| Order lists        | ✓    | ✓      | ✓       | ✓      | WebSocket batch; individual HTTP requests in demo. |
| OCO orders         | -    | -      | -       | -      | *No native linkage*; manage sibling orders.        |
| Bracket orders     | -    | -      | -       | -      | *No native entry-fill sequencing*.                 |
| Conditional orders | ✓    | ✓      | ✓       | -      | Stop and limit-if-touched orders.                  |

An order list is validated locally as a unit before any leg is sent. When one leg fails validation, that leg is denied
with its specific reason. The remaining legs are denied with `ORDER_LIST_DENIED`. Thus, a partially submitted
list cannot result from a local validation failure. Venue submission is not atomic: Bybit can accept some legs
and reject others.

#### Bracket submission limits

For non-emulated bracket order lists sent to the Bybit adapter, the entry, take-profit (TP), and stop-loss
(SL) legs submit without waiting for entry fills. The adapter does not defer exit submission or provide native
OCO linkage for these legs.

:::warning
Bybit requires an open position for non-conditional reduce-only limit orders. It can accept a
resting bracket entry and its conditional reduce-only stop-market SL while rejecting the limit TP
with `current position is zero, cannot fix reduce-only order qty`. A later entry fill can leave the
position without a TP order. With `StrategyConfig.manage_contingent_orders` enabled, the TP rejection
can also cancel the open SL sibling, leaving neither exit in place. See
[Bybit's reduce-only order rules](https://www.bybit.com/en/help-center/article/Reduce-Only-Order).
:::

Wait for confirmed entry fills before submitting separate reduce-only exits, and size them to the filled
position. Handle `OrderRejected` for each leg, and manage sibling cancellation and quantity updates in your
strategy. See [Strategy-managed contingencies](../concepts/orders/advanced.md#strategy-managed-contingencies)
for automatic management of open sibling orders. To use native TP/SL, pass [order parameters](#order-parameters)
to `submit_order` for a single entry order. Order-list `params` apply to every leg.

### Order parameters

Individual orders can be customized using the `params` dictionary when submitting orders:

| Parameter          | Type             | Description                                                         |
| ------------------ | ---------------- | ------------------------------------------------------------------- |
| `is_leverage`      | `bool`           | Spot only. Enables margin trading (borrowing). Default: `False`.    |
| `take_profit`      | `str` or `float` | TP trigger price. Attaches a native TP to the order.                |
| `stop_loss`        | `str` or `float` | SL trigger price. Attaches a native SL to the order.                |
| `tp_trigger_by`    | `str`            | TP trigger type: `"LastPrice"`, `"IndexPrice"`, or `"MarkPrice"`.   |
| `sl_trigger_by`    | `str`            | SL trigger type: `"LastPrice"`, `"IndexPrice"`, or `"MarkPrice"`.   |
| `tp_order_type`    | `str`            | TP execution type: `"Market"` or `"Limit"`.                         |
| `sl_order_type`    | `str`            | SL execution type: `"Market"` or `"Limit"`.                         |
| `tp_limit_price`   | `str` or `float` | Limit price for TP when `tp_order_type` is `"Limit"`.               |
| `sl_limit_price`   | `str` or `float` | Limit price for SL when `sl_order_type` is `"Limit"`.               |
| `tp_trigger_price` | `str` or `float` | Explicit TP trigger price sent alongside `take_profit`.             |
| `sl_trigger_price` | `str` or `float` | Explicit SL trigger price sent alongside `stop_loss`.               |
| `tpsl_mode`        | `str`            | TP/SL mode: `"Full"` or `"Partial"`.                                |
| `close_on_trigger` | `bool`           | Close the position when TP/SL triggers.                             |
| `position_idx`     | `int`            | Hedge-mode position index. See [Hedge mode](#hedge-mode-bothsides). |
| `bbo_side_type`    | `str`            | Linear/inverse BBO side: `"Queue"` or `"Counterparty"`.             |
| `bbo_level`        | `str` or `int`   | Linear/inverse BBO book level: `"1"` through `"5"`.                 |
| `smp_type`         | `str`            | Self-match prevention. See [SMP](#self-match-prevention).           |

Parameters left unset are omitted from the request, so Bybit's own defaults apply.

:::warning
Bybit's `close_on_trigger` parameter is not the generic `close_position` whole-position exit contract used by
the risk engine. The adapter sends the order quantity, and it ignores an unknown `close_position` parameter.
Do not add `BYBIT` to `full_position_exit_venues` based on `close_on_trigger`. Leave the venue unlisted so
ordinary quantity and notional checks apply.
:::

The adapter validates these params before emitting `OrderSubmitted` and denies the order with a
`VALIDATION_FAILED` reason when a rule is broken:

- Every TP override field (`tp_trigger_by`, `tp_order_type`, `tp_limit_price`, `tp_trigger_price`)
  requires `take_profit`, and every SL override field likewise requires `stop_loss`.
- `tp_order_type="Limit"` requires `tp_limit_price`, and `tp_limit_price` requires
  `tp_order_type="Limit"`. The same pairing applies to `sl_order_type` and `sl_limit_price`.
- `bbo_side_type` and `bbo_level` must be provided together.
- `smp_type` must be `"None"`, `"CancelMaker"`, `"CancelTaker"`, or `"CancelBoth"`, matched
  case-insensitively.

When `take_profit` or `stop_loss` is set without `tpsl_mode`, the adapter sends `Full`. For Linear and Inverse,
`Full` covers the entire position and supports only market TP/SL. Set `tpsl_mode="Partial"` to size native TP/SL
to the entry's filled quantity and support limit TP/SL. See Bybit's
[create-order parameters](https://bybit-exchange.github.io/docs/v5/order/create-order#request-parameters).
When a TP or SL price is set without its own `tp_trigger_by` or `sl_trigger_by`, the adapter derives the trigger
type from the order's trigger type.

:::note
On demo, native TP/SL params route through the HTTP create-order endpoint, with one exception. The endpoint
cannot carry the custom trigger prices `tp_trigger_price` and `sl_trigger_price`. Thus, the adapter denies
orders that set either price. The `is_leverage` param applies to Spot products only. See
[Bybit's isLeverage documentation](https://bybit-exchange.github.io/docs/v5/order/create-order#request-parameters).
:::

When `bbo_side_type` and `bbo_level` are set, Nautilus sends Bybit's
`bboSideType` and `bboLevel` fields and omits the order price from the API
request. BBO orders are supported for linear and inverse limit, stop-limit, and
limit-if-touched orders.

#### Self-match prevention

Self-match prevention (SMP) tells Bybit what to do when one of your orders would trade against
another of your own orders. Bybit accepts four values on an order, shown below in their canonical
wire spellings. The adapter matches them case-insensitively and always sends the canonical spelling.

| Value         | Behavior                         |
| ------------- | -------------------------------- |
| `None`        | No self-match prevention.        |
| `CancelMaker` | Cancel the resting maker order.  |
| `CancelTaker` | Cancel the incoming taker order. |
| `CancelBoth`  | Cancel both orders.              |

Set `smp_type` on the execution client config to send that value on every order the client submits:

```python
from nautilus_trader.adapters.bybit import BybitExecutionClientConfig

config = BybitExecutionClientConfig(
    api_key="YOUR_API_KEY",
    api_secret="YOUR_API_SECRET",
    smp_type="CancelMaker",
)
```

Pass `smp_type` through the order `params` to override the configured default for a single order:

```python
params = {"smp_type": "CancelBoth"}
```

The adapter denies an order whose `smp_type` is not one of the four values above, and it rejects a client
config carrying any other value. With neither the config nor the param set, the adapter omits `smpType`, so
Bybit's own default applies. Bybit overrides the setting in some regions. Derivatives accounts in Kazakhstan
have SMP force-enabled and cannot opt out. For spot accounts in Turkey, Kazakhstan, and Georgia, Bybit uses
`CancelMaker` when `smpType` is omitted, `None`, or invalid.

Bybit documents the values and the regional rules in the V5
[SMP guide](https://bybit-exchange.github.io/docs/v5/smp).

#### Example: Order with native TP/SL

```python
order = strategy.order_factory.limit(
    instrument_id=InstrumentId.from_str("BTCUSDT-LINEAR.BYBIT"),
    order_side=OrderSide.BUY,
    quantity=Quantity.from_str("0.01"),
    price=Price.from_str("60000.0"),
)
strategy.submit_order(
    order,
    params={
        "take_profit": "65000.0",
        "stop_loss": "58000.0",
        "tp_trigger_by": "LastPrice",
        "sl_trigger_by": "LastPrice",
    },
)
```

#### Example: BBO order

```python
order = strategy.order_factory.limit(
    instrument_id=InstrumentId.from_str("BTCUSDT-LINEAR.BYBIT"),
    order_side=OrderSide.BUY,
    quantity=Quantity.from_str("0.01"),
    price=Price.from_str("60000.0"),
    params={"bbo_side_type": "Queue", "bbo_level": 1},
)
strategy.submit_order(order)
```

#### Example: Spot margin trading

```python
# Submit a Spot order with margin enabled
order = strategy.order_factory.market(
    instrument_id=InstrumentId.from_str("BTCUSDT-SPOT.BYBIT"),
    order_side=OrderSide.BUY,
    quantity=Quantity.from_str("0.1"),
    params={"is_leverage": True},  # Enable margin for this order
)
strategy.submit_order(order)
```

:::note
Without `is_leverage=True` in the params, Spot orders use your available balance
and do not borrow funds, even if you have auto-borrow enabled on your Bybit account.
:::

For a complete example of using order parameters including `is_leverage`, see the
[Python execution tester](https://github.com/nautechsystems/nautilus_trader/blob/develop/examples/live/bybit/exec_tester.py).

### Spot trading limitations

The following limitations apply to Spot products, as positions are not tracked on the venue side:

- `reduce_only` orders are *not supported*.
- Trailing stop orders are *not supported*.

### Options trading

Bybit lists European-style options on crypto and US equity underlyings, such as BTC, ETH, SOL,
and NVDA, settled in USDT or USDC.
The adapter uses the `CryptoOption` instrument type and the `-OPTION` symbol
suffix. See the [symbology section](#symbology) for the full symbol format.

Option instruments carry `exercise_style` `EUROPEAN` and `settlement_type` `CASH`. Bybit definitions have
neither field; the values follow the
[Bybit options specification](https://www.bybit.com/en/help-center/article/Introduction-to-Bybit-Options).

With `OPTION` in `product_types`, the adapter loads options for every listed base coin,
including BTC, ETH, and SOL, on mainnet, testnet, and demo. Instrument refreshes and
status updates cover the same base coins.

#### Options data

The adapter supports real-time options market data through the WebSocket ticker
channel:

| Data type                  | Description                                                              |
| -------------------------- | ------------------------------------------------------------------------ |
| Quotes (bid/ask)           | Top-of-book prices and sizes for each option contract.                   |
| Greeks                     | Delta, gamma, vega, theta, plus bid/ask/mark IV. Bybit publishes no rho. |
| Mark price                 | Exchange mark price for each option contract.                            |
| Index price                | Underlying index price.                                                  |
| Underlying reference price | Per-expiry venue reference used for ATM determination.                   |
| Open interest              | Per-contract open interest.                                              |
| Order book deltas          | L2 MBP updates from the option orderbook stream.                         |

Subscribe to per-instrument Greeks or aggregate them into option chain
snapshots with ATM-relative strike filtering. See the
[options concept guide](../concepts/options.md) for subscription patterns and
the [options data tutorial](../tutorials/options_data_bybit.md) for a
step-by-step walkthrough. NautilusTrader builds the option chain view locally
from Bybit's per-contract option market data.

Bar (kline) data is not available for options. Bybit does not provide kline
streams for this product type.

Option book prices, quotes, and live trades use the instrument's price precision. A price
that requires more decimal places produces a parse error, including on a live block trade.
A recent trade response can use a higher precision to preserve prices from an earlier tick
size. Separate responses can use different precisions. Mark and index prices retain the
reported value at the build's fixed-point precision. Order and fill reports retain exact
representable prices that exceed the instrument's precision.

#### Option price increments

Bybit can set a different tick size for each option premium range.

- The **tick size bands** in `info["tick_size_steps"]` come from Bybit's `priceFilter.tickSizeStep`.
  The fields `min`, `max`, and `tickSize` use decimal strings. Each range is `(min, max]`.
  The final band also accepts `""` for `max` to indicate no upper bound.
  See [Bybit V5 instruments info](https://bybit-exchange.github.io/docs/v5/market/instrument).
- The adapter **rejects invalid order prices before sending**. A price must be a positive multiple of
  the tick size for its range, or of `price_increment` if the instrument has no bands. A nonblank
  `order_iv` skips the cash price check on submission. An amend with an explicit price always checks
  that price.
- To **construct an exact fine-band price**, use `Price.from_str("4.79")` in Python or
  `Price::from("4.79")` in Rust. The instrument's `price_precision` covers the scalar and band ticks.
  `make_price`, `next_bid_price`, and `next_ask_price` use the scalar `price_increment`. For an ETH
  option with a scalar increment of 0.10, `make_price` rounds 4.79 to 4.80.
- For **standalone HTTP orders and amends**, load the instrument with `request_instruments` on the
  HTTP client that handles the order. If you load the definition separately, use that client's
  `cache_instrument` method. WebSocket domain methods for priced orders and amends use the HTTP cache
  attached by `new_trade`. For a WebSocket client without an attached HTTP client, use the WebSocket
  client's `cache_instrument`.

#### Options order parameters

In addition to the standard order parameters, option orders accept:

| Parameter  | Type             | Description                                                      |
| ---------- | ---------------- | ---------------------------------------------------------------- |
| `order_iv` | `str` or `float` | Place or amend the order by implied volatility instead of price. |
| `mmp`      | `bool`           | Enable Market Maker Protection for the order.                    |

These parameters are passed through `params` on `SubmitOrder`. On mainnet they flow through the WebSocket
trade channel. On demo they route through the HTTP create-order endpoint. Amending an existing order by
`order_iv` is not supported in demo mode.

#### Options trading limitations

- Amending an order by implied volatility (`order_iv`) and other WS-trade-only features are not supported in demo mode.
- Leverage is not configurable. Option buyers pay premium. Sellers post margin.
- Position mode is one-way only. Hedge mode is not supported.
- Conditional order types (`STOP_MARKET`, `STOP_LIMIT`, `MARKET_IF_TOUCHED`,
  `LIMIT_IF_TOUCHED`) are not supported.
- Trading stops (TP/SL on positions) are not supported.
- Funding rates do not apply to options.
- Options require a Unified Trading Account (UTA).

### Trailing stops

The adapter does not submit Nautilus `TRAILING_STOP_MARKET` orders to Bybit. Submitting one denies
the order locally with an `UNSUPPORTED_ORDER_TYPE` reason.

Bybit models trailing stops as an attribute of a netted position rather than as an order. Thus, a trailing
stop has no venue-side client order ID. It cannot be queried until it is already open. Attach a trailing stop
through the Bybit interface if you need one, and manage the resulting position exit outside Nautilus.

## Spot margin borrowing and repayment

NautilusTrader can automatically repay spot margin borrows after BUY orders fill, and strategies can drive borrowing, repayment, and borrow queries manually.

### Background

When trading Spot with margin enabled (`is_leverage=True`), Bybit automatically borrows coins when you execute short positions.
However, after you close the short position (BUY order fills), the borrowed coins are **NOT automatically repaid** - they continue accruing hourly interest charges until manually repaid.
This can result in significant interest costs if left unattended.

### Automatic repayment (recommended)

Set `auto_repay_spot_borrows=True` to enable automatic repayment after tracked Spot BUY orders
fully fill. Keep `use_ws_execution_fast=False` so the client subscribes to the standard `execution`
channel that triggers repayment.

**How it works**:

1. On a full fill, the execution client attempts to repay the base coin borrow. With the standard
   stream selected, REST fill recovery can also trigger repayment for a tracked quote-quantity
   Spot market BUY order.
1. The repayment is capped at the lesser of the outstanding borrow and the base quantity acquired
   across the order's executions.
1. The execution client uses Bybit's converting repay endpoint to cover base-denominated trading
   fees. For MNT, which Bybit excludes from converting repayment, it uses no-convert repay and
   subtracts MNT-denominated fees from the amount.
1. A failed request or `FA` result status is logged without crashing the execution client. A `P`
   result status is logged as processing, not complete.
1. The execution client defers queued repayments during Bybit's UTC blackout window.

Automatic repayment for a quote-quantity market order applies only in the execution client that
submits it. After restoring such an order, check the outstanding borrow before repaying it manually.

**Example**:

```python
from nautilus_trader.adapters.bybit import BybitExecutionClientConfig
from nautilus_trader.adapters.bybit import BybitProductType

config = BybitExecutionClientConfig(
    api_key="YOUR_API_KEY",
    api_secret="YOUR_API_SECRET",
    product_types=[BybitProductType.SPOT],
    auto_repay_spot_borrows=True,
)
```

### UTC blackout window

Bybit blocks both repayment endpoints from **4 minutes through 5 minutes 30 seconds past every UTC
hour** for interest calculation. Auto-repayment keeps the request queued and attempts it at 5
minutes 31 seconds past the hour.

### Auto-repayment configuration

| Option                    | Type   | Default | Description                                                                                                                |
| ------------------------- | ------ | ------- | -------------------------------------------------------------------------------------------------------------------------- |
| `auto_repay_spot_borrows` | `bool` | `False` | If `True`, automatically repay Spot margin borrows after BUY orders fully fill. Repayment is deferred during the blackout. |

### Auto-repayment notes

- Auto-repayment only triggers on **Spot BUY orders**, not derivatives.
- Repayment uses converting repayment except for MNT, which uses no-convert repayment.
- Bybit documents the endpoint restrictions and result statuses in
  [Manual Repay](https://bybit-exchange.github.io/docs/v5/account/repay) and
  [Manual Repay Without Asset Conversion](https://bybit-exchange.github.io/docs/v5/account/no-convert-repay).
- Automatic repayment in Demo is unverified. Bybit omits both repayment endpoints from its
  [Demo API list](https://bybit-exchange.github.io/docs/v5/demo#available-api-list).
- Manual borrowing is still required before opening short positions unless auto-borrow is enabled
  on your Bybit account. See [Manual margin operations](#manual-margin-operations).

### Manual margin operations

Strategies control spot margin borrowing directly through `query_account` params. An unknown or
missing `action` refreshes the account state instead of performing a margin operation, and an
unknown value also logs a warning.

| Param    | Type            | Description                                                                      |
| -------- | --------------- | -------------------------------------------------------------------------------- |
| `action` | `str`           | `borrow`, `repay`, or `get_borrow_amount` (case-insensitive).                    |
| `coin`   | `str`           | Required. Without it the client logs an error and publishes no result.           |
| `amount` | `str` or number | Required for `borrow` and must be positive. Omit on `repay` to repay everything. |

An `amount` that is present but null, zero, negative, or not a string or number publishes a failed
result rather than repaying everything. Unlike v1, the params must use plain strings or numbers:
`json.dumps` raises `TypeError` on `Decimal` values and enum objects. An omitted `amount` asks the
venue to repay the whole outstanding borrow, bounded by the available coin balance, so query the
remaining borrow with `get_borrow_amount` before treating the liability as cleared.

```python
account_id = self.portfolio.account(BYBIT_VENUE).id

# Borrow the base coin before opening a short
self.query_account(
    account_id=account_id,
    params={"action": "borrow", "coin": "ETH", "amount": 0.5},
)

# Repay a specific amount, or omit "amount" to repay the whole outstanding borrow
self.query_account(
    account_id=account_id,
    params={"action": "repay", "coin": "ETH", "amount": 0.05},
)

# Query the current borrowed amount
self.query_account(
    account_id=account_id,
    params={"action": "get_borrow_amount", "coin": "ETH"},
)
```

Each action that names a `coin` publishes custom data:

| Action              | Published type            | Notes                                                                  |
| ------------------- | ------------------------- | ---------------------------------------------------------------------- |
| `borrow`            | `BybitMarginBorrowResult` | `success` and `message`; a missing or invalid `amount` publishes this. |
| `repay`             | `BybitMarginRepayResult`  | `result_status` is the venue `P` or `SU` on success, `FAIL` otherwise. |
| `get_borrow_amount` | `BybitMarginStatusResult` | `borrow_amount`; a failed query publishes nothing.                     |

Manual repayment differs from auto-repayment:

- REPAY uses Bybit's
  [no-convert repay](https://bybit-exchange.github.io/docs/v5/account/no-convert-repay) endpoint,
  so an explicit amount that exceeds the available coin balance fails rather than spending other
  assets. Repaying immediately after a Spot BUY fill can therefore fall short by the base-coin
  trading fee; use `auto_repay_spot_borrows` to cover that shortfall by conversion.
- A REPAY is checked immediately before the request and, inside the hourly
  [blackout window](#utc-blackout-window), is not sent: the client publishes a failed result whose
  `message` names the retry time. A request admitted just before the window opens can still reach
  the venue and fail with the venue's error. Borrow and borrow-amount queries are not blocked.
- A manual repay can race the auto-repay queue on the same coin; the losing side fails with the
  venue's error and publishes or logs it.

Subscribe with each type's name and unwrap the `CustomData` in `on_data`:

```python
from nautilus_trader.adapters.bybit import BybitMarginBorrowResult
from nautilus_trader.adapters.bybit import BybitMarginRepayResult
from nautilus_trader.adapters.bybit import BybitMarginStatusResult
from nautilus_trader.model import CustomData
from nautilus_trader.model import DataType


class MyStrategy(Strategy):
    def on_start(self):
        self.subscribe_data(DataType(BybitMarginBorrowResult.__name__))
        self.subscribe_data(DataType(BybitMarginRepayResult.__name__))
        self.subscribe_data(DataType(BybitMarginStatusResult.__name__))

    def on_data(self, data: CustomData) -> None:
        result = data.data
        if isinstance(result, BybitMarginRepayResult) and not result.success:
            self.log.error(f"Repay failed: {result.message}")
```

## Funding rates

The adapter receives funding rate data from the
[Linear Ticker](https://bybit-exchange.github.io/docs/v5/websocket/public/ticker#response-parameters)
WebSocket stream. Bybit provides the `fundingIntervalHour` field in ticker updates,
which the adapter uses to populate the `interval` field on `FundingRateUpdate`.

The adapter caches the last known `fundingIntervalHour` per symbol so that partial
ticker updates (which may omit the field) still carry the correct interval.

For historical funding rate requests, the adapter computes the interval from consecutive
funding timestamps. The oldest record in a response has no earlier timestamp to pair with,
so its interval is unset.

## Bybit specific data

### Liquidations

The adapter emits `BybitLiquidation` custom data from Bybit's public
[all liquidation](https://bybit-exchange.github.io/docs/v5/websocket/public/all-liquidation) WebSocket stream
(`allLiquidation.{symbol}`). Bybit publishes this stream for linear and inverse contracts only, so the adapter
rejects Spot and Option subscriptions. Bybit pushes updates every 500 ms, and one update can carry several
liquidations. The adapter emits one `BybitLiquidation` for each of them.

| Field              | Type           | Description                                                       |
| ------------------ | -------------- | ----------------------------------------------------------------- |
| `instrument_id`    | `InstrumentId` | Instrument of the liquidated position.                            |
| `position_side`    | `PositionSide` | Side of the liquidated position, `LONG` for Bybit `Buy`.          |
| `bankruptcy_price` | `Price`        | Bankruptcy price of the liquidated position.                      |
| `quantity`         | `Quantity`     | Executed liquidation size.                                        |
| `ts_event`         | `int`          | UNIX timestamp in nanoseconds when Bybit updated the liquidation. |
| `ts_init`          | `int`          | UNIX timestamp in nanoseconds when the object was built.          |

`position_side` is the side of the liquidated position, not the liquidation order. Bybit reports `Buy` for a
liquidated long position and `Sell` for a liquidated short position. `bankruptcy_price` is the price at which
the position's margin is exhausted, not the price at which the liquidation executed.

Subscribe from an actor or strategy with `DataType(BybitLiquidation.__name__)`. The
`instrument_id` metadata key is required:

```python
from nautilus_trader.adapters.bybit import BybitLiquidation
from nautilus_trader.model import ClientId
from nautilus_trader.model import CustomData
from nautilus_trader.model import DataType

self.subscribe_data(
    data_type=DataType(
        BybitLiquidation.__name__,
        metadata={"instrument_id": "BTCUSDT-LINEAR.BYBIT"},
    ),
    client_id=ClientId("BYBIT"),
)


def on_data(self, data: CustomData) -> None:
    liquidation = data.data
    if isinstance(liquidation, BybitLiquidation):
        self.log.info(
            f"{liquidation.instrument_id} {liquidation.position_side} liquidated: "
            f"{liquidation.quantity} @ {liquidation.bankruptcy_price}",
        )
```

Each emitted `CustomData` carries the `DataType` the subscription used, so events reach the
subscribing actor's `on_data`. The adapter holds one data type per instrument and rejects a
subscription to the same instrument with a different data type until the first is unsubscribed.

`BybitLiquidation` supports Arrow/Parquet catalog persistence under
`data/custom/BybitLiquidation/{identifier}`. Rust builds need the `nautilus-bybit` `arrow` feature
flag for this persistence.

:::warning
The feed contains the liquidation events Bybit publishes. Treat it as a venue-reported signal, not
as independently audited, exchange-wide ground truth of every liquidation.
:::

## Rate limiting

The adapter queues requests against exact rolling windows before it creates an authentication
timestamp or signature. HTTP clients and the trade WebSocket share UID state for the same API key
on the default hosts for an environment. Custom hosts have separate UID state per API key and host.
Data and execution clients also share IP state when they use the same origin and proxy.

| Scope                         | Bybit limit                           | Adapter behavior                              |
| ----------------------------- | ------------------------------------- | --------------------------------------------- |
| HTTP IP                       | 600 requests per 5 seconds            | Shared by origin and proxy                    |
| HTTP and trade WebSocket UID  | Varies by endpoint and product        | Shared by API key and environment or host     |
| Trade WebSocket IP            | 3,000 requests per second             | Shared by WebSocket origin and proxy          |
| WebSocket connection attempts | 500 attempts per 5 minutes per domain | Shared across initial connects and reconnects |
| Option subscriptions          | 2,000 arguments per connection        | Rejected before subscription state changes    |

The UID limiter includes the documented lower-rate account and user routes, 50-request read
routes, product-specific order routes, cancel-all limits, and weighted batch operations. Within one
process, transaction-log requests to the same REST host with the same API key share one
25-request-per-second quota across category filters. Withdrawal history allows 300 requests
per rolling minute. Each withdrawal-history attempt
[budgets one extra minute](#rest-timeouts-and-retries) for a quota wait. HTTP
and trade WebSocket responses update the configured UID limit from `X-Bapi-Limit`, track
`X-Bapi-Limit-Status`, and honor a future `X-Bapi-Limit-Reset-Timestamp` when the remaining count
reaches zero.

The adapter queues withdrawal requests at up to five per second. Bybit also allows one withdrawal
per coin and chain every 10 seconds. See the [withdrawal reference](https://bybit-exchange.github.io/docs/v5/asset/withdraw).

The execution client's `recv_window_ms` applies to signed REST requests and trade WebSocket order
commands. A queued WebSocket order gets its timestamp and receive-window header only after all
applicable quotas allow the send. A reconnect retry rebuilds the command with a fresh header and
uses a connection-bound write, so the transport cannot replay a stale order payload.

:::warning
Bybit returns `retCode` `10006` ("Too many visits") when the API rate limit is exceeded.
Exceeding the IP ceiling of 600 requests per 5 seconds returns HTTP 403 and bans the IP for at
least 10 minutes. A matching 403 discards the affected pooled HTTP session and starts a shared
10-minute cooldown. Other 403 responses do not activate the cooldown.
:::

:::warning
Coordination is process-local. Another process or host using the same API key or public IP can
consume venue quota that this adapter cannot reserve in advance. Response headers reduce this
gap for UID limits, but separate processes still require operational coordination.
:::

The following outcomes do not prove whether Bybit accepted the command. The adapter emits no
`OrderRejected`, `OrderModifyRejected`, or `OrderCancelRejected`. The order stays in flight until
a later order update or reconciliation resolves it:

- HTTP or WebSocket `retCode` `10006` ("Too many visits") or `10429` ("System level frequency
  protection") on submit, modify, or cancel
- Transport timeouts
- Service restarts
- Duplicate request identifiers

:::info
For more details on rate limiting, see the official documentation: <https://bybit-exchange.github.io/docs/v5/rate-limit>.
:::

## Account types

The execution client factory determines the account type and OMS type from the configured product
types:

- **Spot only**: `CASH` account type with a `HEDGING` OMS type.
- **Derivatives or mixed products**: `MARGIN` account type (UTA - Unified Trading Account) with a
  `NETTING` OMS type.

This allows you to trade Spot alongside derivatives in a single Unified Trading Account, which is the standard account type for most Bybit users.

:::info
**Unified Trading Accounts (UTA) and Spot margin trading**

Most Bybit users now have Unified Trading Accounts (UTA) as Bybit steers new users to this account type.
Classic accounts are considered legacy.

For Spot margin trading on UTA accounts:

- Borrowing is **NOT automatically enabled** - it requires explicit API configuration
- To use Spot margin via API, you must submit orders with `is_leverage=True` in the parameters (see [Bybit docs](https://bybit-exchange.github.io/docs/v5/order/create-order#request-parameters))
- If auto-borrow/auto-repay is enabled on your Bybit account, the venue will automatically borrow/repay funds for those margin orders
- Without auto-borrow enabled, you'll need to manually manage borrowing through Bybit's interface

**Important**: The Nautilus Bybit adapter defaults to `is_leverage=False` for Spot orders, so they do not use
margin unless you explicitly enable it.
:::

## Fee currency logic

Understanding how Bybit determines the currency for trading fees is important for accurate accounting and position tracking. The fee currency rules vary between Spot and derivatives products.

For standard `execution` messages and REST execution reports, the adapter takes the commission amount
and currency directly from the venue's `execFee` and `feeCurrency` fields. The fast-execution path
described below derives commission instead.

### Spot trading fees

For Spot trading, the fee currency depends on the order side and whether the fee is a rebate (negative fee for maker orders):

#### Normal fees (positive)

- **BUY orders**: Fee is charged in the **base currency** (e.g., BTC for BTCUSDT)
- **SELL orders**: Fee is charged in the **quote currency** (e.g., USDT for BTCUSDT)

#### Maker rebates (negative fees)

When maker fees are negative (rebates), the currency logic is **inverted**:

- **BUY orders with maker rebate**: Rebate is paid in the **quote currency** (e.g., USDT for BTCUSDT)
- **SELL orders with maker rebate**: Rebate is paid in the **base currency** (e.g., BTC for BTCUSDT)

:::note
**Taker orders never have inverted logic**, even if the maker fee rate is negative. Taker fees always follow the normal fee currency rules.
:::

#### Example: BTCUSDT Spot

- **Buy 1 BTC as taker (0.1% fee)**: Pay 0.001 BTC in fees
- **Sell 1 BTC as taker (0.1% fee)**: Pay equivalent USDT in fees
- **Buy 1 BTC as maker (-0.01% rebate)**: Receive USDT rebate (inverted)
- **Sell 1 BTC as maker (-0.01% rebate)**: Receive BTC rebate (inverted)

### Derivatives trading fees

For all derivatives products (LINEAR, INVERSE, OPTION), fees are always charged in the **settlement currency**:

| Product Type | Settlement Currency              | Fee Currency |
| ------------ | -------------------------------- | ------------ |
| LINEAR       | USDT (typically)                 | USDT         |
| INVERSE      | Base coin (e.g., BTC for BTCUSD) | Base coin    |
| OPTION       | USDT or USDC                     | Settle coin  |

### Fast execution commission derivation

With `use_ws_execution_fast=True`, the adapter subscribes to `execution.fast` instead of the standard
`execution` channel. The fast channel omits `execFee`, `feeCurrency`, `feeRate`, and execution type.
Before connecting the private stream, the adapter requests account maker and taker rates from
Bybit's `/v5/account/fee-rate` endpoint and derives fast-fill commissions from the cached rates:

- Spot uses base quantity times the fee rate for base-denominated fees and quote notional times the
  fee rate for quote-denominated fees. Maker rebates use the opposite fee currency and a negative
  commission amount.
- Linear and inverse derivatives use instrument notional times the fee rate, denominated in
  settlement currency. No currency conversion is applied when quote and settlement currencies differ.
  A charged Linear fee rounds up at the settlement currency precision, as Bybit's `execFee` does.
- The adapter rejects `use_ws_execution_fast=True` with the `OPTION` product type. The fast payload
  lacks the underlying/index price and cap inputs required by Bybit's Option fee formula.

If the fee-rate request fails and no previous rates are cached, the connection fails. On a later
connect, a failed refresh retains the previous rates.

The adapter never substitutes zero commission. When it cannot derive a commission, because the
instrument has no cached rate or the calculation fails, it logs an error and emits no fill from the
stream. Only execution reconciliation can then record the fill, and it does not always do so:

- With `open_check_interval_secs` set, the open-order check can infer the fill from the order status
  report while the order is still open in the system. The inferred fill has a generated trade ID and
  no commission.
- Without periodic checks, the fill stays unrecorded until the next reconciliation.
- A fill skipped before the order is canceled, or during shutdown, can stay unrecorded: the order
  closes or the session ends before a check covers it.

The adapter refreshes these rates each time the execution client connects, not when an individual
WebSocket automatically reconnects. Fast fills with an empty `orderLinkId` are correlated by venue
order ID and deferred until the corresponding order update when necessary.

:::warning
Fast-execution commissions are estimates. Cached rates can be stale, and the calculation uses the
adapter's rounding rules and excludes RPI fee rates, `extraFees`, and product-specific fee caps.
Use the standard `execution` channel or REST execution reports for venue-reported `execFee` accounting.
:::

The fast channel delivers only ordinary `Trade` executions. It does not provide other execution types
such as ADL or liquidation fills, and it does not trigger `auto_repay_spot_borrows`. Use the standard
channel for these behaviors.

### Official documentation

For complete details on Bybit's fee structure and currency rules, refer to:

- [Bybit WebSocket Private Execution](https://bybit-exchange.github.io/docs/v5/websocket/private/execution)
- [Bybit WebSocket Fast Execution](https://bybit-exchange.github.io/docs/v5/websocket/private/fast-execution)
- [Bybit Get Fee Rate](https://bybit-exchange.github.io/docs/v5/account/fee-rate)
- [Bybit Spot Fee Currency Instruction](https://bybit-exchange.github.io/docs/v5/enum#spot-fee-currency-instruction)

## Configuration

Both clients use `[BybitProductType.LINEAR]` when `product_types` is omitted or empty. The Python
config constructors and Rust client constructors reject duplicate product types and conflicting
[endpoint overrides](#endpoint-overrides). For execution, validation also covers `load_ids` and
the fast execution restrictions below. The Python execution config constructor validates the
`smp_type` string as well.

The same constructors reject these connection settings, with an error that names the field:

- **Both clients**: a zero `http_timeout_secs`, `retry_delay_initial_ms`, or
  `heartbeat_interval_secs`; a `retry_delay_max_ms` below `retry_delay_initial_ms`; or a blank
  `proxy_url` or endpoint override that the client uses.
- **Execution client**: a zero `auth_timeout_secs` or `recv_window_ms`, or a blank `api_key` or
  `api_secret`. Client construction also rejects a blank credential from the environment.

### REST timeouts and retries

These limits apply to every REST request:

- **Request**: `http_timeout_secs` covers sending the request and reading the response. It starts
  after any wait for local rate-limit quota.
- **Attempt**: the quota wait and the request share 60 seconds, or `http_timeout_secs` when longer.
  Withdrawal history adds 60 seconds to this limit. A quota wait shortens the request when less than
  `http_timeout_secs` remains. At 60 seconds or more, any wait does so. Withdrawal history first
  absorbs a wait of up to 60 seconds.
- **Operation**: all attempts and retry delays share 180 seconds, or the attempt limit when longer.
  A retry gets only the time that remains.

Only reads retry, up to `max_retries` times. The adapter makes one attempt for each write. The HTTP
transport may resend a request that the server refused without processing it. A write that times out
may still have reached Bybit.

### WebSocket heartbeats

`heartbeat_interval_secs` accepts any positive value. Bybit
[recommends a ping every 20 seconds](https://bybit-exchange.github.io/docs/v5/ws/connect#how-to-send-the-heartbeat-packet),
which is the default. In general, it closes a connection after 10 minutes without a ping or stream
data, so a longer interval can drop a quiet connection.

### Data client configuration options

The data client uses public WebSockets and unsigned REST market requests. It can run without
API credentials.

| Option                             | Default    | Description                                                                                                     |
| ---------------------------------- | ---------- | --------------------------------------------------------------------------------------------------------------- |
| `product_types`                    | `[LINEAR]` | Sequence of `BybitProductType` values to enable.                                                                |
| `environment`                      | `MAINNET`  | Bybit environment enum. Use `BybitEnvironment.MAINNET`, `BybitEnvironment.DEMO`, or `BybitEnvironment.TESTNET`. |
| `api_key`                          | `None`     | API key; loaded from the matching environment variable when omitted.                                            |
| `api_secret`                       | `None`     | API secret; loaded from the matching environment variable when omitted.                                         |
| `base_url_http`                    | `None`     | Override for the REST base URL.                                                                                 |
| `base_url_ws_public`               | `None`     | Override for the public WebSocket URL.                                                                          |
| `base_url_ws_private`              | `None`     | Unused by the data client.                                                                                      |
| `proxy_url`                        | `None`     | Optional proxy URL for HTTP and WebSocket transports.                                                           |
| `http_timeout_secs`                | `60`       | Timeout (seconds) for each REST request. See [REST timeouts and retries](#rest-timeouts-and-retries).           |
| `max_retries`                      | `3`        | Maximum retry attempts for REST reads.                                                                          |
| `retry_delay_initial_ms`           | `1,000`    | Initial retry delay for REST reads (milliseconds).                                                              |
| `retry_delay_max_ms`               | `10,000`   | Maximum retry delay for REST reads (milliseconds).                                                              |
| `heartbeat_interval_secs`          | `20`       | Interval (seconds) between WebSocket heartbeats.                                                                |
| `recv_window_ms`                   | `5,000`    | Receive window in milliseconds. Unused because the data client sends unsigned requests.                         |
| `update_instruments_interval_mins` | `60`       | Interval (minutes) between background instrument refreshes. `0` disables periodic refresh.                      |
| `instrument_status_poll_secs`      | `60`       | Interval (seconds) between polls for subscribed instrument definitions and statuses. `0` disables polling.      |
| `book_snapshot_timeout_secs`       | `10`       | Initial, reconnect, and recovery snapshot wait; `0` disables it.                                                |
| `transport_backend`                | `Sockudo`  | WebSocket transport backend.                                                                                    |
| `bars_timestamp_on_close`          | `True`     | Timestamp bars on the interval close; `False` timestamps them on the interval open.                             |

### Execution client configuration options

| Option                      | Default    | Description                                                                                                                  |
| --------------------------- | ---------- | ---------------------------------------------------------------------------------------------------------------------------- |
| `product_types`             | `[LINEAR]` | Sequence of `BybitProductType` values to enable.                                                                             |
| `environment`               | `MAINNET`  | Bybit environment enum. Use `BybitEnvironment.MAINNET`, `BybitEnvironment.DEMO`, or `BybitEnvironment.TESTNET`.              |
| `api_key`                   | `None`     | API key; loaded from the matching environment variable when omitted.                                                         |
| `api_secret`                | `None`     | API secret; loaded from the matching environment variable when omitted.                                                      |
| `base_url_http`             | `None`     | Override for the REST base URL.                                                                                              |
| `base_url_ws_private`       | `None`     | Override for the private WebSocket base URL.                                                                                 |
| `base_url_ws_trade`         | `None`     | Trade WebSocket URL override for Mainnet and Testnet.                                                                        |
| `proxy_url`                 | `None`     | Optional proxy URL for HTTP and WebSocket transports.                                                                        |
| `http_timeout_secs`         | `60`       | Timeout (seconds) for each [REST request](#rest-timeouts-and-retries) and for cancel-all with its confirmation.              |
| `max_retries`               | `3`        | Maximum retry attempts for REST reads.                                                                                       |
| `retry_delay_initial_ms`    | `1,000`    | Initial REST read retry delay and cancel-all polling interval (milliseconds).                                                |
| `retry_delay_max_ms`        | `10,000`   | Maximum REST read retry delay (milliseconds).                                                                                |
| `heartbeat_interval_secs`   | `20`       | Interval (seconds) between WebSocket heartbeats.                                                                             |
| `auth_timeout_secs`         | `None`     | Optional WebSocket authentication timeout (seconds).                                                                         |
| `recv_window_ms`            | `5,000`    | Receive window (milliseconds) for signed REST and trade WebSocket requests.                                                  |
| `account_id`                | `None`     | Nautilus account ID used by the factory. The factory defaults to `BYBIT-001`.                                                |
| `use_spot_position_reports` | `False`    | Report Spot wallet balances as positions for scoped requests; bulk reports omit Spot (no pair attribution).                  |
| `auto_repay_spot_borrows`   | `False`    | Automatically repay Spot margin borrows after tracked BUY orders fully fill. Keep `use_ws_execution_fast=False`.             |
| `use_ws_execution_fast`     | `False`    | Use `execution.fast` instead of `execution`; derives non-authoritative commissions. Rejected in demo mode and with `OPTION`. |
| `margin_mode`               | `None`     | Unified margin mode setting for the account.                                                                                 |
| `smp_type`                  | `None`     | Self-match prevention sent on every order. See [SMP](#self-match-prevention).                                                |
| `transport_backend`         | `Sockudo`  | WebSocket transport backend.                                                                                                 |
| `load_ids`                  | `None`     | Instrument IDs included in reconciliation. See [Reconciliation](#reconciliation).                                            |

The compiled default is Sockudo when the `transport-sockudo` Cargo feature is enabled and
Tungstenite otherwise.

Direct Rust construction with `BybitExecutionClient::new(core, config)` always uses `core.account_id`.

Use `BybitDataClientConfig` with `BybitDataClientFactory` and `BybitExecutionClientConfig` with
`BybitExecutionClientFactory`. The current Python examples show the complete
`LiveNode.builder(...)` configuration for data and execution clients.

### API credentials

The execution client requires an API key and secret. Set `api_key` and `api_secret` in the client
config or use the environment variables for your selected environment.

For Bybit live clients, you can set:

- `BYBIT_API_KEY`
- `BYBIT_API_SECRET`

For Bybit demo clients, you can set:

- `BYBIT_DEMO_API_KEY`
- `BYBIT_DEMO_API_SECRET`

For Bybit testnet clients, you can set:

- `BYBIT_TESTNET_API_KEY`
- `BYBIT_TESTNET_API_SECRET`

:::tip
We recommend using environment variables to manage your credentials.
:::

At startup, the execution client waits for private WebSocket authentication before requesting
private topic subscriptions. On Mainnet and Testnet, startup also requires trade WebSocket
authentication. Demo uses REST for orders. The client loads the initial account state over signed
REST. Startup completes with the required WebSockets connected and authenticated, while private
subscription acknowledgments can still be pending. The low-level `BybitWebSocketClient` waits
for authentication before sending trade WebSocket order commands. Check your key's permissions
for the trading operations you intend to use.

## Contributing

:::info
For additional features or to contribute to the Bybit adapter, please see our
[contributing guide](https://github.com/nautechsystems/nautilus_trader/blob/develop/CONTRIBUTING.md).
:::
