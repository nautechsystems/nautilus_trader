# Interactive Brokers

The Interactive Brokers adapter connects NautilusTrader to Trader Workstation (TWS) or IB Gateway
through the [TWS API](https://ibkrcampus.com/campus/ibkr-api-page/twsapi-doc/). It provides live
market data, execution, instrument discovery, historical requests, and optional management of a
Dockerized IB Gateway.

The Python package includes the adapter. Follow the [installation guide](../getting_started/installation.md),
then use the examples under [`examples/live/interactive_brokers`](https://github.com/nautechsystems/nautilus_trader/tree/develop/examples/live/interactive_brokers/).

## Connect to TWS or IB Gateway

Enable socket API access in TWS or IB Gateway before starting a client. To place orders, also turn on
**Bypass Order Precautions for API Orders** (see
[orders TWS holds for a precaution](#orders-tws-holds-for-a-precaution)).

IB uses these default ports:

| Application | Paper trading | Live trading |
| ----------- | ------------- | ------------ |
| TWS         | `7497`        | `7496`       |
| IB Gateway  | `4002`        | `4001`       |

The `ibapi` transport, pinned to the `wboayue/rust-ibapi` revision in the workspace `Cargo.toml`, requires TWS or
IB Gateway server protocol version **213 or newer**. This is the API protocol version, not the application's
release number. Older servers are unsupported even when their TCP port accepts connections.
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
orders, and never below IB's next valid ID. An ID below the client's partition is moved into it.

IB keeps a next valid ID that it raised above the partition, for example after the client listed every
client's open orders, and refuses every lower ID. The client then numbers its orders from IB's ID and logs
a warning. Those IDs can equal order IDs of another `client_id`, which IB permits.

Connecting fails if the completed orders do not arrive in full within `request_timeout`, since an ID floor
taken from part of them could fall below an ID the client used.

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
gateway.safe_start_blocking(None)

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

The first connect retries while TWS or IB Gateway starts, through ibapi's
`ClientBuilder::connect_retry_for`: a refused port, a connection reset during the handshake, or any
attempt that delivered notice 10141 for the paper trading disclaimer. Attempts are paced like the
reconnect (1, 2, 3, 5 s, and longer) and start until 5 s before `connection_timeout` ends, so the last
attempt has time to report its own error. The connect never waits past `connection_timeout`. A
`connection_timeout` of 5 s or less makes a single attempt. When the retries end after a 10141, the
connect fails with an error that names the notice and says a person must accept the paper trading
disclaimer in the TWS window, since TWS turns away every connect until then. Other errors fail the
connect at once.

Each data stream opens through ibapi's `Client::resubscribing`, which requests the stream again after a transport
reconnect and after a 10182 on keep-up-to-date bars. ibapi delivers a 1101 to its notice stream only, so the
adapter wraps `resubscribing` to request the stream again after a 1101 too, or after a lag of the notice stream,
which may have evicted one. Data from the outage is missing, except bars: real-time bars are back-filled, and
keep-up-to-date bars resume from the last bar sent. One generic stream driver owns this lifecycle policy for
every stream type, so recovery behavior cannot drift between quotes, trades, depth, bars, greeks, and index
prices. TWS resets the session's market-data type to realtime after a
reconnect. The `ibapi` transport sends the configured frozen or delayed mode again before the reconnected session
takes requests, so resubscribed streams keep that mode.

An internet outage leaves the API socket up. TWS reports its data farms broken and later OK, and resumes
market data, tick-by-tick, depth, and real-time bar streams on their own requests, with the missed real-time
bars back-filled. Each stream resumes when its own farm is back, which can come before the 1102, after it, or
with no 1102. A stream on a historical data farm that the 1102 lists as not connected stays silent until that
farm returns, up to 30 s later. Paper TWS showed this for cuts of 15 s to 20 min, none of which ended in a 1101.
These streams therefore keep their requests across farm notices, and a notice such as
10197 on a market-data stream is logged without ending the stream. TWS ends a keep-up-to-date bars request
with error 10182 when its historical data farm breaks, which can come 10 to 64 s after the cut and
reaches only the requests of the farm that broke. That stream waits, with no time limit, until the farm
reports OK (or TWS reports connectivity restored with 1101 or 1102), then requests the bars again from the
last bar it sent. The stream cancels the ended request just before the new request. ibapi also requests the
bars again when the broken farm reports inactive (2107) or when its watch of TWS notices lags. TWS then holds
the new request until the farm is back, so the warning that the request sent no bars within `request_timeout`
can appear although nothing is wrong; the bars arrive when the farm returns. The bars of the outage arrive in the first batch of the new request, and no bar is sent
twice. Without revised bars, the bar forming when the request broke is not published from its pre-outage
values while the stream waits for the farm or the socket. If it has closed by then, its final comes with the
first batch of the new request; if it is still open, it [can miss earlier prices](#data-client). The 10182
can arrive 20 to 50 seconds after the cut, so a bar can close and be published from its
pre-outage values before it. If a late update or the replay then gives other values for that bar, the adapter
publishes it again under the same `ts_event`, the way revised bars are, and a warning names the bar. A late
update also corrects, without an outage, a bar published because no update completed it within 10 seconds of
its close. A replayed final equal to the published bar, such as a session's last bar, is not published again.
Once a later bar is published, an earlier one is no longer corrected, because the correction would carry an
older `ts_event` than the last bar.

TWS can also end an internet cut with 1102 and send no 10182, and the request then keeps values from before
the cut. Each keep-up-to-date bars stream reads `Client::link_state()`, at least once a second (the 5-second
bars stream does not). A historical data farm in these rules is any one TWS reports, also one that does not
serve the contract.

- While TWS reports its link to IB lost, the adapter publishes no forming bar at the end of the 10 seconds
  and applies no live update. It applies a batch TWS sends, and publishes a correction of a bar it had
  already published before any later bar. A batch that answers a request sent during the loss ends both holds.
- While a historical data farm that broke after the request is still broken, the adapter publishes no forming
  bar at the end of the 10 seconds. A farm already broken when the request went out is waited for only when it
  breaks again after it recovers.
- When the link is back, also with a farm still broken, and the request has sent its first batch, the adapter
  requests the bars again from the last bar it sent, once for each outage. It does not request them when a batch
  arrived after the restore, or answered a request sent during the loss, such as the request the library
  reopens after a 10182. A batch that arrives during the loss and answers a request sent before TWS reported
  it can hold values from before the cut, so the adapter requests the bars again, also after a reopen.

A bar published before TWS reported the loss is corrected in the same way. TWS reported one loss 21 s after a
cut, so a bar can still go out with pre-cut values first.

A farm that returns requests nothing by itself. After a farm break with neither a 10182 nor a 1102, the bar
forming at the break can go out with values from before it, once the farm is back or with the next bar, and
bars that closed during the break can be missing. A batch TWS sends again on the request corrects a last bar
published at the end of the 10 seconds and adds the bars after the last one published. A farm that never
reports OK again keeps the 10-second publication off until the stream is requested again, such as after the
next restore; the next bar still completes the forming one.

A market-data or depth request for a CFD that IB answers with the underlying contract ends without data. The
adapter logs the underlying's contract ID and exchange and stops the stream; subscribe to the underlying instead.

Order-bound error frames arrive on the order update stream as notices with the originating order or request
ID. The transport's routing layer delivers these notices instead of a decoded message variant. Thus, the
update stream stays alive across error frames.

```mermaid
stateDiagram-v2
    [*] --> Streaming: subscribed
    Streaming --> Waiting: connection_reset
    Waiting --> Streaming: transport_connected
    Streaming --> FarmWait: bars_10182
    FarmWait --> Streaming: historical_farm_ok
    Streaming --> Streaming: data_lost_1101_or_notice_lag
    Streaming --> [*]: unsubscribe
    Waiting --> [*]: unsubscribe
```

When TWS reports 1101 (connectivity to IB restored, data lost), TWS has dropped every market data and
account data request. Each stream watches the notice stream, and on a 1101, or on a lag of the notice stream
that may have evicted one, it cancels its request and requests it again, the cancel first: quotes, option greeks, index prices, tick-by-tick data, real-time bars, depth,
keep-up-to-date bars, and PnL. Depth clears its book before applying the replacement rows and cancels
any pending reopen for dropped rows. Quotes and greeks drop the values cached from
the old request, and keep-up-to-date bars resume from the last bar sent. The streaming account summary is requested again too. A 1102 (restored,
data maintained) requests nothing again, except keep-up-to-date bars as described above. The adapter logs PnL
updates at debug level and publishes no PnL event. Depth gets one reset at the first farm break of an outage,
and the whole book as inserts when it resumes.

TWS does not back-fill a real-time bars request that a 1101, a transport reconnect, or a lag of the notice stream
reopened. After any of them, or after a lag of the bars stream itself, the 5-second bars stream requests historical 5-second bars from the last bar it published to now, with the stream's
contract, price type, and trading hours, once the real-time request is open again. Live bars that arrive meanwhile
wait for the reply. The stream then publishes the missed bars and the live bars in order, each bar once.
The backfill's `request_timeout` starts when the historical request is sent. If the backfill fails or times out,
the adapter logs a warning and publishes any usable historical bars with the buffered live bars. An empty,
unverified reply also produces a warning if the merged bars have a gap. A historical request sent during
an outage is held and answered at the later of the 1102
and the historical data farm's return, not refused (0.2 to 1.0 s after the 1102 in cuts of 2 and 6 minutes, 24.5 s
after it in a cut of 20 minutes), so only `request_timeout` ends it. A stream that has published no bar requests nothing.

Only a transport reconnect, a 1101, a lag of the notice stream, or a 10182 on keep-up-to-date bars requests a
stream again, with seven exceptions:

- **Keep-up-to-date bars after an outage**: the stream requests the bars again as described above.

- **Stream end**: a stream that ends without an error is requested once more, and stops if the new request
  ends too before delivering data.
- **Lost depth rows**: when the client drops depth rows it could not deliver in time (a lag gap), the depth
  stream clears the book and requests it again, at most once a minute; a later loss within the minute logs
  a warning that the book can differ from IB's. Bar streams log a warning naming the stream, since a bar
  can then miss updates; quote and trade streams continue with the next tick.
- **Failed request**: a request that fails to go out with a socket write error is sent again up to 5 times,
  after 1 s and then twice the previous delay. An error that would recur, such as an invalid request or a
  client that shut down, stops the stream.
- **Historical bar pacing**: a keep-up-to-date request rejected for pacing (error 162) retries after
  1, 2, 4, 8, and 16 seconds. Receiving bars resets the retry count.
- **Depth without rows**: when a depth request delivers no row within `book_snapshot_timeout_secs` and TWS
  does not report its link to IB lost, the client cancels it and requests the depth again. This also applies
  to the request made after a reconnect or a 1101. The client retries at once, then with a growing delay, up
  to eight attempts in 180 s, and then every 1 to 15 minutes until a row arrives or you unsubscribe, so an
  empty market keeps retrying. After a 317 reset TWS resends the book, and the client requests nothing.
- **One-sided depth**: when one side of a depth stream stops updating, the client requests the depth again, as
  described below.

Other errors from TWS stop the stream.

Quotes, trades, depth, bars, option greeks, and index prices follow this lifecycle. Before a depth
stream applies data from a replacement subscription, it clears the existing book so stale levels
cannot survive, and the delta sequence continues from the replaced subscription. IB can stop sending
one side of a depth subscription without an error. When one side has not updated for 5 minutes while
the other side updated in the last 10 seconds, the client resubscribes: it cancels the request and
requests the depth again a second later, so the new request does not exceed the account's depth line
limit while the old one is still open. Depth notices are logged at INFO.

If the order update stream ends or yields an error, the execution client drops the subscription,
waits, and binds it again, retrying a failed bind. TWS does not replay the order events between the
end and the re-bind, so each re-bind starts the order recovery pass described below. If the ibapi
transport has shut down, or the global notice stream ends, the execution client reports disconnected
instead of appearing healthy with a dead stream.

A transport reconnect keeps the order update stream open. TWS omits the order events sent during the
outage. Startup, socket replacement, a restored link, and gaps in the order updates can trigger recovery.
The adapter reads open orders, completed orders, and today's executions within one `request_timeout`.
It binds these reads to the API socket with `Client::on_socket`, so a read started before a socket
replacement fails instead of mixing replies, and it counts restored links per socket with
`Client::restored_outages`. Only one pass runs at a time, and a queued change can start a second pass.
The pass uses the following evidence.

- For **terminal orders**, the adapter keeps one tracking record until the reported filled quantity
  is accounted for. Recovery, explicit order queries, and held-fill resolution merge terminal
  snapshots and executions into that record, which retains its client and venue order IDs.
  Live fills can complete the recovery immediately. If executions are missing, the adapter
  retries the execution read once after three seconds, within `request_timeout`. When the
  retry still falls short, it warns and reports the verified terminal snapshot for engine
  fill inference. A read or retry that overlaps a loss of TWS's link to IB resolves nothing, as
  TWS can hold or omit executions then; the pass after the restore notice reads again. A retry
  read that fails or times out also resolves nothing, as TWS can hold an executions request
  before it reports the link loss: the adapter schedules another retry, and a second failed
  read with no outage between reports the terminal snapshot as above. An explicit order query
  schedules the retry too. An order query whose reads overlap a loss of TWS's link to IB, or a
  new socket, reports nothing and infers no cancel. An executions reply that
  TWS answers from its own state before it reports the link loss looks like a complete reply,
  and the adapter cannot tell it apart. The retry
  reports an execution whose commission report is still missing or pending with zero commission,
  as a live fill after its commission wait, so its fill is not lost.
  If IB supplies only a Filled status and never lists the order, the adapter
  publishes the executions it recovered and hands any remaining discrepancy to reconciliation.
  Pending evidence survives interrupted recovery and resumes on startup or reconnect.
  Mass reconciliation waits for listed orders with pending terminal evidence, for at most four
  times `request_timeout` plus 14 seconds, which covers a fill recovery queued behind one other
  recovery pass, and includes their recovered executions and the live fills
  already sent for them. When the wait ends first and TWS's link to IB was lost or restored
  during it, mass status fails, as it does when the link is lost at its start. When the wait ends
  first with the link held, or the executions still fall short of the reported filled quantity,
  the adapter logs a warning and reports the order as IB lists it for reconciliation; startup
  continues. A single order status report fails while terminal recovery
  is pending or its published fills have yet to reach the cache, so the engine reads it again
  later. A bulk order status report leaves out only the affected orders.
- **Working order**: An order IB still works receives `OrderAccepted` if the outage hid its acceptance,
  and IB's fills as fill reports. It leaves out an execution still without its commission report.
  The adapter skips trade IDs already accounted for by the tracker.
  The pass infers no terminal state for a working order.
- **Unresolved order**: The pass logs a warning and leaves the order for reconciliation when the query
  fails or times out, when the order has duplicate broker identities, or when IB lists it nowhere. An
  order TWS never acknowledged and IB lists nowhere goes to
  [the reads](#orders-tws-may-never-have-created) instead.

The executions query covers the current day only, so a fill from before midnight of an outage that
spans midnight is not recovered.

### Order identity and cancellation

The adapter sends the client order ID as IB's order reference and drops a final `:` and digits when it
reads a reference back. It denies an order whose client order ID ends that way.

Other programs and the TWS user can tag many orders with one order reference, so the adapter identifies
the order of each report with the first rule that applies:

1. A cached or tracked order has the report's permanent ID: the report takes that order's client order
   ID, also a `DUP-` ID.
1. A cached or tracked order has the reference as its client order ID: the report takes it unless the
   report shows another order:
   - Once the order's permanent ID is known, another permanent ID shows another order.
   - Until then, the report must carry the order's API order ID, so a node restarted under another
     `client_id` still finds its order. While the API order ID is unknown, the report must carry this
     node's `client_id`.
   - IB can report one API order ID under two permanent IDs. When one read shows both, only the
     report with this node's `client_id` takes the order, and neither does when this client has none
     or both of them.
   - Some completed rows carry neither ID. A mass status takes both from an execution with the same
     permanent ID. Without one, and in an order status request, which reads no executions, the order
     takes the row only while IB reports the reference with one permanent ID and the row has the
     order's instrument, side, and total quantity, so an order that ended unfilled still closes. A
     quote-quantity order needs the same instrument and side only, as IB does not count in its units.
   - When IB reports the reference of those rows with two permanent IDs, the order takes neither.
     An order that ended unfilled then stays open, also through the open-order check while
     `open_check_open_only` is `True` (the default), and each row appears as an external order whose
     client order ID is its venue order ID.
1. No such order has the reference: it is the client order ID of the only permanent ID IB reports with
   it. With several permanent IDs, it names none of them. Each is an external order whose client order
   ID is its venue order ID, and combo legs are named from it.

The adapter applies these rules to reports and to live fills of orders it does not track. It compares the
orders and executions one reconciliation reads. For a reference of a cached or tracked order, the count
of permanent IDs starts again at each read, so a later read that shows one of them can give the order
its row. For other references, the adapter remembers the permanent IDs while it runs. An external order
whose client order ID is its venue order ID keeps that ID: IB's later updates of it still belong to it, and a
single order query finds it by the venue order ID.

**Other programs' fills**: A live execution of another client never reaches the node, because TWS sends
it only to the Master API client ID and the IB client library delivers it to no order stream. The node
learns of other programs' fills only from an executions request: at start, in recovery, and in
reconciliation. A live fill of an order the node does not track comes from an order of its own
`client_id`. Such a fill cannot show an order IB reports later with the same reference, so the first such
order can keep it until a restart reads both.

For an order the adapter tracks, distinct broker permanent IDs sharing its client order reference remain
separate physical orders. The adapter reports each additional order under its own client order ID:
`DUP-<account length>:<account ID>:PERM-<permanent ID>`. Thus, the execution engine creates it as an external
order. The instrument's external order claim applies, or otherwise the `EXTERNAL` strategy. An unresolved
duplicate group blocks modification.

When an execution arrives for an order the adapter does not track, including such a duplicate, the
adapter holds the fill and queries the order's details and executions. It then reports the order
together with its real fills, so the engine creates the order at its full quantity. The query is
bounded by `request_timeout` and at most 3 seconds, below the live node's default
`position_check_threshold_ms` of 5 seconds. If the query fails, returns nothing, or times out, the
adapter logs a warning and forwards the held fills unchanged.

A fill is held from its arrival, also when the node has not loaded its contract. The adapter loads
that instrument while the query runs, and the load does not use the time allowed for the query:

- **Loaded contract**: the fill goes out when the query ends, so after at most 3 seconds.
- **Contract not loaded**: the fill stays held until its load ends, bounded by `request_timeout`
  from the first held fill of the order. A fill that arrives during the query starts its load as
  soon as the load running then ends. A fill whose load ends during the query goes out with the
  order; after the query, it goes out as a plain report once its instrument loads. A fill that
  arrives after the query ends is held with its own resolution.
- **Query that failed**: when the query fails, or times out, while a held fill waits for its
  contract, the adapter runs it once more after the load ends, within the time left and at most
  the query's own bound. The engine then gets the order at its full quantity, and the fills the
  order carries are not sent again.
- **Instrument that cannot load**: the fill is dropped with an error log that names the execution
  and the contract and gives the cause, because Nautilus cannot receive a fill without its
  instrument.

When the execution client stops, held fills are forwarded the same way.

With `strategy_only=True` (the default), the strategy issues individual cancellations for its own orders. With
`strategy_only=False`, cancel-all is instrument-wide within the selected account and side. A side-filtered
cancel-all skips duplicate orders whose broker side is still unknown. Canceling the original order also
considers its known working duplicates.

The adapter cancels only uniquely bound routes owned by the configured API client. Ambiguous or unbound orders
remain explicitly unresolved and require TWS binding or operator action. One cancellation confirmation does
not establish group completion.

Risk checks and execution use the same account routing. The risk engine denies an order whose
account is unresolved rather than skipping account checks.

While the client is not connected, including during a transport reconnect, the adapter denies a submit with
`IB_CLIENT_NOT_READY`, a modify with `OrderModifyDenied`, and a cancel with `OrderCancelDenied`. Cancel-all
cancels only orders not yet sent to IB. For the rest it emits no event and they stay working, so repeat it
after the reconnect.

While TWS reports its link to IB lost, the adapter sends no modify, and no cancel that must look up a `PERM-`
venue order ID or that covers duplicate orders. It emits `OrderModifyRejected` or `OrderCancelRejected` with the
reason `TWS link to IB is lost; order listing deferred until it reconnects`.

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

The adapter acknowledges an order only after venue evidence, such as a working status, an open-order
message, or the first execution. An order-bound IB error notice resolves against tracked orders and is
handled by order state.

If an order is acknowledged while a cancel or modify is pending, a working status moves it to
`ACCEPTED`. A first fill can move it to `PARTIALLY_FILLED` or `FILLED`. Track cancel outcomes through
`OrderCanceled` and `OrderCancelRejected` because `is_pending_cancel()` can return false while the cancel
is still in flight. A modify can produce `OrderUpdated` or `OrderModifyRejected`. An echo that confirms
unchanged terms clears the pending modify without an `OrderUpdated` event.

Before acceptance, codes 103, 110, 200, 201, 321, 388, 461, 10243, 10244, 10311, 10317, and 10318 emit a
terminal `OrderRejected` at once when they are the first message about the order, and 201 also when it follows
an `Inactive` status. When IB reports the order `Inactive` without a reason, the adapter waits
up to 3 seconds for the rejection notice and uses its text as the reason. On paper TWS, the notice for a BTC/USD
order on PAXOS arrived about 0.7 seconds after the `Inactive` status. Without a notice, the reason is
`IB reported order as inactive`. Any other notice that can refuse the order triggers a venue query: a rejection
code after an advisory notice, an `ApiPending`, `PendingSubmit`, or working status, or a cancel sent before any
status, and any other error code, also one in `[200, 399]`. The order is rejected, with the notice text as the
reason, only when IB lists it neither as open nor as completed, since such a notice does not prove IB refused
the order. rust-ibapi classifies informational codes, such as 10349 (time in force set from an order preset), as warnings. A warning
for an order, or any other notice that proves nothing, starts a query with no rejection reason, which never
rejects an order IB lists nowhere: only a completed record that says the order was rejected or canceled ends it.
A presence query that fails, times out, or ends early leaves the order working. A notice that refuses a modify of
an unaccepted order emits `OrderModifyRejected` and leaves the order. Code 404 means IB holds the order for a
short-sale locate and the order works, whatever its last status: the adapter logs the notice and never rejects the
order, starts no presence query for it, and leaves a pending modify or cancel as it is. A stock that cannot be
shorted draws a 201 instead.
Every notice that proves nothing about an order whose last status held it `Inactive` for a locate keeps its earlier
handling until a recording shows what it means, except that a 202, a warning, or a data notice of such an order
only logs.

After acceptance, a notice emits `OrderModifyRejected` when it refuses the pending modify, by a code IB sends for
refused modifies in the order's last status, including a refusal up to 1 second after an open-order message
reflected the modify. The notice does not say which modify it answers, so a refusal that arrives after a later
modify was sent rejects the later one. A 355, 10242, or 10318 under order ID 0 refuses the modify only when it is
the one request pending across the orders. A 388 (size below the board lot) under the order's own ID refuses the
pending modify of a working order, and the order keeps working. A cancel reply that refuses the pending cancel
emits `OrderCancelRejected`. A 201 for a working order with a modify pending and then a cancel pending refuses the
modify with `OrderModifyRejected`, never the cancel, also when TWS delivers it on the cancel's request; the cancel
then ends with its `Cancelled` status. A 10148 for state `Filled` refuses the cancel also when the order has no
last status, as after a new connection.
What TWS answers to a cancel of a finished order depends on the time since the order finished, not on the
connection: 10148 with the state at first, 10147 later (see
[Orders TWS may never have created](#orders-tws-may-never-have-created)). TWS sends no executions of an order
that finished while the node was disconnected. When a presence query, a read for
[orders TWS may never have created](#orders-tws-may-never-have-created), or the query after a cancel with an
unknown outcome finds the order finished with more filled than the adapter has booked, the adapter reads the
order's executions and ends it with those fills. When the reads fail or show no execution, it still ends the
order as IB listed it, with the listed filled quantity and no fill. The engine infers that fill only at a
price: the limit price of a limit order, or
the average price an earlier status showed for the same quantity. Without one, as for a market or stop-market
order, the engine books no fill, so a `Filled` order stays open and a `Canceled` one ends without it, and the
adapter logs an error that names the order and the missing quantity: reconcile it.
A 10148 for state `PendingCancel` only logs and leaves the cancel pending. Any other notice triggers a venue
presence query rather than a terminal event. With a cancel pending, the cancel is rejected when IB lists the
order working and not `PendingCancel`, and at once when the query cannot run: no venue access, a read error,
or a timeout. A query that only an advisory notice started, with no rejection notice and no cancel to settle,
runs at most once every 5 seconds for an order. IB reports modify rejections with the same codes while the
original order keeps working, so the query prevents a false terminal event. IB can also reject an order after
accepting it with 201, for example when an FX trade would add currency leverage or an order exceeds a size
limit. IB then reports the order as `Inactive`, sends the notice, and moves the order from the open orders to
the completed orders, where it is listed as `Cancelled` with nothing filled. On paper TWS, a size-limit
rejection left the open orders within 50 ms and appeared in the completed orders about 200 ms later, so the
query looks up the completed orders again for about 3 seconds while IB lists the order nowhere. The query
rejects an order listed as `Inactive`, or as canceled after a rejection notice, with the notice text as the
reason when a rejection notice started it. Without a rejection notice, it rejects an order listed as canceled
or `Inactive` with nothing filled when its completed status text starts with `Rejected` (`Rejected by System:`
and the rejection text), with that text as the reason. It cancels an order with partial fills instead. An
order IB still lists nowhere after these lookups stays open and needs reconciliation.

An order status acts as it did when its context is one IB was recorded in: `PreSubmitted` or `Submitted` for a
new or working order, `PendingCancel` after a working status, `Cancelled` after `PendingCancel` or a cancel of
the order, `Filled`, and `Inactive`. A status that proves nothing in its context emits no event but starts a
venue query: `ApiPending` or `PendingSubmit` after another status, a working status after `PendingCancel` or
while a cancel is pending, a `PendingCancel` that is the first status of an order nobody cancelled, a
`Cancelled` or `ApiCancelled` after a working status with no cancel pending, the first `Cancelled` status of
an order whose cancel was asked, as for a held order of a linked list, a `PreSubmitted` or `Submitted` with a
`why_held` the adapter does not know, and an unaccepted order reported `Inactive` while a cancel or a modify
is pending. A status equal to the last one in kind, `why_held`, and filled quantity only logs, unless the
query it started failed, when it starts the query again. The unconfirmed orders read the lists for an order
they hold, so such an order starts no query. A query started by a status that proves nothing runs at most once
every 5 seconds for an order. The queries of `Cancelled`, `ApiCancelled`, and `Inactive` statuses and the
query that can accept an order are not held back, and the first two read the completed orders for 3 seconds. A
query started by a `PreSubmitted` or `Submitted` status accepts an unaccepted order IB lists working. A query
started by a `Cancelled` or `ApiCancelled` status emits `OrderCanceled` when the completed orders list the
order, whatever the completed text says, and one listed with more filled than booked ends with its executions
instead. The 202 notice that follows a first `Cancelled` status cancels the
order if the query did not: a held order's discard names no permanent ID, so the status's ID confirms the
cancel. An unaccepted order reported `Inactive` with a cancel or modify pending is no longer rejected after 3
seconds: it is rejected with the reason `IB reports Inactive after a venue notice` when the completed orders
list it `Inactive`, and it stays working when no completed record lists it. A working status after `Inactive`
ends the wait for the rejection notice. `OrderAccepted` comes from the `orderStatus` message, not from the
open-order message before it, and the `OrderUpdated` that message gives follows `OrderAccepted`. A modify sent
while a cancel waits does not replace the cancel, so a cancel reply still answers the cancel. An order IB
holds for a short-sale locate keeps its earlier handling, as do `Filled` without an earlier working status or
while a cancel is pending, and `Inactive` with a fill, with another reason, or for an accepted order; an
accepted order reported `Inactive` again still has its pending modify refused.

When IB reports a partially filled order as `Inactive` and no modify is pending, the adapter emits
`OrderCanceled`. An accepted order with no fill stays open with a warning.

#### Cancels TWS has not confirmed

A cancel sent before IB assigns a permanent ID is answered `ApiCancelled` with permanent ID 0. After no
status, or a status other than `ApiPending`, the adapter emits `OrderCanceled`. After `ApiPending`, TWS
still holds the order and can send it later, so the adapter keeps it open with one warning. No order
query, mass status report, or recovery pass closes it.

The first time TWS leaves a strategy cancel of such an order unconfirmed, by this answer or by refusal
10147, the adapter emits `OrderCancelRejected`, and the strategy has the order back. A later unconfirmed
cancel of the same order stays `PENDING_CANCEL`, so a strategy that cancels again on each rejection does
not loop.

Such an order can stay open for good when TWS never sends it. Paper TWS listed no such order afterwards and
answered a later cancel with 10147, but neither proves that TWS holds it no longer: orders that TWS did send
later had also left the open order list after their cancel. Check such an order in TWS.

In either case, when the order later works at TWS with a permanent ID, the adapter warns and sends the
cancel again, once for each appearance. If it cannot send that cancel while a strategy cancel is pending,
it emits `OrderCancelRejected`, so the strategy has the working order back. It books a fill at its own price and
commission, also on an order already published as cancelled.

The adapter holds this state in memory, for tracked orders and the last 10,000 closed ones. After a
node restart with a persisted cache, it reads back the cancels of orders never accepted that are still
`PENDING_CANCEL` or that it rejected as unconfirmed. When one of those orders works at TWS with a
permanent ID, the adapter warns and sends the cancel again, once. If it cannot send that cancel, the next
working row tries again. Check every other order TWS held in
TWS: the cleanup cancels of a linked list leave no record, and an order published as cancelled that
appears later is an external order.

#### Orders TWS holds for a precaution

**Bypass Order Precautions for API Orders** must be on in TWS. When it is off and TWS holds a new
order with error 354 (no market data) or 383 (size limit), listed `ApiPending`, the execution client
cancels the order. Once TWS confirms the cancel, it emits `OrderRejected` with TWS's text. The other
orders of a bracket follow the rule for a refused child of
[a linked list](#commands-and-order-attributes). A fill, a working status, or the strategy's own
cancel that comes first stands.

The client does not cancel an order that TWS holds in two cases: after a restart, no error names the
precaution, so the order stays `SUBMITTED`; and TWS can open a window for it without sending an error.

#### Orders TWS may never have created

When in-flight retries run out, the live node keeps an unacknowledged IB order unresolved under
both `RetainUnresolved` and `ResolveLocally`. It emits no local timeout rejection. There is no fixed
resolution deadline. Later venue evidence can settle the submission, including qualified absence
reads after a reconnect.

The adapter checks some refusals of a new order against IB's order lists: 439 ("Algorithm definition not
found"), and a rejection code that arrives after another notice, after a status such as `ApiPending`, or with a
cancel pending. While TWS reports its link to IB lost, the lists cannot be read, and the adapter rejects the
order with the notice. It does not reject an order TWS has started to work, such as one reported
`PendingSubmit`, an order with a modify pending, or, for a 321, an order with a cancel pending; that order stays
as it is.

TWS can drop an order sent while it has lost its link to IB, with no status, listing, or error. It names such
orders in notice 1104 ("Pending to create 2 orders: 55, 57"), and answers a cancel of an order it never
created with 10147 ("needs to be cancelled is not found"). A 10147 alone does not show that TWS never created
the order: TWS also answers it for an order that filled or was cancelled some time before, which IB's
completed orders list. The adapter remembers the refused and the named orders and reads this client's
open and completed orders at least 5 s and 30 s after TWS reports its link to IB restored (1101 or 1102), or
after the notice or refusal when TWS never reported the link lost. It rejects an order only when both reads
list it nowhere and the order got no status, open-order record, or execution since, and never an order IB
shows a fill of, such as one whose executions order recovery read. It reads the executions of such an order
up to twice and books its fills, and logs an error when the order stays open after them: it then needs
reconciliation. A read during which TWS's link to IB was lost does not count, and the next one waits for the
link.
The reason says that IB never created the order and that two reads of its order lists found no trace of it,
and for an order whose cancel drew 10147, names that code. A status of `ApiPending` does not count, as TWS
reports it for orders it never creates. A read that lists the order `ApiPending` shows TWS still has it, so
the order is read again rather than counted absent: after as long again as its check has run, from 5 s up to
60 s apart, until the 10-minute limit. TWS lists an order it has not acknowledged as an `ApiPending` status
alone, with no open-order row and permanent ID 0, and the read counts that status as the listing. The error
logged then says that TWS still lists the order `ApiPending`. An order a read lists as working is left alone,
and so is one IB lists Inactive while its last status held it for a short-sale locate: IB keeps that order,
which waits for shares. An order listed as finished gets the event of its listing, as for a linked order
below.

Each read judges an open row of a working status together with the `orderStatus` message TWS sends after it,
which carries the `why_held` a row lacks. A row that neither the row nor that status shows to be working
leaves the order unsettled: a `PendingSubmit` or `PendingCancel` row of an order with no request that explains
it, or a row with no status after it. TWS lists the order, so it created it, and the order's reads start
again, so a later absence is its first, and the order is read again 1 s later, backing off to 30 s. A cancel
the order waits on does not count against a row that reads working without it. After 10 minutes of reads the
adapter logs an error and leaves the order as it is. A leg of a linked list that such a row lists is cancelled
again, up to 3 times, and counts as transmitted, as for a working row. A row of a finished status (`Filled`,
`Cancelled`, `ApiCancelled`, or `Inactive`) and a row of a status the adapter does not model keep their
earlier handling, whether the row is open or completed. A completed row of an order decides it over an open
row of the same order that leaves it unsettled, unless the two rows carry different permanent IDs.

When the adapter falls behind TWS's notices and ibapi drops some, a lost notice can be a 1104. The
adapter then treats every order Nautilus has not accepted as if a 1104 named it, and the reads above
settle each one. It does the same for a 1104 whose order IDs ibapi cannot read. An order IB holds
for a short-sale locate is working at IB and stays out, as do an order with fills and a what-if
analysis.

Order recovery after missed updates hands over one order in the same way when the order has no
permanent ID, so TWS never acknowledged it, and neither IB's open orders nor its completed orders
list it. The reads above then reject it only when both list it nowhere, and an order IB created in
the meantime is left alone with no event. An order the adapter already checks keeps its reads, and
an order with a permanent ID that no list shows stays unresolved.

TWS's link to IB, as ibapi's link state (`Client::link_state()`) reports it, decides when the reads
count:

- **Loss**: a 1100 discards the reads taken so far, and they start again after the next restore.
  While the link is lost, TWS holds open-orders and executions requests until the farms return,
  and answers a completed-orders request at once with no rows, which is not a finding that an
  order is absent. A resting order kept its status through every cut.
- **1104 again**: a 1104 that names an order after the restore restarts that order's reads.
- **New session**: a connect, a transport drop, or a transport reconnect makes the link unknown. The
  reads wait for 1101 or 1102, or for 30 s after the link turned unknown without a 1100; with no
  1100 the link stays unknown and the reads go on. TWS does not repeat 1101 or 1102 to a new
  connection, so a loss reported before a drop does not carry over. ibapi reports no event for a
  drop, so the adapter sees it at its task's next wake-up or at the reconnect gap. A session that
  connects during an outage gets notice 2110 in its handshake and no 1100. ibapi reads the 2110 as
  the link lost, so the first link snapshot at connect can be lost with no up link before it, and
  ibapi's reconnect gap keeps the link lost.

The adapter reads the link state on each link notice, at connect, and before each wake-up of its
unconfirmed orders task, and logs each change of the link, the transport session, or the epoch at info.

When a linked order list is sent only in part, the adapter rejects the unsent orders and cancels the
sent ones. TWS holds the sent orders untransmitted, lists them nowhere, and keeps them across a client
disconnect and reconnect to the same TWS process; only a cancel discards them. A TWS restart
drops them: on paper TWS (2026-11-29), a held order's cancel afterwards drew 10147 ("OrderId ... that
needs to be cancelled is not found.") and IB listed the order nowhere, while a resting order kept its
order ID and permanent ID. If a cleanup cancel cannot go out within the request timeout,
for example while the connection to TWS is down, or fails to send, the adapter logs an error that
names the order and says which of the two happened. Once reads succeed, it cancels the order whatever
the lists show, at most three times, 5 s apart. A cancel that cannot be sent does not count toward
the three.

- **Discarded**: TWS answers the cancel of a held order with status `Cancelled`, 202 "Order was
  discarded", and 161. The order is rejected with a reason that names the held order, whether the
  cleanup cancel went out in time or a later cancel discarded it. It never worked, as it was never
  transmitted.
- **Not found**: an order whose cancel TWS answers with 10147, and that two reads list nowhere, is
  rejected with the reason "IB holds no such order", which adds that a TWS restart, for
  example, drops a held order. If IB reported on the order before, the adapter
  logs an error instead, and the order needs reconciliation.
- **Listed finished**: an order listed as finished gets the event the presence query above gives the
  same listing: a completed status text that starts with `Rejected`, or `Inactive` with nothing
  filled, rejects it, and any other `Cancelled` or `Inactive` listing cancels it.
- **Filled**: a filled order is left to its fills with a warning. A partly filled order has its
  remainder cancelled.
- **Unanswered**: an order IB still lists working, or lists nowhere, after three cancels gets an error
  log, and you resolve it at IB. TWS can leave a cancel unanswered, as it did for a resting order on
  a closed market.

The adapter sends no cancel while the strategy's own cancel of the order is pending, and checks that
again just before it writes each cleanup cancel, so a strategy cancel sent meanwhile defers the cleanup
cancel to the next read. TWS's refusals of the adapter's own cancels never reach the strategy as cancel
rejections. TWS uses 10147, 10148, and 161 only to refuse cancels, so they never reject a pending
modify; ibapi's `Notice::cancel_reply` reads them, and reads a 202 whose reason names a discard as the
discard of the order. A cleanup cancel that the deadline
cuts while it is being sent may never have reached TWS, so the order is handed over as well, and so
is an order whose cleanup cancel fails to send for another reason. An order still unanswered after
three cancels, which no read listed and IB never reported on, keeps its mark, so a late discard
still rejects it as a held order. The mark does not hide TWS's refusal of a later strategy cancel,
which reaches the strategy as a cancel rejection.

The adapter also cancels held orders when IB refuses an order of a linked list, as
[order lists](#commands-and-order-attributes) describes.

The adapter gives up on reads that keep failing or time out, retried after 1 s and doubling up to
30 s, once the next would fall more than 10 minutes after the restore. The first failed read logs a
warning with its error, and later ones log nothing until a read succeeds or the link changes. An error log names each order,
which is left as it is until the link changes, a 1104 names it again, or TWS answers a strategy
cancel of it with 10147. A link that TWS reports lost for over 10 minutes gets a warning naming the
orders waiting on it; with none waiting then, the warning comes when the first order starts waiting.

Two paper TWS observations of 2026-11-28 back these rules and are not yet in the rust-ibapi wire
facts:

- **Held order discarded**: an order sent with `transmit` off got no answer for 5 s and was absent
  from the open, all-open, and completed orders. Its cancel drew status `Cancelled` with a permanent
  ID, then 202 "Order Canceled - reason:Order was discarded.", then 161. A cancel of an order ID
  never used drew 10147. Through the adapter, two AAPL BUY 1 LMT 1.00 orders held this way, one
  cancelled by the cleanup cancel and one by a later cancel, each got one `OrderRejected` naming the
  held order, and nothing stayed open.
- **Cancel left unanswered**: a cancel of a resting EUR.USD limit order on a closed market stayed
  `PendingCancel` for a day.

On paper TWS 10.54 (server 228) on 2026-12-29, the time since an order finished decided the answer to a cancel
of it, on the connection that placed it and on a new one with the same client ID:

- After `Cancelled`, 10148 with `state: Cancelled` up to 8 s, either code at 10 s, and 10147 from 15 s.
- After `Filled`, 10148 with `state: Filled` up to 20 s, and 10147 from 48 s.
- A held order discarded by its cancel still drew 10148 after 19 s.

The adapter's source holds these rules as a transitions table, each rule with its evidence, and
[`TRANSITIONS.md`](../../crates/adapters/interactive_brokers/src/execution/unconfirmed_orders/TRANSITIONS.md)
renders it in plain words, one rule per line. A case the table does not cover logs a warning that
starts with "IB unconfirmed orders met a case their specification does not cover" and leaves the
order as it was. TWS's link to IB is not in this table: its transitions and their evidence are the
link state table of rust-ibapi's
[state machines page](https://github.com/wboayue/rust-ibapi/blob/215abfd3b319824eeff18c15163e441601715c45/docs/state-machines.md#link-state).

After another refused cancel, an order IB lists nowhere stays open. An order TWS rejects with 200 once
it reaches IB again, as for an order sent after the 1100, is rejected by that notice and not checked
again.

The presence query and the query after an ambiguous cancel look up one order of this client, so they read
only this client's open orders. Other open-order queries read only this client's orders unless
`fetch_all_open_orders` is set. IB raises a client's next valid order ID above every order a
`reqAllOpenOrders` listing returns and keeps the raise, so on a login shared by several API clients IB then
refuses the client's next orders with error 103.

Warning codes in `[2100, 2169]` and warning-form order messages (code 399 with a `Warning:` line) never
terminalize an order. A cancel confirmation (202) only confirms a cancellation: it cancels an order after a
`Cancelled` status, or when TWS reports that it discarded a held order. The global notice stream handles error
frames that cannot be routed to an individual request or order.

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
| Bar                | Yes            | Yes                | External time bars; live from 5 seconds.  |
| Book delta         | Yes            | No                 | Market depth with book clear on recovery. |
| Index price        | Yes            | No                 | Index price events.                       |
| Option greeks      | Yes            | No                 | Greeks plus option open interest.         |
| Instrument status  | Yes            | No                 | From the `preOpen` quote tick attribute.  |

IB has no instrument status request. A `reqMktData` quote subscription publishes an
`InstrumentStatus` when the `preOpen` attribute of its price ticks changes: `PRE_OPEN` when it turns
on and `TRADING` when it turns off. IB sets the attribute both during a halt and during a scheduled
pre-open, so `PRE_OPEN` covers both. An instrument status subscription receives these statuses only
while the instrument's quotes are subscribed through `reqMktData`.

Set `batch_quotes=False` to prefer tick-by-tick bid/ask subscriptions. The client falls back to
`reqMktData` when tick-by-tick quotes are unavailable, such as at IB's limit of tick-by-tick requests
(error 10190), and BAG spread quotes always use
`reqMktData`. `ignore_quote_tick_size_updates=True` filters quote events whose only change is size.
A quote subscription can override `batch_quotes` with `params={"batch_quotes": False}`, as a boolean or a
boolean string.

The 10190 limit counts instruments rather than requests. IB serves a second data type on an instrument
that already holds a tick-by-tick request, and the instrument's slot frees only when all of its
tick-by-tick requests are cancelled. These rules, and a limit of 5 instruments, come from measurements on
one paper account.

Book delta subscriptions support `L1_MBP` and `L2_MBP`; IB publishes no order-by-order book, so
`L3_MBO` is rejected. An `L2_MBP` book holds one level per price: rows that IB depth reports for
different market makers at the same price add up into that level. An `L1_MBP` subscription requests
only the top depth row of each side.
Book subscriptions use SMART depth unless `params={"is_smart_depth": False}`, as a boolean or a boolean
string.

IB can remove a level with an insert or update of size 0, which the client treats as a delete of
that row. A row with a negative or non-finite size is ignored with a warning.

The quote cache assembles bid and ask updates into complete quote ticks. TWS follows each price
tick with a size tick that repeats its size, so the cache drops a quote whose prices and sizes equal
the last published quote. IB no-quote sentinels
(price `-1` without a size, or a zero price with zero size) are filtered before ticks are built
and clear the affected book side, so a one-sided market emits nothing rather than stale values.
For a contract with a price magnifier, IB sends the `-1` multiplied by it (`-100` for a ZC
option), and the adapter filters that the same way.
Genuine zero and negative prices, including a `-1` price with a size, which calendar spreads
produce routinely, flow through.

IB sends `-2` for a greek it has not computed. Option greeks publish only after IB has computed
delta, gamma, vega, and theta once each. After that, a greek IB has not computed keeps its last
value. A theta of `-1` is a real value.

IB reports IDEALPRO prices in steps finer than a pair's `minTick`, which is the pair's price
increment. The adapter rounds a pair's bid prices down and its ask prices up to the increment, so
a published bid is never above IB's bid, a published ask is never below IB's ask, and a quote IB
sends unlocked never locks or crosses. This applies to quotes, historical bid and ask ticks, the
prices of bid and ask bars, and order book levels. Book rows that round to one price add up in one
level. Every other price (trades, midpoint, last and index prices, and the bars built from them)
rounds to the nearest increment, with ties going to the even multiple. Other instruments are not
rounded.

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

`request_bars` and `request_ticks` default to `timeout=60` seconds and `use_rth=True`. They ignore the config's
`request_timeout` and `use_regular_trading_hours`, so raise `timeout` for long requests.

Historical tick requests need both a start and an end time. rust-ibapi pages them backward from the end time
and returns each tick in the range once. Each page request sends only an end bound because IB misinterprets
requests with both bounds. A request has a default cap of 10,000 ticks when no limit is given. The limit counts
ticks after conversion, so a response holds fewer ticks than the limit when conversion drops more ticks than
the earliest second adds.

The standalone request's timeout bounds all pages for one instrument. A timeout or an IB error fails the
request. The Rust error keeps complete seconds from earlier pages and rows received on the interrupted page;
the Python `RuntimeError` carries only the message.
If a quote re-fetch fails, the partial second from the previous page is discarded. rust-ibapi rejects
a page with a missing or out-of-range tick time. Both the historical and data clients also reject returned epoch, negative, or
unrepresentable timestamps and decreasing tick times. Equal times are valid.

A data client quote or trade request with neither `start` nor `limit` returns the latest 10,000 ticks. With
`start` and no `limit`, it pages the whole window.

A historical trade whose size the instrument cannot represent, such as 0.295 shares of a US stock,
is skipped, and one warning per contract gives their count. A price finer than the price precision
rounds to it. `HistoricalInteractiveBrokersClient` rounds a `BID_ASK` size finer than the size precision,
with one warning per contract.

A bar request with a start time returns bars within `[start, end]`, so a start equal to the end
returns the bar that closes then. The adapter drops bars still open at request time.

A data client bar request without `start` asks IB for `1 D` ending at `end`, or now, and `limit` only trims
that reply. Give `start` to get more history. `HistoricalInteractiveBrokersClient.request_bars` also uses `1 D`
without a start or duration.

IB builds a weekly or monthly bar from the part of its period before the request time and the request's
end, so the adapter drops the bar until the period is complete at both, counting the end's last second.
Dates are UTC. A period is complete when it has ended (a week ends with Sunday) or, except for crypto,
when only Saturdays and Sundays remain. The request time counts from an hour earlier, as US extended
hours run to 01:00 UTC in winter. With extended hours, a window end of a US stock completes a day only
from 20:00 New York time, where the US session ends. A stock is a US stock when its contract details name a
US time zone or, without contract details, when its currency is USD. The adapter knows no exchange
holidays, so it also drops a complete bar while a holiday remains in the period. The bars keep the session
date IB reports, which the adapter uses to apply the requested bounds.

The adapter normally fetches a start/end range in one request. For one-second bars on contracts
other than continuous futures, use a start/end range for requests over `2000 S`. The adapter
splits the range into consecutive requests of at most `2000 S`, IB's limit for that bar size.
Continuous futures use one request measured from the current time. For one-second bars, the
start must be within `2000 S` of that time, even if the requested range is shorter.
IB's pacing rules refuse six or more requests for one contract within two seconds, so a one-second
range over about 10,000 seconds can fail. On an IB request error, the historical client returns the
error. The data client skips a page when IB explicitly reports that the query returned no data.
Other request errors return `DataRequestFailed` with the bars fetched so far.

Historical trade ticks with IB's zero size are skipped before constructing the positive-quantity Nautilus
type. Other invalid conversions still fail the request.

IB stamps trades with whole seconds and sends no trade identity, so the adapter builds a trade ID from the
second, price, and size. The first of equal trades in a second keeps that ID, and each later one appends
`-1`, `-2`, and so on. A live stream that joins or reopens partway through a second numbers the trades it
receives, so it can give a trade a different ID than history does.

Use `what_to_show=ib.IbHistoricalWhatToShow.HISTORICAL_VOLATILITY` or `OPTION_IMPLIED_VOLATILITY`
on `HistoricalInteractiveBrokersClient.request_bars` with a `LAST` bar specification such as
`1-HOUR-LAST`. The OHLC fields contain volatility ratios at fixed-point precision, and volume is zero.

Through a data client, request `InteractiveBrokersVolatilityBar` custom data. Name an `EXTERNAL`
`LAST` time bar type and the series in the data type metadata, and give the data type the
identifier `<bar type>-<series>`:

```python
data_type = DataType(
    "InteractiveBrokersVolatilityBar",
    metadata={
        "bar_type": "AAPL.XNAS-1-DAY-LAST-EXTERNAL",
        "what_to_show": "HISTORICAL_VOLATILITY",  # or "OPTION_IMPLIED_VOLATILITY"
    },
    identifier="AAPL.XNAS-1-DAY-LAST-EXTERNAL-HISTORICAL_VOLATILITY",
)
self.request_data(data_type, client_id=ClientId("IB"), start=start, end=end)
```

Each item holds the bar type, the `what_to_show` series, and OHLC volatility ratios. An actor
receives the items in `on_historical_data` and `on_data_response`. They never reach the bar cache,
the `on_historical_bars` hook, or bar indicators. The data engine keys catalogs on the custom data
type and its identifier, not its metadata, so the client refuses a request whose identifier does not
name the bar type and series: each series keeps its own catalog entries. A bar request with
`what_to_show` set to a volatility series fails and names this request.

In a bar request, omit `what_to_show` to use the source derived from the bar type and IB security
type. If you set `TRADES`, `BID`, `ASK`, or `MIDPOINT` explicitly, use the corresponding `LAST`,
`BID`, `ASK`, or `MID` specification.

IB serves no trade data for forex pairs, commodities, and CFDs, so trade bar and trade tick requests
for them fail before they reach IB. Crypto trades use IB's `AGGTRADES` series for historical and
5-second bars, and `TRADES` for streamed bars, since IB refuses `AGGTRADES` with keep-up-to-date
(error 321). IB refuses historical trade ticks for crypto, so those requests also fail before they
reach IB.

A live subscription IB refuses, such as with error 10089 when the account lacks the market data
subscription, ends and logs IB's code and text. It does not resubscribe.

A subscription to bars longer than 5 seconds starts at the subscribe time. Pass
`params={"start_ns": <UNIX nanoseconds>}` to receive the earlier bars from that time first. 5-second bars
ignore it.

The adapter limits historical requests for bars of 30 seconds or less to 60 requests in any 10-minute window.
Connections with the same configured IB account share one budget in the process. Connections opened
without a configured account share a budget per resolved socket address. Data and execution clients
on the same connection use the budget chosen when that connection opened.
When keep-up-to-date bars reopen, the adapter measures the replay lookback at send time, after the pacing wait.

IB also applies its own pacing rules and controls available history, supported bar sizes, and
regular-trading-hours filtering.
For continuous futures, IB rejects an explicit bar end time. The adapter omits it and requests one
duration segment anchored to the request time, so the result can fall outside the requested start
and end range.

### Historical and instrument responses

With `params={"update_catalog": True}`, the data engine writes a response to the catalog only when the data
client marks it completed. The IB data client marks a quotes, trades, bars, or instrument response completed
only when the reply is proven to cover the whole request. Any other reply returns its rows without writing
them, and the client logs a warning that names the reason. `InteractiveBrokersVolatilityBar` data is never
written.

To write quotes, trades, or bars back:

- Set `use_regular_trading_hours=False` on the data client.
- Give the request a `start` and an `end`, and no `limit`.
- End the window at least 30 minutes before the request, or one bar length for longer bars. IB holds
  back the latest history from an account without live market data.
- End a weekly or monthly bar window on a Saturday at 01:00 UTC or later. IB builds these bars from the
  sessions up to the one that holds the requested end, so an earlier end can leave one short. A daily bar
  window takes any end: IB returns each session in full, and a bar that closes after the end is left out.

The catalog does not record trading hours. A written regular-hours window counts as covered, so a later
extended-hours request would not fetch it. A client with `use_regular_trading_hours=True`, the default,
therefore writes no quotes, trades, or bars. Catalog reads do not filter by trading hours either, so keep a
separate catalog for a client that needs regular hours only.

These replies are also not written:

- Paging a tick request does not reach its `start`, or the returned bars do not reach both ends of
  the window.
- One second holds 1,000 or more ticks, the size of a tick page.
- The adapter drops a quote whose size is finer than the instrument's size precision. A trade that the
  instrument cannot represent, with a zero size or one finer than that precision, does not stop the
  write: the catalog holds the other trades, and the request warns with the number of finer ones.
- The instrument is a continuous future. IB takes no end date for one and may restate its history at a
  roll.
- The window holds a weekly or monthly bar whose period is not complete, such as a month whose last
  days fall after a Saturday `end`.
- The bars are daily, weekly, or monthly crypto bars.

The adapter cannot detect rows that IB leaves out inside a reply that reaches both ends of the window.
The catalog does not request a written window again.

An instrument response is completed, so `update_catalog` writes the definitions back, unless coverage
is unverified:

- The request's `start` or `end` excludes an instrument's `ts_init`
- A forced `request_instruments` refresh, or one without contract specs
- The instrument is a generic spread, which the provider builds from its legs

When a request fails, `DataRequestFailed` carries the usable rows received.
The client rejects `request_trades` for currency pairs and `request_bars` for bars other than time bars
synchronously, before contacting IB. The data engine completes each refused request with a terminal
failure response.

Trades without size, trades with zero size, and ticks that exceed the instrument's size precision are skipped.
If ibapi reports a subscription buffer overflow, the data client stops paging
and returns the ticks it received before the notice in `DataRequestFailed`.

A bar page with no `HistoricalDataEnd` stops paging and returns its usable bars and earlier pages in
`DataRequestFailed`. A page with an end marker that reports shorter bounds preserves its usable bars and
allows paging to continue, with the window unverified. Earlier TWS versions report the requested
window. TWS 10.54 reports the first and last bar timestamps. The adapter counts intraday bars to
their close and interprets daily, weekly, and monthly dates at midnight UTC. The returned bars must
reach both ends of the window on either version, because a reported request window does not show which
bars IB returned. The window is therefore also unverified when a daily, weekly, or monthly request ends
after the last session, or an intraday request starts or ends in closed hours.
An explicit HMDS no-data reply also allows paging to continue. Other HMDS errors,
including pacing and permission failures, stop the request and retain bars from earlier successful pages.

Use `params={"force_instrument_update": True}` to route an instrument refresh past the catalog and to IB.
The adapter also accepts a string flag on requests it receives. A forced `request_instrument` completes only
when TWS supplies the requested definition. If the lookup fails after receiving it, `DataRequestFailed`
includes that definition. The adapter rebuilds generic spreads from freshly loaded legs.

A forced `request_instruments` refresh returns the definitions received for the requested contracts.
Without an explicit contract list, it refreshes the instruments already known to the live provider for
the requested venue. When IB has qualified a contract, the refresh uses its IB contract ID, currency, and exchange,
including on a bounded lookup. A bounded lookup uses a temporary provider and leaves the live provider's disk
cache untouched.

`request_instruments` on the data client also takes IB contract dictionaries in
`params={"ib_contracts": [...]}`, as a list or a JSON string.

An invalid `ib_contracts` value or a contract specification that fails to parse, fails to load, or produces no
instruments fails the request. A `conId` must be a JSON integer in the range [0, 2147483647]. Zero means
unspecified and requires another contract selector, such as a symbol. If a spec fails, the response includes
instruments loaded from the other specs and any usable rows from the failed spec. A row with invalid venue
data or an invalid price increment fails individually, and later valid definitions still appear in the response.
When the request specifies a venue, only instruments with that Nautilus venue appear in the response.

For option chains, the data client loads contract details by month for bounded windows and without a date
for open-ended windows. It tries the requested date first for an exact stock or index option expiry,
with a month retry on refusal. The expiry snapshot checks completeness. A failed snapshot or download,
or an advertised expiry without a matching contract for the underlying, produces `DataRequestFailed`
with the usable definitions.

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

The provider ignores a cache file (`cache_path`) written in an earlier format, such as one whose
instruments lack `orderTypes`, and reloads the instruments from IB.

The adapter maps `DAY`, `GTC`, `IOC`, `FOK`, `GTD`, and `AT_THE_OPEN` time in force values. A market
or limit order with `AT_THE_CLOSE` becomes the corresponding market-on-close or limit-on-close IB
order. GTD orders include their Nautilus expiry time in the IB order.
Use `AT_THE_CLOSE` with market and limit orders only. The adapter sends a stop, if-touched, trailing, or
market-to-limit order with it as a `DAY` order, which can fill before the close.

The adapter denies reduce-only orders, and a post-only order submitted alone. It does not check post-only in
an order list: such an order, including a bracket's take-profit (post-only by default), goes to IB as an
ordinary order that can take liquidity.

A quote-quantity order on a forex pair is sent with its quantity as IB's `cashQty`, in the quote currency, for
any side and order type, subject to the display size rule below. IB fills it in the base currency. A crypto market
buy order must use a quote quantity, which IB requires (error 10289),
and is sent the same way. The adapter denies a quote-quantity order on any other instrument or crypto
order, since IB rejects a cash quantity there (error 10244). IB accepts a crypto buy order only with
`IOC` or its `Minutes` time in force, which Nautilus does not have, a crypto market order only with `IOC`,
and no crypto order with `FOK`, so the adapter denies other crypto orders before it sends them. An order
placed outside Nautilus with `Minutes`, which IB cancels unfilled after 5 minutes, is reported as `DAY`.

IB refuses every change to a cash-quantity order (error 10241), so the adapter denies a modify of one.
Cancel the order and submit a new one. Before the order fills, its published quantity is TWS's estimate
of the base quantity, not what will fill. Paper TWS estimated about 20% above the fill. The estimate
stays while the order rests and while it is partly filled, so its remaining quantity, and risk checks
that count it, are overstated until it completes.

IB refuses a fractional base quantity for a currency pair, rejecting the order with "This order doesn't
support fractional quantity trading". A cash order can fill a fraction, such as 1,874.32 EUR, so an
order for the size of that position is rejected. Close it with a quote-quantity order, which converts at
its own fill price and can leave a small remainder.

The adapter sends no display size with a quote-quantity order. It denies such an order, alone or in an
order list, when the order asks to hide part of its quantity:

- **`display_qty`**: a value below the order quantity, both in the quote currency. Zero counts.
- **`displaySize` tag**: any value except `0`, which is IB's default. IB reads the tag in the base
  currency, so no value of it compares with the order quantity.

The adapter accepts the order when its IB order type never rests on the book: `MKT`, `MOC`, `STP`,
`MIT`, or `TRAIL`. These are the types of `MARKET`, `STOP_MARKET`, `MARKET_IF_TOUCHED`, and
`TRAILING_STOP_MARKET` orders. An `orderType` tag changes the type that the adapter checks. A
`display_qty` equal to the order quantity hides nothing and is also accepted.

For other orders, the adapter sends a `display_qty` below the order quantity as IB's `displaySize`,
in whole units. IB reads a `displaySize` of 0 as unset and shows the whole order, so it has no size
that hides one. The adapter denies, alone or in an order list, an order whose `display_qty` is below
the order quantity and below one whole unit, such as 0 or 0.5, unless its IB order type never rests
on the book. An order with the `hidden` tag, which hides the whole order at IB, is also accepted. A
`displaySize` tag of 0 is IB's default and stays valid. A modify follows the same rule at its new
quantity: the adapter denies one that would leave a `display_qty` below one whole unit and below the
quantity.

The instrument uses IB's `minTick` as its fixed price increment. Where tick sizes vary with price,
IB can reject a price that rounds to this increment but falls outside the venue's price grid (error 110).

IB reports a filled quote-quantity order as `PendingCancel`
before `Filled`, although no cancel was sent; the adapter publishes `OrderPendingCancel` only for
cancels it sends. Trailing orders support price offsets and
basis-point offsets, which IB receives as a trailing percent. These checks, and any order the
adapter cannot resolve or transform for IB, emit coded `OrderDenied` reasons before the adapter
sends an order to IB.

A `BASIS_POINTS` trailing stop limit with a `limit_offset` needs a limit price or the `lmtPriceOffset` tag,
or the adapter denies it. The adapter also denies a stop, if-touched, or trailing order with trigger type
`MARK_PRICE` or `INDEX_PRICE`, unless a `triggerMethod` tag sets the trigger method.

### Commands and order attributes

| Capability        | Support | Notes                                                        |
| ----------------- | ------- | ------------------------------------------------------------ |
| Submit order      | Yes     | Single orders and generic spreads.                           |
| Submit order list | Yes     | Brackets go out linked; other lists go order by order.       |
| Modify order      | Yes     | Quantity, price, trigger, and IB parameter updates.          |
| Cancel order      | Yes     | Uses tracked venue order state.                              |
| Cancel all orders | Yes     | Scoped through the execution client.                         |
| Query order       | Yes     | Reads open and completed orders and fills; may infer cancel. |
| Mass status       | Yes     | Orders, fills, and positions.                                |

Brackets from `OrderFactory::bracket()` make the take-profit and stop-loss legs reduce-only by
default, so the adapter denies the whole order list. Set `tp_reduce_only` and `sl_reduce_only` to
`false` to submit the bracket to IB.

:::warning
Exits that are not reduce-only give up the reduce-only guarantee. IB does not cancel bracket exits
when another order closes the position, so a later exit fill opens a position in the opposite
direction. Cancel the remaining exits before closing the position separately.
:::

An order list goes to IB linked only when it is one parent followed by its children, as a bracket
is. TWS holds the other orders of a linked submit until the last one arrives, and that last order
releases only its own parent and siblings. The adapter therefore submits any other list order by
order, each transmitted on its own. It prepares every order of the list first and denies the whole
list if one order cannot be prepared, then sends the orders in list order. Such orders reach IB
one at a time, so one can fill before the next arrives. If a send fails, the orders sent before it
stay working and the orders after it are rejected.

A bracket must not work without one of its exits. On paper TWS (2026-12-28), IB refused the
stop-loss of a bracket and worked the entry and the take-profit without it. So when the adapter
rejects a child of a linked list and the entry has no fill, it cancels the whole list:

1. It cancels the entry. IB cancels the children of a working parent with it.
1. Once IB confirms that the entry ended without a fill, it cancels the children still open. IB
   leaves a held child in place when its parent is cancelled, so this removes the legs TWS had not
   released. For a child that IB already cancelled, TWS refuses the cancel, which changes nothing.

The adapter checks the entry again as each cancel goes out. If the entry then shows a fill, its state
is not known, or the socket to TWS has changed since the adapter decided on the cancel, it sends
neither that cancel nor a later one of the list, and logs an error that names the orders left without a
cancel. It decides on the children's cancels when the entry ends. Cancel the named orders from the
strategy at once: when the entry ended without a fill, a fill of a child opens a position.

TWS keeps the orders it holds across a client disconnect and lists them nowhere. Order recovery after
missed updates therefore
[treats each as an order TWS may never have created](#orders-tws-may-never-have-created) and, at
least 30 s after the reconnect, rejects it without sending a cancel. TWS still holds that order, and
the strategy can no longer cancel it. Restart TWS, which drops held orders, or stop the node and
cancel each by its IB order ID from an API connection with the adapter's client ID. The warning that
recovery logs when it hands the orders over names those IDs.

An order that IB worked ends with `OrderCanceled`. An order that never worked ends with one
`OrderRejected`, with a reason that names the refused child and IB's reason for it. A warning names
both too. The adapter sends no cancel for an order whose strategy cancel is pending, and that
cancel ends the order.

The adapter leaves the other orders in place, and logs an error that names the refused child and the
instrument whose position may be unprotected, when:

- The entry has any fill: an execution, also before its commission report, or a filled quantity that
  an order status or IB's order lists show. The remaining exits keep protecting the position.
- The entry fills before the cancel reaches it. For an entry filled in part, IB cancels the rest of
  it. Whether IB then keeps the exits for the filled quantity is not verified, so check them at IB.
- The state of the entry is not known: IB has yet to show that it created it (1104 or 10147), the adapter
  is still reading back order updates missed across a reconnect, or TWS reports its link to IB lost while the
  entry is open.
- The adapter finds the refusal among the orders it reads back after missed updates.
- The cancel of an entry that TWS had transmitted cannot be sent.
- The adapter restored the child from the cache after a restart. It keeps the record of a list in
  memory only, so it cancels nothing for a list it did not submit.

IB refuses the children of an entry it refuses, so such an entry needs no cancel. An entry that IB
never created is different: when the adapter rejects it, TWS can keep the children it holds, so check
for them at IB. Independent orders, OCO and OUO lists, and a list with a child of a child do not go
out linked, so a refusal leaves their other orders.

An OCO or OUO order without a parent joins an IB OCA group named by its order list ID: OCO orders
use OCA type 1, which cancels the other orders when one fills or is canceled, and OUO orders use
type 2, which reduces the others. Both types block: IB routes one order of the group at a time, so
two orders cannot fill together and overfill. IB reduces the others in proportion to a fill, which
matches one-updates-other only for equal quantities, so the adapter denies an OUO list without a
parent whose quantities differ. IB rejects an OCA order that arrives after its group filled ("OCA
group is already filled"). An `ocaGroup` or `ocaType` in `IBOrderTags` replaces these values. An `ocaGroup` tag
without an `ocaType` uses type 3 (reduce without block), unless an OCO or OUO contingency sets the type. A
bracket's exits keep the link IB gives the children of one parent and take no OCA group.

Pass `params={"exchange": "IEX"}` to submit, submit-list, or modify commands to override the
cached contract exchange for that command. An omitted or empty value retains the cached exchange.
The override applies to an instrument of any type and, on submit-list, to every order of the list.
IB rejects an order on an exchange that does not list the contract ("No security definition has
been found for the request"). IB also rejects a modify that changes the exchange of the working
order ("Order being modified does not match original order"). On a modify, omit the parameter or
pass the exchange the order was submitted with.

A stock ID names the stock's primary listing, and its orders route by SMART, such as `AAPL.XNAS`.
A stock ID on another exchange routes its orders to that exchange: `AAPL.IEXG` and `AAPL.ARCX` load
AAPL on IEX and ARCA, and `AAPL.ISLAND` loads it on NASDAQ, as IB answers a request on ISLAND. An ID
on an exchange where IB does not list the stock fails to load. These IDs share one IB contract ID.
An order keeps the ID it was submitted on in its events and fills, also when the `exchange`
parameter routes it to the exchange of another loaded ID. An order the node did not submit resolves
to the ID whose exchange matches the order's exchange. TWS rejects a direct-routed order, also one
that the `exchange` parameter routes, with notice 10311 "This order will be directly routed to ..."
unless its API precautions allow direct routing. With direct routing allowed, TWS accepts the order
on the requested exchange and fills it there. A modify without the `exchange` parameter keeps the
order on that exchange.

IB holds one position per contract, so a stock held under IDs that share a contract ID reports its
position under one ID:

1. The ID of the cache's open position in the stock, when exactly one ID has one.
1. With no open position, the ID of the cached orders for the stock, when they all name one ID.
1. Otherwise the ID routed by SMART, such as `SAP.XETR` when `SAP.XETR` and `SAP.XFRA` are loaded.

In a mass status with no open position in the stock, the report moves to the ID whose fills in the
execution window hold the position, when the fills of every other ID net to flat. Thus, after a
restart with an empty cache, reconciliation does not open a second position on another ID.

IB accepts a new trailing stop price only together with a new trailing amount (error 10067). A
modify that sets a trailing stop's trigger must pass `params={"trailing_offset": <offset>}` in the
order's offset units: a price amount for `PRICE` offsets, or basis points for `BASIS_POINTS`
offsets. An offset equal to the current one is rejected by IB, and a trigger modify without the
parameter is rejected before it is sent.
The adapter reads `trailing_offset` only when the modify also sets a trigger price. To change only the offset,
set a new trigger price with it, since `modify_order` does not send an unchanged one alone.

IB refuses a modify of a partly filled order to a quantity at or below its filled quantity: error
434 at the filled quantity, and error 355 under order ID 0 below it. The adapter denies such a
modify before it sends it, using the filled quantity in IB's open orders. A 355 under order ID 0
rejects the pending modify when exactly one modify is pending, and so does a 10242 or a 10318 under order ID
0, which IB sends for a fractional size.

IB-specific order fields use a tag prefixed with `IBOrderTags:` followed by a JSON object. Keys use
the `ibapi` order field names in snake case or lower camel case. Unknown fields fail the order
conversion. The adapter normalizes `order_type`, `tif` or `timeInForce`, `action`, `oca_type`,
`trigger_method`, `origin`, `short_sale_slot`, `volatility_type`,
`reference_price_type`, `rule_80_a`, `open_close`, and `NonGuaranteed`. Active, stop, cancel, manual,
and good-till timestamps use `%Y%m%d %H:%M:%S UTC`.

The fields `deltaNeutralOrderType`, `deltaNeutralAuxPrice`, `deltaNeutralConId`,
`deltaNeutralSettlingFirm`, `deltaNeutralClearingAccount`, `deltaNeutralClearingIntent`,
`deltaNeutralOpenClose`, `deltaNeutralShortSale`, `deltaNeutralShortSaleSlot`, and
`deltaNeutralDesignatedLocation` set the delta-neutral hedge of a VOL order. The adapter gathers them
from all the `IBOrderTags` of the order, in any order and in any tag, and builds the hedge once. The
hedge exists only under `deltaNeutralOrderType`: an order whose tags give another of these fields
without it fails the order conversion. Delta-neutral hedge fields apply to volatility (VOL) orders;
On a non-VOL order, TWS rejected a hedge order type with error 321 (observed on limit orders). The
hedge is set only through these flat `deltaNeutral*` keys: a tag that gives the hedge as one
`deltaNeutral` object fails the order conversion.

The Python enums below give the accepted values for some tag fields. Pass `as_i32()` for a code enum
and `as_str()` for a string enum when building the JSON object, for example
`{"origin": IbOrderOrigin.FIRM.as_i32(), "rule80A": IbRule80A.AGENCY.as_str()}`.
`IbBuilderTimeInForce.GOOD_TILL_CROSSING` (`GTX`) is not an accepted `tif` value and fails the order
conversion. `IbTwapStrategyType` and `IbRiskAversion` give the values of the `strategyType` and
`riskAversion` entries of `algoParams`.

| Enum                   | Tag field                       | Value      |
| ---------------------- | ------------------------------- | ---------- |
| `IbOrderOrigin`        | `origin`                        | `as_i32()` |
| `IbShortSaleSlot`      | `shortSaleSlot`                 | `as_i32()` |
| `IbVolatilityType`     | `volatilityType`                | `as_i32()` |
| `IbReferencePriceType` | `referencePriceType`            | `as_i32()` |
| `IbRule80A`            | `rule80A`                       | `as_str()` |
| `IbOrderOpenClose`     | `openClose`                     | `as_str()` |
| `IbBuilderTimeInForce` | `tif`                           | `as_str()` |
| `IbTwapStrategyType`   | `algoParams` tag `strategyType` | `as_str()` |
| `IbRiskAversion`       | `algoParams` tag `riskAversion` | `as_str()` |

The adapter tracks each order by its IB order ID and reference, and checks each execution against the order
side. Thus, tags cannot set `orderId`, `clientId`, `permId`, `orderRef`, `totalQuantity`, `cashQty`,
`parentId`, or `transmit`. A tagged `action` must keep the order side: a SELL order may use `SSHORT` or
`SLONG`, but not `BUY`. Such a tag fails the order conversion.

The optional `conditions` array accepts these shapes:

| Condition        | Required fields          | Optional fields and defaults                          |
| ---------------- | ------------------------ | ----------------------------------------------------- |
| `price`          | `conId`, `price`         | `exchange="SMART"`, `isMore=True`, `triggerMethod=0`. |
| `time`           | `time`                   | `isMore=True`.                                        |
| `margin`         | `percent`                | `isMore=True`.                                        |
| `execution`      | `symbol`                 | `secType="STK"`, `exchange="SMART"`.                  |
| `volume`         | `conId`, `volume`        | `exchange="SMART"`, `isMore=True`.                    |
| `percent_change` | `conId`, `changePercent` | `exchange="SMART"`, `isMore=True`.                    |

Every condition accepts `conjunction="and"` or `"or"`. The default is `"and"`. The defaults apply
only to absent fields. An unknown condition type, a missing required field, a field the condition
does not take, such as `px`, a field of the wrong JSON type, such as a price given
as a string, or an integer outside the 32-bit range fails the order conversion, and the adapter
denies the order.

A `time` condition takes `YYYYMMDD-HH:MM:SS` in UTC, such as `20250315-13:30:00`, or
`YYYYMMDD HH:MM:SS` with an IANA zone name, such as `20250315 09:30:00 US/Eastern`. A zone name
applies that zone's rules: `EST` is a fixed UTC-5 zone with no daylight saving time, so use
`US/Eastern` for New York time. The adapter sends the instant to IB in UTC, and TWS echoes the
condition in the instrument's zone: `20261203-14:35:00` on a US stock comes back as
`20261203 09:35:00 US/Eastern`. A local time that the zone repeats when its clocks go back reads as
the earlier of the two instants. These times fail the order conversion:

- **No zone**: a time with a space and no zone. TWS reads such a time in its login zone, not the
  instrument's.
- **Unsupported form**: any other form, such as the UTC form with a zone added
  (`20250315-09:30:00 UTC`). The error names the accepted forms.
- **Skipped time**: a local time that the zone skips when its clocks go forward, such as
  `20250309 02:30:00 US/Eastern`. The error says that the zone skips it.

Set `"whatIf": true` in `IBOrderTags` to ask IB for an order's margin and commission without placing
it. The adapter rejects the order with the answer as its reason: the IB order state as JSON, with the
initial and maintenance margins and equity with loan before and after, the commission, and IB's warning
text. If IB refuses the order, such as with error 201 for an order the account's margin cannot carry, the
reason is IB's text. No answer within `request_timeout` also rejects the order. An order list with a
what-if order is denied.

### Account state

The connect fails when the initial account state does not arrive, or when the engine has not registered
the account within 30 seconds of it.

On connect and on each account query, the execution client reads one `reqAccountSummary` snapshot
for the configured account and maps its tags to typed margins, and to the balance of an account with
a `base_currency`. It then reads one `reqAccountUpdates` snapshot for the same account and cancels
that stream once IB signals the download end. Every raw tag and key from both snapshots lands in
`AccountState.info` under its IB name, so values IB publishes only on `updateAccountValue` (for
example `PostExpirationExcess` and `PostExpirationMargin`) are readable from Python alongside the
summary tags such as `TotalCashValue`. A key reported once per currency keeps the last value IB
sends.

TWS allows two `reqAccountSummary` requests at a time, and the client keeps one open for account
updates. Account queries therefore run one at a time: a query made while another runs waits for it,
and a query whose request gets no answer within `request_timeout` cancels it before the next one
starts.

The account has no base currency by default. The client then publishes one balance for each currency
in IB's account ledger, which it reads with `reqAccountUpdatesMulti` beside the account summary:

| Balance field          | Value                                                                     |
| ---------------------- | ------------------------------------------------------------------------- |
| Total                  | Cash IB holds in the currency, negative when the account has borrowed it. |
| Free, base currency    | `AvailableFunds`, limited to the total when the total is positive.        |
| Free, other currencies | The total, or zero when the total is negative.                            |

Margins are in the account's base currency, and `NetLiquidation` and the other summary tags are in
`AccountState.info`. A balance does not include the value of stocks or options, futures options among
them; `portfolio.equity()` adds it at their mark price, as
[reported cash balances](../concepts/portfolio.md#reported-cash-balances) describes. A balance already
holds the open profit or loss of futures, so `equity()` adds nothing for them. That profit or loss is
as of the last ledger update, about three minutes apart. Query `equity()` with the venue `IB` or the
venue of any open position: each counts the holdings on every venue.

When the ledger request ends or loses data, the client requests it again and publishes no account
state until the whole ledger has arrived. It also repeats such a request when IB does not end it within
`request_timeout`.

IB counts accrued interest (`AccruedCash`) and accrued dividends (`NetDividend`) in net liquidation
before it pays them. They are in no balance and are never free. `AccountState.info` lists their sum
for each currency under `balances_accrued`, and `portfolio.equity()` adds it, also for a currency
with no cash.

Set `base_currency` to the account's base currency, the currency IB reports the summary tags in, to
get one balance in that currency whose total is `NetLiquidation`. Use it also for an account that
holds several currencies, as `NetLiquidation` covers them all. The balance is marked as
[equity](../concepts/portfolio.md#reported-equity-balances), so `portfolio.equity()` returns it and
adds nothing. The portfolio converts P&L in other currencies with exchange rates from the cache, as for
any account with a base currency. The client logs an error if IB reports the balance in another
currency, which means that `base_currency` is not the account's base currency.

| `base_currency` | Balances                  | `portfolio.equity()`                          | As of                                                 |
| --------------- | ------------------------- | --------------------------------------------- | ----------------------------------------------------- |
| Unset           | Cash in each currency     | Per currency: cash, holdings, and accruals    | Cash: the last ledger update. Holdings: cached prices |
| Set             | One, in the base currency | One figure in the base currency: the IB total | IB's last account summary                             |

## Reconciliation

Mass status requests query three independent IB sources:

- Open and completed orders produce order status reports. A completed order listed as canceled or
  `Inactive` with nothing filled and a completed status text starting with `Rejected` is reported as
  rejected, with that text as the reason. An open order IB lists as `Inactive` with nothing filled is
  reported as `ACCEPTED`: IB can still work it, as it does an order it holds for a short-sale locate.
- Executions paired with commission reports produce fill reports. An execution IB replays without
  its commission report is most often a fill whose report IB has not sent yet. It produces a fill
  report with zero commission, so the engine does not infer a second fill for the order, and it marks
  its instrument's fills incomplete. Executions of an instrument the node has not loaded are skipped,
  logged once per instrument with their count, and also mark its fills incomplete.
  A request with a start time reaches back to the UTC day of the start, at most 7 days, because IB
  returns no earlier executions. A lookback longer than IB's completed-orders period can return fills
  of orders IB no longer lists, and reconciliation drops those fills for lack of an order report. Keep
  the lookback within that period, or rely on a persisted cache that holds the orders.

  TWS can leave a request for the executions of earlier days without an end. Connect asks for the
  last 7 days once. When TWS does not list them within 10 seconds, or within a shorter
  `request_timeout`, or answers with an error, the client reads the current day only and warns that
  fills of earlier days were not read. A mass status whose lookback starts on an earlier day then
  fails, and startup with it: start the node without a lookback, which reads the current day only.

  IB stamps an execution in UTC or with a time zone name. The adapter resolves IANA names, the main
  Windows time zone IDs, gateway names such as `BRT`, `SGT`, or `British Summer Time`, and the
  abbreviations `WEST`, `CEST`, `EEST`, `EDT`, `CDT`, `CST`, `MDT`, `PDT`, `PST`, `AKDT`, and
  `AKST`, reading `CDT`, `CST`, and `PST` as North American zones. A fill whose zone it does not
  know, live or replayed, takes the time it was received as its event time, with a warning, and a
  fill report time window does not exclude it. The trade ID still identifies the fill, so a replay
  is not applied twice, but the replay order behind a position's average price can differ from IB's.
- Account positions produce position status reports. A position in a contract the provider cannot
  build an instrument for, such as a filtered security type or one IB has no definition for, is
  left out with an error log. A lookup that fails on the connection or gets no answer within
  `request_timeout` fails the whole report, so the engine does not read the missing position as flat.
  Before reconciliation, connect publishes the instruments of the open positions within one
  `request_timeout` for all of them, and stops at the first lookup that times out.
- During an internet outage TWS can leave an executions or account request open without an answer.
  It answers a positions request with notice 2151 ("Positions info is not available yet.") and
  nothing more, which fails the position report and the position read at connect at once, with
  that notice. The position report also fails when the positions, with the instrument lookups they
  need, do not end within `request_timeout`, and the fill report when the executions do not. At
  connect, the position read and the account updates read fail the same way with a warning, and
  connect goes on. A first account state that does not arrive within `request_timeout` fails the
  connect.

IB answers these requests one at a time, so a fill can fall between them. A mass status therefore reads the
executions, the positions, the orders, and the executions again. It accepts that read when the second
execution list has no execution that the first one lacks, and lists each execution that the order update
stream delivered in the same window. Otherwise, it reads the account again.

If no read passes within `request_timeout`, the mass status fails and startup fails with it. This happens on
an account that does not stop trading. The node's `timeout_reconciliation` also bounds the start: its default
of 30 seconds ends such a start before the default `request_timeout` of 60 seconds does.

A fill that the stream delivers during the start reaches the cache after the node starts. The mass status
leaves it to the stream where the reports cannot give it to both the order and the position:

- **Cached combo leg**: the fill is taken out of the leg's position report, see
  [Generic spreads](#generic-spreads).
- **Currency pair with `reconciliation_lookback_mins` set**: when the stream delivered each fill that
  a cached order lacks, the order is left out of the order and fill reports. When it delivered some
  of them and not others, the start fails with an error that names the order: start the node again,
  as a new start has no delivered fill.

The adapter reports no position for a forex pair. IB's `CASH` position rows are TWS's virtual FX
position, which can differ from the account's cash and executions, and the currencies held are
account balances. A forex position therefore comes from fills. With `reconciliation_lookback_mins`
set, fill reports read at startup cannot open or add to a forex position (see
[bounded history safety](../concepts/execution/reconciliation_startup.md#bounded-history-safety)),
so keep forex orders and positions in a persisted cache. Without a lookback, reconciliation rebuilds
forex positions from the fills IB returns.

On connect, the execution client publishes an `OrderFilled` event for each listed fill that a cached
currency pair order lacks and the stream does not deliver, such as one made while the node was down.
The events apply before startup reconciliation, so the strategies start with the positions, and
reconciliation then reports the quantity and end of the order as for any other. The order's trade IDs
show which fills it lacks, and a correction of an execution it holds is not one of them. When the
cached quantity of an order cannot take all its missing fills, such as after a change in TWS, the
client publishes none, warns, and leaves the order to reconciliation, which with a lookback applies
the fills to the order only.

When IB counts a quantity as filled and lists no execution for it, reconciliation can infer a fill
under a trade ID of its own. Once a cached position holds that fill, the client publishes no execution
made before it, so the position does not get the quantity twice. It compares TWS's execution time with
the inferred fill's time, so a clock difference can move this boundary. When IB no longer lists the
order, reconciliation can still add the listed execution to the order's filled quantity.

The engine drops a fill of an instrument the cache does not have. The execution client therefore holds a live
report of such an instrument until the data engine has taken its definition, and then sends that instrument's
reports in arrival order; other reports do not wait. If the cache does not accept the definition, the client
logs an error and sends the reports on: reconcile them. A client stop sends held reports on with a warning.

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

Otherwise the report keeps IB's average cost, rounded to the instrument's price precision, and marks it
`AvgPxReconciliation::OpeningOnly`. Commissions can move IB's average cost by more than one price
increment per unit, for example on futures and options, so reconciliation does not compare it with a
cached fill-price average. The quantity check still applies. During recovery, opening from flat or
flipping the position uses the reported average cost, and same-side increases and reductions use the
cached average as the reconciliation fill price. The report also sets `avg_px_open_precision` to the
price precision.

When replayed fills replace IB's average cost, the report is marked `AvgPxReconciliation::Match` and
the adapter clears `avg_px_open_precision`. Comparisons then use the default 0.01% relative tolerance.

IB can report an average cost that is not a price, such as a negative one, until its daily reset. The
report then carries no average price, unless the fills opened the position within the window. In that
case it carries their entry price.

On connect, the execution client resolves the instrument of every open position in the account. It publishes
any instrument absent from the cache. Thus, a position in a contract outside the provider's `load_ids` still
recovers at startup instead of aborting the node.

For a pending-cancel order that IB lists neither as open nor as completed, the adapter checks execution
history before emitting a canceled event. Replayed executions are deduplicated after terminal order
state is evicted, including generated spread-leg fills.

IB reports an option exercise, assignment, or lapse as executions on the option and the
underlying, with no commission report. The execution client reports each one as a fill with zero
commission under venue order ID `EXERCISE-<execution ID>`, which the engine records as an external
order. At startup, reconciliation takes positions changed by an earlier exercise from IB's position
reports.

The adapter recognizes these executions by the marks TWS puts on them. A physical assignment or
exercise whose stock execution carries no such mark and no commission report can still stop startup:
the client cannot confirm that its order is terminal.

After a restart, orders a previous session left working return as open external orders. IB's `PreSubmitted`
status, used for example while an order waits for its `goodAfterTime`, maps to `ACCEPTED`. The execution
client resolves each restored order's IB order ID from its `PERM-` venue order ID and tracks it, so later IB
status updates, fills, and cancels reach the owning strategy. Filled orders from the previous session
reconcile from their real executions. The adapter reports no price for market-type orders, so reconciliation
never infers a fill at price 0.

Replies to execution queries (`reqExecutions`) and their commission reports reach only the query that
requested them, not IB's order update stream. Thus, every execution on the update stream is a live fill,
and startup and periodic execution queries do not apply the same fills again.

A live fill waits for its commission report, except a combo-level fill, which carries no commission.
If the report has not arrived after about 5 seconds, the adapter uses zero commission as a fallback.
A real fee that arrives after the fill goes out triggers a warning, and an execution IB repeats
after that emits no second fill. The emitted fill cannot be amended, but a fee that arrives while the
fill is still held, for its contract to load or for its order to resolve, is applied to it. An execution
still waiting for its report when the execution client stops is dropped with a warning.
The adapter treats an exact `-1.0` commission as a pending fee. NautilusTrader users have
reported this value before IB computes the fee. The live stream delivers only the first
report per execution. After a pending first report, the adapter uses the zero-commission
fallback once the wait ends and it has a currency for the commission. Execution queries can
still return the confirmed fee. The adapter also treats a genuine
rebate of exactly 1.00 as pending and uses zero for amounts too large to represent.

## Symbology and instruments

`InteractiveBrokersInstrumentProviderConfig.symbology_method` selects one of two public methods:

| Method                       | Use                                                       |
| ---------------------------- | --------------------------------------------------------- |
| `SymbologyMethod.SIMPLIFIED` | Readable IDs for normal instrument lookup and examples.   |
| `SymbologyMethod.RAW`        | IDs that retain the IB security type for explicit lookup. |

One symbology value built from this setting drives every mapping site in the adapter, so data,
execution, and provider paths always resolve identical IDs. Raw symbology (`AAPL=STK.XNAS`) preserves
the IB security type and supports local symbols that simplified rules cannot express, such as complex
international listings. Standard futures year suffixes are normalized under both methods.

Standard futures and futures-option codes use two-digit years by default, such as `YMM26.XCBT`
and `YMM26 C45000.XCBT`. Futures-option underlying codes use the same year digits. The instrument's
`raw_symbol` keeps the native IB symbol.

EUREX futures use the trading class as the root, such as `FESXZ26.EUREX` for IB's local symbol
`FESX 20261218 M`. A request by IB's local symbol, such as `FESX 20261218 M.EUREX`, loads the
instrument as `FESXZ26.EUREX`, so update configured IDs and rebuild instrument caches that hold
local-symbol IDs.

IB gives CDE and SGX futures local symbols with a two-digit year, such as `CGBZ26` and `CNZ26`, where
other exchanges use one digit, such as `ESZ6` on CME. These futures keep IB's local symbol under both
year-digit settings, such as `CGBZ26.XMOD` with the Montreal Exchange MIC (the default), or
`CGBZ26.CDE` with `convert_exchange_to_mic_venue=False`.

**Futures exchanges**:

- **Verified**: futures on these exchanges load back from their IDs on paper TWS, also on the
  exchange's MIC where it has one: CME, CBOT, NYMEX, COMEX, NYBOT, CFE, EUREX, MONEP, MEFFRV, FTA, OMS,
  ENDEX, ICEEU, IDEM, BELFOX, CDE, MEXDER, HKFE, SGX, OSE.JPN, KSE, and SNFE.
- **Unverified**: the other futures exchanges the adapter knows (ICE, ICEEUSOFT, IPE, KCBT, MGE, VRTX,
  DTB, SOFFEX, CBOE, CMECRYPTO, and IB's other legacy US futures codes) have no such check. On paper
  TWS, IB found no futures on CBOE or CMECRYPTO for the symbols tried. The adapter does not treat
  LMEOTC, SMFE, or NYSELIFFE as futures exchanges, and IB found no futures on LMEOTC or SMFE on
  paper TWS.

Other simplified ID forms:

- **Index**: an ID with a `^` prefix names IB's local symbol of the index, such as `^SX5E.EUREX` for the
  Euro STOXX 50, whose IB symbol is `ESTX50`. The prefix decides before the futures forms, so `^N225.OSE/JPN`
  and `^VIX9D.CBOE` load indices.
- **Continuous future**: an ID on an exchange that lists futures whose symbol IB finds no future or stock
  for is requested as a continuous future, such as `ESTX50.EUREX`, `N225.OSE/JPN`, or `K200.KSE`.
- **KSE and SGX futures**: these exchanges list futures under IDs of the stock form, such as `016Z.KSE` for
  a KOSPI 200 future and `CNZ26.SGX`. An ID that IB finds no stock for is requested as a future by its
  local symbol. Stock IDs, such as `D05.SGX`, still load stocks.
- **KSE, OSE, and SEHK options**: these exchanges name options by local symbols that read as stock or
  futures symbols, such as `K200220L6.KS.KSE`, `131127718.OSE/JPN`, and `TCH DEC26 640 P.SEHK`. An ID that IB
  finds no stock or future for is requested as an option by its local symbol.
- **SMART is not a venue**: SMART is IB's order router and names no market, so an ID on SMART of any type,
  such as `AAPL.SMART`, `AAPL=STK.SMART`, or `AAPL  261218C00350000.SMART`, fails to load. For a stock, use
  the MIC of its primary exchange, such as `AAPL.XNAS`, or the IB code of that exchange, such as
  `AAPL.NASDAQ`. Both route orders by SMART. CFDs take the `IBCFD` venue, so SMART never selects a CFD. The
  adapter never reports an instrument under SMART: a contract on SMART that names no market, such as a US
  Treasury bond, gets no instrument ID. Instruments on SMART that a Nautilus cache holds from earlier
  versions are skipped with a warning, and an instrument cache file from an earlier version is rebuilt
  from IB.
- **Contracts in orders and fills**: IB reports an order on the exchange it was sent to, such as SMART with
  no primary exchange, and an execution on the exchange that filled it, such as IEX or ARCA for a stock and
  MX2 or BOX for an option, so neither names the listing. A contract of a loaded instrument resolves by
  contract ID. When several loaded IDs share the contract ID, such as `AAPL.NASDAQ` and `AAPL.ARCA`, an
  order resolves to the one routed to its exchange, and an execution to the instrument of its order, else to
  the one routed by SMART. For a contract ID no loaded instrument holds, its instrument is loaded once per
  contract ID from its contract details, on SMART first for a stock or option, and named from them:
  `AAPL.XNAS`, `AAPL  261218C00350000.OPRA`. Reconciliation skips orders and fills whose instrument the
  cache does not hold, so each instrument loaded this way is published once when it loads: at connect for
  the open and completed orders and fills, in a later order or fill report, or for a live fill of an
  untracked order, such as the stock an option assignment delivers, before the fill is reported. A contract ID IB
  has no security definition for is skipped with a warning that names it. Other clients' open orders are
  listed only with `fetch_all_open_orders=True`.
- **US options**: an option IB routes by SMART in USD, including an index option such as SPXW, takes the
  `OPRA` venue with its OCC symbol, such as `AAPL  261218C00350000.OPRA` or `SPXW  261218C06000000.OPRA`.
  These are the IDs Databento's OPRA consolidated feed uses. Orders route by SMART. An OCC symbol on one of
  the option's exchanges, such as `AAPL  261218C00350000.CBOE`, routes to that exchange. IB reports an
  option position on one of its exchanges, such as AMEX, and a fill on the executing exchange; both resolve
  by contract ID, as described below.
- **Several listings**: a stock request on SMART without a primary exchange, such as one sent with the
  `exchange` filter `SMART`, fails when IB answers with more than one listing, and the error names each
  listing's exchange and currency. IB answers AAPL with its NASDAQ, EBS, and TSE listings, in an order that
  varies between answers.
- **Exchanges listing stocks and futures**: the futures forms apply only on an exchange that lists futures
  itself, so with MIC venues `ENI.XMIL` loads the stock, although XMIL also lists the futures exchange IDEM.

HKFE futures options keep IB's local symbol under both year-digit settings, such as `PHS11600L6.HKFE`
for an HSI futures option: the trading class, the strike, a letter for the month and right (`A` to `L`
are calls from January to December, `M` to `X` are puts), and the last digit of the year. A
futures-option local symbol in no known form keeps its security type, such as `PHS11600L6W04=FOP.HKFE`.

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

A stock's lot size is IB's size increment when that is a whole number of shares, such as the board
lot of 400 for HSBC (`5`) on SEHK. A stock IB trades in fractions of a share keeps a lot size of 100.

A stock has size precision 0, so the adapter drops a trade with a fraction of a share rather than
round it. The saved trades of a US stock then lack its odd fractional trades, and volumes computed
from them are low.

A contract that IB reports without a currency does not load, such as the US Treasury bond with
CUSIP `912810TM0`, which IB reports without a symbol or currency.

The symbology method controls symbol conversion. Venue selection is a separate step with this
precedence:

1. CFD and commodity contracts use the adapter pseudo-venues `IBCFD` and `IBCMDTY`.
1. A matching `symbol_to_mic_venue` prefix wins for other security types. The longest matching
   prefix wins, so `ESTX` takes `ESTX50` from `ES`.
   For example, mapping `AAPL` to `XNAS` also assigns `XNAS` to SMART-routed AAPL options.
1. A stock takes the exchange it routes to when that is neither SMART nor its primary exchange, such as
   `AAPL.ARCA` for AAPL details on ARCA. Otherwise its primary exchange, or a compatible cached venue of
   its symbol, takes precedence over SMART routing. A stock contract on SMART with neither gets no
   instrument ID. Stocks skip the next two rules.
1. A contract of another type takes the venue that the loaded instruments of its exchange share,
   such as `XCME` for every CME contract after `ESH27.XCME` loads. SMART and an exchange whose
   instruments use more than one venue skip this rule.
1. A contract routed by SMART takes its market: `OPRA` for a US option, else its primary exchange, else the
   first other exchange in its contract details. A contract with none of these gets no instrument ID.
1. By default (`convert_exchange_to_mic_venue=True`), a known exchange, a stock's included, converts to
   its MIC with the table below. An exchange that several MICs list converts to the first: CME futures to
   `XCME`, never `GLBX`. An ID on another MIC of the same exchange, such as `GLBX` for CME,
   still loads, but the adapter reports its instrument under the converted MIC.
1. The remaining IB exchange value becomes the venue.

When legacy OCC option listings without `ibOccListingById` share a contract ID, an order and its
fill that the adapter cannot match to a cached order use the sole listing with a cached open
position. With no open position, they use the loaded listing derived by the SMART venue rules.
Position reports follow the same preference. When cached orders all name one listing, that
listing takes precedence over the SMART fallback. If several listings hold open positions or
the SMART venue listing is unavailable, the usual report routing applies. A targeted position
query for the listing that owns the contract ID keeps its existing routing.
A US option trades on several exchanges, so `OPRA` gives it a venue independent of where a fill
executes, while a directly routed stock order keeps the exchange in its order echo.

| Region           | IB exchange and MIC                                                                                                                                                                                                                                     |
| ---------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| US futures       | CME `XCME`, CBOT `XCBT`, NYMEX `XNYM`, COMEX `XCEC`, NYBOT `IFUS`, CFE `XCBF`, ENDEX `NDEX`                                                                                                                                                             |
| US stocks        | NASDAQ `XNAS`, NYSE `XNYS`, AMEX `XASE`, ARCA `ARCX`, BATS `BATS`, IEX `IEXG`                                                                                                                                                                           |
| US options       | CBOE `XCBO`, ISE `XISX`; US options routed by SMART take `OPRA`                                                                                                                                                                                         |
| Canada, Mexico   | TSE `XTSE`, CDE `XMOD`, MEXI `XMEX`, MEXDER `XEMD`                                                                                                                                                                                                      |
| Europe stocks    | LSE `XLON`, SBF `XPAR`, IBIS `XETR`, FWB `XFRA`, SWB `XSTU`, AEB `XAMS`, ENEXT.BE `XBRU`, BVL `XLIS`, ISED `XDUB`, EBS, SIX, and SWX `XSWX`, VRTX `XSVX`, BVME and BIT `XMIL`, BM `XMAD`, VSE `XWBO`, BATEEN `DXEX`, BUX `XBUD`, PRA `XPRA`, WSE `XWAR` |
| Nordics          | SFB `XSTO`, CPH `XCSE`, HEX `XHEL`, OSE `XOSL`, ISB `XICE`                                                                                                                                                                                              |
| Europe futures   | EUREX, DTB, and SOFFEX `XEUR`, ICEEU, ICEEUSOFT, and IPE `IFEU`, MONEP `XMON`, MEFFRV `XMRV`, IDEM `XMIL`, BELFOX `XBRD`                                                                                                                                |
| Asia and Pacific | ASX `XASX`, SNFE `XSFE`, SEHK `XHKG`, HKFE `XHKF`, SGX `XSES`, TSEJ and TSE.JPN `XTKS`, OSE.JPN `XOSE`, KSE and KRX `XKRX`, TWSE `XTAI`, SEHKNTL and SSE `XSHG`, SEHKSZSE `XSHE`, NSE `XNSE`, BSE `XBOM`                                                |
| Other            | JSE `XJSE`, TASE `XTAE`, BVC `XBOG`, BVMF `BVMF`                                                                                                                                                                                                        |

IB names Toronto `TSE` and Oslo `OSE`; Tokyo is `TSEJ` and Osaka `OSE.JPN`. Exchanges IB also lists
for European stocks, such as TGATE, GETTEX, and the multilateral venues (CHIXDE, TRQXDE, AQEUDE), keep
their IB code.

The adapter names instruments by MIC venue by default, such as `AAPL.XNAS`, `SPY.ARCX`, and `ESZ26.XCME`.
To keep IB exchange codes, such as `AAPL.NASDAQ`, `SPY.ARCA`, and `ESZ26.CME`, set
`convert_exchange_to_mic_venue=False` in the provider config of both the data and execution clients. An
ID requested on an IB exchange code, such as `AAPL.NASDAQ` in `load_ids`, keeps that venue in both
modes. The setting changes the IDs the adapter derives itself: instruments of `load_contracts`, chains,
positions, and the contracts of orders and fills.

**Exchanges without a MIC**: an exchange that is not in the table keeps its IB code as the venue. These
include:

- **Pseudo-venues and markets**: `IDEALPRO` (forex), `PAXOS` and `ZEROHASH` (crypto), `IBCFD`, `IBCMDTY`, and
  `OPRA`.
- **Futures exchanges**: FTA, OMS, ICE, KCBT, MGE, and IB's legacy US futures codes (GLOBEX, ECBOT,
  CMECRYPTO, CMECURRENCY, CMEINDEX, CMEINTEREST, CMEPRECIOUS, CMEWEATHER, NYMEXENERGY, NYMEXMETALS,
  NYMEXNG, and the FLOOR and OPTIONS codes of CBOT, CFE, CME, NYBOT, and NYMEX).
- **Stock venues**: ISLAND and the European stock venues named above.

**Upgrading from IB-code venues**: instruments that a Nautilus cache holds under IB codes, such as
`AAPL.NASDAQ`, still load, and their orders, fills, and positions keep those IDs. The adapter skips such
an instrument only when the cache also holds its contract under the MIC venue. Instruments loaded from IB
for the first time take MIC venues, so set `convert_exchange_to_mic_venue=False` to keep one naming
scheme with existing caches, catalogs, and configured IDs. An instrument cache file (`cache_path`) from
an earlier version is rebuilt from IB.

An instrument ID string splits at its last dot, so an IB exchange code with a dot becomes a venue
with a slash: OSE.JPN is the venue `OSE/JPN`, as in `161120019.OSE/JPN` for an N225 mini future.
OSE futures local symbols name no root or month, so on a futures venue a symbol in no known form
that contains a digit is requested as a futures local symbol.

```mermaid
flowchart TD
    A{CFD or commodity contract?} -- yes --> P[Pseudo-venue IBCFD or IBCMDTY]
    A -- no --> B{symbol_to_mic_venue prefix match?}
    B -- yes --> M[Configured MIC venue]
    B -- no --> C{Stock?}
    C -- yes --> S[Direct exchange, else primary exchange or compatible cached venue, else none]
    C -- no --> L{Loaded instruments of the exchange share one venue?}
    L -- yes --> V[Shared loaded venue]
    L -- no --> D{SMART contract with a market: OPRA, primary, or valid exchange?}
    D -- yes --> E[Market exchange]
    D -- no --> F{convert_exchange_to_mic_venue and known exchange?}
    S --> F
    E --> F
    F -- yes --> G[Converted MIC venue]
    F -- no --> H[Remaining IB exchange value]
```

The pseudo-venues are part of the adapter namespace under both symbology methods. For example, simplified
symbology can produce `IBDE30.IBCFD` or `XAUUSD.IBCMDTY`, while raw symbology adds the security type to the
symbol. These venues take precedence over `symbol_to_mic_venue` and `convert_exchange_to_mic_venue`. They do
not describe a separate IB routing mechanism.

A contract built from an instrument ID carries the instrument's currency when it is known and an empty
currency otherwise. IB resolves an empty currency when the other fields identify one listing, while a wrong
currency finds nothing (error 200). Forex pairs use their quote currency, and OPRA options use USD.

An option's expiry time is its last trade time in the zone IB states for it. For options on US stocks and ETFs,
IB sends the New York time under the zone of the requested exchange, so the adapter reads it as New York time.
TWS renders the time in UTC or in the operator's zone by converting from that exchange zone, so the adapter
first converts such a time back to the exchange zone's clock.
When IB sends the expiry as a date alone, as for standard monthly US equity options, the expiry is the close of
the trading session, which can differ from the last trade time by up to 15 minutes.

For futures, the adapter uses the last-trade time with its zone as TWS sends it. An explicit zone or a
dashed UTC time takes precedence over the contract's time zone, so the expiry is the same UTC instant
whatever instrument time zone TWS or IB Gateway uses ([#5846](https://github.com/nautechsystems/nautilus_trader/issues/5846)).
A last-trade time without a zone uses the contract's time zone. A zone name the adapter cannot resolve
fails the instrument.

A derivative spread expires at the earliest last-trade time among its legs. The adapter estimates its
activation as 90 days before that time.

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
| `convert_exchange_to_mic_venue` | `True`       | Use MIC venues (`XNAS`), or `False` for IB codes.       |
| `symbol_to_mic_venue`           | Empty        | Override venues for matching symbol prefixes.           |
| `filter_sec_types`              | Empty        | Exclude selected IB security types.                     |
| `filter_callable`               | `None`       | Apply a Python callable by fully qualified import path. |
| `cache_path`                    | `None`       | Read and write the instrument cache at this path.       |

With `cache_validity_days=None`, the cache file never expires. The adapter reads `cache_path` at startup. It
writes the file after loading a chain or a `BAG` contract, after an instruments request with contract specs,
and after a forced instruments refresh. Loading `load_ids` or single contracts does not write it.

`filter_sec_types` takes IB security type codes: `STK`, `OPT`, `FUT`, `CONTFUT`, `IND`, `FOP`, `CASH`,
`BAG`, `WAR`, `BOND`, `CMDTY`, `NEWS`, `FUND`, `CRYPTO`, and `CFD`. `filter_callable` is a `module.function`
path. The function receives each instrument and returns a boolean: `False` drops it, and an exception fails
that load. Startup fails when a filter leaves a `load_ids` or `load_contracts` entry without an instrument.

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

:::note
Each contract dictionary names `secType`, or gives a positive `conId` alone for IB to resolve. A
dictionary without `secType` leaves the security type unset: the adapter does not read it as a stock
(`STK`), as earlier versions did, so name `STK` for a stock given by symbol.
:::

The dictionaries take these keys. The adapter ignores any other key, so a misspelled one such as
`primary_exchange` has no effect.

| Key                                              | Value                                                           |
| ------------------------------------------------ | --------------------------------------------------------------- |
| `secType`                                        | IB security type code, such as `STK`.                           |
| `conId`                                          | IB contract ID, a number.                                       |
| `symbol`, `localSymbol`                          | IB symbol and local symbol.                                     |
| `exchange`, `primaryExchange`                    | IB exchange codes.                                              |
| `currency`, `tradingClass`                       | Currency code and IB trading class.                             |
| `lastTradeDateOrContractMonth`                   | `YYYYMMDD` or `YYYYMM`.                                         |
| `strike`                                         | Number.                                                         |
| `right`                                          | `C`, `CALL`, `P`, or `PUT`.                                     |
| `multiplier`                                     | Number in a string.                                             |
| `includeExpired`                                 | Boolean.                                                        |
| `secIdType`, `secId`                             | `CUSIP`, `ISIN`, `SEDOL`, `RIC`, or `FIGI`, and the identifier. |
| `issuerId`, `description`                        | IB issuer ID and contract description.                          |
| `comboLegs`, `comboLegsDescrip`                  | Legs of a `BAG` contract and their description.                 |
| `build_options_chain`, `build_futures_chain`     | Boolean chain flags.                                            |
| `min_expiry_days`, `max_expiry_days`             | Chain bounds in days.                                           |
| `options_chain_exchange`, `optionsChainExchange` | Exchange of the option chain.                                   |

Set `includeExpired` to `True` in a futures contract dictionary to request expired contracts when
building its futures chain. The adapter includes expired contracts by default when building a
continuous future's chain. The chain's expiry bounds still apply.

Without a chain flag, `CONTFUT` represents IB's continuous future. IB limits continuous futures to historical
data. They do not support live subscriptions or orders.

Chain loading follows these rules:

- **Entry contract**: `build_futures_chain` on its own loads the dated futures and not the entry's own
  contract, so a `CONTFUT` entry with it loads no continuous future. `build_options_chain` also loads the
  underlying, except for `CONTFUT`.
- **Provider flags**: the provider-level chain flags apply to every `load_contracts` entry without its own
  flag, and never to `load_ids`.
- **Expiry bounds**: a dictionary's `min_expiry_days` and `max_expiry_days` override the provider's values,
  except for option chains loaded at startup, where the stricter of the two applies.
- **Option exchange**: options load from `options_chain_exchange`, else from the entry's `exchange`, else from
  the exchange of the underlying.
- **`conId` alone**: a chain entry can give a `conId` without a symbol or exchange, and TWS completes it. Its
  futures chain then holds only the trading class of that contract.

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
submission. IB rejects leg ratios with a common factor, such as 2:2, so the provider refuses such a
spread: use the reduced ratios (1:1) and scale the order quantity. TWS gives every combo on one exchange
the same BAG contract ID, so the adapter identifies a spread by its legs, never by that ID.

Spread executions come back from IB as a combo-level fill for the spread order and one execution per leg. Each
leg execution becomes an `OrderFilled` event on the leg instrument under the spread order's strategy. It has a
`-LEG-` client order ID. The execution engine applies it to the leg position without an order of its own. IB
sends commission reports for the leg executions only, so the combo-level fill carries zero commission.

On connect, the execution client loads and publishes the spread and leg instruments of every open or completed
combo order, and of every combo fill in the last 7 days, the most IB serves. Thus, startup reconciliation
restores those orders and fills even when the node does not load the spread itself. A spread whose legs cannot
be loaded is logged with the cause, and only its fills are skipped. Startup fill reports hold each combo order's
combo-level fills. For a combo order the cache does not hold, such as after a restart with an empty cache, the
mass status also reports each leg as a filled order with its fills, under the client order ID, venue order ID,
and trade ID the live path gives the leg fill. The leg positions then rebuild from those fills with their
commissions.

For a combo order the cache holds, a report cannot keep the order's strategy, so the execution client
publishes an `OrderFilled` event for each leg fill that no cached position holds, open, closed, or archived.
The event has the identity and commission the live path gives the leg fill, and the combo order's strategy.

The client does this on connect, so the events apply before startup reconciliation, and the strategies start
with the leg positions. A missing fill does not prove that the position lacks it: an earlier correction, a
purge, or a corrected execution can hold it.

A fill made before the current cycle of a cached position opened is history that the position left out,
such as a round trip made before the node first ran. For each leg contract, the client neither
publishes nor counts a fill older than the latest opening among the account's cached positions of that
contract, open or closed. It then adds up:

- the cached positions of all strategies of the account, and
- every remaining listed fill of the contract that no cached position holds: the leg fills to publish,
  and any other, such as the fill of a plain order on the leg, which reconciliation applies or offsets.

It publishes the leg fills of that contract only when the sum equals IB's position, with a contract IB lists no
position for counting as flat. It reads the positions and the executions with no execution between them, as a
mass status does. Otherwise it warns once, naming the contract, and reconciliation settles the position from
IB's position report. A mass status publishes no leg fill: it leaves the delivered ones out of the leg position
reports until their events apply, and leaves the others to those reports, so it skips a later copy of one.

When an earlier start did not cache the combo order, its legs got orders of their own, which ended with the
fills they had. A later leg fill then takes these leg IDs with the execution ID as a suffix.

These checks have limits:

- **Purged or corrected positions**: positions purged from the cache give no opening time and do not show
  their fills as applied, and neither does a position that an earlier start corrected under trade IDs of
  its own. When such fills net to zero, such as an opening and a closing order, the sum still equals IB's
  position, so the client publishes them again and the realized PnL of that round trip counts twice.
- **Same second**: an earlier fill stamped in the same second as the cycle's opening is still published.
- **Clock difference**: a position that reconciliation opened without an execution carries a local
  timestamp, so a difference from TWS's clock can move the boundary.
- **Fill missed while running**: a later connect does not publish a leg fill older than the current
  cycle's opening. Reconciliation still settles the quantity, but not that fill's realized PnL.
- **Other fills**: the boundary applies only to what the client publishes on connect. The execution
  engine applies any live fill the adapter sends, however old.
- **Hedging OMS**: the boundary is not verified for hedging positions.

Startup skips orders whose security type is excluded by `filter_sec_types`. For other orders,
startup fails if the adapter cannot resolve a listed order that could still be working. A later
completed row for the same account and permanent order ID can establish that the open row is
terminal. Unresolved terminal rows make the snapshot incomplete when their completion is within
the lookback or unknown, and unresolved rows from the open listing also make it incomplete.

When IB omits an expected commission report, the adapter makes one bounded repeat request.
If the fee is still missing, startup requires evidence that the order is terminal. A matching
completed row can establish this even when its BAG contract cannot be resolved. If IB no
longer lists the order, a persisted terminal order with the same account and permanent ID can
provide the evidence. A live working listing takes precedence over the persisted state.

Fills for confirmed terminal orders retain zero commission and make the snapshot incomplete.
Option exercise, assignment, and expiry fills can have zero commission without making the
snapshot incomplete. TWS may not mark an expiry as such, so an option execution at price 0 on or
after the contract's last trade date also needs no evidence of a terminal order: no order can be
working an expired option.

### Price magnifier

IB prices some contracts in a sub-unit of their currency, such as CBOT grains in cents and LSE
stocks in pence, and reports a `priceMagnifier` for them (100 for both). The adapter divides every
price IB reports for such a contract by the magnifier (market data, historical data, fills, and
order reports), and multiplies the prices of orders it sends by it. Nautilus prices are therefore
in the contract's currency, so a ZC bar IB reports at 486.25 is 4.8625, and `price * multiplier`
is the contract value. On paper TWS, `minTick` and the market rule rows of magnified contracts
(CBOT futures such as ZC and ZL, and LSE, JSE, and TASE stocks) are in the contract's currency. The
instrument's fixed price increment uses `minTick` as reported. IB's contract details report a magnified option's
strike in the contract's currency already, so the instrument's strike is that value. TWS reads the
strike of a request in IB's units and refuses the contract details strike, so the contracts the
adapter sends for a magnified contract carry its contract ID and no strike. Prices given in `IBOrderTags` (for example `starting_price`, `stock_ref_price`,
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
- **Rebuild cached magnified options.** Versions 2.0.0rc8 and rc9 divided a magnified option's
  strike by the magnifier, although IB reports it in the contract's currency already, so an option
  instrument they cached loads with its strike divided by the magnifier. Delete the provider's
  instrument cache file (`cache_path`), and remove those instruments from any cache database the
  node loads instruments from, so the adapter loads them again from IB. Other instruments are
  unchanged: their price increment is IB's `minTick` in both versions.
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
| `use_regular_trading_hours`      | `True`                    | Restrict requests to regular trading hours; `True` blocks write-back.       |
| `market_data_type`               | `MarketDataType.REALTIME` | Select real-time, frozen, delayed, or delayed-frozen data.                  |
| `ignore_quote_tick_size_updates` | `False`                   | Filter quote changes that update only size.                                 |
| `connection_timeout`             | `300` seconds             | Set the socket connection timeout.                                          |
| `request_timeout`                | `300` seconds             | Bound each IB request with one reply, such as a historical bars request.    |
| `handle_revised_bars`            | `False`                   | Publish every revision of an open bar instead of each completed bar once.   |
| `batch_quotes`                   | `True`                    | Prefer `reqMktData` for quote subscriptions.                                |
| `all_last_trades`                | `True`                    | Include AllLast trades; set `False` to request Last trades only.            |
| `subscription_idle_timeout_secs` | `None`                    | Emit a custom-data event after this many seconds without subscription data. |
| `max_reconnect_attempts`         | `None`                    | Bound ibapi's automatic reconnect attempts.                                 |
| `book_snapshot_timeout_secs`     | `10`                      | Request depth again when no row arrives in this many seconds; `0` disables. |
| `instrument_provider`            | Default provider config   | Configure contract and instrument loading.                                  |
| `dockerized_gateway`             | `None`                    | Reserved and rejected; start the gateway separately.                        |

With `handle_revised_bars=False`, the adapter completes a keep-up-to-date bar on the first update
it processes for that bar at or after its close, or when it sees the next bar, whichever comes
first. For an intraday bar still forming 10 seconds after its close, the adapter publishes the
latest values it has, such as when IB stops sending updates at the end of a session. It waits while TWS or a
historical data farm reports an outage, as [Reconnect and resubscribe](#reconnect-and-resubscribe) describes.

IB sends updates for an open bar every 5 seconds and usually sends its final values within about
3 seconds of the close. A delayed partial update can therefore complete the bar before the final
values arrive. Set `handle_revised_bars=True` to receive every revision.

TWS can leave earlier prices out of a bar that is already open when a keep-up-to-date request goes
out, so the bar's open, high, or low can differ from history. This concerns the first bar after each
subscription and after each request the adapter sends again, such as after an outage. The adapter
does not correct it. When the exact values of that bar matter, request it from history after it closes.

When `subscription_idle_timeout_secs` is set, each live subscription emits
`InteractiveBrokersSubscriptionIdle` once per interval of inactivity. A new market-data update rearms the
notification. Subscribe to `DataType("InteractiveBrokersSubscriptionIdle")` through the message bus to receive
these events in `on_data`. Each event identifies the data client, instrument, subscription, timeout, and last
local data receipt time. A quiet instrument or closed market can also trigger an event. Inactivity alone does
not restart a subscription.

A bars subscription of bars longer than 5 seconds that has received no bars from IB within
`request_timeout` logs one warning, whether or not `subscription_idle_timeout_secs` is set. After a gap
(a 10182 or 1101 notice, or a reconnect), that wait starts again when the reopened request goes out.

IB answers a historical bars request in one reply once it has built every bar. On paper TWS,
30 days of EUR.USD 1-minute bars took 103 seconds and 5 years of ES continuous-future hourly bars
took 162 seconds. A lower `request_timeout` fails such requests. Continuous futures take no end
date, so their range cannot be split into shorter requests. When the data and execution clients
share a connection, the client created first sets this bound.

### Execution client

| Option                   | Default                 | Purpose                                              |
| ------------------------ | ----------------------- | ---------------------------------------------------- |
| `host`                   | `127.0.0.1`             | TWS or IB Gateway host.                              |
| `port`                   | `4002`                  | TWS or IB Gateway socket port.                       |
| `client_id`              | `1`                     | IB API client ID.                                    |
| `account_id`             | `None`                  | Raw IB account code such as `DU123456`.              |
| `base_currency`          | `None`                  | Account base currency; `None` is multi-currency.     |
| `connection_timeout`     | `300` seconds           | Set the socket connection timeout.                   |
| `request_timeout`        | `60` seconds            | Set the IB request timeout.                          |
| `fetch_all_open_orders`  | `False`                 | Read open orders of all clients, not only this one.  |
| `max_reconnect_attempts` | `None`                  | Bound ibapi's automatic reconnect attempts.          |
| `instrument_provider`    | Default provider config | Configure contract and instrument loading.           |
| `dockerized_gateway`     | `None`                  | Reserved and rejected; start the gateway separately. |

Set `account_id` to the raw account code that TWS or IB Gateway advertises for the session.
If a nonempty account list omits the configured code (or the default `001`), the execution client
fails to connect and reports that code and the number of accounts advertised. An empty list lets
the connection proceed with a warning that the client cannot verify the account.

The account check uses the initial handshake list. A transparent reconnect can leave that list
stale if the advertised accounts change.

### Dockerized gateway

| Option            | Default                            | Purpose                                                              |
| ----------------- | ---------------------------------- | -------------------------------------------------------------------- |
| `username`        | `TWS_USERNAME`                     | Set the IB login username.                                           |
| `password`        | `TWS_PASSWORD`                     | Set the IB login password; debug output and serialization redact it. |
| `trading_mode`    | `TradingMode.PAPER`                | Select paper or live login and port mapping.                         |
| `read_only_api`   | `True`                             | Disable order entry through the Gateway API.                         |
| `timeout`         | `300` seconds                      | Bound startup readiness; valid values are `1` through `3600`.        |
| `container_image` | `ghcr.io/gnzsnz/ib-gateway:stable` | Select the container image reference.                                |
| `vnc_port`        | `None`                             | Publish VNC on a port from `5900` through `5999`; `None` does not.   |

`DockerizedIBGateway` exposes asynchronous and blocking `start`, `safe_start`, and `stop` methods,
plus `container_status`. The `start` and `safe_start` methods require `wait` in seconds; pass `None` to use
`timeout`. All start methods reuse a ready or starting container of the same trading mode as it is, wait for
its login, and replace an unhealthy one. A change to credentials, `read_only_api`, `container_image`, or
`vnc_port` takes effect only after `stop`. A running container that never logs in is not replaced: the call
fails at the timeout, and `stop` removes it. `container_status` reports a running container that has not
logged in as `CONTAINER_STARTING`.

The container has the Docker restart policy `always`: it keeps running, logged in to IB, after the node exits
until you call `stop`. The adapter sets no VNC password.

## Python enum reference

All public Python enum names use `SCREAMING_SNAKE_CASE`. IB conversion enums expose `as_str()` or
`as_i32()` when callers need the corresponding wire value.

### Connection, contracts, and instruments

| Enum              | Purpose and key members                                                                                                                                |
| ----------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `ContainerStatus` | Gateway lifecycle: `NO_CONTAINER`, `CONTAINER_CREATED`, `CONTAINER_STARTING`, `CONTAINER_STOPPED`, `NOT_LOGGED_IN`, `READY`, or `UNKNOWN`.             |
| `MarketDataType`  | Subscription mode: `REALTIME`, `FROZEN`, `DELAYED`, or `DELAYED_FROZEN`.                                                                               |
| `SymbologyMethod` | Instrument ID mapping: `SIMPLIFIED` or `RAW`.                                                                                                          |
| `TradingMode`     | Gateway login mode: `PAPER` or `LIVE`.                                                                                                                 |
| `IbSecurityType`  | IB contract types: stock, option, future, continuous future, index, futures option, FX, spread, warrant, bond, commodity, news, fund, crypto, and CFD. |
| `IbOptionRight`   | Option side: `CALL` or `PUT`.                                                                                                                          |

### Market and historical data

| Enum                     | Purpose and key members                                                                                 |
| ------------------------ | ------------------------------------------------------------------------------------------------------- |
| `IbHistoricalTickType`   | Historical ticks: `TRADES` or `BID_ASK`.                                                                |
| `IbHistoricalWhatToShow` | Historical source such as trades, midpoint, bid, ask, volatility, fee rate, schedule, or adjusted last. |
| `IbRealtimeWhatToShow`   | Real-time bar source: `TRADES`, `MIDPOINT`, `BID`, or `ASK`.                                            |
| `IbTradingHours`         | Regular or extended trading hours.                                                                      |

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
| `IbReferencePriceType`   | Average of NBBO or NBBO.                                                                                                 |
| `IbVolatilityType`       | Daily or annual volatility.                                                                                              |
| `IbRule80A`              | IB Rule 80A account and agency classifications.                                                                          |
| `IbOcaType`              | No OCA, cancel with block, reduce with block, or reduce without block.                                                   |
| `IbTriggerMethod`        | Default, double bid/ask, last, double last, bid/ask, last or bid/ask, or midpoint.                                       |
| `IbComboLegOpenClose`    | Same, open, close, or unknown combo-leg designation.                                                                     |
| `IbConditionKind`        | Price, time, margin, execution, volume, or percent-change condition.                                                     |
| `IbConditionConjunction` | `AND` or `OR`.                                                                                                           |
| `IbTwapStrategyType`     | Marketable, matching midpoint, matching same side, or matching last.                                                     |
| `IbRiskAversion`         | Get done, aggressive, neutral, or passive.                                                                               |

## Test the adapter

For market data, `examples/live/interactive_brokers/data_tester.py` streams the configured
instrument with the built-in `DataTester` actor, and the Rust equivalent runs with
`cargo run --example ib-data-tester --package nautilus-interactive-brokers --features examples`.
Both connect to a locally running TWS or IB Gateway and place no orders.

Like `data_tester.py`, `exec_tester.py` connects as soon as you run it, and it places orders on the account in
`TWS_ACCOUNT`. The other Python examples construct offline by default, and their run flags separate connection
from order submission. The Rust execution tester uses the same boundary:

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
- Check the connection with `cargo run --example ib-data-tester --package nautilus-interactive-brokers
  --features examples`, which places no orders.

For IB error codes, pacing, and connection settings, see the
[official TWS API reference](https://ibkrcampus.com/campus/ibkr-api-page/twsapi-doc/).
