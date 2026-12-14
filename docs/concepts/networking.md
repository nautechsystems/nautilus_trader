# Networking

NautilusTrader adapters use the shared `nautilus-network` clients for HTTP request/response APIs,
WebSocket streams, and suffix-framed TCP protocols. These clients add trading-system policy around
the underlying Rust transports: rate limits, connection reuse, liveness checks, reconnect control,
replay coordination, and bounded reads.

| Client         | Underlying transport                | Use when                           | Added policy                                                                                    |
| -------------- | ----------------------------------- | ---------------------------------- | ----------------------------------------------------------------------------------------------- |
| HTTP           | Hyper                               | Finite request/response operations | Layered quotas, pooled connections, keepalive, timeouts, proxy routing, and bounded bodies      |
| WebSocket      | `tokio-tungstenite` or `sockudo-ws` | Long-lived framed streams          | Runtime backend selection, quotas, heartbeats, liveness checks, reconnects, and session fencing |
| Raw TCP socket | Tokio and `rustls`                  | Suffix-framed byte streams         | Framing, initial retries, heartbeats, liveness checks, reconnects, and ordered replay           |

The [Adapters](adapters.md) guide explains how venue clients translate these transports into
Nautilus domain messages. This page covers the shared transport behavior beneath that boundary.

## HTTP client

[`HttpClient`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/network/src/http/client.rs) wraps one reusable Hyper client and one or more shared
rate limiters. A request waits for each applicable quota before the inner client builds and executes it.

```mermaid
flowchart LR
    adapter[Adapter HTTP client]

    subgraph network[nautilus-network]
        client[HttpClient]
        limiter[RateLimiter]
        inner[InnerHttpClient]
    end

    hyper["Hyper client<br/>pool and keepalive"]
    endpoint[HTTP endpoint]

    adapter --> client
    client -->|await quotas| limiter
    client -->|execute| inner
    inner <--> hyper
    hyper <--> endpoint
```

The outer client applies quota policy. The reusable inner client owns connection and response policy.

The Rust API exposes `http::Method`, `http::StatusCode`, and `url::Url`. Requests return
`HttpResponse` or `HttpResponseStream`, and failures return `HttpClientError`.

### Rate limiting and requests

The rate limiter uses the generic cell rate algorithm (GCRA) with a default quota and optional
per-key overrides. A request can carry several keys, such as an endpoint and an order scope, and
waits for them together. Multiple limiters let one request consume independent budgets, such as
per-IP and per-account limits. Sharing their `Arc` values across HTTP clients keeps those budgets
process-wide instead of creating one allowance per connection.

The client accepts default and per-request headers, query parameters with repeated values, raw
request bodies, and `GET`, `POST`, `PUT`, `PATCH`, and `DELETE` methods. A client-level timeout applies to
all requests unless a request supplies its own timeout.

### Client certificates

By default, HTTPS uses system trust without a client certificate. Set `certs_dir` on
`HttpClient::builder()` for mutual TLS.

- **Identity**: Supply a PEM client certificate and matching unencrypted PEM private key. Client creation
  fails without a matching pair.
- **Server trust**: All HTTPS requests from that client use bundled web PKI roots plus other certificates
  in the directory instead of system trust. Use a dedicated directory with restricted write access,
  because those additional certificates become trust anchors. On Unix, a world-writable directory
  logs a warning.
- **Simulation**: Setting `certs_dir` fails client creation; client certificates are unsupported.

### Proxy routing

By default the client honors ambient proxy configuration. With `use_system_proxy` at its default of `true` and
no explicit `proxy_url`, requests use the proxy named by `HTTP_PROXY`, `HTTPS_PROXY`, or `ALL_PROXY`
(lowercase variants included). Destinations matched by `NO_PROXY` bypass that proxy.

This default deliberately trusts the process environment. An actor who controls that environment chooses the
proxy that observes all plaintext HTTP traffic and the CONNECT tunnels that carry HTTPS.

An optional explicit `proxy_url` applies to both HTTP and HTTPS traffic and always takes precedence
over ambient lookup. Passing `use_system_proxy(false)` disables ambient lookup, so requests route
directly only when `proxy_url` is unset.

**HTTP status errors stay normal `HttpResponse` values** so each adapter can interpret the venue's body and
retry rules. Transport retries cover:

- Requests canceled before transmission on reused connections.
- Remote HTTP/2 `GOAWAY(NO_ERROR)` or `REFUSED_STREAM` errors, with two retries allowed.

Other transport failures and HTTP status codes do not trigger retries. Adapters can wrap retryable operations
with [`RetryManager`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/network/src/retry.rs), but the adapter must decide which venue errors and
operations are safe to retry.

### Connection reuse and response bounds

Each production `HttpClient` enables `TCP_NODELAY`, keeps up to 32 idle connections per host, and keeps an
idle connection for up to 60 seconds. HTTP/2 connections send keepalive probes at 30-second intervals even
while idle. Reusing a client preserves the pool and avoids a new TCP and TLS handshake for each request.

HTTP/2 connections use fixed flow-control windows of 16 MiB per stream and 32 MiB per connection. Thus, a
server can send up to 16 MiB of a response before the client acknowledges any of it. Setting
`NAUTILUS_HTTP2_ADAPTIVE_WINDOW=true` before building a client selects Hyper's adaptive windows instead. The
value `false` or an unset variable keeps the fixed windows, and any other value makes the client build fail.
[Flow-control windows](#flow-control-windows) explains how these sizes were chosen.

The client adds only the request origin (scheme, host, and port) to transport errors and response-stream
diagnostics. It excludes userinfo, paths, queries, and fragments from this URL context. Set
`HttpClient::builder().redact_url(true)` to omit the added origin. Requests and diagnostic messages
from lower layers are unchanged; TLS certificate errors and dependency logs can still include the hostname.

#### Buffered responses

Buffered requests advertise gzip unless default or per-request headers set `Accept-Encoding`. The client
decodes gzip and removes `Content-Encoding` and `Content-Length` from selected headers. Unsupported or corrupt
encodings fail regardless of status; responses whose method or status forbids content are not decoded.
With `Content-Encoding: gzip` and zero wire bytes, the client returns the response without decoding and
preserves its status and selected headers.

Received and decoded bodies have separate 100 MiB default limits. Oversized declared lengths fail before
reading; chunked or unbounded bodies stop at the limit on received bytes. The request deadline includes
decompression. Configure the decoded limit with `HttpClient::builder().max_decompressed_bytes(...)`; Tardis sets 1 GiB.

#### Streaming responses

`HttpClient::get_stream` returns status and raw chunks without buffering or decoding the body. Default headers
apply; it adds no `Accept-Encoding` or total body size limit. One absolute deadline covers headers and the body,
including chunk processing. No rate-limit keys are supplied, so no quota is consumed.

Dropping an unfinished response releases the exchange, including its
[simulated connection task](dst.md#simulated-http-and-websocket-transport). Dataset downloads stream to a
temporary file before renaming it. Separate header and per-read timeouts let a progressing download exceed
the configured timeout in total.

### HTTP transport benchmarks

The [HTTP comparison](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/network/benches/BENCHMARKS.md#http-transport-comparison), measured
2026-09-09 on an AMD Ryzen Threadripper 9980X, compares the previous Reqwest 0.13.4 client with the
direct Hyper implementation. Both run in the same `bench-lto` binary with fat LTO and one codegen
unit. The CPU governor is `performance`, ASLR is disabled per process, and client and server threads
are pinned to separate physical cores. Accepted sessions have no sampled Cargo or compiler activity.

Five independent sessions provide 60 paired samples per workload. The following 64 KiB cases summarize GET and
POST at concurrency 1 and 16. The full report includes 1 KiB and 1 MiB responses, p99 values, uncertainty
intervals, and resource measurements.

| 64 KiB workload      | Reqwest req/s | Hyper req/s | Paired throughput change | Paired p99 change |
| -------------------- | ------------- | ----------- | ------------------------ | ----------------- |
| GET, concurrency 1   | 29,516        | 30,645      | +3.6%                    | -3.1%             |
| POST, concurrency 1  | 27,054        | 28,223      | +4.1%                    | -3.4%             |
| GET, concurrency 16  | 55,870        | 55,460      | -0.5%                    | +0.4%             |
| POST, concurrency 16 | 47,779        | 47,631      | -0.3%                    | +0.2%             |

Throughput columns are medians of sample summaries. Changes are medians of paired within-round ratios.
Positive throughput changes and negative p99 changes favor Hyper.

Serial throughput for 1 KiB and 64 KiB responses improves by 3.6% to 5.0%. Concurrent cases range
from -2.6% to +0.2%, and the 1 KiB concurrent POST case has a paired p99 increase of 1.8%. These
results support a modest serial improvement, with regressions in some concurrent workloads.

The benchmark exercises complete requests and validates response bodies, status, headers, and
connection reuse over loopback HTTP/1.1. It excludes TLS, HTTP/2, proxies, WAN latency, and adapter
parsing, so the results do not establish a production-wide speedup.

### Flow-control windows

HTTP/2 flow control limits how much response data a server can send before the client acknowledges
it. Each round trip delivers at most one window, so on a long path the window rather than the link
can set download speed. Hyper offers two modes:

- Adaptive windows start at 65,535 bytes and grow toward 16 MiB as PING probes measure the
  bandwidth-delay product, with SETTINGS frames raising the window.
- Fixed windows stay constant. Hyper's defaults are 2 MiB per stream and 5 MiB per connection.

`HttpClient` uses fixed windows of 16 MiB per stream and 32 MiB per connection. Adaptive windows
caused two problems:

- Cloudflare resets: Cloudflare fronts `api.tardis.dev`, which serves the 284 MB uncompressed Deribit
  instrument list. Downloads reset mid-body in 13 of 21 runs with adaptive windows. All 49 downloads with
  fixed windows of 2, 8, or 16 MiB completed. The evidence points to the probe and SETTINGS traffic of
  adaptive growth as the trigger, not the window size.
- Slow new connections: each body larger than 65,535 bytes needs extra round trips while the window grows. At
  100 ms RTT, a 1 MiB response on a new connection took 616 ms with adaptive windows and 207 ms with fixed
  windows.

Hyper's fixed default avoids both problems but delivers at most 2 MiB per round trip, so large
bodies slow down. A local benchmark compared the settings over TLS on loopback, with a relay adding
round-trip delay. The following cases at 100 ms RTT show the pattern, as median milliseconds:

| Body   | Connection | Adaptive | Fixed 2 MiB | Fixed 8 MiB | Fixed 16 MiB |
| ------ | ---------- | -------- | ----------- | ----------- | ------------ |
| 64 KiB | New        | 308      | 206         | 206         | 206          |
| 1 MiB  | New        | 616      | 207         | 207         | 207          |
| 4 MiB  | New        | 875      | 413         | 209         | 208          |
| 16 MiB | New        | 1,185    | 1,037       | 416         | 211          |
| 1 MiB  | Warm       | 154      | 103         | 104         | 103          |
| 4 MiB  | Warm       | 105      | 310         | 105         | 105          |
| 16 MiB | Warm       | 212      | 935         | 315         | 108          |

Warm connections had already served three requests of the same size, which gives adaptive windows time to
grow. The 16 MiB stream window equals the adaptive ceiling, so a response gets that capacity from its first
round trip without the probe traffic.

Tests covered 20, 100, and 250 ms RTT, bodies from 32 KiB to 16 MiB, and new and warm connections. Fixed 16
MiB matched the faster of adaptive and Hyper's default within 1 ms or beat it. Fixed 8 MiB took two to three
times as long for 16 MiB bodies. The 32 MiB connection window lets two large responses on one connection each
use a full stream window.

Before flow control applies backpressure, a slow reader can receive up to 16 MiB per stream and 32 MiB per
connection. Adaptive windows allow at most 16 MiB for each.

Loopback bandwidth is effectively unlimited, so the benchmark overstates large-body gains. On a real link, the
window limits throughput only when it is smaller than bandwidth times RTT. At 100 ms RTT, 2 MiB allows about
20 MiB/s and 16 MiB about 160 MiB/s. The
[HTTP/2 flow-control benchmark](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/network/benches/BENCHMARKS.md#http2-flow-control-windows) has the
full tables, the method, and the Cloudflare runs.

## WebSocket client

[`WebSocketClient`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/network/src/websocket/client.rs) separates connection lifecycle
from frame transport. A controller owns reconnect and shutdown transitions, one writer serializes
all sink access, and handler mode assigns each connection to one reader task. An optional heartbeat
task sends liveness traffic through the same writer.

```mermaid
flowchart LR
    adapter[Adapter]

    subgraph client[WebSocketClient]
        limiter[RateLimiter]
        controller[Controller]
        reconnect[Reconnect handle]
        reader[Reader task]
        writer[Writer task]
        heartbeat[Heartbeat task]
        state[SocketStateSink]
    end

    transport["WsTransport<br/>Message and TransportError"]
    tungstenite[tokio-tungstenite]
    sockudo[sockudo-ws]
    endpoint[WebSocket endpoint]

    adapter -->|send| limiter --> writer
    adapter -->|request reconnect| reconnect --> controller
    reader -->|messages| adapter
    controller -->|availability edges| state --> adapter
    controller -->|replace| reader
    controller -->|replace| writer
    heartbeat --> writer
    writer <--> transport --> reader
    transport -. runtime backend .-> tungstenite
    transport -. runtime backend .-> sockudo
    tungstenite <--> endpoint
    sockudo <--> endpoint
```

The lifecycle tasks use one neutral transport interface, so adapters do not depend on a concrete
WebSocket library.

### Connection modes

| Mode    | Reader ownership       | Automatic reconnect            | Liveness behavior                              |
| ------- | ---------------------- | ------------------------------ | ---------------------------------------------- |
| Handler | Internal callback task | Exponential backoff and jitter | Heartbeat and application-data idle timeouts   |
| Stream  | Caller-owned reader    | Disabled                       | Caller reports failure and replaces the client |

Handler mode is the usual choice for long-lived adapter connections. Stream mode suits adapters
that need direct stream backpressure or own a protocol-specific reconnect sequence.

Handler-mode builders accept an `InitialConnectRetryPolicy` for the initial connection. Its
`max_attempts` includes the initial attempt, so a value of 1 disables retries. Without a policy, the
builder makes one attempt. Retryable failures use the policy's backoff and jitter; permanent failures
return before the attempt limit. Stream mode does not use this policy.

### Transport backends

The `WsTransport` abstraction normalizes text, binary, Ping, Pong, and Close frames together with
transport errors. `WebSocketConfig.backend` selects either backend at runtime:

| Backend                                                           | Availability                                 | Upgrade headers                           | Proxy behavior                   |
| ----------------------------------------------------------------- | -------------------------------------------- | ----------------------------------------- | -------------------------------- |
| [`tokio-tungstenite`](https://crates.io/crates/tokio-tungstenite) | Always compiled                              | Passed through the WebSocket handshake    | HTTP and HTTPS `CONNECT` tunnels |
| [`sockudo-ws`](https://crates.io/crates/sockudo-ws)               | Default with the `transport-sockudo` feature | Passed through a local HTTP/1.1 handshake | HTTP and HTTPS `CONNECT` tunnels |

Disabling default Cargo features removes `sockudo-ws` and makes Tungstenite the default. Both
backends use `rustls` for `wss://` connections and set `TCP_NODELAY` on paths where Nautilus creates
the TCP stream.

:::warning
Malformed proxy URLs and unsupported schemes return an error. This includes SOCKS, because
WebSocket SOCKS tunneling is not implemented. The client **never connects directly** when
`proxy_url` is set.
:::

### Inbound size limits

`WebSocketConfig.max_message_size_bytes` and `WebSocketConfig.max_frame_size_bytes` bound inbound message and
frame payload sizes for one connection. Leave them unset to pass each backend's current default config: **64
MiB per message and 16 MiB per frame**.

The frame cap bounds memory for one inbound frame. Both backends apply the message cap after that frame
payload is read, so a lower message cap does not shrink the buffer. A zero value is rejected on the builder
and on both handler and stream connect paths.

Both backends apply the message cap to single-frame and fragmented messages. A message that exceeds the cap
and fits in the frame cap fails the read with `MessageTooLarge`. Frame-limit errors differ by backend:

- **Sockudo**: a frame that exceeds the frame cap fails first with `FrameTooLarge`, including a fully buffered
  small frame.
- **Tungstenite**: each frame breach is reported as `MessageTooLarge`.

### Liveness and recovery

The configured heartbeat sends either an RFC 6455 Ping or a venue-specific text message at a fixed
interval. Configuring one also arms a response deadline: the client expects the
peer to answer, so an unset `heartbeat_timeout_secs` defaults to three intervals. Set the field to
choose a different window. A transport with no heartbeat gets no default, because nothing would
guarantee the inbound frames needed to keep the window open.

The **heartbeat timeout** resets on each inbound frame, including Ping and Pong, so it detects a peer that has
stopped sending anything. The separate **idle timeout** resets only on text or binary application data, so
control traffic cannot hide a silent market-data stream. A venue that answers the keepalive with a text
payload refreshes the idle timeout exactly like real data does. Thus, this window is meaningful only when it
sits below the heartbeat interval.

An unset timeout leaves that detection off, except that an unset `heartbeat_timeout_secs` still
derives three intervals when a heartbeat is configured. A zero timeout is rejected. Adapters that
expose a non-optional integer map zero to unset rather than passing it through.

A read failure, write failure, Close frame, heartbeat timeout, idle timeout, or explicit reconnect request
moves a handler-mode client into reconnecting state. Reconnect uses exponential backoff with bounded jitter
and allows unlimited attempts by default. A replacement connection that stays active for at least 10 seconds
resets the attempt count and backoff. A configured maximum closes the client after that many consecutive
failed or short-lived attempts. `reconnect_max_attempts: Some(0)` closes the client instead of
reconnecting.

```mermaid
stateDiagram-v2
    [*] --> Active: initial connection succeeds
    Active --> Reconnecting: I/O failure, Close, timeout, or explicit request
    Reconnecting --> Active: replacement succeeds
    Reconnecting --> Reconnecting: attempt fails
    Reconnecting --> Closed: configured attempt limit reached
    Active --> Disconnecting: deliberate disconnect
    Reconnecting --> Disconnecting: deliberate disconnect
    Disconnecting --> Closed: shutdown completes
```

Handler mode publishes `Disconnected` on entry to `Reconnecting` and `Connected` on recovery. Individual
attempts and deliberate disconnects add no state-sink edges.

The writer installs the replacement sink before the controller starts its reader and publishes the
reconnect notification. A **connection epoch** advances with each sink replacement. Reader fences drop
frames from retired sessions, while epoch-aware handlers and sends let an adapter bind work to the
transport that produced it. Mutable reconnect headers apply to later handshakes without interrupting
the active connection.

Adapters can register an `AuthTracker` so a disconnect invalidates authentication. They can also gate the
reconnect buffer on that tracker. Messages then wait for the new session to authenticate. If authentication
fails, the client discards the remaining buffer. `SubscriptionState` separately records confirmed, pending
subscribe, and pending unsubscribe intent for adapter-driven resubscription. It never sends protocol messages
itself.

### Reconnect throttling

Once three reconnect attempts occur inside a rolling two-minute window, each further attempt waits at least
one second, regardless of the configured backoff. The window is purely time-based. A replacement connection
that survives the stability threshold still resets the backoff and attempt count. This has no effect on the
floor. Throttling lifts by itself once fewer than three attempts stay inside the window.

Venues rate-limit new connections per IP (Binance permits 300 connections per five minutes, OKX three per
second). Thus, an unthrottled reconnect loop can turn a transient drop into an IP-level throttle or ban that
affects each client behind that address. The first three attempts in any window incur no additional throttling
delay. Configured backoff still applies. A single drop can still trigger an immediate first reconnect.

### State reporting and explicit reconnect

Clients configured with a `SocketStateSink` publish ordered `Connected` and `Disconnected` availability edges:

1. A successful initial connection publishes `Connected`.
1. Transport loss or an accepted explicit reconnect publishes `Disconnected`.
1. A successful replacement publishes `Connected`.

Initial connection failure, individual retry attempts, retry exhaustion, deliberate disconnect, and client
drop do not add events. The sink describes transport availability and does not report all internal
`ConnectionMode` transitions.

Its callback runs synchronously and serializes edges, so it must return promptly and must not request another
transition through the same sink.

`request_reconnect()` atomically asks a handler-mode controller to replace its active transport. A
cloneable `WebSocketReconnectHandle` gives adapter tasks the same capability without ownership of
the client and distinguishes accepted, already reconnecting, disconnecting, closed, and unsupported
requests.
An accepted request invalidates registered authentication state and publishes `Disconnected` before
the replacement can become active. Stream mode reports `Unsupported` because its reader is
caller-owned.

### Send semantics

Application text and binary sends wait for their rate-limit keys and for an active connection. The ordinary
send methods return after enqueueing the frame, so **success does not prove delivery**.

In handler mode, `connect_timeout_ms` bounds the wait for an active connection and each connection
attempt, but not the rate-limit wait. Keep it above the normal reconnect backoff so sends do not expire
during routine recovery. The client has no separate send-wait timeout.

The writer keeps FIFO order for application messages buffered during reconnect or after a failed write and
replays them on a replacement connection. A control frame belongs to the connection it was issued on, so a
failed Ping, Pong, or Close is dropped rather than replayed.

This in-memory buffer provides reconnect continuity, not durable or exactly-once delivery.

Ownership-bound text sends take an expected connection epoch and wait for the writer result. They
fail if ownership changes and never replay on another connection. Connection-bound Pong sends use
the same epoch check so a response cannot leak onto the connection after the one that received its
Ping.

:::warning
If a bound write times out after it starts, **delivery is undetermined** and the caller must not
retry blindly.
:::

### Writer capacity

`WebSocketConfig::writer_capacity` limits ordinary messages across the writer queue, in-flight writes, and
reconnect buffer. It defaults to 1,024 messages.

Ownership-bound sends, keepalives, and control frames share a separate allowance of the same size so
authentication can proceed when replay fills the ordinary allowance. A full allowance rejects new sends with
`SendError::BufferFull` before enqueueing. These limits bound **message count, not payload bytes**.

### Backend benchmarks

The [WebSocket benchmark](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/network/benches/BENCHMARKS.md) was measured on
2026-07-29. The following 512 B results are the median of three back-to-back runs on the same AMD
Ryzen Threadripper 9980X host:

| Metric                            | `tokio-tungstenite 0.30.0` | `sockudo-ws 2.0.1`       |
| --------------------------------- | -------------------------: | -----------------------: |
| Round-trip text latency, p99      | 3.305 us                   | 0.651 us                 |
| One-way binary burst latency, p99 | 17.647 us                  | 15.053 us                |
| Text receive throughput           | 7.187 million messages/s   | 8.504 million messages/s |
| Text send throughput              | 6.400 million messages/s   | 7.207 million messages/s |
| Text round-trip throughput        | 0.530 million messages/s   | 1.852 million messages/s |

Across the measured 64 B, 512 B, and 4,096 B payloads, `sockudo-ws 2.0.1` reduced round-trip p99
latency by 73% to 82%. At 512 B it processed 18% more receives, 13% more sends, and 250% more round
trips.

These are backend frame-transport microbenchmarks over established, uncompressed 1 MiB in-memory
Tokio duplex streams. They exclude DNS, TCP connect, TLS, HTTP upgrade, kernel network I/O,
external latency, keepalive traffic, and the reconnecting client lifecycle. These WebSocket
measurements do not cover HTTP or raw TCP clients, and their absolute values should only be
compared on the same machine.

## Raw TCP socket client

[`SocketClient`](https://github.com/nautechsystems/nautilus_trader/blob/develop/crates/network/src/socket/client.rs) supports plain and TLS byte streams for
protocols that delimit messages with a fixed suffix. A controller coordinates the connection, one
reader splits inbound frames, and one writer appends the suffix while serializing concurrent sends.

```mermaid
flowchart LR
    adapter[Adapter]

    subgraph client[SocketClient]
        controller[Controller]
        reconnect[Reconnect handle]
        reader["Reader task<br/>split and strip suffix"]
        writer["Writer task<br/>append suffix"]
        heartbeat[Heartbeat task]
        state[SocketStateSink]
    end

    replay[Reconnect replay]
    stream[Plain or TLS TCP stream]
    endpoint[TCP endpoint]

    adapter -->|send| writer
    adapter -->|request reconnect| reconnect --> controller
    reader -->|complete message| adapter
    controller -->|availability edges| state --> adapter
    controller -->|replace| reader
    controller -->|replace| writer
    heartbeat --> writer
    replay -->|before buffered sends| writer
    writer <--> stream --> reader
    stream <--> endpoint
```

The writer owns framing and replay order. The adapter receives complete messages without the configured
suffix.

### Framing and liveness

The suffix must contain at least one byte and applies in both directions. The reader keeps a partial frame
across reads and strips the suffix before invoking the callback. While the session stays active, it emits
complete messages in arrival order. If an unterminated frame grows past 10 MiB, the reader stops and the
controller reconnects instead of allowing unchecked memory growth.

An optional heartbeat task sends a configured byte payload at a fixed interval. The writer appends the same
suffix as it does for application messages. A raw socket has no Ping frames, so the payload is required.

`heartbeat_timeout_secs` stops the reader when no bytes arrive within the window. Unset, it defaults to three
intervals when a heartbeat is configured and leaves detection off otherwise. A zero timeout is rejected.

The socket enables `TCP_NODELAY` to avoid Nagle delays for small protocol messages.

### Connection and TLS policy

The client accepts `host:port` or URL input and supports plain or TLS mode. TLS uses the standard
web PKI roots. A certificate directory can add trusted roots and, when it contains a matching
certificate and private key, supply a client identity for mutual TLS.

Initial connection establishment makes up to five attempts by default, with a 10-second bound per attempt and
exponential backoff. Despite its name, `connection_max_retries` bounds total attempts including the first.
`Some(0)` and `Some(1)` both make one attempt.

Once connected, transport loss uses the configurable reconnect timeout, exponential backoff, bounded jitter,
and unlimited attempts by default. `reconnect_max_attempts: Some(0)` disables reconnection. As with the
WebSocket client, 10 seconds of stable uptime resets the reconnect cycle. The same reconnect throttling bounds
its attempt rate once reconnects flap. An optional state sink reports semantic connection loss and recovery.

### State reporting and explicit reconnect

The optional `SocketStateSink` has the same availability contract as the WebSocket client. It
publishes `Connected` after successful initial connection, `Disconnected` when an active transport
enters reconnect, and `Connected` after recovery. It omits initial failures, individual attempts,
retry exhaustion, deliberate disconnect, and drop. Its synchronous callback must return promptly
and must not request another transition through the same sink.

`request_reconnect()` atomically asks the controller to replace an active plain or TLS transport. The
cloneable `SocketReconnectHandle` lets adapter tasks make that request without owning the client. It reports
whether the request was accepted. The request is rejected if the client is already reconnecting,
disconnecting, or closed. An accepted request publishes `Disconnected` before waking the controller. Normal
reconnect replay and buffer ordering then apply to the replacement.

### Replay and delivery boundaries

During reconnect, the writer buffers application messages in FIFO order. Recovery proceeds as follows:

1. After installing a replacement writer, it can send protocol replay messages supplied by the adapter, such as
   a logon or session setup sequence.
1. The writer drains the buffered application messages.
1. The replacement reader starts only after that drain succeeds.

A post-reconnection callback runs after the writer, buffer, and reader are ready.

```mermaid
sequenceDiagram
    participant C as Controller
    participant W as Writer task
    participant P as Replacement peer
    participant R as Reader task
    participant A as Adapter

    C->>C: Establish replacement connection
    C->>W: Install writer and optional replay batch
    opt replay is configured
        W->>P: Send protocol replay
    end
    W->>P: Drain buffered sends in FIFO order
    alt drain succeeds
        W-->>C: Confirm completion
        C->>R: Retire previous reader
        C->>C: Enter Active and publish Connected
        C->>R: Start replacement reader
        opt callback is configured
            C-->>A: Run post-reconnection callback
        end
    else send fails or times out
        W-->>C: Report failure
        C->>C: Keep reconnecting and retry
    end
```

A raw TCP replacement becomes active only after optional protocol replay and buffered application messages
drain successfully. The reader and post-reconnection callback start afterward.

:::warning
`send_bytes` returns when the message enters the writer channel, not when the peer receives it. A
concurrent disconnect can still prevent delivery. Reconnect replay and buffering are process memory,
so protocols that require durable or exactly-once delivery must enforce those guarantees above the
socket client.
:::

### Writer capacity

`SocketConfig::writer_capacity` limits the combined number of queued, in-flight, and replay messages and
defaults to 1,024. Once full, the writer rejects new sends with `SendError::BufferFull`, including sends
through `SocketClient::writer_tx`. Accepted messages keep their replay policy. This limits message count, not
payload bytes.

## TCP socket options

The WebSocket and raw TCP socket clients apply the same options to each outbound connection, including the hop
to an HTTP `CONNECT` proxy. The HTTP client uses a separate Hyper connector with `TCP_NODELAY`.
The HTTP client's keepalive starts after 15 seconds idle, with 15 seconds between probes and three retries.
The HTTP client also uses a 30-second `TCP_USER_TIMEOUT` on Linux, Android, and Fuchsia.
The table below applies to WebSocket and raw TCP clients.

| Option             | Value                           | Detects or prevents                                       |
| ------------------ | ------------------------------- | --------------------------------------------------------- |
| `TCP_NODELAY`      | Enabled                         | Nagle delaying a small frame behind an unacknowledged one |
| Keepalive          | 20 s idle, 10 s apart, 3 probes | An idle peer that has gone away without closing           |
| `TCP_USER_TIMEOUT` | 1 minute, Linux only            | Outbound data that is never acknowledged                  |

These catch a connection that stops delivering without closing. A NAT or load balancer produces this condition
when it drops state with no `FIN` and no `RST`. Writes keep succeeding into the send buffer and return `Ok`
for messages the peer will never receive. Kernel defaults take approximately 15 minutes to detect this
failure. These settings limit detection to approximately one minute.

`TCP_USER_TIMEOUT` is sized to exceed the keepalive probe budget. On Linux it also overrides
`TCP_KEEPCNT`, so detection there follows the timeout rather than the probe count, which applies on
macOS and Windows.

Treat them as a backstop. The heartbeat timeout usually fires first, and unlike it these need no
configuration and still bound a connection whose reader task has stopped making progress. A socket
that rejects an option is still usable, so failures are logged and the connection proceeds.

## Testing

The network crate separates algorithm checks from operating-system I/O and simulated failure topologies. This
keeps a failure local. A state-machine invariant should fail without a socket. Wire behavior should fail
against a small loopback peer. Reconnect races should fail under a reproducible network schedule.

### Unit and component tests

Tests beside the implementation cover configuration validation, state transitions, rate limits, backoff, retry
budgets, framing, transport conversion, authentication, subscription state, and reconnect buffer policy. Pure
logic uses fake clocks and direct state models. Async task tests use paused Tokio time, in-memory duplex
streams, injected transports, or an ephemeral loopback server. Thus, they exercise the real reader, writer,
heartbeat, and controller tasks without an external service.

The client suites then test their own protocol boundary. HTTP tests cover request serialization,
response headers and body limits, timeouts, proxy behavior, and URL redaction. WebSocket and raw TCP
tests cover concurrent sends, liveness timeouts, framing, connection epochs, state sinks, explicit
reconnect, replay order, and shutdown races. The shared TLS tests cover certificate loading and a
complete mutual-TLS handshake. A separate loopback integration suite exercises the WebSocket HTTP
`CONNECT` proxy path for plain `ws://` upstreams.

### Property tests

[`proptest`](https://github.com/proptest-rs/proptest) generates values and operation traces for invariants
that example cases cannot enumerate. The suites compare GCRA decisions with a reference model and check
backoff and retry bounds. They round-trip transport messages through both WebSocket backends and exercise
authentication, subscription, and reconnect-buffer state machines. Selected suites persist minimized failures
in `crates/network/proptest-regressions` so a discovered case becomes a permanent regression test.

### Deterministic network simulation

[`turmoil`](https://crates.io/crates/turmoil) tests compile the production raw TCP and WebSocket clients
against simulated TCP types through the crate's `net` seam. Fixed seeds make failures reproducible. Stressed
runs vary task order and message latency. Scenarios inject connection drops, partitions and repairs, stalled
peers, handshake failures, and disconnects during backoff or recovery. Assertions cover eventual state,
attempt limits, heartbeat behavior, message ordering, authentication gating, and clean shutdown. Separate
suites exercise the Tungstenite and Sockudo backends over the same simulated protocol.

Default tests keep real Tokio loopback networking and exclude the simulation-only suites. Enabling
the `turmoil` feature swaps the TCP layer and includes those suites:

```bash
cargo nextest run -p nautilus-network
cargo nextest run -p nautilus-network --features turmoil
```
