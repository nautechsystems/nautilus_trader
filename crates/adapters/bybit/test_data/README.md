# Bybit Test Fixtures

## Recent public trades

The [recent linear trades fixture](http_get_trades_recent_linear_ordering.json) preserves four rows
from a public Bybit Testnet `GET /v5/market/recent-trade?category=linear&symbol=BTCUSDT&limit=50`
response captured on 2026-12-27. The first two rows share a trade timestamp.

## API key compliance permissions

The [query response](http_get_user_query_api.json) and
[master update response](http_post_user_update_master_api.json) follow Bybit's
[API key information](https://bybit-exchange.github.io/docs/v5/user/apikey-info) and
[master update](https://bybit-exchange.github.io/docs/v5/user/modify-master-apikey) examples.
The query fixture changes `readOnly` from `1` to `0` to match the documented grant requirements.
The [permission denial response](http_post_user_update_master_api_permission_denied.json)
is synthetic and uses Bybit's generic [permission error `10005`](https://bybit-exchange.github.io/docs/v5/error#uta).

## Subaccount Bybit Pay Orders permissions

- The [granted key list fixture](http_get_user_sub_apikeys_bybit_pay.json) pairs `readOnly: true`
  with `FiatBitPay: ["FaitPayOrder"]` from the [Bybit key list response example](https://bybit-exchange.github.io/docs/v5/user/list-sub-apikeys#response-example).
- The [revoked key update fixture](http_post_user_update_sub_api_bybit_pay.json) pairs `readOnly: 1`
  with `FiatBitPay: []` from the [Bybit key update response example](https://bybit-exchange.github.io/docs/v5/user/modify-sub-apikey#response-example).

The [key list](http_get_user_sub_apikeys.json) and [key update](http_post_user_update_sub_api.json)
fixtures without Bybit Pay Orders omit `FiatBitPay`.

## Canceled IV-priced option order

[`http_get_order_iv_canceled.json`](http_get_order_iv_canceled.json) contains a Bybit mainnet order
from `GET /v5/order/history?category=option`, captured on 2026-11-17. The fixture replaces `orderId`
and `orderLinkId` and preserves the remaining venue values, including empty `price` and `avgPrice`.

## Portfolio margin wallet balances

The [REST wallet response](http_get_wallet_balance_portfolio_margin.json) and the
[private wallet update](ws_account_wallet_portfolio_margin.json) come from Bybit Demo on 2026-12-02.
The account held ETHUSDT linear and BTC option positions with resting linear, option, and Spot
orders. The REST fixture is the response to `GET /v5/account/wallet-balance?accountType=UNIFIED`.
The WebSocket fixture is the last private `wallet` update after those orders and replaces the
account UID in `id`. Both fixtures preserve the remaining venue values, including empty per-coin
`totalOrderIM`, `totalPositionIM`, and `totalPositionMM` and zero `accountIMRate` and `accountMMRate`.

## Portfolio margin positions

The [linear REST response](http_get_positions_portfolio_margin_linear.json),
[option REST response](http_get_positions_portfolio_margin_option.json),
[linear WebSocket update](ws_account_position_portfolio_margin_linear.json), and
[option WebSocket update](ws_account_position_portfolio_margin_option.json) come from Bybit Demo
on 2026-12-05 with an open ETHUSDT linear position and an open ETH option position. The REST
fixtures come from `GET /v5/position/list` with a symbol filter and clear the pagination cursor.
The private `position` updates replace their envelope IDs. The REST rows and the option update
preserve empty `positionIM` and `positionMM` values. The linear update preserves `"0"` for both.

## Spot order without a trigger price

[`ws_account_order_spot.json`](ws_account_order_spot.json) is a private `order` update from Bybit
mainnet, captured on 2026-12-28 after an XRPUSDC limit order was accepted. The fixture replaces the
envelope `id`, `orderId`, and `orderLinkId` and preserves the remaining venue values, including
the `"0.0000"` in `triggerPrice`, `takeProfit`, and `stopLoss`.

## Spot conditional order with equal `triggerPrice` and `basePrice`

The [canceled DOTUSDT order](http_get_order_spot_equal_trigger.json) comes from a Bybit Testnet
single-order `GET /v5/order/realtime` response captured on 2026-12-31. The fixture replaces
`orderId`, `orderLinkId`, and `smpGroup` and clears the pagination cursor. The row has `triggerDirection: 0`,
an empty `lastPriceOnCreated`, equal `triggerPrice` and `basePrice` of `"0.51989"`, and zero fills.
The [DOTUSDT instrument](http_get_instruments_spot_dotusdt.json) comes from a public Testnet
`GET /v5/market/instruments-info` response on the same date.

## Unified account transaction log

[`http_get_transaction_log.json`](http_get_transaction_log.json) and
[`http_get_transaction_log_last_page.json`](http_get_transaction_log_last_page.json) are synthetic,
shaped as the documented response of `GET /v5/account/transaction-log`, and form two pages, newest
first. The first page holds a transfer in, a maker trade with a fee rebate and a funding settlement
received on a short, with a next-page cursor. The last page holds a funding settlement paid on the
short, a transfer out and the opening transfer in, with an empty cursor. Each entry's `change`
equals `cashFlow + funding - fee`, each settlement's `funding` equals
`-abs(size) * tradePrice * feeRate`, and each `cashBalance` is the older balance plus `change`.
Fields Bybit leaves empty for an entry type stay empty strings.
