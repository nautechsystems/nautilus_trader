# Lighter Test Data

## Sources

- `http_order_book_details.json`, `http_order_books.json`, `http_order_book_orders.json`, and
  `http_recent_trades.json` were captured from Lighter Mainnet REST endpoints on
  2026-05-05.
- `http_order_book_depth.json` and `http_orders.json` are schema fixtures for REST models whose
  exact public endpoint response was not available without auth or was blocked for unauthenticated
  access during fixture collection.
- `http_rate_limit_synthetic.json` is a constructed rate-limit response for retry-delay tests.
- `http_binary_option_events.json` combines one-off multi-book Testnet and recurrent Mainnet
  `events` captures from 2026-12-17. Event descriptions, account IDs, selected statistics, metadata,
  and the page cursor use synthetic values to exercise field mapping and exact decimal decoding.
- `http_binary_option_trades.json` combines Mainnet `trades` captures from 2026-12-17 for a normal
  binary options trade and a settlement. Account IDs and transaction hashes use synthetic values.
- `http_candles_unadjusted.json` uses synthetic uppercase OHLC values to test decimal precision.
- `http_tx.json` uses synthetic values to test documented REST transaction lifecycle metadata.
- `signing_cancel_all_tx_oracle.json` records immediate, scheduled, and abort-scheduled cancellation
  outputs from the official `lighter-go` v1.0.12 compiled signer. Regenerate it with
  [`generate_oracle.py --cancel-all-out`](../../../../scripts/oracle-py/lighter/README.md).
- `signing_order_attributes_oracle.json` records versioned modifications and market-filtered
  cancellations from the `lighter-sdk` 1.3.2 signer. See the
  [regeneration instructions](../../../../scripts/oracle-py/lighter/README.md#regenerate-the-order-attributes-fixture).
- Unless noted below, `ws_*.json` fixtures follow the official Lighter WebSocket documentation
  examples and message field definitions.
- `ws_account_all_positions_transaction_time.json` and `ws_account_all_assets_transaction_time.json`
  are constructed fixtures based on the existing account frames and the documented optional
  `transaction_time` envelope field.
- `ws_bo_market_stats_update.json` and `ws_account_all_positions_bo_update.json` are constructed
  binary-option WebSocket fixtures built from the `http_binary_option_events.json` stats schema and
  the documented `bo_positions` envelope shape.
- `ws_account_tx_metadata.json` uses synthetic transaction data to cover full and sparse updates.
- `ws_order_book_subscribe_failed.json` is a constructed error fixture for subscription-failure
  routing tests. Its `channel` attribution is assumed until a genuine live 30012 frame is captured.
- `ws_spot_market_stats_subscribed_single_empty_mid.json` is a verbatim live Testnet
  `subscribed/spot_market_stats` frame captured on 2026-09-18, pinning the venue's empty-string
  mid price on a market with no resting quotes on one side.
- `ws_*_subscribed_*_bad_body.json` fixtures are constructed malformed confirmation frames
  (valid `type`/`channel` header, mistyped body) proving subscriptions complete from the
  header instead of hanging.
- `http_order_book_details_widened_ids.json` and `http_order_books_widened_ids.json` cover the
  post-September-2026 64-bit market-ID allocation: the 4095/4098 rows mirror live Lighter Testnet
  responses captured on 2026-09-18, while the 40000/50000 rows are synthetic future IDs above the
  legacy `i16` range in the same venue shape. The `ws_*_widened.json` frames apply the same
  widened IDs to the documented WebSocket shapes.

## References

- REST OpenAPI: <https://raw.githubusercontent.com/elliottech/lighter-python/main/openapi.json>
- WebSocket docs: <https://apidocs.lighter.xyz/docs/websocket-reference>
- Public REST base URL: <https://mainnet.zklighter.elliot.ai/api/v1>
