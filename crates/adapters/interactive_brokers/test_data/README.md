# Interactive Brokers Test Fixtures

`order_report_responses.json` contains synthetic frames constructed from the pinned `ibapi 5.0.0`
[protobuf definitions](https://docs.rs/crate/ibapi/5.0.0/source/src/proto/protobuf.rs) and
[message IDs](https://docs.rs/crate/ibapi/5.0.0/source/src/messages.rs). These frames are not captured
TWS or Gateway responses. The dependency keeps its protobuf types and stub client private, so the
test sends these frames through its public TCP client.

Each response includes its length prefix and protobuf message ID, which includes the protocol's
offset of 200:

| Request          | Outgoing ID | Incoming IDs  |
| ---------------- | ----------- | ------------- |
| Start API        | 271         | 209, 215      |
| All open orders  | 216         | 205, 205, 253 |
| Completed orders | 299         | 301, 302      |

The entry `PERM-10` is a filled buy market order completed at `20260924 12:02:04 UTC`. The open
exits `PERM-11` and `PERM-12` are a sell stop and sell limit. Both reference parent order 1 and
client 7, and share the `EXIT-1` OCA group with reduce-with-block behavior. The account `DU123`
is synthetic. The terminal-response negative case changes the first exit's status from
`Submitted` to `Cancelled` without changing the frame length.

This fixture proves collection, filtering, and linking against the pinned client. It does not
establish conformance with real venue payloads. Captured venue responses are still required to
meet the adapter guide's valid-fixture sourcing requirement and to validate the full wire format.

`historical_bar_responses.json` contains synthetic `HistoricalData` and `HistoricalDataEnd` frames built
from the same pinned protobuf definitions. The replay covers two one-second bar requests from 12:00 to 12:40 UTC.
Both pages contain the bar opening at 12:15. IB can return earlier trading seconds to cover
a duration across a gap. Each page ends with its own `HistoricalDataEnd`.

`option_chain_responses.json` uses synthetic frames from the pinned protobuf definitions to load an AAPL put
expiring on January 15, 2027. `futures_option_chain_responses.json` qualifies a continuous ES future, returns the
dated ESH27 contract for the two futures queries, and returns its January futures option. The regression tests
vary the response sequence to cover missing contracts and interrupted downloads.

`chain_and_bar_requests.json` contains the expected outbound protobuf bodies, excluding the message
ID and length prefix. The replay server checks each body before returning the corresponding response.
The two AAPL bar pages request 1,200 seconds of one-second trades ending at 12:40 and 12:20 UTC.
The AAPL option lookup requests stock chain metadata without a futures exchange, then all strikes
and both rights for the January 15, 2027 expiry on SMART. The ES lookup qualifies continuous conId
500, scans for dated futures on CME twice, and requests option metadata on CME for dated conId 501.
Its final lookup requests all strikes and both rights for the same expiry on CME. These expected
request bodies were encoded from those selectors using the published protobuf field definitions.

`eurex_option_refresh_responses.json` contains synthetic definitions for two EUREX calls with the same local
symbol. The cached contract has conId 9001 and a tick of 1. Its refresh requests conId 9001 in EUR, with
underlying symbol ESTX50 and trading class OESX. The response gives it a tick of 0.5. The row with conId 9002
has a tick of 0.25 so the test can detect a refresh from the wrong contract.

The dated ES cases qualify conId 501 with and without a security type before requesting the
ES futures for CME, USD and trading class ES. The cached AAPL case requests conId 265598 as an
option with put right, even when the provider already holds a stock with that ID.

`smart_stock_lookup_responses.json` contains synthetic details for two SMART-routed stock listings
with the same symbol but different contract IDs, exchanges, currencies, and ticks. The test selects
response frames to cover one listing, repeated details for the same listing, multiple listings,
and a decode error before the end marker. The expected request omits the primary exchange.
