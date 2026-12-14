# Historical Book Contracts

The adapter replays returned L2 events from a snapshot seed using the provider's whole-hour
continuation. End-to-end coverage and agreement with independent historical books remain unverified.

## Sources and fixtures

The [deployed OpenAPI](https://api.prediction-markets.finfeedapi.com/swagger/v1/swagger.json)
describes hourly files, storage order, cursor headers, and REST actions as of 4 December 2026.
The [fixture guide](../test_data/README.md) records authored scenarios and sanitized captures,
including the observed SUB removal. The opt-in live comparison in
[book_history.rs](integration/book_history.rs) uses a separately supplied raw response.

## Raw event boundary

| Field           | JSON type     | Behavior exercised by authored fixtures                 |
| --------------- | ------------- | ------------------------------------------------------- |
| `symbol_id`     | String        | Preserve exact spelling and outcome suffix.             |
| `time_exchange` | String        | Preserve nanoseconds and storage order, including ties. |
| `price`         | Number/string | Preserve exact values; reject overflow and underflow.   |
| `size`          | Number/string | Preserve zero and fractional sizes.                     |
| `is_sell_ask`   | Boolean       | Preserve both sides.                                    |
| `update_type`   | Integer       | Retain raw codes; check replay actions separately.      |
| `id`            | String        | Preserve empty and nonempty IDs.                        |
| `time_coinapi`  | String        | Preserve optional processing clocks.                    |

Authored cases do not establish provider requiredness, nullability, a closed action enum, stable IDs,
or snapshot-completion markers. Market/exchange IDs, sequence, and measured receive clocks cannot be
inferred from a symbol or exchange timestamp.

Related formats differ:

- The [dataset schema](https://www.coinapi.io/datasets/prediction-market-limitbook-full) defines
  `is_sell_ask=true` as ask and includes a receive clock; this does not establish the REST projection.
- The [FinFeed CSV sample](https://www.finfeedapi.com/products/prediction-markets-api/data-samples)
  uses `is_buy`; its side convention is not the REST field's convention.
- The [Flat Files guide](https://www.finfeedapi.com/products/flat-files/docs/datasets/limitbook) maps
  codes 0/1/2/3/4 to ADD/SUB/SET/DELETE/MATCH, including Prediction Markets Flat Files, without a numeric
  SNAPSHOT code. The adapter does not use this conflicting map for REST replay.

## Ordering and continuation

The raw client returns one page in storage order, including ties and backward exchange timestamps.
The native paths start at the containing UTC hour and follow `X-Next-Time-Start` with a fixed upper
selector. The provider completes each hourly file it starts, so a page can exceed the requested row
threshold. An absent header ends traversal. Invalid, repeated, backward, or out-of-range cursors
reject the entire request. The client appends page rows without deduplication.

In the bounded Polymarket sample, the two pages concatenated to exactly the 1,533 rows of the
single unpaged response in storage order. All rows carried `time_coinapi`. This verifies continuation for
the selected files. An empty hour can still reflect unavailable data.

## Bounded replay contract

The [pinned provider processing example](https://github.com/api-bricks/api-bricks-sdk/blob/db3b1d1bdd8b7f5b71ab80663c54aa391595d052/coinapi/flat-files-api-processing-samples/limitbook_full_l2l3/Program.cs)
uses ADD=0, SET=1, SUB=2, SNAPSHOT=3, DELETE=4, MATCH=5. It adds relative ADD sizes, sets absolute
SET/SNAPSHOT sizes, and clears on entry to a contiguous snapshot block. The deployed REST schema
agrees on the numeric actions, and the live capture confirms exact SUB removal. Replay rejects
nonpositive SUB amounts and amounts above the resting size, and deletes a zero remainder.
The implementation is independently written. Codes 4 and 5 remain unsupported.

Replay requires a returned seed at or before `start`, retrieving from the hour containing `start`
without lookback. Leading updates are validated and discarded before the seed. It assumes each
contiguous same-time snapshot run is a complete replacement.
Each contiguous snapshot or incremental run at a timestamp forms a separate `F_LAST` group.
Every applied group must leave a valid book, even if a later group shares its timestamp. Applied groups at or
before `start` on the derived ordering clock contribute to the generated seed.
Timestamp-spanning snapshots fail.

A row's source clock is its processing timestamp when present, otherwise its exchange timestamp.
Each completed group's derived `ts_init` is the maximum of those clocks and the preceding group's
ordering time. Every delta in the group uses that value; original `ts_event` and application order
remain unchanged. This is a synthetic ordering clock, not measured receipt time. Seed placement and
inclusive end selection use the same clock. A group that straddles a bound on individual source
clocks is selected atomically at its final derived time. Replay stops before action and integrity
validation of the first group past `end`; a cut post-end group cannot invalidate the requested prefix. See
[request and limit rules](../../../../docs/integrations/finfeed.md#historical-books).

The [authored replay fixture](../test_data/book-replay.json) checks exact ladders after relative adds,
absolute sets, zero-size deletion, tied events, replacements, and empty sides. Rust and Python
`OrderBook` consumers verify replay under these assumptions, not source continuity or venue history.

## Complete replay acceptance case

This stronger claim remains unverified. Use live open and closed outcomes with an initial book at
00:00 UTC and an independent final book at the next UTC midnight:

1. Verify a complete reset's processing boundary, start/end, both sides, and later replacement rules.
1. Apply confirmed actions with exact sizes; check every level after additions, replacements, and deletions.
1. Compare cursor pages with the same unpaged selection, including ties. Repeat retrieval to check
   bounds with differing processing and exchange clocks.
1. Compare every final level and size with the independent reference. Reject missing initialization,
   unknown actions, unavailable continuation, and gaps.

This acceptance case still needs verified file coverage and independent historical reference
books. The current-book route cannot supply those past reference books.
