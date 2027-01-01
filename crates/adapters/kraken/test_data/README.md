# Kraken test fixtures

## Spot order rows

`http_open_orders_conditional.json`, `http_closed_orders_conditional_canceled.json` and
`http_closed_orders_conditional_triggered.json` are OpenOrders and ClosedOrders responses Kraken
returned on 2026-10-13 for 5 USDC buy orders on USDC/EUR, placed on a live account and canceled
there. No order could fill: the untriggered orders had triggers 50% from the market and the limit
order a limit at half of it, and the orders meant to trigger had limits at half the market or less.
The order IDs are replaced with IDs of the same form (`OCAP01-STOPL-000001` onward); every other
value is as Kraken returned it, with two-space indentation.

- `http_open_orders_conditional.json` holds eight untriggered orders: two stop-losses, one placed
  at `+50%`, a take-profit, a stop-loss-limit, a take-profit-limit, a trailing-stop at `+50%`, a
  trailing-stop-limit at `+50%` with a `+1%` limit offset, and a limit placed at `-50%`. Kraken
  resolves the relative prices of non-trailing orders when it accepts them and keeps the trailing
  offsets.
- `http_closed_orders_conditional_canceled.json` holds the same eight orders once canceled, the
  first stop-loss amended to a new trigger (`misc` is `amended`).
- `http_closed_orders_conditional_triggered.json` holds a stop-loss-limit and a take-profit-limit
  canceled untriggered, and a stop-loss-limit, a take-profit-limit and a trailing-stop-limit
  canceled after triggering (`misc` is `stopped` or `touched`).

`http_query_orders_stop_loss_limit_filled.json` is a QueryOrders response Kraken returned on
2026-11-18, read through Kraken's CLI, for a 5 USDC buy stop-loss-limit on USDC/EUR placed on a live
account through AddOrder with trigger `0.9121` and limit `0.9132`. It triggered and filled at
`0.9122`: `descr.price` keeps the trigger, while `stopprice` reads `0.91220000`, the market price
that triggered it. The order ID, trade ID and timestamps are replaced; every other value is as
Kraken returned it.

`http_open_orders_doc_example.json` and `http_query_orders_doc_example.json` are the complete
response examples from Kraken's
[Get Open Orders](https://docs.kraken.com/api-reference/account-data/get-open-orders) and
[Query Orders Info](https://docs.kraken.com/api-reference/account-data/query-orders-info)
documentation, retrieved on 2026-10-13 and unchanged apart from whitespace. A QueryOrders row has
the ClosedOrders row shape: the 2026-10-13 capture read the same canceled orders through both
endpoints and received equal rows. The query example's stop-loss-limit row `OBCMZD-JIEE7-77TH3F`
describes its order as `@ limit 27500.0` with `price2` `0`, a form neither capture returned for a
canceled or triggered stop-loss-limit, so no test asserts it.

Eight robustness tests change captured rows: a malformed `descr.price`, an empty or relative
trailing-stop `stopprice`, an empty or relative stop-loss `descr.price`, a malformed `stopprice` on
the filled stop-loss-limit, an untriggered trailing-stop-limit's offset written unsigned, a triggered
take-profit-limit's side flipped with its trigger and limit exchanged, the same row flipped with
both prices at the limit, and a limit row's order type replaced with `iceberg`. Those variants are
not venue responses.

## Spot executions frames

`ws_executions_pending_new_doc_example.json` and `ws_executions_trade_doc_example.json` are the
`pending_new` and `trade` update frames from Kraken's
[executions channel documentation](https://docs.kraken.com/exchange/api-reference/spot-websocket-v2/executions),
retrieved on 2026-10-13 and unchanged apart from whitespace. A test replaces the `pending_new`
frame's `order_type` with `iceberg`; that variant is not a venue response.

`ws_executions_external_orders.json` holds the nine `update` frames of two USDC/EUR orders another
client placed on a live account: a stop-loss-limit buy of 5 that triggered and filled, then a market
sell of 5. They were captured on a second executions subscription through Kraken's CLI, which
re-serializes frames. Order IDs, execution IDs, `trade_id` values and timestamps are replaced; every
other value is as received. The CLI printed the second frame's `order_status` as `unknown`, which it
prints for any value outside its catalog. The file has `triggered`, inferred because the node logged
no deserialization error for that frame.

`ws_executions_order_snapshot.json` holds the executions frames of a USDC/EUR post-only limit buy
of 5 placed on a live account, amended to 6 and canceled, as received directly from Kraken on two
subscriptions. The `pending_new`, `new`, `amended` and `canceled` updates arrived on one subscribed
without `snap_orders`. Between the amendment and the cancel, a second subscription with
`snap_orders` received the `snapshot` frame, which the file holds in arrival order. The order ID
and timestamps are replaced; every other value is as received. The snapshot entry states the
amended quantity and the amendment's timestamp, and no `cum_qty`.

## Futures edit response

`http_edit_order_futures.json` is the response example from Kraken's
[Edit order](https://docs.kraken.com/api-reference/order-management/edit-order) documentation,
retrieved on 2026-11-06 and unchanged apart from whitespace. Tests also replace or remove its
`editStatus.orderId`, add an `editStatus.order_id`, replace its `editStatus.status` with each
status that page documents and some it does not, empty its `editStatus.orderEvents`, and set its
`result` to `error` with or without an `error` code; those variants are not venue responses.

## Futures send responses

`http_send_order_futures_placed.json` and `http_send_order_futures_executed.json` are the `placed`
and `executed` response examples from Kraken's
[Send order](https://docs.kraken.com/api-reference/order-management/send-order) documentation,
retrieved on 2026-11-08 and unchanged apart from whitespace. Tests replace the order's `type`; those
variants are not venue responses.

The send-status `orderTrigger` test cases reuse `http_send_order_futures_unknown_trigger.json`, a
synthetic payload, because the Send order documentation has no `orderTrigger` example; they replace
its `type` and add a `sendStatus.order_id`.

## Unified WebSocket market data

These are public market data Kraken sent on 2026-12-28, from `wss://uws.kraken.com/v2/public` and
`https://futures.kraken.com`. Values are as Kraken sent them. The REST pages are cut to the rows named here
and indented.

- `ws_unified_book_snapshot.json` and `ws_unified_book_updates.json` hold a `PF_XBTUSD` book at depth 100
  and the first six updates after it, as a JSON array. Kraken stamped the first update earlier than the
  snapshot.
- `ws_unified_ticker_perpetual.json`, `ws_unified_ticker_fixed_maturity.json`, and
  `ws_unified_ticker_no_ask.json` hold a perpetual, a fixed-maturity contract without funding fields, and a
  perpetual without an ask or a last trade.
- `ws_unified_trade.json` holds one `PF_ADAUSD` trade.
- `http_futures_instruments_unified.json` and `http_futures_tickers_unified.json` hold the rows of
  `PF_XBTUSD`, `PF_ADAUSD`, and `FF_ETHUSD_270326`.
- `http_futures_executions_unified.json` holds three `PF_XBTUSD` trades with one timestamp.
  `http_futures_trade_history.json` holds the last two and the next trade from `/derivatives/api/v3/history`.
  The history row's `uid` matches the nested execution's `uid`. Its `sequence_id` matches the live `trade_id`.

## Futures split amendment

`ws_futures_split_amend.json` is a synthetic sequence authored on 2026-10-31, not a venue capture.
It combines the wire shapes in Kraken's
[open orders](https://docs.kraken.com/exchange/api-reference/futures-websocket/open_orders) and
[fills](https://docs.kraken.com/exchange/api-reference/futures-websocket/fills) documentation with
the immediate size reduction and delayed reprice described in the
[22 October 2026 changelog](https://docs.kraken.com/exchange/changelog) and
[Maker Protection guide](https://docs.kraken.com/exchange/guides/futures/maker-protection).
These sources were retrieved on 2026-10-31. No source supplies this exact split-amend WebSocket sequence.

The fixture follows the [live report in #5694](https://github.com/nautechsystems/nautilus_trader/issues/5694).
On a resting partial fill, `qty` is the open remainder and `filled` is the cumulative fill.
The total order size is `qty + filled`.

The five frames describe one `PF_APEUSD` buy order: placement of 0.0040 at 70000.0, reduction to
0.0025 at 70000.0, a maker fill of 0.0007 at the old price, its cumulative open-order update, and
repricing to 70123.5 with 0.0018 left. Prices, sizes, instrument increments, timestamps, and UUIDs
are invented. The 20 ms interval between reduction and repricing models a hold; it does not measure
venue latency.
The test processes the fill and its cumulative update in both arrival orders. Neither ordering is
claimed as a venue guarantee. The guide says an order can fill at its old price during a held
amend and that a reduction in the amend applies when the hold opens.

This fixture and its test check local dispatch and downstream order-state compatibility. They do
not certify venue activation, feed ordering, margin reservation, REST response envelopes, or batch behavior.

## Spot amend response

`http_amend_order_spot.json` is the successful response example from Kraken's
[Amend Order reference](https://docs.kraken.com/api-reference/trading/amend-order),
retrieved on 2026-11-16, with two-space indentation.

## Spot WebSocket batch_add response

`ws_batch_add_response_doc_example.json` is the response example from Kraken's
[Spot WebSocket v2 `batch_add` reference](https://docs.kraken.com/exchange/api-reference/spot-websocket-v2/batch_add),
retrieved on 2026-11-22, with its `time_out` as published. No WebSocket `batch_add` response has
been captured. `ws_batch_add_response_partial.json` is synthetic: it nests per-order results, each
with its own `success`, under `result.orders`, a shape the reference does not describe.
