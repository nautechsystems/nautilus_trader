# FinFeed Conformance

Run these checks from the repository root. They cover the adapter's market-data surfaces against
local peers; live checks require separate authorization and provider access. Execution and other
FinFeed products are out of scope.

See the [data-testing specification](../../../../docs/developer_guide/spec_data_testing.md),
[field contracts](market_contracts.md), [book replay contracts](book_history.md), and
[fixture provenance](../test_data/README.md). The [integration guide](../../../../docs/integrations/finfeed.md)
describes supported capabilities and provider limits.

## Test gates

### Native and Python

Test the adapter alone to avoid feature unification from other workspace members. These commands cover
standard precision, default high precision, Python bindings, and shared trader/data-engine behavior:

```bash
CARGO_BUILD_JOBS=8 NEXTEST_TEST_THREADS=8 cargo nextest run --locked \
  -p nautilus-finfeed --lib --test integration --no-default-features \
  --cargo-profile nextest --profile ci
CARGO_BUILD_JOBS=8 NEXTEST_TEST_THREADS=8 cargo nextest run --locked \
  -p nautilus-finfeed --lib --test integration --cargo-profile nextest --profile ci
CARGO_BUILD_JOBS=8 NEXTEST_TEST_THREADS=8 cargo nextest run --locked \
  -p nautilus-finfeed --lib --test integration --features python \
  --cargo-profile nextest --profile ci
CARGO_BUILD_JOBS=8 NEXTEST_TEST_THREADS=1 cargo nextest run --locked \
  -p nautilus-finfeed --test ws_logging --cargo-profile nextest --profile ci
CARGO_BUILD_JOBS=8 NEXTEST_TEST_THREADS=4 cargo nextest run --locked \
  -p nautilus-system --lib --cargo-profile nextest --profile ci \
  -E 'test(/trader::tests::test_.*(retir|dispos)/)'
CARGO_BUILD_JOBS=8 NEXTEST_TEST_THREADS=4 cargo nextest run --locked \
  -p nautilus-data --test integration --no-default-features --cargo-profile nextest --profile ci \
  -E 'test(=engine::book::test_process_book_snapshot_publish_for_multiple_intervals_same_instrument)'
uv run --project python --no-sync pytest python/tests/unit/adapters/finfeed -q
bash .pre-commit-hooks/check_dst_conventions.sh
```

The Python suite requires the built extension in `python/.venv`. It checks configuration, validation,
secret redaction, factory wiring, and node requests, subscriptions, interval books, and retirement.
Local peers verify `Authorization` and `X-Referrer` on every request.

`test_discovery_replay_subscriptions_and_fresh_node_restart` reuses the discovery function and
historical-book actor from the examples. It checks definitions apart from construction timestamps,
final book ladders, every quote field, stopped caches, ten REST request paths, and two WebSocket `hello`
messages. It disposes and drops the first node before building another on the same thread; this tests a
fresh node, not client reconnect.

### Simulation

Enable both `simulation` and `cfg(madsim)`. `make cargo-test-sim` includes compatible FinFeed library
and integration tests; native TLS/proxy, credential subprocess, and live tests remain excluded.

```bash
for seed in 1 7 42 999; do
  CARGO_BUILD_JOBS=8 NEXTEST_TEST_THREADS=8 MADSIM_TEST_SEED="$seed" \
    MADSIM_TEST_NUM=5 MADSIM_TEST_JOBS=1 \
    RUSTFLAGS="--cfg madsim ${RUSTFLAGS:-}" cargo nextest run --locked \
    -p nautilus-finfeed --lib --test integration --no-default-features --features simulation \
    --cargo-profile nextest --profile ci
done
CARGO_BUILD_JOBS=8 NEXTEST_TEST_THREADS=8 MADSIM_TEST_SEED=7 \
  MADSIM_TEST_NUM=5 MADSIM_TEST_JOBS=1 \
  RUSTFLAGS="--cfg madsim ${RUSTFLAGS:-}" cargo nextest run --locked \
  -p nautilus-finfeed --lib --test integration --no-default-features \
  --features simulation,high-precision --cargo-profile nextest --profile ci
```

Each test repeats five times with consecutive seeds, matching the nightly gate. Repetitions run
sequentially within a process; nextest runs processes concurrently. Bar tests reset the global clock
before tasks start. Madsim controls scheduling, time, and local HTTP and WebSocket transport; tests use
synthetic credentials and control delays, retries, admission, and refreshes without production test controls.

For fresh-process reproducibility, run `dst::all_endpoint_paths_queries_and_models` twice with
`MADSIM_TEST_SEED=7` and `--no-capture` and compare its `wire:` and `model:` records.

### Live checks

Run one authorized check at a time, with at least ten seconds between checks on the same account.
Local attempt limits do not coordinate clients or guarantee billing or account-wide quota.
Stop after HTTP 429 and follow provider retry/reset guidance. Empty history does not prove source coverage.

The ignored `live::bounded_*` checks accept `FINFEED_API_KEY` or `COINAPI_API_KEY`. Select one test:

```bash
CARGO_BUILD_JOBS=8 NEXTEST_TEST_THREADS=1 cargo nextest run --locked \
  -p nautilus-finfeed --test integration --cargo-profile nextest --profile ci \
  --run-ignored only -E 'test(=live::bounded_read_only_rest_smoke)'
```

For raw-sample comparisons, save the provider response, wait at least ten seconds, and replace the filter
with the test below. Both use `FINFEED_API_KEY`, make one managed GET without retries, and compare every
modeled field and response position using exact decimals:

| Test                                                               | Raw capture and sample variable                                                                                                                         | Required result             |
| ------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------- |
| `book_history::bounded_live_history_matches_raw_sample`            | Outcome in [the live check](integration/book_history.rs), 8 October 2026 [00:00, 01:00) UTC, `limit=100`; `FINFEED_BOOK_HISTORY_SAMPLE`                 | 696 matching records        |
| `exchange_ohlcv::bounded_live_exchange_history_matches_raw_sample` | `/v1/ohlcv/POLYMARKET/history`, `period_id=1HRS`, `time_start=2026-10-11T00:00:00Z`, `time_end=2026-10-12T00:00:00Z`, `limit=5`; `FINFEED_OHLCV_SAMPLE` | Five distinct matching rows |

Set the sample variable to the saved JSON path. These comparisons do not prove completeness,
action semantics, or query-bound inclusion.

### Delivery checks

Native [delivery checks](integration/delivery.rs) compare callbacks with raw responses forwarded
through a recording peer using curl 7.83 or newer. Supply a key containing only ASCII letters, digits,
hyphens, and underscores, followed by `\nSOPS_OK\n` on stdin, then close the pipe. Emit the marker
only after credential extraction succeeds. Keep the key out of arguments, environment variables,
files, and logs. Use `cargo test` so
the test inherits stdin; run one check per process:

```bash
CARGO_BUILD_JOBS=8 cargo test --locked -p nautilus-finfeed --test integration --profile nextest -- \
  --ignored --exact delivery::bounded_quote_history_matches_received_provider_rows \
  --nocapture --test-threads=1
```

To select the bar check, replace the exact test name and set `FINFEED_BAR_OUTCOME` to an active
FinFeed Polymarket outcome ID ending in `_YES` or `_NO`. Choose an outcome with recent `1SEC` bars.

| Test                                                             | Max GETs per run | Required delivery                                                                                         | Deadlines and cadence                     |
| ---------------------------------------------------------------- | ---------------- | --------------------------------------------------------------------------------------------------------- | ----------------------------------------- |
| `delivery::bounded_quote_history_matches_received_provider_rows` | 4                | Three quotes from the requested hour, selected from covering-hour history in receive-time order           | 600 s per GET; 640 s for native delivery  |
| `delivery::bounded_closed_bar_publication_and_reconnect`         | 18               | Positive initial and resumed bars; exact returned periods; strict advancement past the retained watermark | 600 s per generation; 100 s poll interval |

The client stays disconnected for at least ten seconds to give the source time to close another bar.
The first resumed bar must end by the time reconnect starts, exposing an incorrect reconnect-time
watermark reset. Output lists the returned period ends and matching raw rows. The success summary
includes the retained watermark. A local `bar_polling` test checks duplicate suppression across overlapping responses.
Both delivery checks use at least ten-second GET spacing, no retries, and stop forwarding after any
non-200 response or transport failure. A captured status of `None` means no provider HTTP status is established;
the peer supplies a synthetic 504. Empty data, deadlines, and quota failures leave delivery unverified.
The quote check expects the single-hour response to omit `X-Next-Time-Start`. Its covering-hour
control alone does not prove native delivery or complete history.

### Observed live bar delivery

On 2026-12-05 UTC, the native client published three initial and three resumed `1SEC` bars for
Polymarket outcome `BITCOIN-ABOVE-52K-ON-DECEMBER-5-2026_YES`. Each bar matched the returned FinFeed
period in OHLCV and used the period end for both timestamps. The test also checked the instrument
and external bar type. The first resumed bar ended at `00:24:48`, after the retained watermark at
`00:24:37` and before reconnect began at `00:25:01`.
The test used 12 GETs, including bootstrap and period lookups. All returned HTTP 200.

The result applies to the sampled outcome and reconnect window. See the integration guide's
[prices and finality limits](../../../../docs/integrations/finfeed.md#prices-and-finality).

### Observed historical samples

Bounded read-only Polymarket samples exercise native pagination and delivery on 2026-11-02 UTC.
For outcome `BITCOIN-ABOVE-76K-ON-NOVEMBER-3-2026_YES`:

| Native history | Window (UTC)           | Observed result                                                         |
| -------------- | ---------------------- | ----------------------------------------------------------------------- |
| Book deltas    | `[20:00:05, 20:02:00]` | 13900 deltas; 13774 completed groups pass book integrity checks         |
| Quotes         | `[20:00:00, 20:59:59]` | 30132 quotes across four pages; every field matches joined raw controls |
| Trades         | `[20:00:00, 20:59:59]` | 8 trades; every field matches the raw control                           |

Reconstructed bid/ask prices and sizes match quote history at all 639 comparable timestamps in the
book window. These are comparisons between FinFeed surfaces, not independent historical venue books.
A separate capped cross-hour book response matches all 10000 records against independent hourly controls.

For outcome `WILL-SANDRA-HULLER-BE-NOMINATED-FOR-BEST-SUPPORTING-ACTRESS-AT-THE-99TH-ACADEMY-AWARDS-2026101318015_YES`,
native one-minute bars in `[20:00:00, 21:00:00]` match all seven raw control periods. Native activity in
`[20:01:00, 21:56:00]` matches 294 quotes and one trade against both hourly controls. The native book
request for that two-hour window times out with a 180-second HTTP timeout. Its raw cross-hour control
returns 508 records in approximately 105 seconds, matching both hourly book controls.

These samples do not establish complete coverage, a maximum timestamp delay, all markets or dates,
or a reliable response-time bound. Live trades and bars do not saturate their production page caps.
The quote smoke above selects an end 100 ns before the next UTC hour to retain its four-GET allowance;
local native request tests separately cover inclusive hour boundaries.

## LiveNode and DataTester checks

### Recorded Kalshi samples

Two bounded Python `LiveNode` runs on 2026-11-10 UTC each load one `FINFEED_KALSHI` outcome with public
Kalshi market/event metadata. Each run receives one FinFeed quote and an L2 book, then stops cleanly. Each uses
four FinFeed managed attempts and two public Kalshi metadata GETs, ten-second pacing, and no application retries. Definitions and data retain
six-place prices and two-place sizes; both public markets define a `0.01` tick.

| Outcome                   | Bid levels | Ask levels |
| ------------------------- | ---------- | ---------- |
| `BEYONCEGENRE-30-TCA_YES` | 1          | 11         |
| `CHINAUSGDP-30_NO`        | 20         | 18         |

These samples do not verify Kalshi history or trade delivery. Local [Kalshi tests](integration/kalshi.rs)
cover Yes and No outcomes, price bands, archive lookup, mixed-venue reconnect, and failed-refresh preservation.
The committed live runners below target Polymarket.

### Runnable Polymarket checks

Local [Rust node tests](integration/node.rs) route WebSocket quotes and REST-polled managed books through
`DataTester`, checking exact values, headers, and requests. Python's
`test_builtin_data_tester_streams_quotes_and_trades_over_ws_and_stops` checks every WebSocket quote and
trade field and verifies clean shutdown.

For an authorized live Rust run with `FINFEED_API_KEY` or `COINAPI_API_KEY`:

```bash
CARGO_BUILD_JOBS=8 NEXTEST_TEST_THREADS=1 cargo nextest run --locked \
  -p nautilus-finfeed --test integration --cargo-profile nextest --profile ci \
  --run-ignored only -E 'test(=node::bounded_live_data_tester_publishes_quotes_and_book_and_stops)'
```

This requires quotes, a two-sided managed book, a stopped node, and stable cached data after stop.
Use `test(=node::bounded_live_book_unsubscribe_resubscribe)` instead for two depth-5 subscription cycles;
it requires five levels on each side and no events after unsubscribe or disconnect.

The [Python live runner](../../../../python/tests/integration/finfeed_live.py) requires the built
extension and `FINFEED_API_KEY`:

```bash
uv run --project python --no-sync python python/tests/integration/finfeed_live.py
```

It checks quote/trade/book delivery, distinct FinFeed/native Polymarket definitions, and stable caches
after stop. It also compares exact prices, nanosecond timestamps, and independently normalized volumes
for the first three priced daily bars in a fixed 49-day window against raw REST rows. Each raw volume
must meet the normalization bounds. At least one priced bar must exist; empty results fail. This does
not verify complete history or completed live bars.

| Check                       | FinFeed managed attempts | Additional raw GETs |
| --------------------------- | ------------------------ | ------------------- |
| Rust LiveNode/DataTester    | At most 4                | 0                   |
| Rust book resubscription    | At most 4                | 0                   |
| Python node and raw history | At most 8                | 2                   |

All use no execution client, ten-second FinFeed pacing, and no FinFeed retries. The Python runner also
loads one native Polymarket condition with that provider's retry policy, without native subscriptions
or periodic refresh. Follow the [shared live-check limits](#live-checks).

## REST endpoint matrix

[Transport tests](integration/dst.rs) cover exact routes, queries, authentication, attribution,
pagination termination/bounds/cycles/duplicates, malformed data, precision, overflow, retries,
redirects, timeouts, cancellation, pacing, concurrency, budgets, and redaction. Native tests cover
explicit proxies and disabled ambient proxies.

| Endpoint family              | Transport evidence                                             | Domain evidence                                                                           |
| ---------------------------- | -------------------------------------------------------------- | ----------------------------------------------------------------------------------------- |
| Exchanges and metadata       | `exchanges_use_authenticated_shared_transport`                 | Startup and selected-exchange validation                                                  |
| Listings and active IDs      | `cursor_and_active_pagination_terminate_only_at_terminal_page` | `dst::paginated_discovery_loads_only_the_explicit_outcome`                                |
| Outcome metadata             | Exact route/model tests                                        | `data::fresh_instrument_requests_and_empty_windows_preserve_every_field`                  |
| Public Kalshi metadata       | [Kalshi tests](integration/kalshi.rs)                          | Market/event identity, archive fallback, retry pacing, and credential/allowance isolation |
| Current/latest activity      | Exact route/model tests                                        | REST `get_current`/`get_latest` raw models (live quotes/trades use WebSocket)             |
| Current book                 | Exact route/model tests                                        | Atomic L2 MBP snapshots, delta batches, and depth                                         |
| Historical book events       | [Book history tests](integration/book_history.rs)              | [Bounded replay](book_history.md#bounded-replay-contract)                                 |
| OHLCV periods/latest/history | Exact route/model tests                                        | Catalog matching, closed-bar polling, and historical bars                                 |
| Exchange-wide OHLCV          | [Exchange OHLCV tests](integration/exchange_ohlcv.rs)          | Raw market rows; no native mapping or metadata traversal                                  |
| Flat-file OHLCV              | [Flat-file tests](integration/flat_file_ohlcv.rs)              | Explicit raw source; native bars stay DB-backed                                           |
| Trade/quote history          | Exact route/model tests                                        | Covering-hour retrieval, whole-hour cursors, filtering, ordering, ties, and limits        |

`all_endpoint_paths_queries_and_models` supplies the shared route/model checks.
[Model](../src/http/models.rs), [symbol](../src/common/symbol.rs), [parser](../src/http/parse.rs),
and [error](../src/http/error.rs) tests separately pin fields, identity, definitions, retry classification,
and redaction. [Data tests](integration/data.rs) check domain projections and response envelopes.
The [Python HTTP suite](../../../../python/tests/unit/adapters/finfeed/test_finfeed_http.py) covers
query/result projection, both traversal methods, exception conversion, redaction, and cancellation.

## Data acceptance cases

Case IDs follow the shared data-testing specification. Rust cases run in native and simulation legs;
Python cases run through the [node suite](../../../../python/tests/unit/adapters/finfeed/test_finfeed_node.py).

| Case           | Capability                         | Evidence or unsupported reason                                                                       |
| -------------- | ---------------------------------- | ---------------------------------------------------------------------------------------------------- |
| TC-D01         | Request instruments                | `data::fresh_instrument_requests_and_empty_windows_preserve_every_field`                             |
| TC-D02         | Subscribe instrument               | Unsupported; fresh requests publish definition updates                                               |
| TC-D03         | Load specific instrument           | `dst::instrument_startup_and_fresh_requests_return_exact_selections`                                 |
| TC-D10, TC-D14 | Book deltas and managed book       | `book_polling::shared_snapshot_polls_replace_consumers_and_reject_invalid_duplicate_stale_books`     |
| TC-D11         | Interval book callbacks            | Python `test_polling_actor_stop_releases_rest_demand`; shared interval cadence test                  |
| TC-D12         | Book depth                         | `book_polling` depth-limit, duplicate-command, and above-inline-capacity cases                       |
| TC-D13, TC-D41 | Book snapshots and historical bars | `data::books_and_closed_bars_preserve_complete_envelopes`; future-closing bars excluded              |
| TC-D20, TC-D30 | Quote/trade streaming              | `websocket::ws_upgrade_headers_hello_and_quote_trade_streaming` and per-venue WS suite               |
| TC-D21, TC-D31 | Quote/trade history                | `data::quotes_and_trades_preserve_envelopes_boundaries_order_and_exact_limits`; empty hours and ties |
| TC-D40         | Bar polling                        | `bar_polling::public_bars_start_at_subscribe_and_restore_without_duplicates`                         |
| TC-D50, TC-D51 | Mark/index prices                  | Unsupported subscriptions                                                                            |
| TC-D52, TC-D53 | Funding rates/history              | Unsupported                                                                                          |
| TC-D60         | Instrument status                  | Unsupported event; lifecycle metadata uses fresh definitions                                         |
| TC-D61         | Instrument close                   | Unsupported event; no inferred settlement price                                                      |
| TC-D62, TC-D63 | Greeks/option chains               | Unsupported subscriptions                                                                            |
| TC-D70         | Unsubscribe on stop                | Python `test_polling_actor_stop_releases_rest_demand`; Rust in-flight cancellation                   |
| TC-D71         | Custom subscribe params            | Unsupported; polling controls use config                                                             |
| TC-D72         | Custom request params              | Book `end`/`book_type`; L3 and snapshot time aliases rejected; opaque params preserved               |
| TC-D73         | Retirement cleanup                 | Python `test_retirement_preserves_shared_internal_bars_until_final_subscriber`; shared trader tests  |
| TC-D74, TC-D75 | DeFi pool demand/bootstrap         | Unsupported subscriptions and snapshots                                                              |

Additional test-to-case mappings:

- **TC-D12**: `book_polling::depth_limits_return_available_levels_and_duplicate_commands_are_idempotent`
  and `book_polling::depth_above_inline_capacity_keeps_sorted_available_levels`.
- **TC-D31**: `data::empty_daily_page_advances_and_point_window_retains_shared_timestamps`.
- **TC-D21/TC-D31**: `data::multi_day_history_crosses_empty_hours_and_keeps_earliest_records`.
- **TC-D21**: `data::exhausted_history_budget_discards_a_successful_first_page` checks atomic failure
  when a continuation exceeds the remaining attempt allowance.
- **TC-D41**: `data::periods_closing_after_now_never_become_historical_bars`,
  `data::complete_calendar_bars_use_the_full_window`, and Python
  `test_public_bar_requests_return_complete_calendar_periods`.

For TC-D72, `data::historical_books_preserve_correlation_bounds_and_reconnect_replay` checks snapshot
`end`; `missing_instruments_invalid_windows_and_historical_books_fail_before_io` rejects L3 and time
aliases. The quote/trade and book/bar envelope tests preserve opaque params.

Subscription and lifecycle coverage splits by transport:

- **WebSocket streaming** ([websocket.rs](integration/websocket.rs)): Per-venue upgrade headers, `hello`
  handshakes, in-place updates, local feed filtering, multi-venue isolation, planned and abrupt
  reconnects, `hello` ack timeout, transient and permanent errors, HTTP 401 suspension, terminal
  deactivation, and hybrid WS+REST operation.
- **Book and bar polling** ([book_polling.rs](integration/book_polling.rs),
  [bar_polling.rs](integration/bar_polling.rs)): Shared consumers, due times, retry recovery, suspension,
  idempotence, budgets, reconnect, late-response suppression, and in-flight cancellation
  (`book_polling::unsubscribe_or_disconnect_cancels_inflight_book_without_late_publication`,
  `bar_polling::bar_unsubscribe_and_disconnect_cancel_delayed_latest`).

[Lifecycle tests](integration/lifecycle.rs) cover open/suspended refresh, terminal outcomes, in-flight
cancellation, stale generations, and retained history.
Historical replay checks apply exact ladders to Rust and Python `OrderBook` consumers under the source assumptions.

Shared [trader tests](../../../system/src/trader.rs), including
`test_retirement_removes_component_subscriptions` and
`test_retirement_releases_bar_aggregator_after_final_subscriber`, cover handler removal and shared
aggregator retention until final retirement. Failed stop/fault/disposal hooks preserve registration
and subscriptions until retry. The Python retirement test verifies the factory-to-peer WebSocket boundary
and socket closure after the final subscriber retires.
The [data-engine interval test](../../../data/tests/integration/engine/book.rs)
`test_process_book_snapshot_publish_for_multiple_intervals_same_instrument` checks exact counts at
successive virtual-clock boundaries, separately from Python snapshot delivery and cancellation.

## Robustness and polling workloads

`fuzz-rest` uses production parsers to check market, listing, activity, book, and bar responses.
Accepted values retain exact prices/timestamps and quote/trade sizes; bars follow the
[volume normalization rule](../../../../docs/integrations/finfeed.md#prices-and-finality).
It checks book integrity at full depth and local depths 1 and 10, OHLC bounds, and definition identity
round trips. Exact-token regression tests separately check decimal decoding.

With the installed nightly toolchain and `cargo-fuzz`, run a bounded campaign:

```bash
mkdir -p crates/adapters/finfeed/corpus/fuzz-rest
CARGO_BUILD_JOBS=8 CARGO_PROFILE_RELEASE_LTO=false cargo +nightly fuzz run fuzz-rest \
  crates/adapters/finfeed/corpus/fuzz-rest crates/adapters/finfeed/test_data \
  --fuzz-dir crates/adapters/finfeed --features fuzz -- \
  -max_total_time=60 -max_len=16384 -rss_limit_mb=4096 -print_funcs=0 -print_final_stats=1
```

Corpus and crash artifacts stay in the repository's ignored adapter directories.

The [Criterion suite](../benches/data.rs) checks exact output fields and complete record counts before
timing REST decoding and conversion. Each workload has a `decode_convert` case measured in bytes per
second and a predecoded `convert` case measured in records or input book levels per second, for each
input size and book depth where applicable.

| Workload                | Input sizes                                     | Checked output                         |
| ----------------------- | ----------------------------------------------- | -------------------------------------- |
| Mixed activity          | 1, 10, or 100 records per quote/trade list      | Every quote and trade, in source order |
| Quote and trade history | 1, 100, or 10,000 records                       | Every tick field and timestamp         |
| Current book            | Authored book; 1, 10, 100, or 1,000 levels/side | Full book and depths 1 and 10          |
| Priced and empty bars   | 1, 100, or 10,000 records                       | Exact bars or omitted empty periods    |
| Normalized-volume bars  | 1, 100, or 10,000 records                       | Exact prices and rounded volume        |

Scale inputs repeat fixture rows or construct book ladders; they do not establish provider limits or
history continuity. Book `convert` throughput counts all input levels because validation precedes truncation.
Fixture preparation and semantic checks stay outside timing. The cases exclude network I/O, scheduling,
deduplication, and publication. The local-peer workload below checks request I/O and scheduling;
[book](integration/book_polling.rs) and [bar](integration/bar_polling.rs) polling tests separately check
deduplication and publication.

Smoke-run all 66 cases before measuring:

```bash
CARGO_BUILD_JOBS=8 cargo bench --locked -p nautilus-finfeed --bench data -- --test
```

Use the default `bench` profile for local measurements:

```bash
CARGO_BUILD_JOBS=8 cargo bench --locked -p nautilus-finfeed --bench data --profile bench
```

Pass a name filter after `--`, such as `history/quotes` or `book/convert/levels_1000`.
For published results, use `bench-lto` and the controls in the
[benchmarking policy](../../../../BENCHMARKING.md).

The local-peer workload tests 1, 16, and 128 markets with both book feeds and a bar type per market. It
checks two rounds, shared requests, period lookups, and five-second endpoint intervals with 1 ms request
pacing; its reported managed call count also includes one canceled setup request per market. Simulation
also checks admission spacing under controlled network latency.
Use `--no-capture` for sequential cases with printed call counts and elapsed times:

```bash
CARGO_BUILD_JOBS=8 cargo nextest run --locked \
  -p nautilus-finfeed --test integration --cargo-profile nextest --profile ci \
  -E 'test(workload::)' --no-capture
```

Excluding canceled setup calls and retries, `N` Polymarket outcomes use `1 + N` bootstrap calls, `3N`
calls in the first polling round, and `2N` calls in later rounds (live quotes and trades stream over
WebSocket without consuming REST polling slots). Each bar scope loads its period catalog once per
connection generation.
At default ten-second pacing, saturated steady cycles have these minimum start-to-start intervals,
excluding response time and retries:

| Markets | Bootstrap calls | First poll calls | Later poll calls | Steady cycle spacing |
| ------- | --------------- | ---------------- | ---------------- | -------------------- |
| 1       | 2               | 3                | 2                | 20 seconds           |
| 16      | 17              | 48               | 32               | 320 seconds          |
| 128     | 129             | 384              | 256              | 2560 seconds         |

The default 100-attempt allowance cannot bootstrap 128 markets. Sixteen Polymarket outcomes need at least 160
seconds of pacing, beyond the default 120-second bootstrap deadline. Excluding canceled setup calls, budget
at least `1 + N + 3N + 2N * R` attempts for `R` later rounds, plus explicit requests and retries, and size
deadlines for response times. These local measurements do not prove provider throughput or billing; reconnect
does not reset provider quota.

Retention and limit tests cover 128-instrument/bar-type bounds and single-poll OHLCV limit checks
(`bar_polling::bar_poll_limit_leaves_a_slot_for_the_closed_period` across limits 1, 1000, 1001, and 10000,
verifying the `poll_limit + 1` wire limit and single-poll `WARN`/`DEBUG` log levels). Book scopes retain
one full valid snapshot per instrument; memory depends on supplied depth.
The ignored `live::bounded_ws_quote_trade_streaming_and_reconnect` check requires at least one initial
quote or trade, reconnects cleanly (allowing zero ticks if the reconnect window is quiet), and verifies
quiet shutdown.
