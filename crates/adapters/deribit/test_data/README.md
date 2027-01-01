# Deribit Fixture Provenance

## Option tick sizes

Deribit Testnet returned these
[`public/get_instrument`](https://docs.deribit.com/api-reference/market-data/public-get_instrument.md)
responses on 2026-12-29 UTC (`usOut`). Each response includes one entry in `tick_size_steps`.

- **Inverse** [`BTC-29JAN27-48000-C`](http_get_instrument_option_inverse.json)
- **Linear** [`BTC_USDC-29JAN27-48000-C`](http_get_instrument_option_linear.json)

## Native spot instrument

`http_get_instrument_spot.json` captures the 2026-12-30 UTC Deribit Testnet response to
`public/get_instrument` for `BTC_USDT`. The response omits `is_cbe_routed` and `is_csr`, which
identifies the pair as not routed to Coinbase at capture time.

## Funding rate history

`http_get_funding_rate_history.json` captures the 2026-12-23 Deribit Testnet response to
`public/get_funding_rate_history`. It contains five `BTC-PERPETUAL` observations from 2026-12-16 UTC.
The one-hour and eight-hour rates differ in each row. The response includes both ordinary decimal
and scientific notation.

## Instrument state

`ws_instrument_state.json` contains the instrument names, states, and millisecond timestamps from
Deribit Testnet at the 2026-12-22 daily settlement. The fixture reconstructs three JSON-RPC notifications
for the [`instrument.state.future.BTC` channel](https://docs.deribit.com/subscriptions/market-data/instrumentstatekindcurrency).

## Extra JSON-RPC fields

Public and private trade, combo-leg, and order-response fixtures include synthetic extra fields.
Parser tests verify that the adapter uses the standard order and trade IDs, timestamps in
milliseconds, and exact financial values. An empty `label` maps to an absent Nautilus client order ID.

## Private trades

- `ws_user_trades_mixed.json` adapts `ws_user_trades_extra_fields.json` into a synthetic batch.
  The first trade omits `order_type` and `liquidity`, the second has a null fee, and the third
  has a maker rebate. The client skips the second trade and emits the other two fills in order,
  the first without a liquidity side.
- `ws_user_trades_replay.json` repeats the second trade as a single object with a numeric zero fee.
  The client emits the corrected fill once even when it receives the replay twice.
- `ws_user_trades_timestamps.json` adapts the [Deribit private trade example](https://docs.deribit.com/subscriptions/user/usertradeskindcurrencyinterval.md)
  to `BTC-PERPETUAL`. The two synthetic trades use the last millisecond that fits in unsigned
  64-bit nanoseconds and the next millisecond.

- `ws_user_trades_option_combo.json` contains one synthetic sell of 0.3 at a negative price in USDC. It follows
  the shape of a private combo trade that Deribit Testnet sent on 2026-12-30 UTC.
  `http_get_instrument_option_combo.json` captures the `public/get_instrument` response for its
  instrument, `ETH_USDC-IBUT-29JAN27-1000_1400_1700`, on the same day.

## Private orders and submit replies

Both fixtures are synthetic.

- `ws_user_orders_malformed.json` contains a `user.orders` notification with a numeric `label`, an empty
  `order_id`, a blank `label`, and then a valid order. The client skips the first three orders and accepts
  the valid one.
- `ws_order_buy_mixed_trades.json` contains a `private/buy` reply with a valid order and the three trades
  of `ws_user_trades_mixed.json`. The client skips the second trade, which has a null fee, and accepts the
  order with the other two fills.

## Account currencies

Instrument definitions supply the currency codes, and account summaries supply balances and margins by
currency. The available-currency list from [`private/get_currencies`](https://docs.deribit.com/api-reference/account-management/private-get_currencies.md)
is outside both load paths.
