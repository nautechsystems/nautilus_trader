# Interactive Brokers

The Interactive Brokers adapter connects NautilusTrader to Trader Workstation (TWS) or IB Gateway
through the [TWS API](https://ibkrcampus.com/campus/ibkr-api-page/twsapi-doc/). It provides live
market data, execution, instrument discovery, historical requests, and optional management of a
Dockerized IB Gateway.

The Python package includes the adapter. Follow the [installation guide](../getting_started/installation.md),
then use the examples under [`examples/live/interactive_brokers`](https://github.com/nautechsystems/nautilus_trader/tree/develop/examples/live/interactive_brokers/).

## Connect to TWS or IB Gateway

Enable socket API access in TWS or IB Gateway before starting a client. IB uses these default ports:

| Application | Paper trading | Live trading |
| ----------- | ------------- | ------------ |
| TWS         | `7497`        | `7496`       |
| IB Gateway  | `4002`        | `4001`       |

The pinned `ibapi 4.0.1` transport requires TWS or IB Gateway server protocol version **213 or newer**. This
is the API protocol version, not the application's release number. Older servers are unsupported even when
their TCP port accepts connections.
[Issue #4796](https://github.com/nautechsystems/nautilus_trader/issues/4796) reports this failure with
protocol 187 on Gateway 10.41. Upgrade TWS or IB Gateway before connecting.

The transport rejects an older version before sending `StartApi` when the server completes the initial
handshake. If an old server does not answer that handshake, the connection timeout also applies. Increasing
the timeout does not add protocol support.

The adapter defaults to `127.0.0.1:4002`. Each process connected to the same TWS or Gateway session
needs a distinct IB API `client_id`. An execution client ID cannot be a multiple of `1000` because
the adapter partitions order IDs with `client_id % 1000`.

IB refuses an order ID at or below one the same `client_id` already used, across sessions (error 103). On
connect, the execution client starts above its `client_id`'s highest order ID among IB's open and completed
orders. It keeps IB's next valid ID only when it falls in the client's partition. If IB's next valid ID lies
above the partition, IB would refuse every ID in it, so connecting fails. Use another `client_id`. Connecting
also fails if the completed orders do not arrive in full within `request_timeout`.

IB lists completed orders for a limited period only, so a client that left no order open can still start below
an ID it used before that period.

The data and execution clients can share one provider configuration:

```python
from nautilus_trader.adapters import interactive_brokers as ib
from nautilus_trader.model import AccountId
from nautilus_trader.model import InstrumentId
from nautilus_trader.model import TraderId


trader_id = TraderId.from_str("TRADER-001")
account_id = AccountId.from_str("IB-DU123456")
provider_config = ib.InteractiveBrokersInstrumentProviderConfig(
    symbology_method=ib.SymbologyMethod.SIMPLIFIED,
    load_ids={InstrumentId.from_str("AAPL.XNAS")},
)

data_config = ib.InteractiveBrokersDataClientConfig(
    host="127.0.0.1",
    port=7497,
    client_id=101,
    market_data_type=ib.MarketDataType.DELAYED_FROZEN,
    instrument_provider=provider_config,
)

exec_config = ib.InteractiveBrokersExecutionClientConfig(
    host="127.0.0.1",
    port=7497,
    client_id=102,
    account_id="DU123456",
    instrument_provider=provider_config,
)

data_factory = ib.InteractiveBrokersDataClientFactory()
exec_factory = ib.InteractiveBrokersExecutionClientFactory()
```

Pass these factories and configs to `LiveNode.builder`. The
[`connect_with_tws.py`](https://github.com/nautechsystems/nautilus_trader/blob/develop/examples/live/interactive_brokers/connect_with_tws.py)
example shows the complete node setup. Its default invocation constructs the node offline. Set
`IB_V2_RUN_NODE=1` to connect.

### Market data modes

| Enum value                      | IB mode                                      |
| ------------------------------- | -------------------------------------------- |
| `MarketDataType.REALTIME`       | Live subscribed data.                        |
| `MarketDataType.FROZEN`         | Last available live data after market close. |
| `MarketDataType.DELAYED`        | Delayed data.                                |
| `MarketDataType.DELAYED_FROZEN` | Last available delayed data.                 |

IB permissions still determine which mode and instruments return data. Delayed or delayed-frozen
data can support paper-account checks outside market hours, but it does not prove a live tick path.

### Dockerized IB Gateway

`DockerizedIBGateway` manages the
[gnzsnz IB Gateway container](https://github.com/gnzsnz/ib-gateway-docker). Supply credentials in
the config or set `TWS_USERNAME` and `TWS_PASSWORD`:

```python
from nautilus_trader.adapters import interactive_brokers as ib


gateway = ib.DockerizedIBGateway(
    ib.DockerizedIBGatewayConfig(
        trading_mode=ib.TradingMode.PAPER,
        read_only_api=True,
        timeout=300,
    ),
)
gateway.safe_start_blocking()

data_config = ib.InteractiveBrokersDataClientConfig(
    host=gateway.host,
    port=gateway.port,
    client_id=101,
)
```

Start the gateway before constructing clients that connect. Python owns the container lifecycle through
`DockerizedIBGateway`. The client configs accept only `host` and `port`. Set `read_only_api=False` only when
the gateway must accept orders. Readiness uses login messages from the current container session, so retained
logs from an earlier session cannot report a false ready state.

## Architecture

The adapter is one Rust implementation exposed through the native Rust API and PyO3 bindings. It translates
between IB's TWS API and the Nautilus live engines. It does not own a transport: `ibapi` speaks the TWS socket
protocol and reconnects it. The adapter owns domain mapping, subscription lifecycle, and policy (commands,
events, instrument conversion, stream resubscription, and execution reconciliation). That boundary explains
the crate's layout, and it is why the `http` and `websocket` modules standard in other adapters do not exist
here.

```mermaid
flowchart LR
  TWS[TWS or IB Gateway]
  subgraph ibapi [ibapi crate]
    TRANSPORT[Transport: reconnect, routing, decoding]
  end
  subgraph adapter [nautilus-interactive-brokers]
    SHARED[common::shared_client]
    DATA[data client]
    EXEC[execution client]
    PROV[instrument provider]
    HIST[historical client]
  end
  subgraph nautilus [Nautilus live]
    DE[DataEngine]
    EE[ExecutionEngine]
  end
  TWS <--> TRANSPORT
  TRANSPORT <--> SHARED
  SHARED --> DATA
  SHARED --> EXEC
  SHARED --> PROV
  SHARED --> HIST
  DATA -- DataEvent --> DE
  EXEC -- ExecutionEvent --> EE
  PROV --> DATA
  PROV --> EXEC
```

Data, execution, and historical clients with the same `(host, port, client_id)` share one
reference-counted `ibapi` connection. Concurrent acquisition for the same key converges on one
connection, and the registry removes it after the final client releases its handle.

| Module       | Responsibility                                                                    |
| ------------ | --------------------------------------------------------------------------------- |
| `common`     | Contracts, enums, generic spread IDs, symbology, and shared connections.          |
| `providers`  | Contract qualification, chain discovery, venue resolution, and instrument cache.  |
| `data`       | Live subscriptions, historical request routing, conversion, and stream recovery.  |
| `execution`  | Commands, order state, updates, reports, conditions, spreads, and reconciliation. |
| `historical` | Standalone instrument, bar, and tick requests.                                    |
| `gateway`    | Docker container configuration, lifecycle, and readiness.                         |
| `python`     | PyO3 classes, enums, factories, and conversion boundaries.                        |
| `config`     | Typed data, execution, provider, and gateway configuration.                       |
| `factories`  | `DataClientFactory` and `ExecutionClientFactory` implementations.                 |

The integration surface with the rest of Nautilus is deliberately thin. The node builder hands each factory a
typed config. The factory builds the client and seeds the instrument provider from the engine cache, which the
adapter never writes.

The data client sends typed data events (ticks, bars, instruments, and correlated request responses) and the
execution client sends typed execution events (order events, fills, and account state) into the engines
through their event channels. These channels are the only paths into the engines. The adapter registers its
factories and config extractors with the global PyO3 registry, which is how Python `TradingNode`
configurations reach the Rust factories. Reconciliation is a pull interface driven by the execution engine
(see [Reconciliation](#reconciliation)).

### Reconnect and resubscribe

The `ibapi` transport reconnects the socket with Fibonacci backoff up to a bounded attempt count
(`max_reconnect_attempts`), then establishes a complete session. A TCP connection followed by a transient
handshake or startup error consumes an attempt and retries instead of ending recovery. A successful reconnect
resets open subscription channels by delivering a connection-reset error to each. On exhaustion the transport
shuts down and the adapter reports disconnected.

Both data and execution client configs accept `max_reconnect_attempts`. `None` keeps ibapi's default of
20 attempts; `0` disables automatic reconnect retries. Clients with the same `(host, port, client_id)`
share a connection and use the first creator's setting. Set the same value on clients that share a connection.

Each data stream then waits for the transport, subscribes again, and retries failed resubscriptions with a
delay. One generic stream driver owns this lifecycle policy for every stream type, so recovery behavior cannot
drift between quotes, trades, depth, bars, greeks, and index prices. Market-data farm notices use the same
stream policy without treating a farm outage as a socket failure. TWS resets the session's market-data type to
realtime after a reconnect. The notice monitor restores the configured frozen or delayed mode before releasing
recovered subscriptions.

Order-bound error frames arrive on the order update stream as notices with the originating order or request
ID. The transport's routing layer delivers these notices instead of a decoded message variant. Thus, the
update stream stays alive across error frames.

```mermaid
stateDiagram-v2
    [*] --> Subscribing
    Subscribing --> Streaming: subscribed
    Subscribing --> Waiting: transport_down
    Subscribing --> Backoff: subscribe_failed
    Streaming --> Subscribing: connection_reset
    Streaming --> Backoff: farm_recovery
    Backoff --> Subscribing: retry_delay
    Waiting --> Subscribing: transport_connected
    Streaming --> [*]: unsubscribe
    Waiting --> [*]: unsubscribe
```

Quotes, trades, depth, bars, option greeks, and index prices follow this lifecycle. Before a depth
stream applies data from a replacement subscription, it clears the existing book so stale levels
cannot survive. If the order update stream ends or yields an error, the execution client drops the
subscription, waits, and binds it again, retrying a failed bind; order events between the end and
the re-bind are not replayed. If the ibapi transport has shut down, or the global notice stream
ends, the execution client reports disconnected instead of appearing healthy with a dead stream.

### Order identity and cancellation

Distinct broker permanent IDs sharing one client order reference remain separate physical orders. The adapter
reports each additional order under its own client order ID:
`DUP-<account length>:<account ID>:PERM-<permanent ID>`. Thus, the execution engine creates it as an external
order. The instrument's external order claim applies, or otherwise the `EXTERNAL` strategy. An unresolved
duplicate group blocks modification.

When an execution arrives for an order the adapter does not track, including such a duplicate, the
adapter holds the fill and queries the order's details and executions. It then reports the order
together with its real fills, so the engine creates the order at its full quantity. The query is
bounded by `request_timeout` and at most 3 seconds, below the live node's default
`position_check_threshold_ms` of 5 seconds. If the query fails, returns nothing, or times out, the
adapter logs a warning and forwards the held fills unchanged.

With `strategy_only=True` (the default), the strategy issues individual cancellations for its own orders. With
`strategy_only=False`, cancel-all is instrument-wide within the selected account and side. A side-filtered
cancel-all skips duplicate orders whose broker side is still unknown. Canceling the original order also
considers its known working duplicates.

The adapter cancels only uniquely bound routes owned by the configured API client. Ambiguous or unbound orders
remain explicitly unresolved and require TWS binding or operator action. One cancellation confirmation does
not establish group completion.

Risk checks and execution use the same account routing. The risk engine denies an order whose
account is unresolved rather than skipping account checks.

### Execution order flow

The execution client is split along message direction: outbound commands (submit, modify, cancel), inbound
venue updates, combo-fill assembly, and account streams are separate modules sharing one order-state owner.
That owner holds the client-to-venue ID maps, active orders, and a bounded terminal-order cache behind a
single lock. The terminal cache absorbs IB's execution replays after a reconnect. Thus, a completed order's
re-sent fills deduplicate instead of duplicating. The client converts each Nautilus order once, applies
optional IB tags, and then submits it through `ibapi`.

```mermaid
sequenceDiagram
    participant EE as ExecutionEngine
    participant C as Commands
    participant T as Order state
    participant IB as ibapi client
    participant U as Updates
    EE->>C: SubmitOrder
    C->>T: track order
    C->>IB: submit converted order
    IB-->>U: openOrder / orderStatus
    U->>T: mark accepted
    U-->>EE: OrderAccepted
    IB-->>U: order-bound error notice
    U->>T: resolve ID, check state
    U-->>EE: OrderRejected or OrderModifyRejected
    IB-->>U: executionData + commissionReport
    U->>T: deduplicate, update fill progress
    U-->>EE: OrderFilled
```

```mermaid
flowchart TD
    Command[Submit or modify command] --> Ready{Client ready}
    Ready -->|no| Denied[Emit denial event]
    Ready -->|yes| Transform[Transform Nautilus order]
    Transform --> Submit[Submit through ibapi]
    Submit --> Track[Record order state]
    Track --> Updates[Order and execution updates]
    Updates --> Pair[Pair execution with commission]
    Pair --> Deduplicate[Deduplicate fill]
    Deduplicate --> Event[Emit Nautilus event]
```

Every engine-visible order event originates from venue evidence on the update stream: `OrderAccepted` requires
an order status or open-order message, never local send success. An order-bound IB error notice resolves
against tracked orders and is handled by order state.

Before acceptance, an order rejection code in `[200, 399]` emits a terminal `OrderRejected`. Any other error
code triggers a venue query. The order is rejected only when IB lists it neither as open nor as completed. IB
also sends such codes for working orders (10349 sets the time in force from an order preset). A presence query
that fails, times out, or ends early leaves the order working.

After acceptance, a notice emits `OrderModifyRejected` when a modify is pending or `OrderCancelRejected` when
a cancel is pending. Otherwise, it triggers a venue presence query rather than a terminal event. IB reports
modify rejections with the same codes while the original order keeps working, so the query prevents a false
terminal event.

Warning codes in `[2100, 2169]`, warning-form order messages (code 399 with a `Warning:` line), and the cancel
confirmation (202) never terminalize an order. The global notice stream handles error frames that cannot be
routed to an individual request or order.

Ambiguous command outcomes resolve through a venue query. It recovers missed fills from execution history
before inferring any terminal state. Thus, a fill can never be misreported as a cancellation. Cancel-all
prefers the tracked TWS order ID over the permanent ID, which lets the originating client cancel its own live
orders without a cross-client lookup.

## Data capabilities

| Nautilus data type | Live subscribe | Historical request | Notes                                     |
| ------------------ | -------------- | ------------------ | ----------------------------------------- |
| Instrument         | No             | Yes                | Startup loading and explicit requests.    |
| Quote tick         | Yes            | Yes                | Tick-by-tick or batched `reqMktData`.     |
| Trade tick         | Yes            | Yes                | Tick-by-tick live and historical trades.  |
| Bar                | Yes            | Yes                | External time bars.                       |
| Book delta         | Yes            | No                 | Market depth with book clear on recovery. |
| Index price        | Yes            | No                 | Index price events.                       |
| Option greeks      | Yes            | No                 | Greeks plus option open interest.         |

Set `batch_quotes=False` to prefer tick-by-tick bid/ask subscriptions. The client falls back to
`reqMktData` when tick-by-tick quotes are unavailable, and BAG spread quotes always use
`reqMktData`. `ignore_quote_tick_size_updates=True` filters quote events whose only change is size.

The quote cache assembles bid and ask updates into complete quote ticks. IB no-quote sentinels
(price `-1` without a size, or a zero price with zero size) are filtered before ticks are built
and clear the affected book side, so a one-sided market emits nothing rather than stale values.
For a contract with a price magnifier, IB sends the `-1` multiplied by it (`-100` for a ZC
option), and the adapter filters that the same way.
Genuine zero and negative prices, including a `-1` price with a size, which calendar spreads
produce routinely, flow through.

IB reports IDEALPRO prices in steps finer than a pair's `minTick`, which is the pair's price
increment. The adapter rounds a pair's bid prices down and its ask prices up to the increment, so
a published bid is never above IB's bid, a published ask is never below IB's ask, and a quote IB
sends unlocked never locks or crosses. This applies to quotes, historical bid and ask ticks, and
the prices of bid and ask bars. Every other price (trades, midpoint, last and index prices, and the
bars built from them) rounds to the nearest increment, with ties going to the even multiple. Order
book levels are not rounded, because two IB levels could round to one price. Other instruments are
not rounded.

For historical data, `HistoricalInteractiveBrokersClient` accepts an instrument provider and data
client config. Constructing this Python client connects immediately, so keep it behind the same
explicit run gate as the request:

```python
from nautilus_trader.adapters import interactive_brokers as ib


provider_config = ib.InteractiveBrokersInstrumentProviderConfig()
provider = ib.InteractiveBrokersInstrumentProvider(provider_config)
config = ib.InteractiveBrokersDataClientConfig(
    host="127.0.0.1",
    port=7497,
    client_id=180,
    market_data_type=ib.MarketDataType.DELAYED,
    instrument_provider=provider_config,
)

# This constructor connects to TWS or IB Gateway.
client = ib.HistoricalInteractiveBrokersClient(provider, config)
```

| Method                | Selectors and controls                                                                                                                                       |
| --------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `request_instruments` | Accepts Nautilus instrument IDs, IB contract dictionaries, or both.                                                                                          |
| `request_bars`        | Accepts bar specification strings, an end time, and either a start time or IB duration string; contracts or instrument IDs select the instruments.           |
| `request_ticks`       | Accepts `IbHistoricalTickType.TRADES` or `BID_ASK`, a bounded time range, contracts or instrument IDs, regular-hours filtering, timeout, and a result limit. |

Historical tick requests need both a start and an end time. They page backward from the end time, with a
default cap of 10,000 ticks when no limit is given. They send only an end bound because IB misinterprets
requests with both bounds. They deduplicate the boundary second that IB's second-resolution end encoding
re-delivers. When one second holds a full page and the window cannot retreat, the request stops with a warning
instead of looping.

A bar request with a start time returns the bars closing within `[start, end]`. The adapter fetches it in one
request, or for one-second bars in consecutive requests of at most `2000 S`, IB's limit for that bar size. IB's
pacing rules refuse six or more requests for one contract within two seconds, so a one-second range over about
10,000 seconds can fail. On an IB request error, the historical client returns the error. The data client skips
a page when IB explicitly reports that the query returned no data. Other request errors return
`DataRequestFailed` with the bars fetched so far.

Historical trade ticks with IB's zero size are skipped before constructing the positive-quantity Nautilus
type. Other invalid conversions still fail the request.

IB controls pacing, available history, supported bar sizes, and regular-trading-hours filtering.
For continuous futures, IB rejects an explicit bar end time. The adapter omits it and requests one
duration segment anchored to the request time, so the result can fall outside the requested start
and end range.

### Catalog write-back

Historical and instrument requests on the data client report whether IB returned everything requested. The data
client turns this coverage into one of three events:

| Coverage   | Condition                                                                       | Event                                      |
| ---------- | ------------------------------------------------------------------------------- | ------------------------------------------ |
| Complete   | Quote and trade paging reached `start`, or bar requests covered `[start, end]`. | Completed `DataResponseEnvelope`.          |
| Failed     | A request, a download, a stream item, or a row conversion failed.               | `DataRequestFailed` with the rows fetched. |
| Unverified | Any other result.                                                               | Plain `DataResponse`.                      |

A window that did not fail is unverified when the request has no `start` or sets `limit`, when tick paging found no
older ticks before `start` or could not move its end back, and for bar requests by IB duration, including continuous
futures. Bars of a price type IB does not serve itself, such as `MARK`, are unverified too: IB returns trade prices
for them, which a catalog would store under the requested price type. A window is also unverified unless it is final:

- **Regular trading hours**: with `use_regular_trading_hours=True`, the default, IB returns only regular-hours data,
  and a catalog does not record that filter. Set it to `False` on clients that write back to a catalog.
- **Recent data**: the window must end at least one minute before the request starts, and for bars longer than a
  minute at least one bar before it. IB still adds ticks to the current second and builds the current bar, and its
  historical data can lag the market. The data engine sets a missing `end` to the current time, so set `end` at
  least that far in the past to write back.

Ticks dropped by design do not fail a request: trades without a size or with a zero size, and ticks whose size the
instrument's size precision cannot hold. If ibapi reports that its subscription buffer dropped messages
(`SUBSCRIPTION_LAG_CODE`), the data client stops paging and returns `DataRequestFailed` with the quote or
trade ticks it received before the notice.

The data client expects `HistoricalDataEnd` on every bar page. For a bounded request, the reported start and end
must cover the whole page. If the marker is missing or its bounds fall short, paging stops and `DataRequestFailed`
includes usable bars from the current and earlier pages. When IB reports `HMDS query returned no data` (code 162),
the data client continues to the next page. It returns a plain response for that window because IB did not confirm
the page bounds. Other HMDS errors, including pacing and permission failures, still stop the request.

Only a complete window is written back to a catalog when the request sets `params={"update_catalog": True}`. The data
engine rejects a request that sets both `update_catalog` and `limit`. See
[catalog write-back](../concepts/data/catalog.md#reading-data).

Use `params={"force_instrument_update": True}` to route an instrument refresh past the catalog and to IB.
The adapter also accepts a string flag on requests it receives. A forced `request_instrument` completes only
when TWS supplies the requested definition. If the lookup fails after receiving it, `DataRequestFailed`
includes that definition. The adapter rebuilds generic spreads from freshly loaded legs and returns
them without catalog write-back.

A forced `request_instruments` refresh returns the definitions received for the requested contracts.
Without an explicit contract list, it refreshes the instruments already known to the live provider for
the requested venue. When IB has qualified a contract, the refresh uses its IB contract ID, currency and exchange,
including on a bounded lookup. A forced batch skips catalog write-back. For a request with `start` or `end`,
the adapter keeps current IB definitions available to the caller. It only permits catalog write-back
if every returned definition's `ts_init` falls within the requested bounds, inclusive.
A bounded lookup uses a temporary provider and leaves the live provider's disk cache untouched.

An invalid `ib_contracts` value or a contract specification that fails to parse, fails to load, or produces no
instruments fails the request. A `conId` must be a JSON integer in the range 0 to 2147483647. Zero means
unspecified and requires another contract selector (for example, a symbol). If a spec fails, the response
includes instruments loaded from the other specs and any usable rows from the failed spec. A row with an
invalid price increment fails individually, and later valid definitions still appear in the response.
When the request specifies a venue, only instruments with that Nautilus venue appear in the response.

## Execution capabilities

### Order types

| Nautilus order type    | IB order type       | Price inputs                          |
| ---------------------- | ------------------- | ------------------------------------- |
| `MARKET`               | Market              | None.                                 |
| `LIMIT`                | Limit               | Limit price.                          |
| `MARKET_TO_LIMIT`      | Market to limit     | None.                                 |
| `STOP_MARKET`          | Stop                | Trigger price.                        |
| `STOP_LIMIT`           | Stop limit          | Limit and trigger prices.             |
| `MARKET_IF_TOUCHED`    | Market if touched   | Trigger price.                        |
| `LIMIT_IF_TOUCHED`     | Limit if touched    | Limit and trigger prices.             |
| `TRAILING_STOP_MARKET` | Trailing stop       | Trailing offset and optional trigger. |
| `TRAILING_STOP_LIMIT`  | Trailing stop limit | Limit and trailing offsets.           |

For individual contracts, including spread legs loaded from IB, `instrument.info["orderTypes"]`
contains a comma-separated list of the order types IB reports. `ALGO` is a hint that the contract
may support algo orders. Adaptive eligibility also depends on the specific order.

Instruments restored from a provider cache written before this update lack `orderTypes`.
To populate the field after upgrading, move the existing cache file (`cache_path`) aside and
reload the instruments from IB.

The adapter maps `DAY`, `GTC`, `IOC`, `FOK`, `GTD`, and `AT_THE_OPEN` time in force values. A market
or limit order with `AT_THE_CLOSE` becomes the corresponding market-on-close or limit-on-close IB
order. GTD orders include their Nautilus expiry time in the IB order.

The adapter rejects post-only and reduce-only orders. Quote quantity is valid only for inverse
instruments, and only on BUY `MARKET` orders, which IB sizes by `cashQty` (IB rejects a cash
quantity on any other order type with error 10244). Trailing orders support price offsets and
basis-point offsets, which IB receives as a trailing percent. These checks, and any order the
adapter cannot resolve or transform for IB, emit coded `OrderDenied` reasons before the adapter
sends an order to IB.

### Commands and order attributes

| Capability        | Support | Notes                                                        |
| ----------------- | ------- | ------------------------------------------------------------ |
| Submit order      | Yes     | Single orders and generic spreads.                           |
| Submit order list | Yes     | Includes bracket and linked orders.                          |
| Modify order      | Yes     | Quantity, price, trigger, and IB parameter updates.          |
| Cancel order      | Yes     | Uses tracked venue order state.                              |
| Cancel all orders | Yes     | Scoped through the execution client.                         |
| Query order       | Yes     | Checks open orders, then executions before inferring cancel. |
| Mass status       | Yes     | Orders, fills, and positions.                                |

Brackets from `OrderFactory::bracket()` make the take-profit and stop-loss legs reduce-only by
default, so the adapter denies the whole order list. Set `tp_reduce_only` and `sl_reduce_only` to
`false` to submit the bracket to IB.

:::warning
Exits that are not reduce-only give up the reduce-only guarantee. IB does not cancel bracket exits
when another order closes the position, so a later exit fill opens a position in the opposite
direction. Cancel the remaining exits before closing the position separately.
:::

Pass `params={"exchange": "IEX"}` to submit, submit-list, or modify commands to override the
cached contract exchange for that command. An omitted or empty value retains the cached exchange.

IB accepts a new trailing stop price only together with a new trailing amount (error 10067). A
modify that sets a trailing stop's trigger must pass `params={"trailing_offset": <offset>}` in the
order's offset units: a price amount for `PRICE` offsets, or basis points for `BASIS_POINTS`
offsets. An offset equal to the current one is rejected by IB, and a trigger modify without the
parameter is rejected before it is sent.

IB-specific order fields use a tag prefixed with `IBOrderTags:` followed by a JSON object. Keys use
the `ibapi` order field names in snake case or lower camel case. Unknown fields fail the order
conversion. The adapter normalizes `order_type`, `tif` or `timeInForce`, `action`, `oca_type`,
`trigger_method`, `origin`, `short_sale_slot`, `volatility_type`,
`reference_price_type`, `rule_80_a`, `open_close`, and `NonGuaranteed`. Active, stop, cancel, manual,
and good-till timestamps use `%Y%m%d %H:%M:%S UTC`.

The adapter tracks each order by its IB order ID and reference, and checks each execution against the order
side. Thus, tags cannot set `orderId`, `clientId`, `permId`, `orderRef`, `totalQuantity`, `cashQty`,
`parentId`, or `transmit`. A tagged `action` must keep the order side: a SELL order may use `SSHORT` or
`SLONG`, but not `BUY`. Such a tag fails the order conversion.

The optional `conditions` array accepts these shapes:

| Condition        | Required fields | Optional fields and defaults                                                |
| ---------------- | --------------- | --------------------------------------------------------------------------- |
| `price`          | None            | `conId=0`, `exchange="SMART"`, `price=0`, `isMore=True`, `triggerMethod=0`. |
| `time`           | None            | `time=""`, `isMore=True`.                                                   |
| `margin`         | None            | `percent=0`, `isMore=True`.                                                 |
| `execution`      | `symbol`        | `secType="STK"`, `exchange="SMART"`.                                        |
| `volume`         | None            | `conId=0`, `exchange="SMART"`, `volume=0`, `isMore=True`.                   |
| `percent_change` | None            | `conId=0`, `exchange="SMART"`, `changePercent=0`, `isMore=True`.            |

Every condition accepts `conjunction="and"` or `"or"`. The default is `"and"`.

### Account state

On connect and on each account query, the execution client reads one `reqAccountSummary`
snapshot for the configured account and maps its tags to typed balances and margins. It then
reads one `reqAccountUpdates` snapshot for the same account and cancels that stream once IB
signals the download end. Every raw tag and key from both snapshots lands in `AccountState.info`
under its IB name, so values IB publishes only on `updateAccountValue` (for example
`PostExpirationExcess` and `PostExpirationMargin`) are readable from Python alongside the summary
tags such as `TotalCashValue`. A key reported once per currency keeps the last value IB sends.

The account has no base currency by default and keeps one balance per currency. Set `base_currency`
to the account's base currency, the currency IB reports the summary tags in, for a single-currency
account. The portfolio then converts P&L in other currencies with exchange rates from the cache, as
for any account with a base currency. The client logs an error if IB reports a balance in another
currency.

## Reconciliation

Mass status requests query three independent IB sources:

- Open and completed orders produce order status reports.
- Executions paired with commission reports produce fill reports.
- Account positions produce position status reports.

An execution without its commission report produces no fill report, and the adapter logs a warning. A fill
report request fails when such an execution falls within its filters, so a position check does not
synthesize the fill while it is pending. Startup requires an affected order to be confirmed terminal
before omitting it and its fills. A completed account-specific position snapshot establishes that an
omitted contract is flat, including each leg of a deferred spread. Startup checks that exposure and
average cost stay stable through order and fill collection. Reconciliation uses the position
reports and the other orders to restore the position or leave it unresolved. A bounded mass status
reports the history as incomplete. This recovery requires position reconciliation for the affected
instruments. When position reports are filtered out, startup cannot restore or verify their exposure.

Position updates do not create synthetic order status reports. If IB returns a position without
matching order or fill history, the execution engine can adopt the position from the position report
alone by creating its internal reconciliation fill. This preserves the report boundary: the adapter
reports venue state, while the engine owns inferred state needed to reconcile its cache.

IB's position average cost includes commissions, while a position rebuilt from fills averages their prices.
The adapter replays an instrument's fills, including the leg executions of combo orders, from the quantity
held before the fill window. When the replay passes through flat or flips, the position report carries the
average price of the fills after the last crossing, so a position held across a restart reconciles.

Fills that share a timestamp have no known execution order. If such a group mixes sides or flips, the entry
price stays unknown until a later fill opens from flat or flips.

The replay infers the quantity held before the window, so a missing execution would change the result. The
report carries the replayed entry price only when both conditions hold:

- Every execution of the instrument was parsed.
- The price reproduces IB's average cost.

For this check, the expected average cost is the entry price plus opening commissions per unit for a long. For
a short, it is the entry price minus those commissions. A lot opened by a flip carries no commission.

Otherwise the report keeps IB's average cost, rounded to the instrument's price precision. The report
sets `avg_px_open_precision` to that precision, so average-price comparisons allow one unit at that
precision in addition to the default 0.01% relative tolerance. For price precision 2, the extra allowance
is 0.01. This lets a cached fill-price average reconcile with IB's commission-inclusive average cost
even after the entry fills leave the lookback window. Larger differences remain unresolved if recovery
cannot restore the reported average.

When the report carries this precision and the cached average matches within that allowance, same-side
quantity increases and reductions use the cached average as the reconciliation fill price. This
preserves the cached entry average instead of inferring a price from the small average-cost difference.
Opening from flat or flipping the position uses the reported average cost. Outside the allowance,
same-side increases use a price calculated to reach the reported average, while reductions use the
reported average cost and leave the remaining entry average unchanged.

When replayed fills replace IB's average cost, the adapter clears `avg_px_open_precision`. Comparisons
then use the relative tolerance without the extra rounding allowance. The same-side preservation rule
above no longer applies.

On connect, the execution client resolves the instrument of every open position in the account. It publishes
any instrument absent from the cache. Thus, a position in a contract outside the provider's `load_ids` still
recovers at startup instead of aborting the node.

For a pending-cancel order missing from the open-orders snapshot, the adapter checks execution
history before emitting a canceled event. Replayed executions are deduplicated after terminal order
state is evicted, including generated spread-leg fills.

Set `track_option_exercise_from_position_update=True` only when position changes should drive option
exercise tracking. This setting does not restore synthetic position-derived order reports.

After a restart, orders a previous session left working return as open external orders. IB's `PreSubmitted`
status, used for example while an order waits for its `goodAfterTime`, maps to `ACCEPTED`. The execution
client resolves each restored order's IB order ID from its `PERM-` venue order ID and tracks it, so later IB
status updates, fills, and cancels reach the owning strategy. Filled orders from the previous session
reconcile from their real executions. The adapter reports no price for market-type orders, so reconciliation
never infers a fill at price 0.

Replies to execution queries (`reqExecutions`) also arrive on IB's order update stream. The adapter
treats only unsolicited execution details there as live fills, so startup and periodic execution
queries do not apply the same fills again.

A live fill waits for a confirmed commission report, except a combo-level fill, which carries no commission.
IB sometimes sends a placeholder commission before it sends the fee.
If the report has not arrived after about 5 seconds, the adapter uses zero commission as a fallback.
For an untracked order, a fee received during order recovery can still be included before the adapter
forwards the fill. Once a fill goes out with zero commission, a real fee that arrives later triggers a
warning. The emitted fill cannot be amended.

## Symbology and instruments

`InteractiveBrokersInstrumentProviderConfig.symbology_method` selects one of two public methods:

| Method                       | Use                                                       |
| ---------------------------- | --------------------------------------------------------- |
| `SymbologyMethod.SIMPLIFIED` | Readable IDs for normal instrument lookup and examples.   |
| `SymbologyMethod.RAW`        | IDs that retain the IB security type for explicit lookup. |

One symbology value built from this setting drives every mapping site in the adapter, so data,
execution, and provider paths always resolve identical IDs. Raw symbology (`AAPL=STK.SMART`) preserves
the IB security type and supports local symbols that simplified rules cannot express, such as complex
international listings. Standard futures year suffixes are normalized under both methods.

Standard futures and futures-option codes use two-digit years by default, such as `YMM26.XCBT`
and `YMM26 C45000.XCBT`. Futures-option underlying codes use the same year digits. The instrument's
`raw_symbol` keeps the native IB symbol.

Rust APIs use `nautilus_model::identifiers::futures::FuturesYearDigits::{One, Two}`, with `Two` as the
default. Python configuration keeps the integer values `1` and `2`.

When using Databento data with Interactive Brokers execution, set `futures_year_digits` to the same
value in both adapters so their instrument IDs match.

After upgrading, either set `futures_year_digits=1` on `InteractiveBrokersInstrumentProviderConfig` or
re-import existing data into a separate catalog, rebuild instrument caches, and update configured instrument IDs. Renaming catalog files does not change
IDs stored in records.

Keep `futures_year_digits=1` until working orders are canceled and positions opened with one-digit IDs are
closed. Rebuild cached trading state before switching to two-digit IDs.

Simplified stock IDs keep IB's share-class space by default, such as `BRK B.XNYS`, which matches
Databento's IDs. Set `share_class_space=False` on `InteractiveBrokersInstrumentProviderConfig` to retain
existing hyphenated IDs such as `BRK-B.XNYS`. Rebuild instrument caches after changing it, since cached
contracts keep the IDs they were loaded with.

The symbology method controls symbol conversion. Venue selection is a separate step with this
precedence:

1. CFD and commodity contracts use the adapter pseudo-venues `IBCFD` and `IBCMDTY`.
1. A matching `symbol_to_mic_venue` prefix wins for other security types.
1. Stock primary exchange and a compatible cached venue take precedence over SMART routing.
1. Contract details can supply a non-SMART valid exchange.
1. `convert_exchange_to_mic_venue=True` converts a known exchange to its MIC.
1. The remaining IB exchange value becomes the venue.

```mermaid
flowchart TD
    A{CFD or commodity contract?} -- yes --> P[Pseudo-venue IBCFD or IBCMDTY]
    A -- no --> B{symbol_to_mic_venue prefix match?}
    B -- yes --> M[Configured MIC venue]
    B -- no --> C{Stock primary exchange with compatible cached venue?}
    C -- yes --> S[Primary exchange venue]
    C -- no --> D{Contract details supply a non-SMART valid exchange?}
    D -- yes --> E[Contract details exchange]
    D -- no --> F{convert_exchange_to_mic_venue and known exchange?}
    F -- yes --> G[Converted MIC venue]
    F -- no --> H[Remaining IB exchange value]
```

The pseudo-venues are part of the adapter namespace under both symbology methods. For example, simplified
symbology can produce `IBDE30.IBCFD` or `XAUUSD.IBCMDTY`, while raw symbology adds the security type to the
symbol. These venues take precedence over `symbol_to_mic_venue` and `convert_exchange_to_mic_venue`. They do
not describe a separate IB routing mechanism.

Use the same provider config for data and execution clients so both resolve identical IDs. Startup
`load_ids` and `load_contracts` are required entries: client initialization fails if a configured
instrument cannot be resolved.

### Provider configuration

| Option                          | Default      | Purpose                                                 |
| ------------------------------- | ------------ | ------------------------------------------------------- |
| `symbology_method`              | `SIMPLIFIED` | Select simplified or raw symbol conversion.             |
| `futures_year_digits`           | `2`          | Use two-digit years, or `1` for existing futures IDs.   |
| `share_class_space`             | `True`       | Keep share-class spaces (`BRK B`), or use `BRK-B`.      |
| `load_ids`                      | Empty        | Load Nautilus instrument IDs at startup.                |
| `load_contracts`                | Empty        | Load IB contract dictionaries at startup.               |
| `min_expiry_days`               | `None`       | Minimum relative expiry for chain loading.              |
| `max_expiry_days`               | `None`       | Maximum relative expiry for chain loading.              |
| `build_options_chain`           | `None`       | Override option chain construction.                     |
| `build_futures_chain`           | `None`       | Override futures chain construction.                    |
| `cache_validity_days`           | `None`       | Lifetime of persisted instrument data.                  |
| `convert_exchange_to_mic_venue` | `False`      | Convert known IB exchanges to MIC venues.               |
| `symbol_to_mic_venue`           | Empty        | Override venues for matching symbol prefixes.           |
| `filter_sec_types`              | Empty        | Exclude selected IB security types.                     |
| `filter_callable`               | `None`       | Apply a Python callable by fully qualified import path. |
| `cache_path`                    | `None`       | Persist the instrument cache at the selected path.      |

Contract dictionaries use IB field names. Chain bounds are days from the request date:

```python
from nautilus_trader.adapters import interactive_brokers as ib


provider_config = ib.InteractiveBrokersInstrumentProviderConfig(
    load_contracts=[
        {
            "secType": ib.IbSecurityType.STOCK.as_str(),
            "symbol": "SPY",
            "exchange": "SMART",
            "primaryExchange": "ARCA",
            "build_options_chain": True,
            "min_expiry_days": 7,
            "max_expiry_days": 45,
        },
        {
            "secType": ib.IbSecurityType.CONTINUOUS_FUTURE.as_str(),
            "symbol": "ES",
            "exchange": "CME",
            "build_futures_chain": True,
            "min_expiry_days": 30,
            "max_expiry_days": 180,
        },
    ],
)
```

Without a chain flag, `CONTFUT` represents IB's continuous future. IB limits continuous futures to historical
data. They do not support live subscriptions or orders.

### Generic spreads

Build spread IDs with `new_generic_spread_id`. Do not format their leg grammar by hand. All legs must use the
same venue, and the ratio sign selects the IB leg action:

```python
from nautilus_trader.model import new_generic_spread_id


spread_id = new_generic_spread_id(
    [
        (long_leg.id, 1),
        (short_leg.id, -1),
    ],
)
```

Load the leg instruments before requesting the spread. The provider qualifies each leg, constructs
the IB BAG contract, and caches the resulting spread instrument before data subscription or order
submission.

Spread executions come back from IB as a combo-level fill for the spread order and one execution per leg. Each
leg execution becomes an `OrderFilled` event on the leg instrument under the spread order's strategy. It has a
`-LEG-` client order ID. The execution engine applies it to the leg position without an order of its own. IB
sends commission reports for the leg executions only, so the combo-level fill carries zero commission.

On connect, the execution client loads and publishes the spread and leg instruments of every open or completed
combo order, so startup reconciliation restores those orders even when the node does not load the spread
itself. Startup fill reports hold each combo order's combo-level fills. Its leg executions are left out, and
the leg positions reconcile from IB's position reports.

### Price magnifier

IB prices some contracts in a sub-unit of their currency, such as CBOT grains in cents and LSE
stocks in pence, and reports a `priceMagnifier` for them (100 for both). The adapter divides every
price IB reports for such a contract by the magnifier (market data, historical data, fills, and
order reports), and multiplies the prices of orders it sends by it. Nautilus prices are therefore
in the contract's currency, so a ZC bar IB reports at 486.25 is 4.8625, and `price * multiplier`
is the contract value. IB's `minTick` is already in the contract's currency, so the instrument's
price increment is the `minTick` as reported. A magnified option's strike is divided by the
magnifier too. Prices given in `IBOrderTags` (for example `starting_price`, `stock_ref_price`,
`discretionary_amt`, and `delta_neutral_aux_price`) and in order conditions are passed to IB as
given, in IB's units, so a magnified contract's tag or condition price is the price IB reports for
it, not the Nautilus price.

Position average cost is a price in the contract's currency times the multiplier, so the adapter
divides it by the multiplier only. IB reports a magnified option's computation (the underlying price
and the greeks) in the contract's currency already, so the adapter publishes it unchanged.

The execution client needs an instrument's magnifier before it submits or modifies an order for it.
When its provider has not loaded the instrument, for example one a data client loaded after the
execution client was created, the client takes the contract and magnifier from the instrument in
the cache, or else requests the contract details from IB and waits up to `request_timeout` for
them. It emits `OrderDenied` or `OrderModifyDenied` when neither supplies the magnifier in time.
An order canceled while it waits, singly or by a cancel-all, is canceled in the client and never
reaches IB. Canceling one order of a waiting order list stops the whole list, and the client
denies the list's other orders.

#### Upgrading with magnified contracts

Earlier versions converted a magnified contract's prices differently on each path. Before
upgrading a node that trades or records contracts with a magnifier above 1:

- **Flatten positions and cancel working orders in those contracts.** Earlier versions reported
  fills and order prices at the magnifier squared times the price this version reports, reported
  position average prices divided by the magnifier, and divided the prices of orders they sent by
  it. A position opened before the upgrade and closed after it, or an order placed before it and
  modified after it, mixes the two scales.
- **Rebuild cached magnified options.** A magnified option's strike is now divided by the magnifier,
  but an option instrument cached by an earlier version loads unchanged and keeps its strike in
  IB's units beside prices in the contract's currency. Delete the provider's instrument cache file
  (`cache_path`), and remove those instruments from any cache database the node loads instruments
  from, so the adapter loads them again from IB. Other instruments are unchanged: their price
  increment is IB's `minTick` in both versions.
- **Convert recorded live data, not history.** Data from history requests (`request_bars`,
  `request_quotes`, `request_trades`, and `HistoricalInteractiveBrokersClient`) and index prices
  were already divided by the magnifier, so they match this version. Data recorded from
  subscriptions was not: divide tick-by-tick quotes by the magnifier squared, and other quotes,
  trades, bars, and order book data by the magnifier. Recorded fills, orders, and positions follow
  the scales in the first item.

## Configuration reference

### Data client

| Option                           | Default                   | Purpose                                                                     |
| -------------------------------- | ------------------------- | --------------------------------------------------------------------------- |
| `host`                           | `127.0.0.1`               | TWS or IB Gateway host.                                                     |
| `port`                           | `4002`                    | TWS or IB Gateway socket port.                                              |
| `client_id`                      | `1`                       | IB API client ID.                                                           |
| `use_regular_trading_hours`      | `True`                    | Restrict requests to regular trading hours.                                 |
| `market_data_type`               | `MarketDataType.REALTIME` | Select real-time, frozen, delayed, or delayed-frozen data.                  |
| `ignore_quote_tick_size_updates` | `False`                   | Filter quote changes that update only size.                                 |
| `connection_timeout`             | `300` seconds             | Set the socket connection timeout.                                          |
| `request_timeout`                | `60` seconds              | Set the IB request timeout.                                                 |
| `handle_revised_bars`            | `False`                   | Publish every revision of an open bar instead of each completed bar once.   |
| `batch_quotes`                   | `True`                    | Prefer `reqMktData` for quote subscriptions.                                |
| `all_last_trades`                | `True`                    | Include AllLast trades; set `False` to request Last trades only.            |
| `subscription_idle_timeout_secs` | `None`                    | Emit a custom-data event after this many seconds without subscription data. |
| `max_reconnect_attempts`         | `None`                    | Bound ibapi's automatic reconnect attempts.                                 |
| `instrument_provider`            | Default provider config   | Configure contract and instrument loading.                                  |
| `dockerized_gateway`             | `None`                    | Reserved and rejected; start the gateway separately.                        |

With `handle_revised_bars=False`, a bar IB keeps up to date is published once it completes. IB
revises the open bar every 5 seconds and sends its final values about half a second after the bar
closes, so the bar is published when that update arrives. If none arrives, because the last 5
seconds had no trades, the bar is published 2 seconds after its close or on the next bar's first
update, whichever comes first.

When `subscription_idle_timeout_secs` is set, each live subscription emits
`InteractiveBrokersSubscriptionIdle` once per interval of inactivity. A new market-data update rearms the
notification. Subscribe to `DataType("InteractiveBrokersSubscriptionIdle")` through the message bus to receive
these events in `on_data`. Each event identifies the data client, instrument, subscription, timeout, and last
local data receipt time. A quiet instrument or closed market can also trigger an event. Inactivity alone does
not restart a subscription.

### Execution client

| Option                                       | Default                 | Purpose                                              |
| -------------------------------------------- | ----------------------- | ---------------------------------------------------- |
| `host`                                       | `127.0.0.1`             | TWS or IB Gateway host.                              |
| `port`                                       | `4002`                  | TWS or IB Gateway socket port.                       |
| `client_id`                                  | `1`                     | IB API client ID.                                    |
| `account_id`                                 | `None`                  | Raw IB account code such as `DU123456`.              |
| `base_currency`                              | `None`                  | Account base currency; `None` is multi-currency.     |
| `connection_timeout`                         | `300` seconds           | Set the socket connection timeout.                   |
| `request_timeout`                            | `60` seconds            | Set the IB request timeout.                          |
| `fetch_all_open_orders`                      | `False`                 | Request all open orders visible to the session.      |
| `track_option_exercise_from_position_update` | `False`                 | Track option exercise through position updates.      |
| `max_reconnect_attempts`                     | `None`                  | Bound ibapi's automatic reconnect attempts.          |
| `instrument_provider`                        | Default provider config | Configure contract and instrument loading.           |
| `dockerized_gateway`                         | `None`                  | Reserved and rejected; start the gateway separately. |

### Dockerized gateway

| Option            | Default                            | Purpose                                                              |
| ----------------- | ---------------------------------- | -------------------------------------------------------------------- |
| `username`        | `TWS_USERNAME`                     | Set the IB login username.                                           |
| `password`        | `TWS_PASSWORD`                     | Set the IB login password; debug output and serialization redact it. |
| `trading_mode`    | `TradingMode.PAPER`                | Select paper or live login and port mapping.                         |
| `read_only_api`   | `True`                             | Disable order entry through the Gateway API.                         |
| `timeout`         | `300` seconds                      | Bound startup readiness; valid values are `1` through `3600`.        |
| `container_image` | `ghcr.io/gnzsnz/ib-gateway:stable` | Select the container image reference.                                |
| `vnc_port`        | `None`                             | Expose VNC on a port from `5900` through `5999`; `None` disables it. |

`DockerizedIBGateway` exposes asynchronous and blocking `start`, `safe_start`, and `stop` methods,
plus `container_status`. The safe start variants reuse a ready container, wait for a starting one to
log in, and replace an unhealthy one. A running container that never logs in is not replaced: the
call fails at the timeout, and `stop` removes it.

## Python enum reference

All public Python enum names use `SCREAMING_SNAKE_CASE`. IB conversion enums expose `as_str()` or
`as_i32()` when callers need the corresponding wire value.

### Connection, contracts, and instruments

| Enum                                | Purpose and key members                                                                                                                                |
| ----------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `ContainerStatus`                   | Gateway lifecycle: `NO_CONTAINER`, `CONTAINER_CREATED`, `CONTAINER_STARTING`, `CONTAINER_STOPPED`, `NOT_LOGGED_IN`, `READY`, or `UNKNOWN`.             |
| `MarketDataType`                    | Subscription mode: `REALTIME`, `FROZEN`, `DELAYED`, or `DELAYED_FROZEN`.                                                                               |
| `SymbologyMethod`                   | Instrument ID mapping: `SIMPLIFIED` or `RAW`.                                                                                                          |
| `TradingMode`                       | Gateway login mode: `PAPER` or `LIVE`.                                                                                                                 |
| `IbSecurityType`                    | IB contract types: stock, option, future, continuous future, index, futures option, FX, spread, warrant, bond, commodity, news, fund, crypto, and CFD. |
| `IbOptionRight`                     | Option side: `CALL` or `PUT`.                                                                                                                          |
| `IbBondIdentifierKind`              | Bond identifier: `CUSIP` or `ISIN`.                                                                                                                    |
| `IbFundAssetType`                   | Fund asset classification: none, other, money market, fixed income, multi-asset, equity, sector, guaranteed, or alternative.                           |
| `IbFundDistributionPolicyIndicator` | Fund distribution policy: `NONE`, `ACCUMULATION_FUND`, or `INCOME_FUND`.                                                                               |

### Market and historical data

| Enum                     | Purpose and key members                                                                                                 |
| ------------------------ | ----------------------------------------------------------------------------------------------------------------------- |
| `IbHistoricalBarSize`    | Historical bar intervals from one second through one month.                                                             |
| `IbHistoricalTickType`   | Historical ticks: `TRADES` or `BID_ASK`.                                                                                |
| `IbHistoricalWhatToShow` | Historical source such as trades, midpoint, bid, ask, volatility, fee rate, schedule, or adjusted last.                 |
| `IbRealtimeBarSize`      | IB real-time bar size; IB supports `SEC5`.                                                                              |
| `IbRealtimeWhatToShow`   | Real-time bar source: `TRADES`, `MIDPOINT`, `BID`, or `ASK`.                                                            |
| `IbTradingHours`         | Regular or extended trading hours.                                                                                      |
| `IbTickType`             | The full IB numeric tick-field set, including live and delayed prices, sizes, option values, yields, NAVs, and volumes. |

### Orders and conditions

| Enum                     | Purpose and key members                                                                                                  |
| ------------------------ | ------------------------------------------------------------------------------------------------------------------------ |
| `IbAction`               | Order action and execution side: buy, sell, bought, sold, sell short, or sell long.                                      |
| `IbOrderType`            | Native IB order types used by conversion and `IBOrderTags`; direct Nautilus support is limited to the order table above. |
| `IbOrderStatus`          | Native lifecycle status from API pending through submitted, pending cancel, canceled, filled, or inactive.               |
| `IbTimeInForce`          | IB time in force values used for order conversion.                                                                       |
| `IbBuilderTimeInForce`   | Time in force values accepted by IB order builders, including good-till-crossing and opening auction.                    |
| `IbOrderOpenClose`       | Open or close designation.                                                                                               |
| `IbOrderOrigin`          | Customer or firm origin.                                                                                                 |
| `IbShortSaleSlot`        | No short-sale slot, broker, or third party.                                                                              |
| `IbAuctionStrategy`      | Match, improvement, or transparent auction strategy.                                                                     |
| `IbAuctionType`          | Opening, closing, or volatility auction.                                                                                 |
| `IbReferencePriceType`   | Average of NBBO or NBBO.                                                                                                 |
| `IbVolatilityType`       | Daily or annual volatility.                                                                                              |
| `IbRule80A`              | IB Rule 80A account and agency classifications.                                                                          |
| `IbOcaType`              | No OCA, cancel with block, reduce with block, or reduce without block.                                                   |
| `IbTriggerMethod`        | Default, double bid/ask, last, double last, bid/ask, last or bid/ask, or midpoint.                                       |
| `IbLiquidity`            | None, added, removed, routed out, or explicitly unknown liquidity.                                                       |
| `IbComboLegOpenClose`    | Same, open, close, or unknown combo-leg designation.                                                                     |
| `IbLegAction`            | Buy or sell combo-leg action.                                                                                            |
| `IbConditionKind`        | Price, time, margin, execution, volume, or percent-change condition.                                                     |
| `IbConditionConjunction` | `AND` or `OR`.                                                                                                           |
| `IbExerciseAction`       | Exercise or lapse an option.                                                                                             |
| `IbTwapStrategyType`     | Marketable, matching midpoint, matching same side, or matching last.                                                     |
| `IbRiskAversion`         | Get done, aggressive, neutral, or passive.                                                                               |
| `IbArticleType`          | Text or binary news article.                                                                                             |

## Test the adapter

For market data, `examples/live/interactive_brokers/data_tester.py` streams the configured
instrument with the built-in `DataTester` actor, and the Rust equivalent runs with
`cargo run --example ib-data-tester --package nautilus-interactive-brokers --features examples`.
Both connect to a locally running TWS or IB Gateway and place no orders.

The Python examples construct offline by default. Their run flags separate connection from order
submission. The Rust execution tester uses the same boundary:

```bash
# Construct the tester without connecting.
cargo run --example ib-exec-tester \
  --package nautilus-interactive-brokers \
  --features examples

# Connect in dry-run mode. This can subscribe but cannot submit tester orders.
NAUTILUS_IB_ACCOUNT_ID=DU123456 \
NAUTILUS_IB_RUN=1 \
cargo run --example ib-exec-tester \
  --package nautilus-interactive-brokers \
  --features examples

# Submit paper-account stop orders only after the second opt-in.
NAUTILUS_IB_ACCOUNT_ID=DU123456 \
NAUTILUS_IB_RUN=1 \
NAUTILUS_IB_LIVE_ORDERS=1 \
NAUTILUS_IB_EXEC_PROFILE=stop \
cargo run --example ib-exec-tester \
  --package nautilus-interactive-brokers \
  --features examples
```

Available execution profiles are `lifecycle`, `cancel-modify`, `rejection`, `options`, `stop`,
`stop-limit`, `trailing`, `bracket`, and `unsupported-flags`. Run live tests only against an account
and instruments intended for the selected profile.

## Troubleshooting

- Confirm TWS or IB Gateway is running, logged in, and configured for socket API access.
- Confirm the port matches the application and trading mode.
- Confirm no other process uses the same IB API client ID.
- Confirm the account has permission for the requested market data type and instrument.
- Run the ignored connection smoke explicitly when a paper session is available:
  `cargo test -p nautilus-interactive-brokers --test connection -- --ignored`.

For IB error codes, pacing, and connection settings, see the
[official TWS API reference](https://ibkrcampus.com/campus/ibkr-api-page/twsapi-doc/).
