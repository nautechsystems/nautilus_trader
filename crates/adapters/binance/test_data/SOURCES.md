# Binance fixture sources

This file maps Binance parser surfaces to their primary docs sources.

Use the docs examples first. Fall back to live capture for SBE wire payloads and
for cases where a docs example is missing or stale.

## Spot HTTP

| Surface          | Parser functions                                                                                              | Primary source                                                                                                         |
| ---------------- | ------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------- |
| Market data REST | `decode_ping`, `decode_server_time`, `decode_depth`, `decode_trades`, `decode_klines`, `decode_exchange_info` | [Spot REST market data docs](https://developers.binance.com/docs/binance-spot-api-docs/rest-api/market-data-endpoints) |
| Account REST     | `decode_account`, `decode_account_trades`, `decode_orders`                                                    | [Spot REST account docs](https://developers.binance.com/docs/binance-spot-api-docs/rest-api/account-endpoints)         |
| Trading REST     | `decode_new_order_full`, `decode_cancel_order`, `decode_order`, `decode_cancel_open_orders`                   | [Spot REST trading docs](https://developers.binance.com/docs/binance-spot-api-docs/rest-api/trading-endpoints)         |

## Spot WebSocket

| Surface          | Parser functions                                                                                          | Primary source                                                                                                              |
| ---------------- | --------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------- |
| User data stream | `parse_spot_exec_report_to_order_status`, `parse_spot_exec_report_to_fill`, `parse_spot_account_position` | [Spot user data stream docs](https://developers.binance.com/docs/binance-spot-api-docs/user-data-stream)                    |
| WS API trading   | Spot WebSocket API request and response parsing around trading flows.                                     | [Spot WebSocket API trading docs](https://developers.binance.com/docs/binance-spot-api-docs/websocket-api/trading-requests) |

## Spot SBE

| Surface                               | Parser functions                                                                                          | Primary source                                                                                         |
| ------------------------------------- | --------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------ |
| HTTP SBE responses                    | Spot `decode_*` functions in `src/spot/http/parse.rs`.                                                    | Spot REST docs above for semantic examples, then live SBE capture for raw payloads.                    |
| Market data stream SBE                | `decode_market_data`, `parse_trades_event`, `parse_bbo_event`, `parse_depth_snapshot`, `parse_depth_diff` | [Spot SBE market data docs](https://developers.binance.com/docs/binance-spot-api-docs/sbe-market-data) |
| SBE schema and payload interpretation | Shared SBE decoding and fixture derivation work.                                                          | [Spot SBE FAQ](https://developers.binance.com/docs/binance-spot-api-docs/faqs/sbe_faq)                 |

## Futures

| Surface             | Parser functions                                                                                                                                                                                                   | Primary source                                                                                         |
| ------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------ |
| Futures HTTP        | HTTP models under `src/futures/http` and response fixtures under `test_data/futures/http_json`.                                                                                                                    | Official Binance Futures REST docs for each endpoint we cover.                                         |
| Market data streams | `parse_agg_trade`, `parse_trade`, `parse_book_ticker`, `parse_depth_update`, `parse_mark_price`, `parse_kline`, `extract_symbol`, `extract_event_type`                                                             | USD-M Futures market stream docs for aggregate trade, book ticker, diff depth, mark price, and klines. |
| User data streams   | `parse_futures_order_update_to_order_status`, `parse_futures_order_update_to_fill`, `parse_futures_algo_update_to_order_status`, `parse_futures_account_update`, `decode_order_client_id`, `decode_algo_client_id` | USD-M Futures user-data docs for balance and position updates, order updates, and algo order updates.  |

## Portfolio Margin

| Surface               | Parser functions                                     | Primary source                                                                                                                                 |
| --------------------- | ---------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------- |
| PAPI account REST     | Account models under `src/papi/http/models.rs`.      | [PAPI account docs](https://developers.binance.com/en/docs/catalog/advanced-trading-derivatives-trading-portfolio-margin/api/rest-api/account) |
| PAPI trade REST       | Trade models under `src/papi/http/models.rs`.        | [PAPI trade docs](https://developers.binance.com/en/docs/catalog/advanced-trading-derivatives-trading-portfolio-margin/api/rest-api/trade)     |
| PAPI user data stream | Event models under `src/papi/websocket/messages.rs`. | [PAPI user data streams](https://developers.binance.com/en/docs/products/derivatives-trading-portfolio-margin/user-data-streams)               |

## Notes

- The `papi/http_json/*.json` fixtures are synthetic, independently authored from the official PAPI
  response schemas and examples. They cover exact decimal values, missing/empty/zero fields, and
  both balance response shapes; they are not documentation or live captures.

- The official `binance-sdk-derivatives-trading-portfolio-margin` 17.1.0 wheel confirms both balance
  response shapes. It confirms decimal field types for balance and account information, as well as
  USD-M V1, USD-M V2, and COIN-M account details.
  `papi/http_json/account_decimal_edge_cases.json` covers sparse USD-M V2 asset and position rows.
  It tests rejection of JSON numbers and inexact decimal strings across the account routes.

- The PAPI position-risk fixtures follow the account response schemas, cross-checked against the
  official `binance-sdk-derivatives-trading-portfolio-margin` 17.1.0 wheel.
  - `papi/http_json/um_position_risk_response.json` covers the one-way response from Query UM Position Information.
  - `papi/http_json/cm_position_risk_response.json` covers the hedge response from Query CM Position Information.

- The `papi/http_json/*_account_trades_response.json` fixtures follow the UM Account Trade List,
  CM Account Trade List, and Margin Account Trade List sections of the PAPI trade docs.
  The fields match the official `binance-sdk-derivatives-trading-portfolio-margin` 17.1.0 wheel.
  The `papi/http_json/account_trade_edge_cases.json` fixture covers empty lists and malformed responses.

- The `papi/http_json/*_order_response.json` fixtures follow the published Binance order examples.
  They use distinct identifiers, prices, quantities, and timestamps to detect precision loss and
  field swaps. The fields match the official `binance-sdk-derivatives-trading-portfolio-margin`
  17.1.0 wheel for [Query UM Order][papi-query-um-order], [Query CM Order][papi-query-cm-order],
  and [Query Margin Account Order][papi-query-margin-account-order].

- The `papi/http_json/order_query_edge_cases.json` fixture covers missing metadata, JSON `null`
  and string `"null"` prevention fields, unavailable historical quote quantity, and malformed responses.

- The `papi/http_json/*algo_order*_response.json` fixtures follow the UM and CM algo order query
  examples for individual orders, open lists, and history. The official
  `binance-sdk-derivatives-trading-portfolio-margin` 17.1.0 wheel confirms their field types and
  response shapes. [PAPI trade docs](https://developers.binance.com/en/docs/catalog/advanced-trading-derivatives-trading-portfolio-margin/api/rest-api/trade)

- The `papi/http_json/algo_order_query_edge_cases.json` fixture covers empty lists and malformed
  responses.

- The `papi/http_json/*_force_orders_response.json` fixtures follow the published [USD-M][papi-force-um],
  [COIN-M][papi-force-cm], and [Cross-Margin][papi-force-margin] forced order examples. The official
  `binance-sdk-derivatives-trading-portfolio-margin` 17.1.0 wheel confirms the row fields.

- The `papi/http_json/force_order_edge_cases.json` fixture covers empty results, omitted and null
  Cross-Margin identities, and malformed responses. Synthetic empty and whitespace-only `symbol`
  values check that decoding preserves reported strings.

- The `papi/user_data_json/events.json` fixtures are independently authored synthetic examples
  of the 12 Portfolio Margin private event families. They cover partial updates and both
  open-order loss formats described in the [PAPI change log](https://developers.binance.com/en/docs/products/derivatives-trading-portfolio-margin/change-log).

- As of March 12, 2026, Binance spot REST, user-data stream, and WS API docs
  publish canonical JSON examples for the major parser surfaces.
- As of March 12, 2026, Binance SBE docs publish schema and transport guidance,
  but not a complete set of raw binary fixture payloads.
- As of March 12, 2026, the Spot user-data docs examples are wrapped in a
  `subscriptionId` and `event` envelope. The WebSocket handler in this crate
  now accepts both wrapped docs payloads and legacy top-level event payloads.
- The low-level Spot user-data message structs still deserialize the inner
  event object directly, so wrapped docs fixtures should use the shared
  `load_event_fixture` loader in tests.
- For SBE coverage, the docs define the expected fields. Live capture supplies
  the canonical wire bytes.
- The fixture `spot/market_data_json/trade_stream.json` adapts the
  [Spot trade stream example](https://developers.binance.com/docs/binance-spot-api-docs/web-socket-streams#trade-streams)
  to a combined-stream frame with BTCUSDT values and distinct event and trade timestamps.
- As of November 10, 2026, Binance does not list a USD-M individual trade
  stream on the market-stream docs pages. The fixtures
  `futures/market_data_json/trade_stream.json` and
  `futures/market_data_json/trade_stream_na.json` are the `data` objects of
  live `btcusdt@trade` messages captured from the combined stream at
  `wss://fstream.binance.com/public/stream` on that date. The first is an
  order book trade (`X="MARKET"`). The second is an `X="NA"` message with zero
  price and quantity, which the stream interleaves with trades.
- The fixtures `futures/market_data_json/kline_stream_closed.json`,
  `futures/user_data_json/order_update_trade.json`, and
  `futures/user_data_json/algo_update_new.json` are narrow derived variants of
  a published docs example so we can test alternate parser branches that the
  docs do not show directly.
- The fixture `futures/http_json/position_risk_hedge.json` is a narrow derived
  position-risk response used to cover simultaneous long and short hedge-mode
  rows for one symbol.
- The fixtures `futures/http_json/order_partially_filled.json` and
  `futures/http_json/order_partial_fills.json` are synthetic variants of
  `futures/http_json/order_response.json` and `futures/http_json/user_trade.json`
  with matching order IDs and fills between creation and update times.
- The fixture `futures/http_json/algo_order_response.json` uses distinct creation
  and update times to test acceptance timestamps.
- The funding rate history fixtures are public Testnet responses captured on 2026-12-27 UTC
  with `limit=5`. Each date bound is at 00:00 UTC.
  - `futures/http_json/funding_rate_usdm.json` uses `GET /fapi/v1/fundingRate` for `BTCUSDT`
    from 2026-12-20 to 2026-12-27.
  - `futures/http_json/funding_rate_coinm.json` uses `GET /dapi/v1/fundingRate` for `BTCUSD_PERP`
    from 2026-06-16 to 2026-06-20.
- The fixtures `spot/user_data_sbe/list_status_executing.sbe` and
  `spot/user_data_sbe/list_status_rejected.sbe` contain synthetic template-606 payloads
  with distinct child identities and microsecond timestamps, encoded from the
  [Spot SBE schema 3:5](https://github.com/binance/binance-spot-api-docs/blob/master/sbe/schemas/spot_3_5.xml).
  They cover an executing OCO list and a rejected list with a venue reason; they are not mainnet captures.

[papi-query-um-order]: https://developers.binance.com/en/docs/catalog/advanced-trading-derivatives-trading-portfolio-margin/api/rest-api/trade#query-um-order
[papi-query-cm-order]: https://developers.binance.com/en/docs/catalog/advanced-trading-derivatives-trading-portfolio-margin/api/rest-api/trade#query-cm-order
[papi-query-margin-account-order]: https://developers.binance.com/en/docs/catalog/advanced-trading-derivatives-trading-portfolio-margin/api/rest-api/trade#query-margin-account-order
[papi-force-um]: https://developers.binance.com/en/docs/catalog/advanced-trading-derivatives-trading-portfolio-margin/api/rest-api/trade#query-users-um-force-orders
[papi-force-cm]: https://developers.binance.com/en/docs/catalog/advanced-trading-derivatives-trading-portfolio-margin/api/rest-api/trade#query-users-cm-force-orders
[papi-force-margin]: https://developers.binance.com/en/docs/catalog/advanced-trading-derivatives-trading-portfolio-margin/api/rest-api/trade#query-users-margin-force-orders
