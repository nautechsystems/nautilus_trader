# Deribit Fixture Provenance

## Extra JSON-RPC fields

Public and private trade, combo-leg, and order-response fixtures include synthetic extra fields.
Parser tests verify that the adapter uses the standard order and trade IDs, timestamps in
milliseconds, and exact financial values. An empty `label` maps to an absent Nautilus client order ID.

## Account currencies

Instrument definitions supply the currency codes, and account summaries supply balances and margins by
currency. The available-currency list from [`private/get_currencies`](https://docs.deribit.com/api-reference/account-management/private-get_currencies.md)
is outside both load paths.
