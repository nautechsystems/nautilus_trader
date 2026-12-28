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
