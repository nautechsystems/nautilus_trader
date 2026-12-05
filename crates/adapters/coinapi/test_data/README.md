# Coinbase Capture Provenance

All three fixtures come from CoinAPI production requests made on 4 December 2026 UTC for
Coinbase BTC/USD (`COINBASE_SPOT_BTC_USD`). The WebSocket requests used the exact symbol filter
`COINBASE_SPOT_BTC_USD$` at `wss://ws.coinapi.io/v1/`.

- [L3 order book](ws_book_l3_coinbase_capture.jsonl) keeps the initial snapshot and first update
  from each of two `book_l3` connections at 23:54 UTC. The fixture keeps selected orders and their
  update entries in wire order, preserving all fields of retained entries.
- [Streaming OHLCV](ws_ohlcv_coinbase_capture.jsonl) keeps two consecutive `ohlcv` messages for
  period `1SEC` from 23:55 UTC. The period starting at 23:55:02 contains three-decimal prices,
  and the following message closes it in the test.
- [Historical OHLCV](ohlcv_coinbase_capture.json) keeps rows 1, 2, and 5 from
  `GET /v1/ohlcv/COINBASE_SPOT_BTC_USD/history` on `rest.coinapi.io`. The request used `period_id=1MIN`,
  `limit=5`, `time_start=2026-12-03T12:00:00Z`, and `time_end=2026-12-03T12:05:00Z`.
  The test prepends a synthetic prior period and adds a small tail to the second row's volume
  to check rounding at the absolute cap.
