# GridNews

[GridNews](https://www.gridnews.io/docs/introduction?ref=nautilus) supplies financial news
articles and press releases. The `nautilus-gridnews` crate provides historical search and live
WebSocket subscriptions through `GridNewsDataClient`. Both paths use `GridNewsEvent`.

## Connect

Create an API key in the GridNews account dashboard. Choose a plan with Query API access for
historical search and catalog backfill, and Stream API access for live subscriptions and cursor
replay.
GridNews applies history, page size, request rate, daily request and row quotas, and concurrent
stream limits by plan. Query `GET /api/query/usage` for the key's request and row budgets.
[GridNews plans](https://www.gridnews.io/pricing?ref=nautilus), [Query API reference]

Register `GridNewsDataClientFactory` with `GridNewsDataClientConfig` in the live node.
Use the registered client ID explicitly in every GridNews command. The factory name is `GRIDNEWS`.

## Configuration

| Setting                   | Purpose                                | Default                    |
| ------------------------- | -------------------------------------- | -------------------------- |
| `api_key`                 | Secret sent in the `X-API-Key` header. | `GRIDNEWS_API_KEY`         |
| `base_url_http`           | Query API origin.                      | `https://api.gridnews.io`  |
| `base_url_ws`             | Stream API origin.                     | `wss://stream.gridnews.io` |
| `max_requests_per_second` | Historical search requests per second. | No client-side limit       |

An explicit key takes precedence over the environment. Create a new client after key rotation.
The origins accept HTTPS and WSS respectively, or plaintext on numeric loopback addresses for
local tests. Use an origin without a path, query, fragment, or credentials. The config rejects unknown
fields. The adapter automatically sends `User-Agent: NautilusTrader/<version>` on REST requests and
WebSocket upgrades for usage attribution.

Both transports connect directly to the configured origins. The REST client ignores the `HTTP_PROXY`,
`HTTPS_PROXY`, and `ALL_PROXY` environment variables, and the config has no proxy setting.

Set `max_requests_per_second` to the plan's request rate when concurrent requests can exceed it,
such as history requests for many symbols at startup. The client then spaces its search requests
and their retries evenly at that rate, with no initial burst. The setting accepts integers in
[1, 1,000,000,000]. Catalog backfill requests skip the queue to avoid spending their five-second
timeout waiting for a request slot. They can briefly exceed the configured rate. Without the
setting, requests above the plan's rate fail with HTTP `429` once the client's retries run out.

Each client paces only its own requests, so the setting assumes one GridNews client per API key.
If several clients share a key, divide the plan's rate among them.

## Historical search

Send `RequestCustomData` with the client ID, the `GridNewsEvent` data type, both time bounds, and a
nonzero result limit. The bounds apply to the provider's `published_at` ordering time, and both
are inclusive. GridNews applies the start bound at millisecond resolution, so the client rounds a
sub-millisecond start up to the next millisecond.

The request parameters accept two optional filters.

- `keyword` is a non-blank search string for titles and content.
- `symbols` is a non-blank, comma-separated string of provider symbols such as `NVDA,MSFT`.

The client rejects a request with a `symbol` parameter and names `symbols` in the error. The
`symbol` parameter applies only to live subscriptions.

When the data engine has a registered catalog, set `skip_catalog_data` to `true` in the request
parameters to apply the GridNews filters and limit to the entire request. The engine's catalog
routing uses its own filters and can merge catalog rows with GridNews results independently of the
GridNews result limit.

The response preserves the request ID, bounds, and parameters. A complete search returns up
to `limit` events as `CustomData`, including an empty list when no items match. A search that
reaches the limit may have more matches.

The adapter requires confirmation of the requested bounds, complete retrieval on each page,
and consistent pagination. It treats an unrecognized `retrieval.completion` value as incomplete.
It requests up to 100 items per page, accepts a lower page size set by the plan, and stops at the
requested result limit or the last page. The REST client retries transient failures and retryable
partial responses within a per-page budget. If the adapter cannot confirm coverage or needs more
than 10,000 pages, it fails without returning GridNews rows.

Each page reflects the GridNews catalog when the client fetches it. Catalog updates can shift items
between pages, which can omit items or cause the client to reject a repeated item ID.
GridNews caps how far an unfiltered search can page. Supply a keyword or symbols when searching
for specific news, and use the stream to capture ongoing updates. [Query API reference]

## Live subscriptions

The first live subscription opens a WebSocket connection. Send `SubscribeCustomData` with the
registered client ID, the `GridNewsEvent` data type without metadata or an identifier, and a
`symbol` parameter such as `NVDA`. The client trims and uppercases the symbol and rejects an empty
value or a value that contains a comma or whitespace. Each client supports one symbol at a time.

The client publishes items whose symbol tags match the subscribed symbol as `CustomData` after the
provider acknowledges the filter. GridNews rewrites symbols such as `brk-b` to `BRK.B`, so the
match ignores case and a trailing separator and treats `-` as `.`. Other punctuation must match, so
`NBAYA` does not match `NBAY.A`. Without an acknowledgement within 5 seconds, the client reconnects
and subscribes again. If GridNews rejects the filter, the client logs a warning and publishes
nothing on that connection.

### Unsubscribe

To switch symbols, send `UnsubscribeCustomData` for the same client ID and data type, then
subscribe with the new symbol.

The client stops publishing as soon as it receives the local unsubscribe. It sends the wire
`unsubscribe` and waits for the acknowledgement, a rejection, or the 5-second acknowledgement
timeout. It then closes the connection, because GridNews resumes unfiltered delivery when it
clears a filter. The next subscription opens a new connection. A subscription that arrives before
GridNews answers the unsubscribe goes out on the same connection instead.

An unsubscribe during an active replay closes the connection without sending `unsubscribe`.

### Shared subscriptions

The data engine tracks each client's custom data subscriptions by data type and ignores their
parameters. While a `GridNewsEvent` subscription is active on a client, the engine does not forward
another subscribe to that client, even one with a different `symbol`. A second actor that subscribes
with another symbol receives the first symbol's news. The engine forwards an unsubscribe to the
client only after the last subscriber releases the subscription.

Every GridNews client in a node publishes on the same `GridNewsEvent` topic, so each subscribed
actor receives items from every client. Use one symbol per client, and filter on `event.symbols`
in an actor that needs only one symbol.

## Python live node

Import `GridNewsDataClientConfig`, `GridNewsDataClientFactory`, `GridNewsEvent`, and
`GridNewsSource` from `nautilus_trader.adapters.gridnews`. `GridNewsSource` holds the source ID
and name in `GridNewsEvent.source`. Register the factory and config with `LiveNode.builder`.
Pass `DataType(GridNewsEvent.__name__)` and the registered `ClientId` to the actor's
`request_data`, `subscribe_data`, and `unsubscribe_data` methods.

- **Historical search.** Pass timezone-aware `start` and `end` datetimes and a positive `limit`
  to `request_data`. Future or reversed bounds raise `ValueError`. Put `keyword` and `symbols`
  filters in `params`. See [historical search](#historical-search) for how `skip_catalog_data`
  affects filtering when you use a local catalog.
- **Historical callbacks.** On success, `on_historical_data` receives a `list[CustomData]`.
  Both successful and failed requests report a `DataResponse` through `on_data_response`.
  Failed requests set `response.failure_reason`.
- **Live subscriptions.** Pass one `symbol` in `params` to `subscribe_data`. The actor receives
  a `CustomData` item in `on_data`.

In both paths, `CustomData.data` holds a `GridNewsEvent`.

## Reconnect and backfill

A fresh WebSocket subscription starts with live news. After a disconnect, the client restores the
same acknowledged symbol and resumes from the last usable cursor for a matching item accepted into
the Nautilus data queue. GridNews sends replayed items in cursor order before live news, and the
client publishes them as they arrive.
The adapter confirms continuity only after `replay_complete` with `complete: true` and no
error. This covers matching broadcast log entries after the cursor through the point where
the connection rejoins live delivery. The cursor advances past replayed items only after this
confirmation.

- The client deduplicates within its cache of 16,384 recent item IDs. Clearing or changing
  the symbol or restarting the client discards the cursor and IDs.
- Provider log retention depends on broadcast volume. News the provider withholds from the stream
  falls outside replay coverage.
  [Stream recovery guide](https://www.gridnews.io/docs/stream-api/recovery?ref=nautilus)
- The client skips an invalid live or replayed item, such as one with a blank ID or headline, and
  logs a warning.

### Replay retries

The client resumes again from the confirmed cursor when:

- The connection drops during replay.
- `replay_complete` reports an incomplete replay, `replay_unavailable`, or an unrecognized error.
- No replayed item arrives for 10 seconds.
- A frame cannot be parsed during replay. Outside replay, the client skips such a frame and logs a
  warning.

Resume attempts continue for up to 30 seconds after the first attempt, including time the client
cannot connect.

### Unresolved gaps

The client logs an unresolved gap and attempts a catalog backfill for the same symbol through
`GET /api/query/cataloged` when:

- GridNews ends a replay with `replay_gap`, `invalid_cursor`, `replay_window_truncated`, or
  `replay_limit_exceeded`. The client discards the cursor.
- An acknowledged subscription drops before the client records a usable cursor.
- Resume attempts outlast the 30-second retry budget.

The backfill needs an eligible catalog timestamp. It uses the timestamp from the last accepted
stream item. If the stream drops before the next matching live item, it uses the previous
backfill's window end or, before any backfill, the local time when GridNews acknowledged the
subscription:

- The window starts at that catalog timestamp rounded down to the second and ends 35 seconds
  before the query, excluding the end. The start must fall within the last seven days and
  precede the end.
- The client allows up to five pages and five seconds and skips rows explicitly withheld from
  broadcast. It also skips a row with a blank ID or headline and logs a warning.

After the backfill attempt, the client starts a fresh subscription. When the retry budget ran out
and the backfill is ineligible, fails, or times out, the client keeps the cursor and resumes from
it again instead. When a subscription dropped without a cursor and the backfill does not complete,
the client keeps the catalog timestamp for the next backfill.

The fresh subscription does not recover items cataloged between the backfill window end and the
subscription, a span of at least 35 seconds, unless the stream drops before the next matching live
item.

Catalog time can recover late discoveries with older publication times. A complete catalog query
can recover matching rows that GridNews reports for that storage-time window. The gap warning
still applies because the window excludes more recent rows and catalog storage order gives no
evidence of broadcast order. Retain the gap marker after reconciling against the catalog.
Wait for recent rows to settle before querying them, and deduplicate manually recovered items by ID.

### Reconnect delays

After a connection ends or fails to open, the client waits before it reconnects:

- An exponential backoff in [250 ms, 8 s], including up to 100 ms of jitter. The backoff resets
  after a connection stays open for 8 seconds.
- At least 30 seconds after GridNews closes the connection with code `1008`, such as at a
  connection limit.
- At least 10 seconds after `replay_rate_limited`.
- At least 1 second after a replay retry.

## Limits

- **Search pages**: Up to 100 items per page, or a lower page size set by the plan, and at most
  10,000 pages per request.
- **Catalog backfill**: Up to five pages of at most 100 rows each, within five seconds. The window
  must start within the last seven days.
- **REST requests**: Each request times out after 10 seconds, and the client does not follow
  redirects. The client retries a page up to two times within 20 seconds after HTTP `408`, `429`,
  `500`, `502`, `503`, or `504`, a transport failure or timeout, or a retryable partial response.
  It waits at least as long as `Retry-After`, or until `X-RateLimit-Reset` after a `429` with no
  remaining quota. A wait longer than the remaining budget fails the page.
- **Stream messages**: Up to 4 MiB per WebSocket message.
- **Recent item IDs**: The client deduplicates within the last 16,384 item IDs.

## Troubleshoot

| Signal                                                        | Operator action                                                                                                |
| ------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------- |
| Query API HTTP `401` or `403`                                 | Check the key, plan entitlements, and requested history window. Retry the request after correcting the cause.  |
| Stream upgrade HTTP `401` or `403`, or close `4001` or `4003` | Restore access, then restart the node. Disconnect, connect, and resubscribe a client used directly.            |
| HTTP `429` or repeated Stream API connection limits           | Check request, row, and concurrent connection limits. Wait for quota reset or close unused streams.            |
| Query API HTTP `429` during concurrent requests               | Set `max_requests_per_second` to the plan's request rate.                                                      |
| Incomplete search, clipped history, or inconsistent pages     | Split the window into narrower queries within the plan's history range. Deduplicate overlapping results by ID. |
| Search HTTP `400` without `symbols` or `keyword`              | Add `symbols` or `keyword`, or lower `limit`. Plans cap how far an unfiltered search can page.                 |
| Request error for the `symbol` parameter                      | Use `symbols` for historical search.                                                                           |
| Rejected subscription command                                 | Check the client ID, use `GridNewsEvent` without metadata or an identifier, and send one provider symbol.      |
| Warning that GridNews rejected a stream filter command        | Check the symbol, then unsubscribe and subscribe again.                                                        |
| An actor receives news for another symbol                     | Use one symbol per client and filter on `event.symbols`. See [shared subscriptions](#shared-subscriptions).    |
| Unresolved stream gap or failed catalog backfill              | Retain the gap marker and follow the [catalog recovery steps](#unresolved-gaps).                               |

The stream client reconnects after transient failures and stops on authentication failures.
[Query API overview](https://www.gridnews.io/docs/query-api/overview?ref=nautilus),
[Stream API reference](https://www.gridnews.io/docs/stream-api/endpoint?ref=nautilus)

## News event fields

Use the GridNews item ID to identify an item across transports. Each item requires a non-blank ID
and headline. Historical search fails the request on an item without them, while the stream and
catalog backfill skip the item and log a warning.

The decoder treats an item with no kind marker as an article. Press releases carry the
`press_release` marker. An unrecognized marker decodes as `GridNewsKind::Other`. In Python,
`GridNewsEvent.kind` is `article`, `press_release`, or `other`.

An item can include a description or full release text, an original URL, and the source ID and name.
Symbol tags retain the provider's strings and default to an empty list when absent.

GridNews withholds some items from its stream, such as those below its quality threshold. Historical
search returns them with `withheld` set to `true`. Filter them out to match what the stream sends.
[Query API reference](https://www.gridnews.io/docs/query-api/endpoint?ref=nautilus)

## Timestamps and replay

All event clocks use Unix nanoseconds.

| Field                | Meaning                                                                                                      |
| -------------------- | ------------------------------------------------------------------------------------------------------------ |
| `published_at`       | The provider's ordering time.                                                                                |
| `published_at_basis` | The provider's basis for that clock. Only `publisher` identifies publisher time.                             |
| `detected_at`        | When GridNews queued the item for ingestion.                                                                 |
| `cataloged_at`       | When GridNews created the item in its catalog.                                                               |
| `ts_event`           | `published_at` with a `publisher` basis, otherwise `detected_at`, `cataloged_at`, or local observation time. |
| `ts_init`            | Local observation time for a live item or the response page that contains a historical item.                 |

Provider clock fields remain absent when GridNews omits them. The event preserves the ordering clock
and its basis even when the basis does not identify publisher time.

The catalog time gives no evidence of later edits or when a live client received the item. For
point-in-time backtests, choose the time to use in `ts_init` before adding the item:

- **Captured live data**: Retain the recorded observation time of the captured version.
- **Historical search**: Model availability at `cataloged_at` or later. Exclude items without a
  catalog time or evidence that the fields your strategy uses were available at the modeled time.

### Backtest replay and persistence

To download news, backtest on it, and run the same actor live, follow
[Detect NVDA News Bursts (GridNews)](../tutorials/nvda_news_burst_gridnews.md).

`BacktestEngine` delivers each event at its `ts_init`. In Python, `GridNewsEvent` is immutable, so
construct a copy to change that time. This function sets `ts_init` to the catalog time. It drops
items without one and items withheld from the stream. Pass it only items whose fields your strategy
could have used at that time:

```python
from nautilus_trader.adapters.gridnews import GridNewsEvent
from nautilus_trader.model import CustomData
from nautilus_trader.model import DataType


def model_availability(items: list[CustomData]) -> list[CustomData]:
    data_type = DataType(GridNewsEvent.__name__)
    events = [
        item.data for item in items if item.data.cataloged_at is not None and not item.data.withheld
    ]
    events.sort(key=lambda event: event.cataloged_at)
    return [
        CustomData(
            data_type,
            GridNewsEvent(
                id=event.id,
                kind=event.kind,
                title=event.title,
                symbols=event.symbols,
                ts_event=event.ts_event,
                ts_init=event.cataloged_at,
                description=event.description,
                source_url=event.source_url,
                source=event.source,
                published_at=event.published_at,
                published_at_basis=event.published_at_basis,
                detected_at=event.detected_at,
                cataloged_at=event.cataloged_at,
            ),
        )
        for event in events
    ]
```

- **Constructors**: `GridNewsEvent` raises `ValueError` for a blank `id` or `title`, or a `kind`
  outside the values in [News event fields](#news-event-fields). To set source metadata, pass
  `source=GridNewsSource(id=..., name=...)`.
- **Direct replay**: Pass the result to `BacktestEngine.add_data`, which rejects an empty list.
- **Catalog replay**: Save the result with `ParquetDataCatalog.write_custom_data`, then load it with
  `query_custom_data(NautilusDataType.Custom(GridNewsEvent.__name__))`. The query returns every
  stored `GridNewsEvent` unless you set `start` and `end`.
- **Subscription**: In the actor, call `subscribe_data(DataType(GridNewsEvent.__name__))` without a
  client ID or parameters. The actor receives news for all symbols, so filter on `event.symbols`.
- **Registration**: Importing `nautilus_trader` registers `GridNewsEvent` for the Parquet data catalog
  and Feather streams. In Rust, call
  `nautilus_serialization::ensure_custom_data_registered::<GridNewsEvent>()` before writing or reading.

## Run the data tester

Set `GRIDNEWS_API_KEY` to a key with Query API and Stream API access. Run the testers from the
repository root. Both allow time for the filter exchange at shutdown. If the connection drops
during shutdown, the provider may never receive the clear command.

### Rust tester

The Rust tester requests up to five typed events from the previous 24 hours, subscribes to the
same symbol for up to five minutes, and sends an unsubscribe on stop. Replace `NVDA` with a provider
symbol that has recent news. Check the log for the historical row count, live item IDs and clocks,
and any terminal request errors. Live delivery depends on when matching news reaches the provider.

```bash
CARGO_BUILD_JOBS=6 cargo run --locked -p nautilus-gridnews --example node_data_tester -- NVDA
```

### Python tester

[Build the Python extension](../developer_guide/environment_setup.md#builds), then run the Python
tester with the same key. It requests up to ten `NVDA` items from the previous 24 hours and
listens for live news for up to two minutes. Edit the module-level constants to change the symbol,
search window, result limit, or run time.

```bash
uv run --project python --no-sync python examples/live/gridnews/data_tester.py
```

## Capability matrix

The deterministic network tests use local HTTP and WebSocket peers. The production check used a scoped
Enterprise key on the default endpoints with the `NVDA` filter.

| Capability                  | Native and deterministic evidence                                                                                                 | Production evidence                                                              |
| --------------------------- | --------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------- |
| Typed articles and releases | Custom envelope, missing metadata, invalid fields, unknown kinds, and timestamp mapping.                                          | Typed historical and live articles.                                              |
| Bounded historical search   | Filters, pagination, completeness, retries, request pacing, and errors.                                                           | Five typed articles from a 24-hour symbol query in Rust.                         |
| Single-symbol WebSocket     | Factory registration, filter changes, unsubscribe with connection close, and shutdown.                                            | Matching articles delivered, and filter set and cleared.                         |
| Cursor replay               | Replay order, duplicate suppression, incomplete and stalled replay, rate limits, and expired cursors.                             | One missed article recovered within log retention.                               |
| Catalog backfill            | Late discovery, drop before the first item, withheld and invalid rows, incomplete coverage, and failed-backfill cursor retention. | After `replay_gap`, 60 rows delivered once each and 5 withheld rows skipped.     |
| Python live node            | Built extension, typed callbacks, request failures, and wire unsubscribe.                                                         | Ten typed items from history, matching live news, and acknowledged filter clear. |
| Python backtest replay      | Constructed events, value equality, rejected fields, catalog round trip, and delivery at `ts_init`.                               | Twenty `NVDA` items replayed through a catalog at their catalog times.           |

The local peers check
[custom subscription parameters](../developer_guide/spec_data_testing.md#tc-d71-custom-subscribe-params)
and [custom request parameters](../developer_guide/spec_data_testing.md#tc-d72-custom-request-params).
For [unsubscribe on stop](../developer_guide/spec_data_testing.md#tc-d70-unsubscribe-on-stop), the
local peer checks that the client sends `unsubscribe`, suppresses delivery, and closes the
connection. The Python loopback peer checks that it receives the unsubscribe command when the
actor stops. GridNews acknowledged the clear command on both testers' shutdown.
[Multi-actor retirement](../developer_guide/spec_data_testing.md#tc-d73-retirement-cleanup) remains
unverified. GridNews supplies custom news only, so the instrument data cases in groups 1 through 8
and the DeFi cases in group 9 do not apply. GridNews has no execution client.

The production replay check reset both sides of a loopback relay before it could forward a
matching article. The adapter resumed from the previous article's cursor. GridNews confirmed
complete replay, and the Rust actor received the missing article once.

The production backfill check ran through a loopback relay that forwarded frames unchanged:

- **Disconnect and gap**: After the Rust actor accepted an article, the relay aborted both sides
  and refused connections for about 52 minutes. On reconnect, the adapter resubscribed with the
  article's cursor. GridNews acknowledged the subscription and returned `replay_gap`, and the
  adapter logged the unresolved gap.
- **Catalog backfill**: The adapter queried `GET /api/query/cataloged` for `NVDA` articles and
  press releases across the documented [backfill window](#unresolved-gaps). GridNews
  returned 66 rows on one complete page, including the accepted article. The adapter skipped
  that article and 5 rows withheld from broadcast. The actor received the other 60 rows once each.
- **Fresh subscription**: The adapter subscribed without a cursor. GridNews acknowledged the
  subscription, and the actor received two live items.

[Query API reference]: https://www.gridnews.io/docs/query-api/endpoint?ref=nautilus
