# Message Bus

The `MessageBus` enables communication between system components through message passing.
This design creates a loosely coupled architecture where components interact without
direct dependencies.

The *messaging patterns* include:

- Point-to-Point
- Publish/Subscribe
- Request/Response

Messages exchanged through the `MessageBus` fall into three categories:

- Data
- Events
- Commands

## Topic hierarchy

Nautilus keeps market data topics under the `data` root. Live data publications use the direct
`data.<kind>...` topics, for example `data.book.deltas.XCME.ESZ24`.

When requested, replayed, or workflow-generated data flows over the message bus as topic-addressable data, the
`DataEngine` publishes it under `data.pipeline.<kind>...`. For example, book deltas on the pipeline path use
`data.pipeline.book.deltas.XCME.ESZ24`.

Long requests, grouped requests, and aggregation chains can split, transform, and fan data back in before the
parent request completes. These messages are still data messages, but they do not claim the same live ordering
and timing semantics as normal real-time publications.

Correlated request responses are delivered through response handlers keyed by correlation ID. The
`data.response` topic is a capture channel for response publications, not the pipeline data path.

## Message integrity

Once a message is created, **its fields must not be mutated**. This includes container fields such as
`params` maps. Components can read a message and derive local state from it, but they must not
rewrite the original.

Immutable messages keep each consumer seeing the same input, preserve what was true at emission time, and
remove a class of shared-state races. Replay, debugging, and audit all depend on messages remaining stable
after dispatch.

Three ownership rules follow from this:

- Caller-supplied request options stay on the message.
- Response metadata returned to the caller stays on the response.
- Component workflow state (bounded date ranges, grouping state, replay cursors, counters,
  processing flags) stays in component-owned context keyed by message or request ID.

When a component needs a derived message, it creates a new one with the required values instead of
rewriting the original.

## Data and signal publishing

While the `MessageBus` is a lower-level component that users typically interact with indirectly,
`DataActor`, `Strategy`, and `ExecutionAlgorithm` provide typed methods built on top of it:

```python
from nautilus_trader.model import CustomData
from nautilus_trader.model import DataType


def publish_data(self, data_type: DataType, data: CustomData) -> None: ...
def publish_signal(self, name: str, value, ts_event: int = 0) -> None: ...
```

These methods publish custom data and signals without exposing the raw message bus to Python.

## Python topic messaging

Registered Python `DataActor`, `Strategy`, and `ExecutionAlgorithm` components publish arbitrary
Python objects through `publish_message(topic, message)`. Use
`subscribe_topic(topic, handler, priority=0)` and `unsubscribe_topic(topic, handler)` to manage
callbacks on the same runtime bus.
These methods do not construct, replace, or dispose the bus, and do not expose `self.msgbus`.

Subscribe from a component callback such as `on_start`:

```python
from nautilus_trader.common import DataActor


class RiskObserver(DataActor):
    def on_start(self) -> None:
        self.subscribe_topic("app.risk.*", self.on_risk, priority=10)

    def on_risk(self, message: object) -> None:
        self.log.info(f"Risk update: {message}")
```

From another registered component, publish on a matching topic:

```python
self.publish_message("app.risk.limit", {"instrument": "BTCUSDT", "limit": 3})
```

Publication requires a non-empty concrete topic without wildcards. Subscription patterns accept
`*` for zero or more characters and `?` for exactly one character. Wildcards can cross dots, so
`app.risk.*` also matches `app.risk.limit.eu`.

Handlers receive the original object without copying, string conversion, or serialization. Follow
[message integrity](#message-integrity): treat published objects as immutable. Use application-owned topics
such as `app.risk.limit`. System data and event topics carry their own payload types.

These callbacks receive objects published through `publish_message`, not typed market data or signals. Use the
corresponding typed subscription methods for those payloads. Patterns that also match signals or custom data
log an error for each incompatible payload instead of invoking the Python callback.

Python object publication does not send the object to external message-bus storage or transport.

Delivery is **synchronous**, also during a run, when the system
[queues typed handlers](callback_queueing.md). Nested publication finishes before the publishing
callback continues. Higher subscription priorities run first. Equal priority does not imply
subscription insertion order. Use distinct priorities when callback order matters, including
reproducible backtests.

A handler exception is logged, and delivery continues to the remaining handlers. This delivery model does not
make it safe to re-enter a component that is already executing in the publishing call stack.

Subscriptions belong to the subscribing component:

- Repeating the same pattern and callable is a no-op, including attempts to change its priority.
  Unsubscribe first to change priority.
- Python-defined bound methods match by receiver and function, so repeated `self.on_risk` lookups identify
  the same handler. Other callables, including bound built-in methods, match by object identity.
  Keep a reference to these other callables for later unsubscription.
  Neither equality nor representation methods run.
- Unsubscription removes only the exact pattern and callable owned by that component. An absent subscription
  is a no-op. Other components' subscriptions stay independent.
- A callback already selected for a publication can still run if it is unsubscribed during that
  publication.

Stopping keeps subscriptions, and raw topic callbacks can run while a component is stopped. Resuming keeps
those subscriptions. Successful reset and disposal release the component's subscriptions and retained
callables. Successful reset requires subscribing again. A failed disposal keeps subscriptions until retirement
cleanup succeeds. Fault cleanup also releases subscriptions.

These methods raise `RuntimeError` before runtime registration, after successful disposal, from a foreign
thread, or while releasing subscriptions. They also raise `RuntimeError` when the registered bus is
unavailable or replaced. Invalid topics and patterns raise `ValueError`. A non-callable handler raises
`TypeError`. Priority must be an integer in `[0, 4294967295]`. Values outside this range raise
`OverflowError`.

## Messaging styles

NautilusTrader is an **event-driven** framework where components communicate by sending and receiving messages.
Understanding the different messaging styles helps when building trading systems.

This guide explains the four primary messaging patterns available in NautilusTrader:

| **Messaging style**                                            | **Purpose**                          | **Best for**                                          |
| :------------------------------------------------------------- | :----------------------------------- | :---------------------------------------------------- |
| **Custom data publish/subscribe**                              | Structured trading data exchange     | Trading metrics, indicators, data needing persistence |
| **Signal publish/subscribe**                                   | Lightweight notifications            | Simple alerts, flags, and status updates              |
| [**Python object publish/subscribe**](#python-topic-messaging) | In-process Python object exchange    | Application topics shared by Python components        |
| **Rust MessageBus publish/subscribe**                          | Low-level, typed topic communication | Native runtime components                             |

Each approach serves different purposes. Use this guide to decide which pattern to use.

### Rust MessageBus publish/subscribe to topics

#### Concept

The `MessageBus` is the central hub for all messages in NautilusTrader. Rust components can publish
typed messages to named topics and subscribe handlers to those topics. This low-level interface is
not part of the Python actor or strategy surface.

#### Benefits and use cases

Direct message-bus access is for native components that need:

- **Cross-component communication** within the system.
- **Flexibility** to define typed topics and payloads.
- **Decoupling** between publishers and subscribers who do not need to know about each other.
- **Global reach** where messages can be received by multiple subscribers.
- Working with events that do not fit the data actor model.
- Advanced scenarios requiring full control over messaging.

#### Considerations

- You must track topic names manually (typos could result in missed messages).
- You must define handlers manually.

### Custom data publish/subscribe

#### Concept

Custom data exchanges structured values between data actors and strategies. A `CustomData` value
carries a `DataType`, payload, event timestamp, and initialization timestamp for routing and event
ordering.

#### Benefits and use cases

The Data publish/subscribe approach works well when you need:

- **Exchange of structured trading data** like market data, indicators, custom metrics, or option greeks.
- **Event timestamps** (`ts_event`, `ts_init`) for ordering inputs during backtests. Publication itself does
  not sort messages.
- **Data persistence and serialization** through registered custom data classes, integrating with NautilusTrader's data catalog system.
- **Standardized trading data exchange** between system components.

#### Considerations

- The payload must expose `ts_event` and `ts_init`.
- Persistence requires registering a serializable custom data class.

#### Quick overview code

```python
from dataclasses import dataclass

from nautilus_trader.model import CustomData
from nautilus_trader.model import DataType


@dataclass
class GreeksUpdate:
    delta: float
    gamma: float
    ts_event: int
    ts_init: int


data_type = DataType("GreeksUpdate")
data = CustomData(
    data_type,
    GreeksUpdate(
        delta=0.75,
        gamma=0.1,
        ts_event=1_630_000_000_000_000_000,
        ts_init=1_630_000_000_000_000_000,
    ),
)


def on_start(self) -> None:
    self.subscribe_data(data_type)


def on_data(self, data: CustomData) -> None:
    if data.data_type == data_type:
        greeks = data.data
        self.log.info(f"Delta: {greeks.delta}, Gamma: {greeks.gamma}")
```

Once the subscriber is running, publish the update from another registered component.

```python
self.publish_data(data_type, data)
```

See [Custom data](custom_data.md) for registration and persistence.

### Signal publish/subscribe

#### Concept

**Signals** are a lightweight way to publish and subscribe to simple notifications within the actor framework.
This is the simplest messaging approach, requiring no custom class definitions.

#### Benefits and use cases

The Signal messaging approach works well when you need:

- **Simple, lightweight notifications/alerts** like "RiskThresholdExceeded" or "TrendUp".
- **Quick, on-the-fly messaging** without defining custom classes.
- **Broadcasting alerts or flags** as simple primitive values.
- **API integration** through the methods (`publish_signal`, `subscribe_signal`).
- **Multiple subscriber communication** where all subscribers receive signals when published.
- **Minimal setup overhead** with no class definitions required.

#### Considerations

- Each signal carries a single value. The value is converted to a string on publish, so handlers always
  receive `signal.value` as a `str`. Complex data structures are not preserved.
- Differentiate between signals in the `on_signal` handler with `signal.name`.

:::warning[Signal callback reentry]
During a backtest or live run, signal callbacks are [queued](callback_queueing.md) and cannot reenter
an actor. Under [synchronous delivery](callback_queueing.md#synchronous-delivery), signal publication
can reenter an active actor, directly or through another subscriber, causing undefined behavior in
Rust and Python-authored actors. **Releasing cache borrows does not make actor reentry safe.** Avoid
publication cycles that invoke an actor before its current callback returns.
:::

#### Quick overview code

```python
# Define signal constants for better organization (optional but recommended)
import types

from nautilus_trader.common import LogColor
from nautilus_trader.core.datetime import unix_nanos_to_dt

signals = types.SimpleNamespace()
signals.NEW_HIGHEST_PRICE = "NewHighestPriceReached"
signals.NEW_LOWEST_PRICE = "NewLowestPriceReached"

# Subscribe from a DataActor or Strategy
self.subscribe_signal(signals.NEW_HIGHEST_PRICE)
self.subscribe_signal(signals.NEW_LOWEST_PRICE)

# Publish from a DataActor or Strategy
self.publish_signal(
    name=signals.NEW_HIGHEST_PRICE,
    value=signals.NEW_HIGHEST_PRICE,  # value can be the same as name for simplicity
    ts_event=bar.ts_event,  # timestamp from triggering event
)


# Handler (fixed callback name)
def on_signal(self, signal):
    match signal.name:
        case signals.NEW_HIGHEST_PRICE:
            self.log.info(
                f"New highest price was reached. | "
                f"Signal value: {signal.value} | "
                f"Signal time: {unix_nanos_to_dt(signal.ts_event)}",
                color=LogColor.GREEN,
            )
        case signals.NEW_LOWEST_PRICE:
            self.log.info(
                f"New lowest price was reached. | "
                f"Signal value: {signal.value} | "
                f"Signal time: {unix_nanos_to_dt(signal.ts_event)}",
                color=LogColor.RED,
            )
```

### Summary and decision guide

#### Decision guide: Which style to choose?

| **Use case**                           | **Recommended approach**            | **Setup required**                        |
| :------------------------------------- | :---------------------------------- | :---------------------------------------- |
| Native system-level communication      | Rust `MessageBus` publish/subscribe | Typed topic and handler                   |
| Structured Python component data       | `DataActor` custom data methods     | `DataType`, `CustomData`, and `on_data()` |
| Arbitrary in-process Python objects    | Component topic methods             | Application topic and callable            |
| Simple Python alerts and notifications | `DataActor` signal methods          | Signal name and `on_signal()`             |

## External egress and ingress

The `MessageBus` can write serialized messages to external streams. This section describes the
external egress and ingress sides of the external bus. Rust-native live nodes use injected
`MessageBusExternalEgress` and `MessageBusExternalIngress` surfaces, so the core node does not
depend on Redis, a broker, shared-memory implementation, or socket protocol.

:::info
Redis is the built-in external backing for serializable messages. The minimum supported Redis
version is 6.2, required for the `MINID` stream trimming used by autotrim.
:::

When external egress is configured, outgoing publish messages are first dispatched to in-process
subscribers, then serialized into the existing `BusMessage` wire record:

- `topic`: the exact message bus topic used by the internal publish call, for example
  `data.quotes.BINANCE.BTCUSDT` or `events.order.S-001`.
- `type`: the canonical payload type name, for example `QuoteTick` or `OrderEventAny`.
- `payload_kind`: present with the value `typed` for native data requests, replies,
  control, execution, and reconciliation payloads whose fixed type names could also identify custom payloads.
- `encoding`: the payload encoding selected from the message bus encoding policy.
- `payload`: serialized bytes encoded with the selected encoding.

An external producer that writes directly to a Redis stream must follow these rules:

- Include `topic`, `type`, and `payload`. The `topic` must be a valid publish topic and cannot contain `*` or
  `?`.
- The `encoding` field is optional and defaults to JSON when omitted.
- The receiving node skips entries without `type` because it cannot select a payload decoder.
- Set `payload_kind` to `typed` for a fixed typed payload. Without this discriminator, the receiving node
  treats the same type name as custom data.

External egress receives that record as `publish(BusMessage)`. This outbound call must not block the
node's bus thread. Bounded egress implementations drop on a full queue instead of applying
back-pressure to the trading loop. Closing the message bus closes the configured egress.

Inbound external streams are exposed through the separate Rust `MessageBusExternalIngress` trait.
Ingress yields the same `BusMessage { topic, payload_type, encoding, payload, source }` shape.
`republish_external_message` decodes supported inbound messages and republishes them internally
without forwarding the message back out. Normal internal republishing requires the inbound payload
type to be registered for streaming and skips unregistered types without decoding.
When the `DataEngine` registers its handlers, external data-client registrations in its cache enable
built-in market-data processing. Messages whose inbound topic exactly matches the engine's topic for
that payload use normal cache updates, publication, and managed-book maintenance.
Custom data, DeFi data, other topics, and buses without a registered engine retain direct republishing.
See [external streams](#external-streams) for configuration.

The built-in Redis ingress cannot authorize publishers for individual accounts. It rejects
`AccountState` messages and logs an error for each rejection. Use [`types_filter`](#types-filtering)
to exclude `AccountState` from a producer's outbound streams.

A custom `MessageBusExternalIngress` must authorize the publisher for the target account before
forwarding `AccountState` with a valid topic. The bus routes these messages to Portfolio's account
endpoint regardless of topic. Portfolio must be registered. It updates the cache before publishing
accepted states on `events.account.{account_id}`.

A Rust ingress implementation can attach optional `BusMessageSource` provenance: the publisher ID,
process instance ID, stream, and sequence. Rust `msgbus::current_external_source()` exposes it while
handlers and processors run synchronously, including for messages they publish internally. Nested
external dispatch restores the previous source when it returns. Python processors do not receive
provenance. The built-in Redis backing does not attach it.

`LiveNode::add_stream_processor` in Rust and `LiveNode.add_stream_processor` in Python register
callbacks for typed JSON or MessagePack payloads. Processors run in registration order before the
internal streaming registration check, so they receive supported typed messages even when internal
republishing is disabled. Python processors receive a mapping with an added `payload_type` field. A
processor error stops later processors and skips internal republishing for that message.

During data-client connection, the node republishes native data replies registered for streaming
that have pending correlation handlers before normal dispatch. These replies bypass processors and can
overtake buffered messages. Other external messages wait in a FIFO buffer capped at the ingress channel
capacity. If the buffer fills, startup stops draining ingress, so a needed reply behind that traffic can
stall connection until `timeout_connection` expires.

For JSON and MessagePack custom data, egress writes and ingress expects an envelope in the Redis
`payload` field, not the bare custom object. The canonical JSON envelope is:

```json
{
  "type": "MyData",
  "data_type": {
    "type_name": "MyData",
    "metadata": {
      "source": "external"
    },
    "identifier": "optional-storage-key"
  },
  "payload": {
    "value": 42,
    "ts_event": 0,
    "ts_init": 0
  }
}
```

The envelope requires `type` and `payload`. `data_type` is optional on ingress and defaults to the message
type with no metadata or identifier.

- **Canonical output**: `data_type.type_name` uses the same custom type name, `metadata` is an object that may
  be empty, and `identifier` is present only when assigned.
- **Type matching**: the envelope `type` must match the Redis stream `type`.
- **Payload**: the envelope `payload` is the bare object passed to the registered class's `from_json(...)`
  method.

MessagePack uses the same map fields encoded as MessagePack bytes.

For Python custom data, register the class before starting the node:

```python
from nautilus_trader.model import register_custom_data_class

register_custom_data_class(MyData)
```

The external-client subscription registers the payload type for streaming, while
`register_custom_data_class(...)` installs the process-wide JSON decoder. Both registrations are
required. See [Custom data](custom_data.md#registration-architecture) for the class requirements.

For Redis, the message bus sends messages through a Multiple-Producer Single-Consumer (MPSC) channel to a
separate Rust task. That task writes the message to Redis streams.

Offloading I/O to a separate task keeps the publishing thread unblocked.

With MessagePack or JSON, Rust-native external egress forwards serializable typed publications:

- Instruments, order book delta batches, variable-depth snapshots, quotes, trades, and bars.
- Mark prices, index prices, funding rates, and option Greeks (`OptionGreeks`).
- Account state, portfolio snapshots, order events, position events, and custom data.
- With the `defi` feature, DeFi blocks, pools, liquidity updates, fee collects, and flash events.

Direct publications of full order book snapshots, option chain slices, and DeFi pool swaps stay on
the internal bus. The Rust types `OrderBook`, `OptionChainSlice`, and `PoolSwap` lack Serde's
`Serialize` implementation.

`GreeksData` implements `Serialize`, but direct publications also stay on the internal bus.
To forward calculated Greeks,
[wrap them in `CustomData`](greeks.md#recording-calculated-values). Venue-provided `OptionGreeks`
has its own external payload type.

When `external_streams` is non-empty, JSON or MessagePack egress also forwards subscription
commands, trading commands, data requests and replies, and execution mass-status requests. It also forwards
order status reports, fill reports, position status reports, and execution mass-status reports. These payloads
stay local when no external streams are configured.

Application code publishes native requests and replies with Rust `msgbus::publish_any`.
The `DataEngine` does not forward requests for external clients, and `send_response` stays local.
To route inbound replies to pending request callbacks, register `BusPayloadType::DataResponse`
for streaming and subscribe a topic handler that calls `msgbus::send_response`. This completes the request.
For intermediate or payload-free terminal replies, register `BusPayloadType::DataResponseEnvelope`
and call `msgbus::send_response_envelope` from the topic handler.

Native replies use the shared JSON/MessagePack response representation keyed by response kind.
Book replies preserve all orders, metadata, and each side's unfinished L1 batch state. Their encoding
is independent of the `sbe` feature. Python processors receive that serialized shape with an added
`payload_type` field. Unsupported encodings for native requests and replies return an error.

The `encoding_market_data` override supports SBE for these payloads:

- Order book delta batches
- Variable-depth snapshots
- Quotes
- Trades
- Bars
- Mark price updates
- Index price updates
- Funding rate updates
- Option Greeks

Other supported payloads keep their [configured encoding](#encoding).

## Configuration

The message bus external backing technology uses a behavior config plus a technology-owned backing
config. `MessageBusConfig` controls message bus behavior. `RedisMessageBusConfig` owns Redis
connection settings and implements `MessageBusBackingFactory`.

```rust
use nautilus_common::{
    enums::SerializationEncoding,
    msgbus::{MessageBusBackingFactory, MessageBusConfig},
};
use nautilus_infrastructure::redis::msgbus::RedisMessageBusConfig;

let config = MessageBusConfig {
    encoding: SerializationEncoding::MsgPack,
    encoding_market_data: Some(SerializationEncoding::Sbe),
    timestamps_as_iso8601: true,
    buffer_interval_ms: Some(100),
    autotrim_mins: Some(30),
    use_trader_prefix: true,
    use_trader_id: true,
    use_instance_id: false,
    streams_prefix: "streams".to_string(),
    types_filter: Some(vec!["QuoteTick".to_string(), "TradeTick".to_string()]),
    ..Default::default()
};

let redis_config = RedisMessageBusConfig::default();
let backing = redis_config.create(trader_id, instance_id, config.clone())?;
```

Existing Rust callers can continue using `RedisMessageBusFactory::new(redis_config)`, which
delegates to the config implementation.

### Backing config

A `RedisMessageBusConfig` is required when using the built-in Redis backing. For a default Redis
setup on the local loopback you can pass `RedisMessageBusConfig::default()`.

Redis selection is explicit in the Rust type. The config does not use a user-facing selector such
as `type = "redis"` or `backing_type = "redis"`.

Rust-native callers that inject `MessageBusExternalEgress` with
`LiveNodeBuilder::with_external_msgbus_egress` pass concrete connection details when they construct
that egress surface. The core message bus does not require a `RedisMessageBusConfig` for injected
egress.

The Rust live runtime accepts `external_streams` in `MessageBusConfig` and consumes inbound `BusMessage`s when
callers inject a `MessageBusExternalIngress` with `LiveNodeBuilder::with_external_ingress`. The config names
the external stream keys. The injected ingress is the concrete runtime source.

Rust callers can install `RedisMessageBusConfig` with `LiveNodeBuilder::with_external_msgbus_factory`.
Building fails when a factory is combined with separately injected egress or ingress. A factory always
installs egress and creates ingress only when `external_streams` is non-empty.

Python exposes the same builder method. Its only supported built-in backing config is `RedisMessageBusConfig`.
The existing `RedisMessageBusFactory` wrapper stays supported. Native backends implement
`MessageBusBackingFactory` and `MessageBusBacking` and own their concrete connection settings.
Python accepts registered native factory types; it does not accept arbitrary Python factory classes.
Custom backend factories have the same [native integration requirements](cache.md#database-configuration)
as cache backends.

Python configures external message bus backing through `LiveNodeBuilder.with_external_msgbus_factory`.
The concrete Redis backing and its connection, publish, and stream methods are not exposed to Python.

:::warning
The built-in Redis ingress starts each configured stream at the current timestamp, so entries that already
exist when the node starts are not replayed. After startup it advances the last-seen ID for each stream and
preserves those IDs across connection retries. Use cache recovery or the event store when durable pre-start
replay is required. `external_streams` provides live forwarding, not a consumer-group backlog.
:::

### Encoding

Rust-native external message bus egress supports these encoding names:

- JSON (`json`)
- MessagePack (`msgpack`)
- SBE (`sbe`, with the Rust `sbe` feature)

To use SBE for market data and MessagePack for all other payloads, set `encoding = "msgpack"` and
`encoding_market_data = "sbe"`, as in the example above.
Use `encoding_market_data` to override the encoding for market data payloads backed by the external
bus binary codecs. Use `encoding_builtin` to override account state, portfolio snapshot, order
event, and position event payloads. Custom and unmapped payload types always use `encoding`.

`MessageBusConfig::validate` requires the default `encoding` to support custom payloads: JSON or
MessagePack. Category overrides must be supported by each published payload type in that category.
SBE requires the `sbe` feature and supports only `encoding_market_data`;
`encoding_builtin = "sbe"` fails validation.

The Redis cache payload path supports MessagePack and JSON only. SBE is a market data encoding for
Rust-native external message bus egress. Selecting SBE for a Redis cache payload returns an error.

:::tip
The `json` encoding is used by default for human readability and interoperability.
Use `msgpack` when payload size and serialization performance are a primary concern.
:::

### Timestamp formatting

By default timestamps are formatted as UNIX epoch nanosecond integers. Alternatively you can
configure ISO 8601 string formatting by setting `timestamps_as_iso8601` to `true`.

### Message stream keys

Message stream keys identify individual trader nodes and organize messages within streams. The `trader-`
prefix, trader ID, and instance ID segments are optional and controlled by the options below. The streams
prefix is always included. With each segment enabled, a trader key has the following structure:

```
trader-{trader_id}:{instance_id}:{streams_prefix}
```

With the default options (`use_trader_prefix` and `use_trader_id` enabled, `use_instance_id`
disabled) the base stream key is `trader-{trader_id}:{streams_prefix}`.

These options control Redis stream keys. They do not rewrite the `topic` passed to an injected
`MessageBusExternalEgress`. That topic stays the internal message bus publish topic. When `stream_per_topic`
is `True`, Redis egress appends the topic to the stream key. When it is `False`, Redis stores all messages on
the base stream key and keeps the topic as a message field.

#### Trader prefix

Set `use_trader_prefix=False` to omit the `trader-` prefix.

#### Trader ID

Set `use_trader_id=False` to omit the node's trader ID.

#### Instance ID

Each trader node receives a unique UUIDv4 instance ID, which distinguishes individual traders when messages
are distributed across multiple streams. Set `use_instance_id=True` to include it in the trader key and
identify traders across streams in a multi-node trading system.

#### Streams prefix

`streams_prefix` defaults to `"stream"`. It can group streams for a single trader or multiple instances.
To use this string alone as the base key, disable `use_trader_prefix`, `use_trader_id`, and `use_instance_id`.

#### Stream per topic

By default, `stream_per_topic=True` writes each topic to `{base_key}:{topic}`. Redis consumers
must list each exact key in `external_streams`. Wildcards do not match stream keys.

To consume all topics through one key, set `stream_per_topic=False` on the producer and list the
base key on the consumer. See the [producer and consumer example](#example-configuration).

### Types filtering

If a message-bus backing is configured and enabled, published messages are serialized and written to a stream.
You can exclude selected message types from external publication to prevent stream flooding (such as from
high-frequency quotes).

For external publication filtering, pass a list of payload type names to the message-bus configuration's
`types_filter` parameter. Listed types are excluded from external publication. A name shared by a custom
payload and a fixed typed payload excludes both.

```python
from nautilus_trader.config import MessageBusConfig

# Create a MessageBusConfig instance with types filtering
message_bus = MessageBusConfig(types_filter=["QuoteTick", "TradeTick"])
```

### Stream auto-trimming

Use `autotrim_mins` to set a lookback window in minutes. Use `autotrim_maxlen` to set an approximate maximum
number of entries for each Redis stream. You can configure either policy or both. When both are set, the
message bus removes entries that exceed either the time window or the entry-count threshold.

Redis applies `autotrim_maxlen` with approximate trimming for better write performance, so a stream
may contain slightly more entries than the configured threshold.

:::info
The Redis implementation trims each stream at most once per minute, so entries can stay up to roughly a minute
longer than the `autotrim_mins` window.
:::

## External streams

The message bus within a `LiveNode` (node) is referred to as the "internal message bus".
A producer node is one which publishes messages onto an external stream (see [external egress and ingress](#external-egress-and-ingress)).
The consumer node listens to external streams to receive and publish deserialized message payloads on its internal message bus.

```mermaid
flowchart TB
    producer[Producer Node]
    stream[Stream]
    consumer1[Consumer Node 1]
    consumer2[Consumer Node 2]

    producer --> stream
    stream --> consumer1
    stream --> consumer2
```

:::info
List external data client IDs in `LiveDataEngineConfig.external_clients`. The `DataEngine` publishes
subscription and unsubscription commands for these clients on `commands.data.{client_id}` instead
of calling a local adapter. It skips historical requests for these clients. A
[bar warmup request](actors.md#live-bars-during-bar-requests) to an external client returns an error.

Subscriptions register the corresponding streaming payload type for inbound processing when one
exists. Instrument status, instrument close, and option chain subscriptions register no payload type.
Managed delta and depth subscriptions also maintain local order books through `BookUpdater`.
External book subscriptions use the same source-conflict checks as local subscriptions.
The external stream must deliver a book snapshot before incremental deltas.
:::

### Example configuration

In this streaming example, a producer node publishes Binance data externally. A downstream consumer node
publishes these data messages onto its internal message bus.

#### Producer node

The producer node's `MessageBus` publishes to a `"binance"` stream. The settings `use_trader_id`,
`use_trader_prefix`, and `use_instance_id` are all `false`. This gives the stream a simple, predictable key
that consumer nodes can register for.

```rust
let message_bus = MessageBusConfig {
    use_trader_id: false,
    use_trader_prefix: false,
    use_instance_id: false,
    streams_prefix: "binance".to_string(), // <---
    stream_per_topic: false,
    autotrim_mins: Some(30),
    ..Default::default()
};

let redis_config = RedisMessageBusConfig {
    connection_timeout: 2,
    response_timeout: 2,
    ..Default::default()
};

let mut node = LiveNode::builder(trader_id, Environment::Live)?
    .with_msgbus_config(message_bus)
    .with_external_msgbus_factory(Box::new(redis_config))
    .build()?;
node.run().await?;
```

#### Consumer node

The consumer reads the `"binance"` stream through `RedisMessageBusConfig` and `external_streams`.
`LiveNode::run` republishes received messages on the internal bus. Registering `"BINANCE_EXT"`
as an external data client lets the `DataEngine` forward subscription commands and process inbound
market data on matching topics for cache and managed book updates.

```rust
let data_engine = LiveDataEngineConfig {
    external_clients: Some(vec![ClientId::from("BINANCE_EXT")]),
    ..Default::default()
};

let message_bus = MessageBusConfig {
    external_streams: Some(vec!["binance".to_string()]), // <---
    ..Default::default()
};

let redis_config = RedisMessageBusConfig {
    connection_timeout: 2,
    response_timeout: 2,
    ..Default::default()
};

let mut node = LiveNode::builder(trader_id, Environment::Live)?
    .with_data_engine_config(data_engine)
    .with_msgbus_config(message_bus)
    .with_external_msgbus_factory(Box::new(redis_config))
    .build()?;
node.run().await?;
```

## Related guides

- [Actors](actors.md) - Actors use the message bus for event handling.
- [Architecture](architecture.md) - Message bus role in system architecture.
