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

## Account currencies

Instrument definitions supply the currency codes, and account summaries supply balances and margins by
currency. The available-currency list from [`private/get_currencies`](https://docs.deribit.com/api-reference/account-management/private-get_currencies.md)
is outside both load paths.
