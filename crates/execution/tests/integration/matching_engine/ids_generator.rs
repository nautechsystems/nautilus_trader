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

#[path = "../../common/ids_generator.rs"]
mod fixtures;

use std::{cell::RefCell, rc::Rc};

use nautilus_common::cache::{Cache, VenueOrderIdOwnershipError};
use nautilus_core::{DurationNanos, UnixNanos};
use nautilus_execution::matching_engine::ids_generator::IdsGenerator;
use nautilus_model::{
    enums::{OmsType, OrderSide, OrderType},
    events::{OrderFilled, order::spec::OrderFilledSpec},
    identifiers::{
        AccountId, ClientOrderId, PositionId, StrategyId, TradeId, Venue, VenueOrderId,
        stubs::account_id,
    },
    instruments::{Instrument, InstrumentAny},
    orders::{Order, OrderAny, OrderTestBuilder, stubs::TestOrderEventStubs},
    position::Position,
    types::{Price, Quantity},
};
use rstest::{fixture, rstest};

use self::fixtures::*;

#[fixture]
fn market_order_sell(instrument_eth_usdt: InstrumentAny) -> OrderAny {
    OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-2"))
        .submit(true)
        .build()
}

#[fixture]
fn market_order_fill(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    market_order_buy: OrderAny,
) -> OrderFilled {
    OrderFilledSpec::builder()
        .trader_id(market_order_buy.trader_id())
        .strategy_id(market_order_buy.strategy_id())
        .instrument_id(market_order_buy.instrument_id())
        .client_order_id(market_order_buy.client_order_id())
        .venue_order_id(VenueOrderId::new("BINANCE-1"))
        .account_id(account_id)
        .last_qty(Quantity::from("1"))
        .last_px(Price::from("1000.000"))
        .currency(instrument_eth_usdt.quote_currency())
        .position_id(PositionId::new("P-1"))
        .build()
}

#[rstest]
fn test_get_position_id_hedging_with_existing_position(
    instrument_eth_usdt: InstrumentAny,
    market_order_buy: OrderAny,
    market_order_fill: OrderFilled,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let mut ids_generator = get_ids_generator(cache.clone(), false, OmsType::Hedging);

    let position = Position::new(&instrument_eth_usdt, market_order_fill);

    // Add position to cache
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Hedging)
        .unwrap();

    let position_id = ids_generator.get_position_id(&market_order_buy, None);
    assert_eq!(position_id, Some(position.id));
}

#[rstest]
fn test_get_position_id_hedging_with_generated_position(market_order_buy: OrderAny) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let mut ids_generator = get_ids_generator(cache, true, OmsType::Hedging);

    let position_id = ids_generator.get_position_id(&market_order_buy, None);
    assert_eq!(position_id, Some(PositionId::new("BINANCE-1-1")));
}

#[rstest]
fn test_get_position_id_probes_past_cached_positions(
    instrument_eth_usdt: InstrumentAny,
    market_order_buy: OrderAny,
    market_order_sell: OrderAny,
    market_order_fill: OrderFilled,
    #[values(false, true)] closed: bool,
    #[values(false, true)] reset: bool,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let mut generator = get_ids_generator(cache.clone(), true, OmsType::Hedging);

    if reset {
        assert_eq!(
            generator.generate_venue_position_id(),
            Some(PositionId::from("BINANCE-1-1"))
        );
        generator.reset();
    }

    for suffix in [1, 2, 4] {
        let mut fill = market_order_fill.clone();
        fill.position_id = Some(PositionId::from(format!("BINANCE-1-{suffix}")));

        if suffix != 1 {
            fill.client_order_id = ClientOrderId::from(format!("RETAINED-{suffix}"));
        }

        let mut position = Position::new(&instrument_eth_usdt, fill.clone());

        if closed {
            fill.order_side = OrderSide::Sell;
            fill.trade_id = TradeId::from(format!("CLOSE-{suffix}"));
            position.apply(&fill);
        }

        assert_eq!(position.is_closed(), closed);
        cache
            .borrow_mut()
            .add_position(&position, OmsType::Hedging)
            .unwrap();
    }

    let mapped = generator.get_position_id(&market_order_buy, Some(false));
    let first = generator.get_position_id(&market_order_sell, None);
    let next = generator.get_position_id(&market_order_sell, None);

    assert_eq!(mapped, Some(PositionId::from("BINANCE-1-1")));
    assert_eq!(first, Some(PositionId::from("BINANCE-1-3")));
    assert_eq!(next, Some(PositionId::from("BINANCE-1-5")));
    assert_eq!(
        cache
            .borrow()
            .position_id(&market_order_buy.client_order_id()),
        Some(&PositionId::from("BINANCE-1-1"))
    );
}

#[rstest]
fn test_get_position_id_netting(
    instrument_eth_usdt: InstrumentAny,
    market_order_buy: OrderAny,
    market_order_fill: OrderFilled,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let mut ids_generator = get_ids_generator(cache.clone(), false, OmsType::Netting);

    // position id should be none in non-initialized position id for this instrument
    let position_id = ids_generator.get_position_id(&market_order_buy, None);
    assert_eq!(position_id, None);

    // create and add position in cache
    let position = Position::new(&instrument_eth_usdt, market_order_fill);
    cache
        .as_ref()
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();

    // position id should be returned for the existing position
    let position_id = ids_generator.get_position_id(&market_order_buy, None);
    assert_eq!(position_id, Some(position.id));
}

#[rstest]
fn test_get_position_id_netting_filters_by_strategy(
    instrument_eth_usdt: InstrumentAny,
    market_order_fill: OrderFilled,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let mut ids_generator = get_ids_generator(cache.clone(), false, OmsType::Netting);
    let position = Position::new(&instrument_eth_usdt, market_order_fill);
    cache
        .as_ref()
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();

    let order_for_other_strategy = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_eth_usdt.id())
        .strategy_id(StrategyId::from("S-002"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .client_order_id(ClientOrderId::from("O-19700101-000000-001-001-9"))
        .submit(true)
        .build();

    let position_id = ids_generator.get_position_id(&order_for_other_strategy, None);
    assert_eq!(position_id, None);
}

#[rstest]
fn test_generate_venue_position_id() {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let mut ids_generator_with_position_ids =
        get_ids_generator(cache.clone(), true, OmsType::Netting);
    let mut ids_generator_no_position_ids = get_ids_generator(cache, false, OmsType::Netting);

    assert_eq!(
        ids_generator_no_position_ids.generate_venue_position_id(),
        None
    );

    let position_id_1 = ids_generator_with_position_ids.generate_venue_position_id();
    let position_id_2 = ids_generator_with_position_ids.generate_venue_position_id();
    assert_eq!(position_id_1, Some(PositionId::new("BINANCE-1-1")));
    assert_eq!(position_id_2, Some(PositionId::new("BINANCE-1-2")));
}

#[rstest]
fn test_generate_venue_position_id_random_has_rfc4122_v4_shape() {
    let cache = Rc::new(RefCell::new(Cache::default()));

    let mut generator = IdsGenerator::new(
        Venue::from("BINANCE"),
        OmsType::Netting,
        1,
        true,
        true,
        cache,
    );

    let id = generator.generate_venue_position_id().expect("position id");
    let s = id.as_str();

    assert_eq!(s.len(), 36, "expected canonical UUID4 length");
    assert_eq!(s.as_bytes()[14], b'4', "expected UUID v4 version digit");
    assert!(
        matches!(s.as_bytes()[19], b'8' | b'9' | b'a' | b'b'),
        "expected RFC 4122 variant byte",
    );
}

#[rstest]
fn get_venue_position_id(market_order_buy: OrderAny, market_order_sell: OrderAny) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let mut ids_generator = get_ids_generator(cache, true, OmsType::Netting);

    let venue_order_id1 = ids_generator.get_venue_order_id(&market_order_buy).unwrap();
    let venue_order_id2 = ids_generator
        .get_venue_order_id(&market_order_sell)
        .unwrap();
    assert_eq!(venue_order_id1, VenueOrderId::from("BINANCE-1-1"));
    assert_eq!(venue_order_id2, VenueOrderId::from("BINANCE-1-2"));

    // check if venue order id is cached again
    let venue_order_id3 = ids_generator.get_venue_order_id(&market_order_buy).unwrap();
    assert_eq!(venue_order_id3, VenueOrderId::from("BINANCE-1-1"));
}

#[rstest]
fn test_get_venue_order_id_probes_past_preclaimed_candidates(market_order_buy: OrderAny) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let owner_id = ClientOrderId::from("O-OWNER");

    for suffix in 1..=3 {
        cache
            .borrow_mut()
            .add_venue_order_id(
                &owner_id,
                &VenueOrderId::from(format!("BINANCE-1-{suffix}")),
                true,
            )
            .unwrap();
    }

    let mut ids_generator = get_ids_generator(Rc::clone(&cache), true, OmsType::Netting);

    let venue_order_id = ids_generator.get_venue_order_id(&market_order_buy).unwrap();

    assert_eq!(venue_order_id, VenueOrderId::from("BINANCE-1-4"));
    assert_eq!(
        cache
            .borrow()
            .venue_order_id(&market_order_buy.client_order_id()),
        Some(&venue_order_id)
    );

    for suffix in 1..=3 {
        assert_eq!(
            cache
                .borrow()
                .client_order_id(&VenueOrderId::from(format!("BINANCE-1-{suffix}"))),
            Some(&owner_id)
        );
    }
}

#[rstest]
fn test_get_venue_order_id_does_not_replace_authoritative_id(mut market_order_buy: OrderAny) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let venue_order_id = VenueOrderId::from("V-AUTHORITATIVE");
    let owner_id = ClientOrderId::from("O-OWNER");
    cache
        .borrow_mut()
        .add_venue_order_id(&owner_id, &venue_order_id, false)
        .unwrap();
    let accepted = TestOrderEventStubs::accepted(
        &market_order_buy,
        AccountId::from("ACCOUNT-001"),
        venue_order_id,
    );
    market_order_buy.apply(accepted).unwrap();
    let mut ids_generator = get_ids_generator(Rc::clone(&cache), true, OmsType::Netting);

    let returned_id = ids_generator.get_venue_order_id(&market_order_buy).unwrap();
    let error = cache
        .borrow_mut()
        .add_venue_order_id(&market_order_buy.client_order_id(), &returned_id, false)
        .unwrap_err();

    assert_eq!(returned_id, venue_order_id);
    assert!(error.is::<VenueOrderIdOwnershipError>());
    assert_eq!(
        cache.borrow().client_order_id(&venue_order_id),
        Some(&owner_id)
    );
    assert_eq!(
        cache
            .borrow()
            .venue_order_id(&market_order_buy.client_order_id()),
        None
    );
}

#[rstest]
fn test_generate_trade_id_format_and_length_bound() {
    let mut generator =
        build_ids_generator(Venue::from("SOMETHING_VERY_LONG_FOR_SAFETY"), 4_294_967_295);
    let ts = UnixNanos::from(u64::MAX);

    let trade_id = generator.generate_trade_id(ts);
    let value = trade_id.as_str();

    assert!(value.len() <= 36);
    assert!(value.starts_with("T-"));
    assert_eq!(value.len(), "T-0123456789abcdef-001".len());
}

#[rstest]
fn test_generate_trade_id_is_deterministic_across_reset_for_same_ts() {
    let mut generator = build_ids_generator(Venue::from("BINANCE"), 1);
    let ts = UnixNanos::from(1_700_000_000_000_000_000_u64);

    let first = generator.generate_trade_id(ts);
    generator.reset();
    let second = generator.generate_trade_id(ts);
    assert_eq!(
        first, second,
        "same ts_init and reset execution_count must reproduce the same id"
    );
}

#[rstest]
fn test_generate_trade_id_differs_when_ts_init_changes() {
    let mut generator = build_ids_generator(Venue::from("BINANCE"), 1);
    let ts = UnixNanos::from(1_700_000_000_000_000_000_u64);

    let first = generator.generate_trade_id(ts);
    generator.reset();
    let second = generator.generate_trade_id(ts + DurationNanos::new(1));
    assert_ne!(
        first, second,
        "distinct ts_init must produce distinct ids across a reset"
    );
}

#[rstest]
fn test_generate_trade_id_preserves_full_lowercase_hash_width() {
    let mut generator = build_ids_generator(Venue::from("BINANCE"), 0);

    let trade_id = generator.generate_trade_id(UnixNanos::from(3));

    assert_eq!(trade_id.as_str(), "T-0114760c17a06c2c-001");
}

#[rstest]
fn test_generate_trade_id_differs_when_venue_or_raw_id_changes() {
    let ts = UnixNanos::from(1_700_000_000_000_000_000_u64);

    let mut gen_a = build_ids_generator(Venue::from("BINANCE"), 1);
    let mut gen_b = build_ids_generator(Venue::from("BYBIT"), 1);
    let mut gen_c = build_ids_generator(Venue::from("BINANCE"), 2);

    let a = gen_a.generate_trade_id(ts);
    let b = gen_b.generate_trade_id(ts);
    let c = gen_c.generate_trade_id(ts);
    assert_ne!(a, b, "venue must distinguish ids");
    assert_ne!(a, c, "raw_id must distinguish ids");
}

// Parity fixtures: if either Rust or Python changes the hashing scheme,
// one of these assertions will fail and flag the drift.
// The Python mirror lives at python/tests/unit/backtest/test_trade_id_parity.py
#[rstest]
#[case::zero("BINANCE", 1_u32, 0_u64, "T-59d6cf33c843f0cc-001")]
#[case::nanos(
    "BINANCE",
    1_u32,
    1_700_000_000_000_000_000_u64,
    "T-5c080ffb681dc0d4-001"
)]
#[case::long_venue(
    "SOMETHING_VERY_LONG_FOR_SAFETY",
    42_u32,
    1_700_000_000_000_000_000_u64,
    "T-2a2238c5cc0cbaf2-001"
)]
fn test_generate_trade_id_matches_python_parity_fixture(
    #[case] venue: &str,
    #[case] raw_id: u32,
    #[case] ts_init: u64,
    #[case] expected: &str,
) {
    let mut generator = build_ids_generator(Venue::from(venue), raw_id);
    let trade_id = generator.generate_trade_id(UnixNanos::from(ts_init));
    assert_eq!(trade_id.as_str(), expected);
}

// Multi-tick parity: four consecutive bumps at the same ts_init (the
// bar O/H/L/C pattern) must produce counters 001..004. Mirrored in
// tests/unit_tests/backtest/test_trade_id_parity.py
// (test_trade_id_multi_tick_counter_matches_rust_parity_fixture).
#[rstest]
fn test_generate_trade_id_multi_tick_matches_python_parity_fixture() {
    let mut generator = build_ids_generator(Venue::from("BINANCE"), 1);
    let ts = UnixNanos::from(1_700_000_000_000_000_000_u64);
    let sequence: Vec<String> = (0..4)
        .map(|_| generator.generate_trade_id(ts).as_str().to_string())
        .collect();

    assert_eq!(
        sequence,
        vec![
            "T-5c080ffb681dc0d4-001".to_string(),
            "T-5c080ffb681dc0d4-002".to_string(),
            "T-5c080ffb681dc0d4-003".to_string(),
            "T-5c080ffb681dc0d4-004".to_string(),
        ],
    );
}
