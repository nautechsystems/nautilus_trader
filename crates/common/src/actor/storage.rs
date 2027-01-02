// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
//
//  Unless required by applicable law or agreed to in writing, software
//  distributed under the License is distributed on an "AS IS" BASIS,
//  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//  See the License for the specific language governing permissions and
//  limitations under the License.
// -------------------------------------------------------------------------------------------------

//! Known payload storage charged by owned callback routes.

use indexmap::IndexMap;
use nautilus_core::Params;
#[cfg(feature = "defi")]
use nautilus_model::defi::{
    Block, Pool, PoolLiquidityUpdate, PoolSwap, data::PoolFeeCollect, data::PoolFlash,
};
use nautilus_model::{
    data::{
        Bar, BookOrder, CustomData, DataType, FundingRateUpdate, IndexPriceUpdate,
        InstrumentStatus, MarkPriceUpdate, OrderBookDelta, OrderBookDeltas, OrderBookDepth,
        QuoteTick, TradeTick,
        close::InstrumentClose,
        option_chain::{OptionChainSlice, OptionGreeks, OptionStrikeData},
    },
    events::{OrderEventAny, PositionEvent},
    identifiers::{ClientOrderId, InstrumentId},
    instruments::{Instrument, InstrumentAny},
    orderbook::{OrderBook, level::BookLevel},
    types::Price,
};
use smallvec::{Array, SmallVec};
use ustr::Ustr;

use crate::{
    messages::{
        data::{DataResponse, DataResponseEnvelope, InstrumentResponse},
        system::{ComponentStateChanged, QueueStateChanged, SocketStateChanged},
    },
    signal::Signal,
    timer::TimeEvent,
};

/// A route payload that queued delivery copies.
pub trait Payload: Clone + 'static {
    /// Returns the heap bytes charged to a queued copy of this payload.
    fn heap_bytes(&self) -> usize {
        0
    }
}

impl Payload for Bar {}

impl Payload for FundingRateUpdate {}

impl Payload for IndexPriceUpdate {}

impl Payload for InstrumentClose {}

impl Payload for InstrumentStatus {}

impl Payload for MarkPriceUpdate {}

impl Payload for OptionGreeks {}

impl Payload for ComponentStateChanged {
    fn heap_bytes(&self) -> usize {
        self.config.iter().fold(
            self.config
                .capacity()
                .saturating_mul(size_of::<(usize, String, String)>()),
            |bytes, (key, value)| {
                bytes
                    .saturating_add(key.capacity())
                    .saturating_add(value.capacity())
            },
        )
    }
}

impl Payload for QueueStateChanged {}

impl Payload for PositionEvent {}

impl Payload for QuoteTick {}

impl Payload for SocketStateChanged {}

impl Payload for TimeEvent {}

impl Payload for TradeTick {}

impl Payload for CustomData {
    fn heap_bytes(&self) -> usize {
        custom_data(self)
    }
}

impl Payload for DataResponseEnvelope {
    fn heap_bytes(&self) -> usize {
        response_envelope(self)
    }
}

impl Payload for InstrumentAny {
    fn heap_bytes(&self) -> usize {
        self.info().map_or(0, params)
    }
}

impl Payload for OptionChainSlice {
    fn heap_bytes(&self) -> usize {
        option_chain(self)
    }
}

impl Payload for OrderEventAny {
    fn heap_bytes(&self) -> usize {
        order_event(self)
    }
}

impl Payload for OrderBook {
    fn heap_bytes(&self) -> usize {
        book(self)
    }
}

impl Payload for OrderBookDepth {
    fn heap_bytes(&self) -> usize {
        spilled(&self.bids)
            .saturating_add(spilled(&self.asks))
            .saturating_add(spilled(&self.bid_counts))
            .saturating_add(spilled(&self.ask_counts))
    }
}

impl Payload for OrderBookDeltas {
    fn heap_bytes(&self) -> usize {
        self.deltas
            .capacity()
            .saturating_mul(size_of::<OrderBookDelta>())
    }
}

impl Payload for Signal {
    fn heap_bytes(&self) -> usize {
        self.value.capacity()
    }
}

#[cfg(feature = "defi")]
impl Payload for Block {
    fn heap_bytes(&self) -> usize {
        block(self)
    }
}

#[cfg(feature = "defi")]
impl Payload for Pool {
    fn heap_bytes(&self) -> usize {
        pool(self)
    }
}

#[cfg(feature = "defi")]
impl Payload for PoolFeeCollect {
    fn heap_bytes(&self) -> usize {
        self.transaction_hash
            .capacity()
            .saturating_add(self.block_hash.as_ref().map_or(0, String::capacity))
    }
}

#[cfg(feature = "defi")]
impl Payload for PoolFlash {
    fn heap_bytes(&self) -> usize {
        self.transaction_hash
            .capacity()
            .saturating_add(self.block_hash.as_ref().map_or(0, String::capacity))
    }
}

#[cfg(feature = "defi")]
impl Payload for PoolLiquidityUpdate {
    fn heap_bytes(&self) -> usize {
        self.transaction_hash
            .capacity()
            .saturating_add(self.block_hash.as_ref().map_or(0, String::capacity))
    }
}

#[cfg(feature = "defi")]
impl Payload for PoolSwap {
    fn heap_bytes(&self) -> usize {
        self.transaction_hash
            .capacity()
            .saturating_add(self.block_hash.as_ref().map_or(0, String::capacity))
    }
}

/// Measures the heap storage of a vector that outgrew its inline capacity.
#[must_use]
fn spilled<A: Array>(values: &SmallVec<A>) -> usize {
    if values.spilled() {
        values.capacity().saturating_mul(size_of::<A::Item>())
    } else {
        0
    }
}

/// Measures known storage for a custom-data envelope, excluding the opaque payload.
#[must_use]
pub(super) fn custom_data(data: &CustomData) -> usize {
    data_type(&data.data_type)
}

/// Measures the failure reason and payload storage of a historical response envelope.
///
/// Batch views share their backing rows, so cloning an envelope adds no row storage.
#[must_use]
pub(super) fn response_envelope(envelope: &DataResponseEnvelope) -> usize {
    envelope
        .failure_reason()
        .map_or(0, str::len)
        .saturating_add(envelope.response().map_or(0, response))
}

fn response(response: &DataResponse) -> usize {
    let data = match response {
        DataResponse::Data(r) => data_type(&r.data_type),
        DataResponse::Instrument(r) => {
            size_of::<InstrumentResponse>().saturating_add(r.data.heap_bytes())
        }
        DataResponse::Instruments(r) => r.data.iter().fold(
            r.data.capacity().saturating_mul(size_of::<InstrumentAny>()),
            |bytes, instrument| bytes.saturating_add(instrument.heap_bytes()),
        ),
        DataResponse::Book(r) => book(&r.data),
        DataResponse::Quotes(r) => instrument_ids(&r.instrument_ids),
        DataResponse::Trades(r) => instrument_ids(&r.instrument_ids),
        DataResponse::BookDeltas(_)
        | DataResponse::BookDepth(_)
        | DataResponse::FundingRates(_)
        | DataResponse::Bars(_)
        | DataResponse::OptionChainReferencePrice(_) => 0,
    };

    data.saturating_add(response.params().map_or(0, params))
}

fn instrument_ids(ids: &Vec<InstrumentId>) -> usize {
    ids.capacity().saturating_mul(size_of::<InstrumentId>())
}

/// Measures string and metadata contents retained by a data type.
#[must_use]
pub(super) fn data_type(data: &DataType) -> usize {
    data.type_name()
        .len()
        .saturating_add(data.topic().len())
        .saturating_add(data.identifier().map_or(0, str::len))
        .saturating_add(data.metadata().map_or(0, params))
}

/// Estimates retained key, value, and element storage in request metadata.
#[must_use]
pub(super) fn params(params: &Params) -> usize {
    params.estimated_heap_size()
}

/// Measures variable-sized contents of an order event.
#[must_use]
pub(super) fn order_event(event: &OrderEventAny) -> usize {
    match event {
        OrderEventAny::Initialized(event) => event
            .linked_order_ids
            .as_ref()
            .map_or(0, |ids| {
                ids.capacity().saturating_mul(size_of::<ClientOrderId>())
            })
            .saturating_add(
                event
                    .tags
                    .as_ref()
                    .map_or(0, |tags| tags.capacity().saturating_mul(size_of::<Ustr>())),
            )
            .saturating_add(event.exec_algorithm_params.as_ref().map_or(0, interned_map)),
        OrderEventAny::Filled(event) => event.info.as_ref().map_or(0, interned_map),
        OrderEventAny::FillVoided(event) => event.info.as_ref().map_or(0, interned_map),
        _ => 0,
    }
}

fn interned_map(map: &IndexMap<Ustr, Ustr>) -> usize {
    map.capacity()
        .saturating_mul(size_of::<(usize, Ustr, Ustr)>())
}

/// Measures visible levels and orders retained by an order-book snapshot.
#[must_use]
pub(super) fn book(book: &OrderBook) -> usize {
    book.bids(None)
        .chain(book.asks(None))
        .fold(0_usize, |bytes, level| {
            bytes
                .saturating_add(size_of::<BookLevel>())
                .saturating_add(level.len().saturating_mul(size_of::<(u64, BookOrder)>()))
        })
}

/// Measures option strike entries retained by a chain slice.
#[must_use]
pub(super) fn option_chain(slice: &OptionChainSlice) -> usize {
    slice
        .calls
        .len()
        .saturating_add(slice.puts.len())
        .saturating_mul(size_of::<(Price, OptionStrikeData)>())
}

/// Measures directly owned strings in a blockchain block.
#[cfg(feature = "defi")]
#[must_use]
pub(super) fn block(block: &Block) -> usize {
    block
        .hash
        .capacity()
        .saturating_add(block.parent_hash.capacity())
}

/// Measures directly owned token strings in a pool definition.
#[cfg(feature = "defi")]
#[must_use]
pub(super) fn pool(pool: &Pool) -> usize {
    pool.token0
        .name
        .capacity()
        .saturating_add(pool.token0.symbol.capacity())
        .saturating_add(pool.token1.name.capacity())
        .saturating_add(pool.token1.symbol.capacity())
}

#[cfg(test)]
mod tests {
    use nautilus_core::{UUID4, UnixNanos};
    use nautilus_model::{
        data::stubs::{stub_custom_data, stub_depth},
        events::OrderInitialized,
        identifiers::{ClientId, TraderId, Venue},
        instruments::stubs::audusd_sim,
        stubs::TestDefault,
    };
    use rstest::rstest;
    use rust_decimal::Decimal;
    use serde_json::Value;

    use super::*;
    use crate::{
        enums::ComponentState,
        messages::data::{
            BarsResponse, BookDeltasResponse, BookDepthResponse, CustomDataResponse,
            FundingRatesResponse, InstrumentsResponse, QuotesResponse, TradesResponse,
        },
    };

    #[rstest]
    fn component_state_changed_payload_charges_config_capacity() {
        let mut key = String::with_capacity(41);
        key.push_str("timeout_secs");
        let mut value = String::with_capacity(83);
        value.push_str("30");
        let contents = key.capacity() + value.capacity();
        let config = IndexMap::from([(key, value)]);
        let expected = config.capacity() * size_of::<(usize, String, String)>() + contents;

        let event = ComponentStateChanged::new(
            TraderId::from("TRADER-001"),
            Ustr::from("Strategy-001"),
            Ustr::from("Strategy"),
            ComponentState::Running,
            config,
            UUID4::new(),
            UnixNanos::from(1),
            UnixNanos::from(1),
        );

        let empty = ComponentStateChanged::new(
            event.trader_id,
            event.component_id,
            event.component_type,
            event.state,
            IndexMap::new(),
            UUID4::new(),
            UnixNanos::from(1),
            UnixNanos::from(1),
        );

        assert_eq!(event.heap_bytes(), expected);
        assert_eq!(empty.heap_bytes(), 0);
    }

    #[rstest]
    fn signal_payload_charges_value_capacity() {
        let mut value = String::with_capacity(137);
        value.push_str("high");

        let signal = Signal::new(
            Ustr::from("level"),
            value,
            UnixNanos::from(1),
            UnixNanos::from(2),
        );

        assert_eq!(signal.heap_bytes(), 137);
    }

    #[rstest]
    fn book_deltas_payload_charges_vector_capacity() {
        let instrument_id = InstrumentId::from("AUD/USD.SIM");
        let delta = OrderBookDelta::clear(instrument_id, 0, UnixNanos::from(1), UnixNanos::from(2));
        let mut deltas = Vec::with_capacity(7);
        deltas.push(delta);
        let deltas = OrderBookDeltas::new(instrument_id, deltas);
        assert_eq!(deltas.heap_bytes(), 7 * size_of::<OrderBookDelta>());
    }

    #[rstest]
    fn book_depth_payload_charges_spilled_levels_only() {
        let inline = stub_depth(10);
        let spilled = stub_depth(25);
        let expected = (spilled.bids.capacity() + spilled.asks.capacity()) * size_of::<BookOrder>()
            + (spilled.bid_counts.capacity() + spilled.ask_counts.capacity()) * size_of::<u32>();
        assert_eq!([inline.heap_bytes(), spilled.heap_bytes()], [0, expected]);
    }

    #[rstest]
    fn instrument_payload_charges_metadata() {
        let mut key = String::with_capacity(43);
        key.push_str("key");
        let mut value = String::with_capacity(89);
        value.push_str("payload");
        let contents = key.capacity() + value.capacity();
        let info = Params::new([(key, Value::String(value))].into());
        let expected = info.capacity() * size_of::<(usize, String, Value)>() + contents;
        let mut pair = audusd_sim();
        pair.info = Some(info);
        assert_eq!(InstrumentAny::CurrencyPair(pair).heap_bytes(), expected);
    }

    #[rstest]
    fn order_event_payload_charges_owned_collections() {
        let mut event = OrderInitialized::test_default();
        event.linked_order_ids = None;
        event.exec_algorithm_params = None;
        event.tags = Some(Vec::with_capacity(5));
        let event = OrderEventAny::Initialized(event);
        assert_eq!(event.heap_bytes(), 5 * size_of::<Ustr>());
    }

    #[rstest]
    fn response_envelope_payload_charges_reason_instrument_ids_and_metadata() {
        let mut value = String::with_capacity(83);
        value.push_str("payload");
        let metadata = Params::new([("key".to_owned(), Value::String(value))].into());
        let expected = params(&metadata) + size_of::<InstrumentId>() + "source failed".len();

        let payload = QuotesResponse::new(
            UUID4::new(),
            ClientId::new("SOURCE"),
            InstrumentId::from("AUD/USD.SIM"),
            vec![QuoteTick::default(); 3],
            None,
            None,
            UnixNanos::from(1),
            Some(metadata),
        );

        let envelope = DataResponseEnvelope::new(DataResponse::Quotes(payload), false, None)
            .with_failure("source failed".to_owned());

        assert_eq!(envelope.heap_bytes(), expected);
    }

    #[rstest]
    fn response_envelope_payload_charges_each_instrument() {
        let mut value = String::with_capacity(89);
        value.push_str("payload");
        let mut pair = audusd_sim();
        pair.info = Some(Params::new(
            [("key".to_owned(), Value::String(value))].into(),
        ));
        let instrument = InstrumentAny::CurrencyPair(pair);
        let mut instruments = Vec::with_capacity(5);
        instruments.extend([instrument.clone(), instrument]);
        let metadata: usize = instruments.iter().map(Payload::heap_bytes).sum();
        let expected = 5 * size_of::<InstrumentAny>() + metadata;

        let payload = InstrumentsResponse::new(
            UUID4::new(),
            ClientId::new("SOURCE"),
            Venue::new("SIM"),
            instruments,
            None,
            None,
            UnixNanos::from(1),
            None,
        );

        let envelope = DataResponseEnvelope::new(DataResponse::Instruments(payload), true, None);

        assert_eq!(envelope.heap_bytes(), expected);
    }

    #[rstest]
    #[case::trades(
        DataResponse::Trades(TradesResponse::new(
            UUID4::new(),
            ClientId::new("SOURCE"),
            InstrumentId::from("AUD/USD.SIM"),
            vec![TradeTick::default(); 2],
            None,
            None,
            UnixNanos::from(1),
            None,
        )),
        size_of::<InstrumentId>()
    )]
    #[case::bars(
        DataResponse::Bars(BarsResponse::new(
            UUID4::new(),
            ClientId::new("SOURCE"),
            Bar::default().bar_type,
            vec![Bar::default(); 2],
            None,
            None,
            UnixNanos::from(1),
            None,
        )),
        0
    )]
    #[case::book_deltas(
        DataResponse::BookDeltas(BookDeltasResponse::new(
            UUID4::new(),
            ClientId::new("SOURCE"),
            InstrumentId::from("AUD/USD.SIM"),
            vec![
                OrderBookDelta::clear(
                    InstrumentId::from("AUD/USD.SIM"),
                    0,
                    UnixNanos::from(1),
                    UnixNanos::from(2),
                );
                2
            ],
            None,
            None,
            UnixNanos::from(1),
            None,
        )),
        0
    )]
    #[case::book_depth(
        DataResponse::BookDepth(BookDepthResponse::new(
            UUID4::new(),
            ClientId::new("SOURCE"),
            InstrumentId::from("AUD/USD.SIM"),
            vec![stub_depth(25)],
            None,
            None,
            UnixNanos::from(1),
            None,
        )),
        0
    )]
    #[case::funding_rates(
        DataResponse::FundingRates(FundingRatesResponse::new(
            UUID4::new(),
            ClientId::new("SOURCE"),
            InstrumentId::from("AUD/USD.SIM"),
            vec![
                FundingRateUpdate::new(
                    InstrumentId::from("AUD/USD.SIM"),
                    Decimal::ZERO,
                    None,
                    None,
                    UnixNanos::from(1),
                    UnixNanos::from(2),
                );
                2
            ],
            None,
            None,
            UnixNanos::from(1),
            None,
        )),
        0
    )]
    fn response_envelope_payload_excludes_shared_batch_rows(
        #[case] response: DataResponse,
        #[case] expected: usize,
    ) {
        let envelope = DataResponseEnvelope::new(response, true, None);
        assert_eq!(envelope.heap_bytes(), expected);
    }

    #[rstest]
    fn response_envelope_payload_excludes_shared_rows_in_a_partial_view() {
        let mut payload = QuotesResponse::new(
            UUID4::new(),
            ClientId::new("SOURCE"),
            InstrumentId::from("AUD/USD.SIM"),
            vec![QuoteTick::default(); 5],
            None,
            None,
            UnixNanos::from(1),
            None,
        );

        payload.data = payload.data.slice(1, 2);
        let envelope = DataResponseEnvelope::new(DataResponse::Quotes(payload), true, None);

        assert_eq!(envelope.heap_bytes(), size_of::<InstrumentId>());
    }

    #[rstest]
    fn response_envelope_payload_charges_the_custom_data_type_only() {
        let row = stub_custom_data(1, 2, None, Some("identifier".to_owned()));
        let expected = custom_data(&row);

        let payload = CustomDataResponse::new(
            UUID4::new(),
            ClientId::new("SOURCE"),
            None,
            row.data_type.clone(),
            vec![row; 2],
            None,
            None,
            UnixNanos::from(1),
            None,
        );

        let envelope = DataResponseEnvelope::new(DataResponse::Data(payload), true, None);

        assert_eq!(envelope.heap_bytes(), expected);
        assert!(expected > 0);
    }

    #[rstest]
    fn response_envelope_payload_charges_the_boxed_instrument_response() {
        let instrument = InstrumentAny::CurrencyPair(audusd_sim());
        let metadata = instrument.heap_bytes();

        let payload = InstrumentResponse::new(
            UUID4::new(),
            ClientId::new("SOURCE"),
            instrument.id(),
            instrument,
            None,
            None,
            UnixNanos::from(1),
            None,
        );

        let payload = DataResponse::Instrument(Box::new(payload));
        let envelope = DataResponseEnvelope::new(payload, true, None);

        assert_eq!(
            envelope.heap_bytes(),
            size_of::<InstrumentResponse>() + metadata
        );
    }

    #[rstest]
    fn terminal_response_envelope_charges_no_heap() {
        let envelope = DataResponseEnvelope::terminal(UUID4::new(), None);
        assert_eq!(envelope.heap_bytes(), 0);
    }

    #[rstest]
    fn fixed_size_payload_charges_no_heap() {
        assert_eq!(QuoteTick::default().heap_bytes(), 0);
    }

    #[rstest]
    fn variable_payload_capacity_is_charged_recursively() {
        let mut text = String::with_capacity(137);
        text.push_str("value");
        let capacity = text.capacity();
        let mut values = Vec::with_capacity(7);
        values.push(Value::String(text));
        let expected = values.capacity() * size_of::<Value>() + capacity;
        let map = IndexMap::from([(String::new(), Value::Array(values))]);
        let expected = expected + map.capacity() * size_of::<(usize, String, Value)>();
        assert_eq!(params(&Params::new(map)), expected);
    }

    #[rstest]
    fn metadata_charges_keys_and_nested_values() {
        let mut key = String::with_capacity(41);
        key.push_str("key");
        let mut value = String::with_capacity(83);
        value.push_str("payload");
        let contents = key.capacity() + value.capacity();
        let values = Params::new([(key, Value::String(value))].into());
        assert_eq!(
            params(&values),
            values.capacity() * size_of::<(usize, String, Value)>() + contents
        );
    }
}
