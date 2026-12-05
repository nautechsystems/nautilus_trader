# Bybit Test Fixtures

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
