# OKX Test Fixtures

`http_get_account_configuration.json` follows the response example in the
[official account-configuration documentation](https://www.okx.com/docs-v5/en/#trading-account-rest-api-get-account-configuration),
retrieved on 2026-09-08. The account IDs are synthetic. The HTTP tests vary the
five configuration fields to exercise documented values and malformed inputs.

`http_get_trade_fee_grouped_response.json` is the complete response example from
the [official fee-rates documentation](https://my.okx.com/docs-v5/en/#trading-account-rest-api-get-fee-rates),
retrieved on 2026-10-04. It includes legacy scalar rates and a `feeGroup` entry
with both `rpiMaker` and `elpMaker`.

`http_get_instruments_spot_group_id.json` is the complete response example from
the [official public-instruments documentation](https://my.okx.com/docs-v5/en/#public-data-rest-api-get-instruments),
retrieved on 2026-10-04. It includes the SPOT instrument's `groupId` alongside
`instCategory` and the deprecated `category` field.

These two documented examples are unchanged apart from whitespace. Tests also
derive synthetic compatibility cases from them: omitted scalar rates, distinct
RPI/ELP rates, unavailable and zero rates, and missing, empty, or alternate group
IDs. Those variants are not venue captures.

`http_error_invalid_access_key.json` is the HTTP 401 body OKX returned on
2026-09-29 for `GET /api/v5/account/balance` with an invalid API key. OKX omits
`data` from this response.

`http_error_not_found.json` is the HTTP 404 body OKX returned on 2026-09-29 for
an unknown `/api/v5` path. Its `code` is a number, unlike the string codes in
OKX API error responses.

`http_get_instruments_events.json` comes from OKX Global mainnet's public
`GET /api/v5/public/instruments?instType=EVENTS&seriesId=BTC-UPDOWN-5MIN` on 2026-12-26.
The fixture narrows the response's `data` array to the live row for `BTC-UPDOWN-5MIN-261226-2235-2240`.

`ws_instruments_events.json` is the complete public `instruments` frame from
OKX Global mainnet for the 2026-12-26 14:40 UTC settlement. The frame includes
the same BTC instrument and omits `seriesId` on all three rows. The tests
vary these captures to check field precedence, identity conflicts, and stale updates.

`event_contract_lifecycle.json` contains a `live` REST instrument row followed by
`settling` and `expired` WebSocket `instruments` rows for
`BTC-UPDOWN-5MIN-261227-1705-1710`, captured from OKX Global mainnet on 2026-12-27.
Both WebSocket rows omit `seriesId`.

`option_summary_responses.json` contains three responses from OKX Global mainnet's public
`GET /api/v5/public/opt-summary` with `instFamily=BTC-USD` on 2026-12-28.

- `valid` retains two options with different forward prices from the request without an expiry filter.
- `empty` contains no rows for the expired series (`expTime=241217`).
- `error` contains error 51000 for `expTime=invalid`.

The tests vary the instrument type, ID, and forward price in `valid`.
