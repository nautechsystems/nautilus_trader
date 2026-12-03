# Architect AX Test Data

## Captured responses

Unless noted below, `captured/` contains sanitized AX sandbox responses captured on 2026-09-24. HTTP captures retain
complete response envelopes, including pagination. The instruments response contains all 29 returned
instruments. WebSocket files retain one complete frame for each observed message or request response.

Account, user, order, trade, and transaction identifiers use consistent fixture replacements. Client
order IDs, account labels, email addresses, and deposit references are also replaced. Prices,
quantities, timestamps, nulls, and protocol fields retain their captured values. Authentication tokens
and request credentials are excluded.

`http_get_underlying_prices.json` is an unmodified AX sandbox `GET /underlying-prices` response
for `SPY-PERP` with `limit=3`, captured on 2026-12-02. The same request for `XAG-PERP` returned an
empty `underlying_prices` array.

`captured/whoami-without-status.json` contains a sanitized sandbox `GET /whoami` response captured
on 2026-11-01. It omits `is_onboarded`, `is_frozen`, and `fiat_deposit_code`. Identity replacements
use the `fixture-whoami-` prefix for this capture.

The HTTP captures cover identity, balances, positions, risk, instruments, tickers, books, trades,
candles, funding rates, funding slots, transactions, fills, orders, and open orders. The
`open-reject`, `open-backoff`, `open-top`, `open-default`, and `open-inactive` captures come from
minimum-size, noncrossing sandbox orders. They cover `rej`, `bo`, `tbl`, omitted `rb`, and `po: false`.
All orders created for these captures were canceled or replaced, with zero executed quantity.

`captured/post-only-crossing.json` contains sanitized REST requests and responses from sandbox
validation on 2026-10-20. Each buy requests 100 EURUSD-PERP contracts at ten ticks above the sampled
ask. Omitted `rb` and explicit `rej` reject with `post-only order would cross the book`. Explicit
`bo` and `tbl` return adjusted `p` values in order history; the accepted `tbl` order also appears
in open orders. Quotes can move between the book snapshot and matching, so `bo` need not equal
the sampled ask minus one tick. The `bo` order later fills 100 contracts; an equal sell fill offsets
that quantity. The `tbl` order is canceled with no fills. All probe orders reach terminal states.

`captured/post-only-replace-rejected.json` records a sandbox replacement on 2026-10-20. The HTTP
response proposes a new order ID, but a subsequent `t: "e"` event rejects the replacement on the
original order ID with `post-only order would cross the book`. Its order snapshot remains
`ACCEPTED` at the original price. The proposed order does not appear in order status or history.
The original order is canceled during cleanup.

The WebSocket captures cover L1/L2/L3 books, tickers, trades, candles, heartbeats, subscription
responses, login, open orders, and errors. `ws-md-bc.json` and `ws-md-response-5.json` retain a BBO
candle and its subscription response; BBO candle subscriptions are not implemented by the adapter.

The additional lifecycle captures include acknowledged, replaced, canceled, expired IOC, rejected,
and filled orders. HTTP captures include nonzero long and short positions, fill history, initial
margin, aggressive-order preview, and single-order status responses. Both test-created long and short
positions are closed after capture. AX WebSocket fills omit commission; the HTTP fill report supplies
the fee and can appear several seconds after the WebSocket event. Captured empty cancellation reasons
map to the model's `Unknown` variant.

## Specification sources

The wire models and enum values use these official specifications, retrieved on 2026-12-02:

- [HTTP API gateway, version 17.9.1](https://docs.architect.exchange/openapi/api-gateway.json).
- [HTTP order gateway, version 17.9.1](https://docs.architect.exchange/openapi/order-gateway.json).
- [Market data AsyncAPI, version 0.1.0](https://docs.architect.exchange/openapi/asyncapi-marketdata-publisher.bundled.json).
- [Orders AsyncAPI, version 0.1.0](https://docs.architect.exchange/openapi/asyncapi-order-gateway.bundled.json).

Their SHA-256 digests, in the same order, are:

```text
97af2036465258632a60b09263eaf56a2f2fa0d12d8c32e2090c0ebcd24da431
337627d5b861b0258ad1f1cf98d0e39317afa3fe6d5400fe0beae2c97fad5362
c3e0606110ffe2e915ebeb18743303924f7999f51f7377a39c1c8e541bf37aba
e97e68121468676c1d2c624f646d770b11111899d83b8013d5776056c7eaecb5
```

`wire_enum_values.json` records the documented values of modeled response enums and the request,
event, and environment variants supported by the adapter. Cancel reason strings are open-ended;
the fixture lists the recognized values, including their fallback.

## Compatibility and derived cases

Unless otherwise noted, the top-level JSON files predate this capture set. Their original capture provenance is not recorded;
use them as targeted examples or compatibility cases. Required account, post-only, position cost-basis,
margin, and instrument metadata fields are aligned with the current schemas where applicable.

`ws_order_amended.json` derives an in-place amendment from the replacement example, following the
schema's `ro`-only form. `ws_order_filled_unknown_state.json` and `ws_order_filled_unknown_tif.json` substitute an unknown
sibling classification to verify that a fill still reaches execution. Files containing `invalid` test obsolete or
malformed shapes. Tests also derive missing, null, and future enum values from these fixtures.

`http_get_orders_partial_canceled.json` and `http_get_fills_partial_canceled.json` are synthetic
fixtures for a partially filled canceled IOC. The fills arrive out of timestamp order and include
a later fill for an unrelated order.

The captures preserve these observed differences from the published schemas:

- HTTP candle timestamps are integer epoch seconds; OpenAPI declares RFC 3339 strings.
- WebSocket ticker price fields and estimated funding amounts can be null; the market data AsyncAPI
  declares them as strings.
- Instrument `additional_product_specs` can be null.

Older ticker captures also omit mark price and instrument state. The decoder keeps those fields
optional for compatibility. L2/L3 `st: false` frames are rejected because the adapter currently builds
books from full snapshots; treating incremental data as a snapshot would clear unchanged levels.
