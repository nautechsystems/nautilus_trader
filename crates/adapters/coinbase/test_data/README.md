# Coinbase Test Data

## GTD order captures

These files hold payloads that the Coinbase Advanced Trade production API sent on 2026-12-28 for two
open `GTD` orders on `BTC-USDC`:

| File                             | Source                                                    | Order      |
| -------------------------------- | --------------------------------------------------------- | ---------- |
| `http_order_gtd_limit.json`      | REST `GET /api/v3/brokerage/orders/historical/{order_id}` | Limit      |
| `http_order_gtd_stop_limit.json` | REST `GET /api/v3/brokerage/orders/historical/{order_id}` | Stop-limit |
| `ws_user_gtd_limit.json`         | WebSocket `user` channel                                  | Limit      |
| `ws_user_gtd_stop_limit.json`    | WebSocket `user` channel                                  | Stop-limit |

These fields hold replacement values:

- `order_id` and `client_order_id`
- `user_id` (REST only) and `retail_portfolio_id`
- `total_value_after_fees` and, in the REST files, `outstanding_hold_amount`

All other fields hold the values that Coinbase sent, including the different `end_time` values in the two
`user` channel files.

## Canceled and expired order captures

These files hold payloads that the Coinbase Advanced Trade production API sent on 2026-12-28 for two
closed limit orders on `BTC-USDC`:

| File                       | Source                                                    | Order                |
| -------------------------- | --------------------------------------------------------- | -------------------- |
| `http_order_canceled.json` | REST `GET /api/v3/brokerage/orders/historical/{order_id}` | `GTC`, user canceled |
| `http_order_expired.json`  | REST `GET /api/v3/brokerage/orders/historical/{order_id}` | `GTD`, expired       |
| `ws_user_canceled.json`    | WebSocket `user` channel                                  | `GTC`, user canceled |
| `ws_user_expired.json`     | WebSocket `user` channel                                  | `GTD`, expired       |

The IDs in `order_id`, `client_order_id`, `user_id` (REST only), and `retail_portfolio_id` are replacement
values. All other fields hold the values that Coinbase sent, and the channel files keep its key spelling,
`reject_Reason`.

## Successful Create Order capture

`http_create_order_success.json` holds the response that the Coinbase Advanced Trade production API sent
on 2026-12-29 to `POST /api/v3/brokerage/orders` for a `BTC-USDC` limit buy. The response has no
top-level `order_id`. The fixture replaces `success_response.order_id` and `success_response.client_order_id`
and sets `base_size`, `limit_price`, and `post_only` to match the test order.

## Rejected Create Order captures

These files hold the `POST /api/v3/brokerage/orders` responses that the Coinbase Advanced Trade production
API sent on 2026-12-28 for two rejected limit orders on `BTC-USDC`:

| File                                     | Order                                 |
| ---------------------------------------- | ------------------------------------- |
| `http_create_order_fok_unfilled.json`    | `FOK`, not post-only, unfilled        |
| `http_create_order_post_only_cross.json` | `GTC`, post-only, crossing the market |

All fields hold the values that Coinbase sent. Both responses contain the same `error_response`.

## Cancel Orders captures

On 2026-12-29, the Coinbase Advanced Trade production API returned these responses to
`POST /api/v3/brokerage/orders/batch_cancel` for the same `BTC-USDC` limit order.
Both files replace only `order_id`.

- `http_cancel_order.json` reports `success: true` with `failure_reason: UNKNOWN_CANCEL_FAILURE_REASON`.
- `http_cancel_order_rejected.json` records the refusal after the order was canceled.

## Sandbox history captures

These files hold the complete responses that the Coinbase static sandbox
(`https://api-sandbox.coinbase.com/api/v3/brokerage`) returned on 2026-12-30:

- `http_orders_sandbox.json` records `GET /orders/historical/batch`. One order has `order_type`
  `TAKE_PROFIT_STOP_LOSS`, a name known only from this capture. The List Orders reference does not
  list it.
- `http_fills_sandbox.json` records `GET /orders/historical/fills`. Two fills have
  `liquidity_indicator` `UNKNOWN_LIQUIDITY_INDICATOR`.
