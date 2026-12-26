# Aperiodic Aggregate Data Contract

## Aggregate wire checks

On 2026-11-28, the authorized catalog returned all 21 datasets in [REST OpenAPI] and [AsyncAPI].
Atlas symbol discovery returned the checked Binance USD-M, OKX, Hyperliquid, and HIP-3 markets.
One daily listing per dataset and venue, on each REST clock, returned consistent Parquet column
names and types. All 126 descriptions reported `Datetime(us)` for `time`. The additional OHLCV
checks covered Binance and OKX TSLA, inverse OKX BTC-USD, and Hyperliquid XYZ dex TSLA.

- Both REST clocks returned rows for the tested 1m and 15m series. The key received HTTP 403 for
  15s and 30s OHLCV on each venue and clock. The matching live subscriptions returned
  `not_entitled`. A live subscription check for every published dataset and interval granted
  143 channels per venue and rejected the 30 sub-minute combinations on each venue. The 36
  additional OHLCV listings for 5m through 1d returned microsecond rows across both clocks and
  all three venues.
- On 2026-12-02, an entitled key returned Binance BTCUSDT OHLCV and flow on 15s and 30s
  intervals. The typed adapter loaded arrival-clock Parquet history and received live rows
  for all four combinations.
- On 2026-12-22, 1h listings for July through September 2026 returned no arrival-clock files for
  `l2_imbalance` or `l2_liquidity` on any venue. BTC files for both datasets start on 2026-10-21.
  Exchange-clock files cover the period. Some of the July 1h exchange-clock files start with the bar
  that opens at 2026-06-30T23:00Z, including Hyperliquid BTC `l2_imbalance` and OKX BTC-USDT
  `funding`. The loader rejects these files. It also rejects the July exchange-clock files for both L2
  datasets on Hyperliquid BTC, ETH, and SOL at 1h, 4h, and 1d.
- Live row identities use exchange IDs 11, 21, and 31 for Binance, OKX, and Hyperliquid. Observed
  rows use the arrival clock and microsecond bar opens. The two 15m index channels emitted
  live rows on all three venues. Control timestamps use milliseconds.
- Open interest includes `open_interest_notional` in Parquet and on the observed live feed.
  The live feed also sends `open_interest_contracts`. AsyncAPI omits both fields.
- Impact stores `large_trade_reversal` in history and leaves it out of live rows. The catalog
  marks it historical-only. The archive has no availability timestamp for the five-trade look-ahead.
- In paired exchange-clock OHLCV samples, OKX BTC-USDT volume matches native contract count.
  OKX reports `ctVal=0.01 BTC` and `ctMult=1`. Inverse BTC-USD volume matches contract count,
  but the provider quote notional differs from the venue candle. That series uses its provider
  identity and preserves the provider values.
- Binance BTCUSDT and TSLAUSDT, OKX TSLA-USDT, and Hyperliquid BTC and XYZ dex TSLA are checked
  against public native metadata and a paired OHLCV row. The Hyperliquid pairs use USDC collateral.
  Atlas keeps the dex qualifier in the market ID, such as `perpetual-XYZ:TSLA-USDC:USDC`.

See the [integration guide](../../../../docs/integrations/aperiodic.md) for the dataset and interval matrix.

The 1-minute OHLCV and flow series for Binance USD-M BTCUSDT use Aperiodic's arrival clock
(`timestamp=true`) for history and live delivery. The exchange clock (`timestamp=exchange`)
groups trades by their Binance timestamps and serves as the reference series for the Binance
kline comparison. [REST history]

## Instrument identity

Aperiodic lists `perpetual-BTC-USDT:USDT` under `binance-futures` as a crypto asset. The Atlas
USD-M record gives it the native ID `btcusdt` and a contract size of one. Match the record to
Binance's `BTCUSDT` and verify the product and currencies before using `BTCUSDT-PERP.BINANCE`.
[Aperiodic discovery] · [Atlas USD-M definitions] · [Binance symbol formatter]

| Property                  | Binance USD-M `exchangeInfo` evidence                   |
| ------------------------- | ------------------------------------------------------- |
| Contract type             | `contractType=PERPETUAL`, `underlyingType=COIN`.        |
| Base / quote / settlement | `baseAsset=BTC`, `quoteAsset=USDT`, `marginAsset=USDT`. |
| Price increment           | `PRICE_FILTER.tickSize` = `0.10` USDT per BTC.          |
| Size increment            | `LOT_SIZE.stepSize` = `0.001` BTC.                      |

The checked mapping covers the unit-size BTCUSDT contract. A contract with an unverified
multiplier needs its own mapping and volume evidence. [Binance exchange information]

## REST listing

The default listing contains `files` and `expires_at`, the expiry time for the signed URLs.
Each file has `year`, `month`, and `url`. Daily partitions add `day`. On 2026-12-22, listings used
monthly files before 2026-12-01 and daily files from that date. Earlier captures include daily files
from 2026-08-01 onward.
Request the listing with the API key and download each object using its signed URL alone.
[REST history]

## Clocks and intervals

| Field                                                                            | UTC epoch unit | Meaning                                                                     |
| -------------------------------------------------------------------------------- | -------------- | --------------------------------------------------------------------------- |
| Parquet row `time`                                                               | Microseconds   | Inclusive interval open.                                                    |
| WebSocket row `time`                                                             | Microseconds   | Inclusive interval open with `timestamp_type="true"` in the checked series. |
| Subscribe `since`, replay frame `time`, and `replayed.from`, `to`, and `missing` | Milliseconds   | Interval open times.                                                        |
| Heartbeat `time`                                                                 | Milliseconds   | Server heartbeat time.                                                      |

The dataset field pages describe the row unit as milliseconds. The inspected Parquet footers
and the 2026-11-25 WebSocket discovery probe give microseconds. The WebSocket guide and AsyncAPI
specify milliseconds for replay metadata. [Candlesticks] · [Flow metrics] · [WebSocket guide] · [AsyncAPI]

A 1m interval covers `[open, open + 60 seconds)`. Set `ts_event` to its exclusive close.
Live `ts_init` is client receipt time and historical `ts_init` is the interval close.
Measure steady-state receipt delay as receipt time minus interval close. Sample data frames
without the `snapshot` or `replay` flag. For a subscription with `since`, start sampling after the
channel's `replayed` frame so replay buffering stays out of the measurement. [WebSocket guide]

## Fields and numeric conversion

[Parquet schema](parquet_schema.json) lists columns and types in file order. The 2026-08-01
files permit nulls in every column. The 2026-11-24 files keep those names and types and mark
`time` required. Neither OHLCV file contains nulls. Each flow file contains one null
`flow_toxicity_score`. Keep null metrics distinct from reported zeros.

The captured BTCUSDT WebSocket channels use `binance-futures` in the channel name and numeric
`exchange: 11` in the row. The row also carries the Atlas symbol, `1m` interval,
`timestamp_type`, and a UTC `day` string in `YYYY-MM-DD` format. Parquet rows inherit
their identity from the listing request. Both transports need a valid row time. [Aperiodic CLI stream example]

| Field or family                                     | Unit                 | Parquet type |
| --------------------------------------------------- | -------------------- | ------------ |
| OHLCV `open`, `high`, `low`, `close`                | USDT per BTC         | Float64      |
| OHLCV `volume`                                      | BTC                  | Float32      |
| OHLCV `volume_notional`                             | USDT                 | Float32      |
| Flow taker buy/sell volumes, including size buckets | USDT                 | Float32      |
| Flow `volume_delta`                                 | BTC, buy minus sell  | Float32      |
| Flow `volume_delta_notional`                        | USDT, buy minus sell | Float32      |
| Flow trade counts, including size buckets           | Trades               | Int32        |
| Flow ratios, fractions, entropy, and toxicity score | Dimensionless        | Float32      |

The `_percentage` fields in the inspected flow file use fractions. Flow buckets classify each
trade by quote notional in USDT. Small is below 100, medium is `[100, 1000)`, and large is 1000
or above. [Flow metrics]

- Read required JSON prices, quantities, and notionals as decimals directly from their number
  tokens. Reject non-numeric, non-finite, or unrepresentable inputs. Keep an explicit null for
  a nullable field. The decimal representation allows a 96-bit mantissa and scale up to 28.
- Convert Parquet Float64 prices to the shortest decimal that round-trips to the stored value.
  The inspected BTCUSDT OHLC prices lie on the Binance tick grid.
- Convert Parquet Float32 quantities and notionals with `Decimal::from_f32_retain`.
  Reject conversions that fail to round-trip to the stored Float32. Several quantities on the
  native size grid can round to one Float32 value. The Float32 encoding of the `0.001` BTC
  size increment needs 33 decimal places for an exact expansion, so history stores a rounded
  decimal that round-trips to that value.
- Preserve both `volume` and `volume_notional` in `AperiodicOhlcv`.

## Capability matrix

The 2026-11-25 comparison pairs closed rows by exchange, Atlas symbol, interval, arrival clock,
and interval open. On 2026-11-28, replay returned rows while both same-day REST listings were empty.

| Capability                         | Evidence or check for BTCUSDT 1m                                                                                                       | Status                                  |
| ---------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------- |
| Discovery and native identity      | Aperiodic discovery probe, pinned Atlas mapping, and public Binance metadata on 2026-11-25.                                            | Confirmed for the checked contract.     |
| Listing and signed-object download | Authenticated OHLCV and flow listings and keyless object downloads on 2026-11-25.                                                      | Confirmed for both datasets.            |
| Daily Parquet schema               | Both arrival-clock files contain 1440 UTC minute opens on 2026-08-01 and 2026-11-24.                                                   | Confirmed for the inspected dates.      |
| Stream entitlement and replay      | On 2026-11-28, each channel replayed five rows on the wire. A separate typed probe replayed four per channel, then streamed live rows. | Confirmed for both channels.            |
| Best-effort snapshots              | A local peer sends a snapshot during replay. The 2026-11-28 snapshot subscription reached live delivery.                               | Local proof. Provider sent no snapshot. |
| Reconnect gap recovery             | An interrupted local peer leaves a replay hole that the adapter fills from a matching Parquet row.                                     | Verified with local peers.              |
| Arrival-clock transport parity     | Five live rows per channel from 2026-11-25 [23:40, 23:45) UTC match the daily Parquet files at their 210 stored field values.          | Confirmed at stored precision.          |
| Live receipt delay                 | 2026-11-25 after replay completion. Six OHLCV rows arrived in [520, 978] ms and five flow rows in [1245, 2053] ms.                     | Measured for the captured rows.         |
| Exchange-clock OHLCV parity        | BTCUSDT, 2026-11-24 [00:00, 01:00) UTC. All 60 Binance klines aligned and matched OHLC and both volumes at stored precision.           | Confirmed for the checked hour.         |
| Native `Bar` projection            | Prove the price and quantity conversions independently for each row.                                                                   | Out of scope.                           |

For the exchange-clock comparison, align interval opens in milliseconds. Add one millisecond to
Binance's inclusive close to get the exclusive close. Record missing minutes and compare each
matched row at the provider's stored precision. [Binance USD-M klines]

| Aperiodic field                | Binance kline field    | Comparison                                                |
| ------------------------------ | ---------------------- | --------------------------------------------------------- |
| `open`, `high`, `low`, `close` | Open, high, low, close | Compare as stored Float64 prices.                         |
| `volume`                       | Base volume            | Compare in BTC after encoding Binance volume as Float32.  |
| `volume_notional`              | Quote volume           | Compare in USDT after encoding Binance volume as Float32. |

## Fixture provenance

| Fixture                                                  | Source and substitutions                                                                              |
| -------------------------------------------------------- | ----------------------------------------------------------------------------------------------------- |
| [REST listing](rest_listing.json)                        | Mixed monthly and daily listing shape from the REST guide. Synthetic URLs use a reserved hostname.    |
| [Parquet schema](parquet_schema.json)                    | OHLCV and flow footers. The public exchange-clock preview supplies the other 19 dataset schemas.      |
| [Stream frames](stream.json)                             | AsyncAPI envelopes and observed row fields. Market values, timestamps, and request IDs are synthetic. |
| [Slippage replay](slippage_replay.json)                  | Synthetic replay rows with exact and unrepresentable `slippage_mean` values.                          |
| [Catalog](catalog.json)                                  | Documented metadata envelope restricted to Impact, with abbreviated descriptions.                     |
| [Symbols](symbols.json)                                  | Documented metadata envelope with the Hyperliquid BTC and HIP-3 Tesla symbols and asset classes.      |
| [Binance exchange info](binance_usdm_exchange_info.json) | Reduced Binance exchange-info schema with synthetic bounds and an unrelated symbol stub.              |

The public preview descriptions use Binance NVDAUSDT at 1h on the exchange clock for 2026-07-01.
The schema fixture normalizes Polars types such as `Datetime(us)` to `timestamp[us]` and keeps
only column names and types. The catalog and symbols fixtures follow the [Metadata API].

The [Rust contract tests](../src/tests.rs) exercise the synthetic fixtures and decimal
boundary cases. Provider captures stay outside the repository fixtures. [Aperiodic data licensing]

[Aperiodic discovery]: https://aperiodic.io/api-docs/metadata?ref=nautilus#GET--metadata-symbols
[Atlas USD-M definitions]: https://github.com/aperiodic-io/atlas/blob/5cdc7c2ba5b89adce55c84292223f9cf2ac7b0de/atlas/data/binance-futures.json
[Binance symbol formatter]: ../../binance/src/common/symbol.rs
[Binance exchange information]: https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/rest-api/market-data#exchange-information
[Binance USD-M klines]: https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/rest-api/market-data#klinecandlestick-data
[REST history]: https://aperiodic.io/api-docs/rest?ref=nautilus
[REST OpenAPI]: https://aperiodic.io/api.data.specification.json
[Candlesticks]: https://aperiodic.io/api-docs/ohlcv?ref=nautilus
[Flow metrics]: https://aperiodic.io/api-docs/flow?ref=nautilus
[WebSocket guide]: https://aperiodic.io/api-docs/live?ref=nautilus
[Aperiodic CLI stream example]: https://github.com/aperiodic-io/cli#live-stream
[AsyncAPI]: https://aperiodic.io/api.data.asyncapi.json
[Aperiodic data licensing]: https://aperiodic.io/licensing?ref=nautilus
[Metadata API]: https://aperiodic.io/api-docs/metadata?ref=nautilus
