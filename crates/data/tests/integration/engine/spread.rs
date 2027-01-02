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

use std::cell::Cell;

use indexmap::IndexMap;
use nautilus_core::datetime::NANOSECONDS_IN_DAY;
use nautilus_model::{
    data::greeks::GreeksData,
    instruments::{
        FixedTickScheme, TickScheme, TieredTickScheme,
        stubs::{equity_aapl, option_contract_appl, option_spread},
        tick_scheme::register_tick_scheme,
    },
};

use super::*;

#[rstest]
#[case::tiered_negative(Some("TEST_SPREAD_ENGINE_NEGATIVE"), ("10.00", "10.10"), Some(("-10.25", "-9.90")))]
#[case::tiered_positive(Some("TEST_SPREAD_ENGINE_POSITIVE"), ("30.00", "30.10"), Some(("9.90", "10.25")))]
#[case::fixed(None, ("10.00", "10.10"), Some(("-10.25", "-9.75")))]
#[case::unregistered(Some("TEST_SPREAD_ENGINE_UNKNOWN"), ("10.00", "10.10"), Some(("-10.25", "-9.75")))]
#[case::unroundable(Some("TEST_SPREAD_ENGINE_BOUNDED"), ("40.00", "40.10"), None)]
fn test_engine_spread_tick_grid(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    client_id: ClientId,
    venue: Venue,
    #[case] scheme_name: Option<&str>,
    #[case] leg_a_prices: (&str, &str),
    #[case] expected: Option<(&str, &str)>,
) {
    let engine = create_snapshot_test_engine(Rc::clone(&clock), Rc::clone(&cache));
    let mut engine = engine.borrow_mut();
    let recorder = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        clock,
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut engine,
    );

    let mut spread = generic_futures_spread();
    spread.price_increment = Price::from("0.25");

    if let Some(name) = scheme_name {
        if name != "TEST_SPREAD_ENGINE_UNKNOWN" {
            let scheme =
                TieredTickScheme::new(&[(0.05, 10.0, 0.05), (10.0, 15.0, 0.25)], 2, 1_000).unwrap();
            register_tick_scheme(name, TickScheme::Tiered(scheme)).unwrap();
        }
        spread.tick_scheme = Some(Ustr::from(name));
    }
    let spread_id = spread.id();
    engine.process(&InstrumentAny::FuturesSpread(spread) as &dyn Any);
    let (leg_a, leg_b) = generic_futures_spread_legs();
    let (handler, saver) = get_typed_message_saving_handler::<QuoteTick>(None);
    msgbus::subscribe_quotes(
        switchboard::get_quotes_topic(spread_id).into(),
        handler,
        None,
    );
    engine.execute(DataCommand::Subscribe(SubscribeCommand::Quotes(
        SubscribeQuotes::new(
            spread_id,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            Some(spread_quote_zero_interval_params()),
        ),
    )));

    for (id, bid, ask, bid_size, ask_size, ts) in [
        (leg_a, leg_a_prices.0, leg_a_prices.1, 5, 6, 1),
        (leg_b, "20.00", "20.10", 7, 8, 2),
    ] {
        engine.process_data(Data::Quote(QuoteTick::new(
            id,
            Price::from(bid),
            Price::from(ask),
            Quantity::from(bid_size),
            Quantity::from(ask_size),
            UnixNanos::from(ts),
            UnixNanos::from(ts),
        )));
    }
    let expected = expected.map(|(bid, ask)| {
        QuoteTick::new(
            spread_id,
            Price::from(bid),
            Price::from(ask),
            Quantity::from(5),
            Quantity::from(6),
            UnixNanos::from(2),
            UnixNanos::from(2),
        )
    });
    assert_eq!(
        saver.get_messages(),
        expected.into_iter().collect::<Vec<_>>()
    );
    assert_eq!(cache.borrow().quote(&spread_id).copied(), expected);
}

// Ticks of 0.05 from 0.05 to 10.00, then of 0.25
const TIERED_GRID: &str = "TEST_SPREAD_ENGINE_GRID_TIERED";
const SIGNED_GRID: &str = "TEST_SPREAD_ENGINE_GRID_SIGNED";

fn register_grid_schemes() {
    let tiered =
        TieredTickScheme::new(&[(0.05, 10.0, 0.05), (10.0, 15.0, 0.25)], 2, 1_000).unwrap();
    let signed =
        TieredTickScheme::from_ticks(vec![Price::from("-0.25"), Price::from("0.50")], 2).unwrap();

    // Cases share the process-wide registry, so a repeat registration is expected
    let _ = register_tick_scheme(TIERED_GRID, TickScheme::Tiered(tiered));
    let _ = register_tick_scheme(SIGNED_GRID, TickScheme::Tiered(signed));
}

struct SpreadGrid {
    increment: &'static str,
    scheme: Option<&'static str>,
    min_price: Option<&'static str>,
    max_price: Option<&'static str>,
}

impl SpreadGrid {
    fn instrument(&self) -> InstrumentAny {
        let mut spread = generic_futures_spread();
        spread.price_increment = Price::from(self.increment);
        spread.price_precision = spread.price_increment.precision;
        spread.tick_scheme = self.scheme.map(Ustr::from);
        spread.min_price = self.min_price.map(Price::from);
        spread.max_price = self.max_price.map(Price::from);
        InstrumentAny::FuturesSpread(spread)
    }
}

const fn grid(increment: &'static str) -> SpreadGrid {
    SpreadGrid {
        increment,
        scheme: None,
        min_price: None,
        max_price: None,
    }
}

const fn scheme_grid(increment: &'static str, scheme: &'static str) -> SpreadGrid {
    SpreadGrid {
        increment,
        scheme: Some(scheme),
        min_price: None,
        max_price: None,
    }
}

fn sparse_grid(name: &'static str, scheme: TickScheme) -> SpreadGrid {
    register_tick_scheme(name, scheme).unwrap();
    scheme_grid("1", name)
}

const fn bounded_grid(
    increment: &'static str,
    scheme: Option<&'static str>,
    min_price: Option<&'static str>,
    max_price: Option<&'static str>,
) -> SpreadGrid {
    SpreadGrid {
        increment,
        scheme,
        min_price,
        max_price,
    }
}

fn subscribe_grid_spread(
    engine: &mut DataEngine,
    client_id: ClientId,
    venue: Venue,
    instrument: &InstrumentAny,
) -> impl Fn() -> Vec<(Price, Price)> + use<> {
    let spread_id = instrument.id();
    engine.process(instrument as &dyn Any);
    let (handler, saver) = get_typed_message_saving_handler::<QuoteTick>(None);
    msgbus::subscribe_quotes(
        switchboard::get_quotes_topic(spread_id).into(),
        handler,
        None,
    );
    engine.execute(DataCommand::Subscribe(SubscribeCommand::Quotes(
        SubscribeQuotes::new(
            spread_id,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            Some(spread_quote_zero_interval_params()),
        ),
    )));

    move || {
        saver
            .get_messages()
            .iter()
            .map(|quote| (quote.bid_price, quote.ask_price))
            .collect()
    }
}

fn process_leg(engine: &mut DataEngine, id: InstrumentId, bid: &str, ask: &str, ts: u64) {
    engine.process_data(Data::Quote(QuoteTick::new(
        id,
        Price::from(bid),
        Price::from(ask),
        Quantity::from(5),
        Quantity::from(5),
        UnixNanos::from(ts),
        UnixNanos::from(ts),
    )));
}

fn prices(expected: Option<(&str, &str)>) -> Vec<(Price, Price)> {
    expected
        .map(|(bid, ask)| (Price::from(bid), Price::from(ask)))
        .into_iter()
        .collect()
}

// The spread is leg A minus leg B, so its bid is A's bid less B's ask
#[rstest]
#[case::across_zero_from_above(scheme_grid("0.25", TIERED_GRID), [("20.01", "20.02"), ("20.00", "20.00")], Some(("-0.05", "0.05")))]
#[case::across_zero_from_below(scheme_grid("0.25", TIERED_GRID), [("19.98", "19.99"), ("20.00", "20.00")], Some(("-0.05", "0.05")))]
#[case::own_negative_ticks(scheme_grid("0.25", SIGNED_GRID), [("19.80", "19.90"), ("20.00", "20.00")], Some(("-0.25", "0.50")))]
#[case::below_own_negative_ticks(scheme_grid("0.25", SIGNED_GRID), [("19.70", "19.90"), ("20.00", "20.00")], None)]
#[case::unrepresentable_bid_tick(scheme_grid("1", "TOPIX100"), [("1020.7", "1020.8"), ("20.0", "20.0")], Some(("1000", "1001")))]
#[case::unrepresentable_ask_tick(scheme_grid("1", "TOPIX100"), [("1020.2", "1020.3"), ("20.0", "20.0")], Some(("1000", "1001")))]
#[case::unrepresentable_negative_tick(scheme_grid("1", "TOPIX100"), [("20.0", "20.0"), ("1020.2", "1020.7")], Some(("-1001", "-1000")))]
#[case::unrepresentable_across_zero(scheme_grid("1", "TOPIX100"), [("20.7", "20.8"), ("20.0", "20.0")], Some(("-1", "1")))]
#[case::sparse_fixed(
    sparse_grid(
        "TEST_SPREAD_SPARSE_FIXED",
        TickScheme::Fixed(FixedTickScheme::new(Price::from("0.100001")).unwrap()),
    ),
    [("2", "3"), ("2", "2")],
    Some(("0", "100001"))
)]
#[case::sparse_tiered(
    sparse_grid(
        "TEST_SPREAD_SPARSE_TIERED",
        TickScheme::Tiered(TieredTickScheme::new(
            &[(1.0, 2.0, 0.5), (2.5, 100_002.0, 1.0), (100_002.0, 100_004.0, 1.0)],
            1,
            100_000,
        ).unwrap()),
    ),
    [("100002.5", "100004.0"), ("2", "2")],
    Some(("1", "100002"))
)]
#[case::significant_figures(scheme_grid("0.001", "SIGNIFICANT_FIGURES_5"), [("143.451", "143.459"), ("20.000", "20.000")], Some(("123.450", "123.460")))]
#[case::betfair(scheme_grid("0.01", "BETFAIR"), [("22.01", "22.01"), ("20.00", "20.00")], Some(("2.00", "2.02")))]
#[case::finer_fixed_scheme(scheme_grid("0.01", "FIXED_PRECISION_3"), [("19.80", "19.90"), ("20.00", "20.00")], Some(("-0.20", "-0.10")))]
#[case::above_max_price(bounded_grid("0.25", Some(TIERED_GRID), None, Some("10.10")), [("30.00", "30.10"), ("20.00", "20.10")], None)]
#[case::at_max_price(bounded_grid("0.25", Some(TIERED_GRID), None, Some("10.25")), [("30.00", "30.10"), ("20.00", "20.10")], Some(("9.90", "10.25")))]
#[case::below_min_price(bounded_grid("0.25", Some(TIERED_GRID), Some("10.00"), None), [("30.00", "30.10"), ("20.00", "20.10")], None)]
#[case::at_min_price(bounded_grid("0.25", Some(TIERED_GRID), Some("9.90"), None), [("30.00", "30.10"), ("20.00", "20.10")], Some(("9.90", "10.25")))]
#[case::increment_above_max_price(bounded_grid("0.25", None, None, Some("-9.80")), [("10.00", "10.10"), ("20.00", "20.10")], None)]
#[case::increment_below_min_price(bounded_grid("0.25", None, Some("-10.20"), None), [("10.00", "10.10"), ("20.00", "20.10")], None)]
fn test_engine_spread_grid_edges(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    client_id: ClientId,
    venue: Venue,
    #[case] grid: SpreadGrid,
    #[case] leg_prices: [(&str, &str); 2],
    #[case] expected: Option<(&str, &str)>,
) {
    register_grid_schemes();
    let engine = create_snapshot_test_engine(Rc::clone(&clock), Rc::clone(&cache));
    let mut engine = engine.borrow_mut();
    let recorder = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(clock, cache, client_id, venue, None, &recorder, &mut engine);
    let published = subscribe_grid_spread(&mut engine, client_id, venue, &grid.instrument());
    let (leg_a, leg_b) = generic_futures_spread_legs();

    for (id, (bid, ask), ts) in [(leg_a, leg_prices[0], 1), (leg_b, leg_prices[1], 2)] {
        process_leg(&mut engine, id, bid, ask, ts);
    }

    assert_eq!(published(), prices(expected));
}

#[cfg(feature = "defi")]
#[rstest]
fn test_engine_spread_suppresses_unsupported_grid_until_replaced(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    client_id: ClientId,
    venue: Venue,
    #[values(true, false)] initially_unsupported: bool,
) {
    let engine = create_snapshot_test_engine(Rc::clone(&clock), Rc::clone(&cache));
    let mut engine = engine.borrow_mut();
    let recorder = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(clock, cache, client_id, venue, None, &recorder, &mut engine);
    let mut spread = generic_futures_spread();
    spread.price_precision = 18;
    spread.price_increment = Price::from_raw(1, 18);
    spread.max_price = Some(Price::from("3"));
    let unsupported = InstrumentAny::FuturesSpread(spread);
    let supported = grid("1").instrument();
    let initial = if initially_unsupported {
        &unsupported
    } else {
        &supported
    };
    let published = subscribe_grid_spread(&mut engine, client_id, venue, initial);
    let (leg_a, leg_b) = generic_futures_spread_legs();
    process_leg(&mut engine, leg_a, "5", "5", 1);
    process_leg(&mut engine, leg_b, "2", "2", 2);

    if !initially_unsupported {
        engine.process(&unsupported as &dyn Any);
    }
    process_leg(&mut engine, leg_a, "6", "6", 3);

    engine.process(&grid("0.05").instrument() as &dyn Any);
    process_leg(&mut engine, leg_a, "7.02", "7.02", 4);

    let mut expected = Vec::new();
    if !initially_unsupported {
        expected.push((Price::from("3"), Price::from("3")));
    }
    expected.push((Price::from("5.00"), Price::from("5.05")));
    assert_eq!(published(), expected);
}

#[rstest]
#[case::increment(grid("0.05"), grid("0.02"), [Some(("1.00", "1.05")), Some(("1.02", "1.02"))])]
#[case::scheme(grid("0.05"), scheme_grid("0.05", "CRYPTO_0_01"), [Some(("1.00", "1.05")), Some(("1.02", "1.02"))])]
#[case::precision(grid("0.05"), grid("0.1"), [Some(("1.00", "1.05")), Some(("1.0", "1.1"))])]
#[case::added_max_price(grid("0.05"), bounded_grid("0.05", None, None, Some("1.04")), [Some(("1.00", "1.05")), None])]
#[case::removed_max_price(bounded_grid("0.05", None, None, Some("1.04")), grid("0.05"), [None, Some(("1.00", "1.05"))])]
fn test_engine_spread_follows_instrument_update(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    client_id: ClientId,
    venue: Venue,
    #[case] before: SpreadGrid,
    #[case] after: SpreadGrid,
    #[case] expected: [Option<(&str, &str)>; 2],
) {
    let engine = create_snapshot_test_engine(Rc::clone(&clock), Rc::clone(&cache));
    let mut engine = engine.borrow_mut();
    let recorder = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(clock, cache, client_id, venue, None, &recorder, &mut engine);
    let published = subscribe_grid_spread(&mut engine, client_id, venue, &before.instrument());
    let (leg_a, leg_b) = generic_futures_spread_legs();
    process_leg(&mut engine, leg_a, "21.02", "21.02", 1);
    process_leg(&mut engine, leg_b, "20.00", "20.00", 2);

    engine.process(&after.instrument() as &dyn Any);
    // Only leg A quotes again, so the spread needs the leg B quote from before the update
    process_leg(&mut engine, leg_a, "21.02", "21.02", 3);

    assert_eq!(published(), expected.map(prices).concat());
}

#[rstest]
#[case::vega((Some(0.15), Some(0.12)), false, ("10.20", "11.20"), ("-1.03", "-0.97"), None)]
#[case::disabled((Some(0.15), Some(0.12)), true, ("10.20", "11.20"), ("-1.20", "-0.80"), None)]
#[case::missing((None, None), false, ("10.20", "11.20"), ("-1.20", "-0.80"), None)]
#[case::invalid((Some(f64::NAN), Some(f64::NAN)), false, ("10.20", "11.20"), ("-1.20", "-0.80"), None)]
#[case::zero_net_vega((Some(0.15), Some(0.15)), false, ("12.00", "13.00"), ("-1.00", "-0.99"), None)]
#[case::zero_net_vega_disabled((Some(0.15), Some(0.15)), true, ("12.00", "13.00"), ("-3.00", "1.00"), None)]
// Without cached Greeks for every leg, each leg takes calculated vega
#[case::calculated((None, None), false, ("10.20", "11.20"), ("-1.01", "-0.99"), Some("150.00"))]
#[case::call_cached((Some(0.15), None), false, ("10.20", "11.20"), ("-1.01", "-0.99"), Some("150.00"))]
#[case::put_cached((None, Some(0.15)), false, ("10.20", "11.20"), ("-1.01", "-0.99"), Some("150.00"))]
fn test_engine_spread_cached_vega(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    #[case] vegas: (Option<f64>, Option<f64>),
    #[case] disable: bool,
    #[case] leg_asks: (&str, &str),
    #[case] expected: (&str, &str),
    #[case] underlying_price: Option<&str>,
) {
    let venue = Venue::from("GLBX");
    let client_id = client_id();
    let engine = create_snapshot_test_engine(Rc::clone(&clock), Rc::clone(&cache));
    let mut engine = engine.borrow_mut();
    let recorder = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        clock,
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut engine,
    );

    let mut call = option_contract_appl();
    call.id = InstrumentId::from("AAPL211217C00150000.GLBX");
    call.activation_ns = UnixNanos::default();
    call.expiration_ns = UnixNanos::from(30 * NANOSECONDS_IN_DAY);
    call.strike_price = Price::from("150.00");
    let mut put = call.clone();
    put.id = InstrumentId::from("AAPL211217P00150000.GLBX");
    put.raw_symbol = put.id.symbol;
    put.option_kind = OptionKind::Put;
    let expiration = call.expiration_ns;
    let call_id = call.id();
    let put_id = put.id();
    for (option, vega) in [(call, vegas.0), (put, vegas.1)] {
        let is_call = option.option_kind == OptionKind::Call;
        let delta = if is_call { 0.5 } else { -0.5 };
        let mut greeks = GreeksData::from_delta(option.id(), delta, 1.0, UnixNanos::default());
        greeks.is_call = is_call;
        greeks.price = 10.5;
        greeks.underlying_price = 150.0;
        greeks.strike = option.strike_price.as_f64();
        greeks.vol = 0.2;
        greeks.expiry_in_years = 1.0;
        engine.process(&InstrumentAny::OptionContract(option) as &dyn Any);

        if let Some(vega) = vega {
            greeks.greeks.vega = vega;
            cache.borrow_mut().add_greeks(greeks).unwrap();
        }
    }
    let mut spread = option_spread();
    spread.id = InstrumentId::from("(1)AAPL211217C00150000___((1))AAPL211217P00150000.GLBX");
    spread.raw_symbol = spread.id.symbol;
    spread.activation_ns = UnixNanos::default();
    spread.expiration_ns = expiration;
    spread.underlying = Ustr::from("AAPL");
    spread.asset_class = AssetClass::Equity;
    let spread_id = spread.id();
    engine.process(&InstrumentAny::OptionSpread(spread) as &dyn Any);
    let (handler, saver) = get_typed_message_saving_handler::<QuoteTick>(None);
    msgbus::subscribe_quotes(
        switchboard::get_quotes_topic(spread_id).into(),
        handler,
        None,
    );
    let mut params = IndexMap::clone(&spread_quote_zero_interval_params());
    if disable {
        params.insert("disable_vega_pricing".to_string(), json!(true));
    }
    let params = Params::new(params);
    engine.execute(DataCommand::Subscribe(SubscribeCommand::Quotes(
        SubscribeQuotes::new(
            spread_id,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            Some(params),
        ),
    )));

    if let Some(price) = underlying_price {
        let mut underlying = equity_aapl();
        underlying.id = InstrumentId::from("AAPL.GLBX");
        let underlying_id = underlying.id;
        engine.process(&InstrumentAny::Equity(underlying) as &dyn Any);
        engine.process_data(Data::Quote(QuoteTick::new(
            underlying_id,
            Price::from(price),
            Price::from(price),
            Quantity::from(1),
            Quantity::from(1),
            UnixNanos::default(),
            UnixNanos::default(),
        )));
    }

    for (id, bid, ask, bid_size, ask_size, ts) in [
        (call_id, "10.00", leg_asks.0, 5, 6, 1),
        (put_id, "11.00", leg_asks.1, 7, 8, 2),
    ] {
        engine.process_data(Data::Quote(QuoteTick::new(
            id,
            Price::from(bid),
            Price::from(ask),
            Quantity::from(bid_size),
            Quantity::from(ask_size),
            UnixNanos::from(ts),
            UnixNanos::from(ts),
        )));
    }
    let quote = QuoteTick::new(
        spread_id,
        Price::from(expected.0),
        Price::from(expected.1),
        Quantity::from(5),
        Quantity::from(6),
        UnixNanos::from(2),
        UnixNanos::from(2),
    );
    assert_eq!(saver.get_messages(), vec![quote]);
    assert_eq!(cache.borrow().quote(&spread_id), Some(&quote));
}

#[rstest]
fn test_subscribe_spread_quotes_default_interval_publishes_on_timer(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    client_id: ClientId,
    venue: Venue,
) {
    let data_engine = create_snapshot_test_engine(Rc::clone(&clock), Rc::clone(&cache));
    let mut data_engine = data_engine.borrow_mut();
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        Rc::clone(&clock),
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let spread = generic_futures_spread();
    let spread_id = spread.id();
    let (leg_a, leg_b) = generic_futures_spread_legs();
    let spread_any = InstrumentAny::FuturesSpread(spread);
    data_engine.process(&spread_any as &dyn Any);

    let (handler, saver) =
        get_typed_message_saving_handler::<QuoteTick>(Some(Ustr::from("spread-quotes-timer")));
    let spread_topic = switchboard::get_quotes_topic(spread_id);
    msgbus::subscribe_quotes(spread_topic.into(), handler, None);
    let (exchange_handler, exchange_saver) =
        get_typed_message_saving_handler::<QuoteTick>(Some(Ustr::from("spread-exchange-timer")));
    msgbus::register_quote_endpoint(
        format!("SimulatedExchange.process_new_quote.{}", spread_id.venue).into(),
        exchange_handler,
    );

    let sub = SubscribeQuotes::new(
        spread_id,
        Some(client_id),
        Some(venue),
        UUID4::new(),
        UnixNanos::default(),
        None,
        Some(spread_quote_default_interval_params()),
    );
    data_engine.execute(DataCommand::Subscribe(SubscribeCommand::Quotes(sub)));

    let timer_name = format!("SPREAD_QUOTE_{spread_id}");
    assert!(
        data_engine
            .clock()
            .borrow()
            .timer_names()
            .iter()
            .any(|name| *name == timer_name)
    );

    advance_clock_and_dispatch(&clock, 0);
    assert!(saver.get_messages().is_empty());

    let quote_a = QuoteTick::new(
        leg_a,
        Price::from("101.00"),
        Price::from("102.00"),
        Quantity::from(5),
        Quantity::from(6),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );

    let quote_b = QuoteTick::new(
        leg_b,
        Price::from("99.00"),
        Price::from("100.00"),
        Quantity::from(7),
        Quantity::from(8),
        UnixNanos::from(2),
        UnixNanos::from(2),
    );
    data_engine.process_data(Data::Quote(quote_a));
    data_engine.process_data(Data::Quote(quote_b));
    assert!(saver.get_messages().is_empty());

    advance_clock_and_dispatch(&clock, 1_000_000_000);

    let spread_quotes = saver.get_messages();
    assert_eq!(spread_quotes.len(), 1);
    assert_eq!(spread_quotes[0].instrument_id, spread_id);
    assert_eq!(spread_quotes[0].bid_price, Price::from("1.00"));
    assert_eq!(spread_quotes[0].ask_price, Price::from("3.00"));
    assert_eq!(spread_quotes[0].bid_size, Quantity::from(5));
    assert_eq!(spread_quotes[0].ask_size, Quantity::from(6));
    assert_eq!(spread_quotes[0].ts_event, UnixNanos::from(1_000_000_000));

    let exchange_quotes = exchange_saver.get_messages();
    assert_eq!(exchange_quotes.len(), 1);
    assert_eq!(exchange_quotes[0], spread_quotes[0]);
}

#[rstest]
fn test_subscribe_spread_quotes_with_zero_interval_publishes_spread_quote(
    data_engine: Rc<RefCell<DataEngine>>,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    client_id: ClientId,
    venue: Venue,
) {
    let mut data_engine = data_engine.borrow_mut();
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        clock,
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let spread = generic_futures_spread();
    let spread_id = spread.id();
    let (leg_a, leg_b) = generic_futures_spread_legs();
    let spread_any = InstrumentAny::FuturesSpread(spread);
    data_engine.process(&spread_any as &dyn Any);

    let (handler, saver) =
        get_typed_message_saving_handler::<QuoteTick>(Some(Ustr::from("spread-quotes")));
    let spread_topic = switchboard::get_quotes_topic(spread_id);
    msgbus::subscribe_quotes(spread_topic.into(), handler, None);
    let (exchange_handler, exchange_saver) =
        get_typed_message_saving_handler::<QuoteTick>(Some(Ustr::from("spread-exchange")));
    msgbus::register_quote_endpoint(
        format!("SimulatedExchange.process_new_quote.{}", spread_id.venue).into(),
        exchange_handler,
    );

    let sub = SubscribeQuotes::new(
        spread_id,
        Some(client_id),
        Some(venue),
        UUID4::new(),
        UnixNanos::default(),
        None,
        Some(spread_quote_zero_interval_params()),
    );
    data_engine.execute(DataCommand::Subscribe(SubscribeCommand::Quotes(sub)));

    let leg_subscriptions: Vec<InstrumentId> = recorder
        .borrow()
        .iter()
        .filter_map(|cmd| match cmd {
            DataCommand::Subscribe(SubscribeCommand::Quotes(cmd)) => {
                Some(cmd.single_instrument_id().unwrap())
            }
            _ => None,
        })
        .collect();

    assert_eq!(leg_subscriptions, vec![leg_a, leg_b]);

    let quote_a = QuoteTick::new(
        leg_a,
        Price::from("101.00"),
        Price::from("102.00"),
        Quantity::from(5),
        Quantity::from(6),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );
    data_engine.process_data(Data::Quote(quote_a));
    assert!(saver.get_messages().is_empty());

    let quote_b = QuoteTick::new(
        leg_b,
        Price::from("99.00"),
        Price::from("100.00"),
        Quantity::from(7),
        Quantity::from(8),
        UnixNanos::from(2),
        UnixNanos::from(2),
    );
    data_engine.process_data(Data::Quote(quote_b));

    let spread_quotes = saver.get_messages();
    assert_eq!(spread_quotes.len(), 1);
    assert_eq!(spread_quotes[0].instrument_id, spread_id);
    assert_eq!(spread_quotes[0].bid_price, Price::from("1.00"));
    assert_eq!(spread_quotes[0].ask_price, Price::from("3.00"));
    assert_eq!(spread_quotes[0].bid_size, Quantity::from(5));
    assert_eq!(spread_quotes[0].ask_size, Quantity::from(6));

    let exchange_quotes = exchange_saver.get_messages();
    assert_eq!(exchange_quotes.len(), 1);
    assert_eq!(exchange_quotes[0], spread_quotes[0]);
}

#[rstest]
#[case::limited(json!(500), false)]
#[case::null(json!(null), true)]
fn test_subscribe_spread_quotes_max_quote_age(
    data_engine: Rc<RefCell<DataEngine>>,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    client_id: ClientId,
    venue: Venue,
    #[case] max_quote_age: serde_json::Value,
    #[case] publishes_stale_leg: bool,
) {
    let mut data_engine = data_engine.borrow_mut();
    let recorder = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        clock,
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let spread = generic_futures_spread();
    let spread_id = spread.id();
    let (leg_a, leg_b) = generic_futures_spread_legs();
    data_engine.process(&InstrumentAny::FuturesSpread(spread) as &dyn Any);

    let (handler, saver) =
        get_typed_message_saving_handler::<QuoteTick>(Some(Ustr::from("spread-quotes-max-age")));
    let spread_topic = switchboard::get_quotes_topic(spread_id);
    msgbus::subscribe_quotes(spread_topic.into(), handler, None);

    let params = serde_json::from_value(json!({
        "aggregate_spread_quotes": true,
        "update_interval_seconds": 0,
        "max_quote_age_ns": max_quote_age,
    }))
    .unwrap();
    let sub = SubscribeQuotes::new(
        spread_id,
        Some(client_id),
        Some(venue),
        UUID4::new(),
        UnixNanos::default(),
        None,
        Some(params),
    );
    data_engine.execute(DataCommand::Subscribe(SubscribeCommand::Quotes(sub)));

    let quote = |id, bid: &str, ask: &str, bid_size, ask_size, ts: u64| {
        QuoteTick::new(
            id,
            Price::from(bid),
            Price::from(ask),
            Quantity::from(bid_size),
            Quantity::from(ask_size),
            ts.into(),
            ts.into(),
        )
    };
    data_engine.process_data(Data::Quote(quote(
        leg_a, "101.00", "102.00", 5_u64, 6_u64, 1_000,
    )));
    data_engine.process_data(Data::Quote(quote(leg_b, "99.00", "100.00", 7, 8, 2_000)));
    data_engine.process_data(Data::Quote(quote(leg_a, "102.00", "103.00", 5, 6, 2_100)));

    let mut expected = vec![quote(spread_id, "2.00", "4.00", 5, 6, 2_100)];
    if publishes_stale_leg {
        expected.insert(0, quote(spread_id, "1.00", "3.00", 5, 6, 2_000));
    }
    assert_eq!(saver.get_messages(), expected);
}

#[rstest]
#[case::update_interval_float((
    "update_interval_seconds",
    json!(5e8),
    "`update_interval_seconds` parameter must be an unsigned 64-bit integer number of seconds"
))]
#[case::update_interval_string((
    "update_interval_seconds",
    json!("500"),
    "`update_interval_seconds` parameter must be an unsigned 64-bit integer number of seconds"
))]
#[case::update_interval_negative((
    "update_interval_seconds",
    json!(-1),
    "`update_interval_seconds` parameter must be an unsigned 64-bit integer number of seconds"
))]
#[case::update_interval_boolean((
    "update_interval_seconds",
    json!(true),
    "`update_interval_seconds` parameter must be an unsigned 64-bit integer number of seconds"
))]
#[case::quote_build_delay_float((
    "quote_build_delay",
    json!(5e8),
    "`quote_build_delay` parameter must be an unsigned 64-bit integer number of microseconds"
))]
#[case::quote_build_delay_string((
    "quote_build_delay",
    json!("500"),
    "`quote_build_delay` parameter must be an unsigned 64-bit integer number of microseconds"
))]
#[case::quote_build_delay_negative((
    "quote_build_delay",
    json!(-1),
    "`quote_build_delay` parameter must be an unsigned 64-bit integer number of microseconds"
))]
#[case::quote_build_delay_boolean((
    "quote_build_delay",
    json!(true),
    "`quote_build_delay` parameter must be an unsigned 64-bit integer number of microseconds"
))]
#[case::disable_vega_float((
    "disable_vega_pricing",
    json!(1.0),
    "`disable_vega_pricing` parameter must be a boolean"
))]
#[case::disable_vega_string((
    "disable_vega_pricing",
    json!("true"),
    "`disable_vega_pricing` parameter must be a boolean"
))]
#[case::disable_vega_negative((
    "disable_vega_pricing",
    json!(-1),
    "`disable_vega_pricing` parameter must be a boolean"
))]
#[case::disable_vega_integer((
    "disable_vega_pricing",
    json!(1),
    "`disable_vega_pricing` parameter must be a boolean"
))]
#[case::vega_timeout_float((
    "vega_pricing_timeout_seconds",
    json!(5e8),
    "`vega_pricing_timeout_seconds` parameter must be an unsigned 64-bit integer number of seconds"
))]
#[case::vega_timeout_string((
    "vega_pricing_timeout_seconds",
    json!("500"),
    "`vega_pricing_timeout_seconds` parameter must be an unsigned 64-bit integer number of seconds"
))]
#[case::vega_timeout_negative((
    "vega_pricing_timeout_seconds",
    json!(-1),
    "`vega_pricing_timeout_seconds` parameter must be an unsigned 64-bit integer number of seconds"
))]
#[case::vega_timeout_boolean((
    "vega_pricing_timeout_seconds",
    json!(true),
    "`vega_pricing_timeout_seconds` parameter must be an unsigned 64-bit integer number of seconds"
))]
#[case::max_quote_age_float((
    "max_quote_age_ns",
    json!(5e8),
    "`max_quote_age_ns` parameter must be an unsigned 64-bit integer number of nanoseconds"
))]
#[case::max_quote_age_string((
    "max_quote_age_ns",
    json!("500"),
    "`max_quote_age_ns` parameter must be an unsigned 64-bit integer number of nanoseconds"
))]
#[case::max_quote_age_negative((
    "max_quote_age_ns",
    json!(-1),
    "`max_quote_age_ns` parameter must be an unsigned 64-bit integer number of nanoseconds"
))]
#[case::max_quote_age_boolean((
    "max_quote_age_ns",
    json!(true),
    "`max_quote_age_ns` parameter must be an unsigned 64-bit integer number of nanoseconds"
))]
#[case::aggregate_string((
    "aggregate_spread_quotes",
    json!("true"),
    "`aggregate_spread_quotes` parameter must be a boolean"
))]
#[case::aggregate_integer((
    "aggregate_spread_quotes",
    json!(1),
    "`aggregate_spread_quotes` parameter must be a boolean"
))]
#[case::update_interval_too_large((
    "update_interval_seconds",
    json!(u64::MAX),
    "`update_interval_seconds` parameter must not exceed i64::MAX nanoseconds"
))]
#[case::quote_build_delay_too_large((
    "quote_build_delay",
    json!(u64::MAX),
    "`quote_build_delay` parameter must not exceed i64::MAX nanoseconds"
))]
#[case::vega_timeout_too_large((
    "vega_pricing_timeout_seconds",
    json!(u64::MAX),
    "`vega_pricing_timeout_seconds` parameter must not exceed i64::MAX nanoseconds"
))]
fn test_subscribe_rejects_invalid_spread_quote_param(
    data_engine: Rc<RefCell<DataEngine>>,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    client_id: ClientId,
    #[case] invalid: (&str, serde_json::Value, &str),
    #[values(false, true)] shared: bool,
    #[values(None, Some("1-MINUTE-BID-INTERNAL"))] bar_spec: Option<&str>,
) {
    let (key, value, expected_error) = invalid;
    let mut data_engine = data_engine.borrow_mut();
    let spread = generic_futures_spread();
    let spread_id = spread.id();
    let venue = spread_id.venue;
    let recorder = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        clock,
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    data_engine.process(&InstrumentAny::FuturesSpread(spread) as &dyn Any);

    let mut fields = json!({
        "aggregate_spread_quotes": true,
        "max_quote_age_ns": 500,
    });
    let valid_params: Params = serde_json::from_value(fields.clone()).unwrap();
    fields[key] = value;
    let invalid_params: Params = serde_json::from_value(fields).unwrap();
    let subscribe_quotes = |params: &Params| {
        SubscribeCommand::Quotes(SubscribeQuotes::new(
            spread_id,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            Some(params.clone()),
        ))
    };

    if shared {
        data_engine
            .execute_subscribe(subscribe_quotes(&valid_params))
            .unwrap();
    }
    let timer_names = |data_engine: &DataEngine| -> Vec<String> {
        let clock = data_engine.clock().borrow();
        clock.timer_names().into_iter().map(String::from).collect()
    };
    let leg_handlers = || {
        let (leg_a, leg_b) = generic_futures_spread_legs();
        [leg_a, leg_b].map(|leg_id| {
            msgbus::exact_subscriber_count_quotes(switchboard::get_quotes_topic(leg_id))
        })
    };
    let commands_before = recorder.borrow().len();
    let timers_before = timer_names(&data_engine);
    let leg_handlers_before = leg_handlers();
    let bars_before = data_engine.subscribed_bars();

    let invalid = if let Some(bar_spec) = bar_spec {
        SubscribeCommand::Bars(SubscribeBars::new(
            BarType::from(format!("{spread_id}-{bar_spec}").as_str()),
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            Some(invalid_params),
        ))
    } else {
        subscribe_quotes(&invalid_params)
    };
    let error = data_engine.execute_subscribe(invalid).unwrap_err();

    assert_eq!(error.to_string(), expected_error);
    assert_eq!(recorder.borrow().len(), commands_before);
    assert_eq!(timer_names(&data_engine), timers_before);
    assert_eq!(leg_handlers(), leg_handlers_before);
    assert_eq!(data_engine.subscribed_bars(), bars_before);

    if shared && bar_spec.is_none() {
        data_engine
            .execute_unsubscribe(&UnsubscribeCommand::Quotes(UnsubscribeQuotes::new(
                spread_id,
                Some(client_id),
                Some(venue),
                UUID4::new(),
                UnixNanos::default(),
                None,
                Some(valid_params),
            )))
            .unwrap();

        assert!(timer_names(&data_engine).is_empty());
    }
}

#[rstest]
fn test_subscribe_spread_quotes_starts_timer_with_largest_durations(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    client_id: ClientId,
    venue: Venue,
) {
    clock
        .borrow_mut()
        .set_time(UnixNanos::from(1_800_000_000_000_000_000));
    let data_engine = create_snapshot_test_engine(Rc::clone(&clock), Rc::clone(&cache));
    let mut data_engine = data_engine.borrow_mut();
    let recorder = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        Rc::clone(&clock),
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );
    let spread = generic_futures_spread();
    let spread_id = spread.id();
    data_engine.process(&InstrumentAny::FuturesSpread(spread) as &dyn Any);
    let params: Params = serde_json::from_value(json!({
        "aggregate_spread_quotes": true,
        "update_interval_seconds": 9_223_372_036_u64,
        "quote_build_delay": 9_223_372_036_854_775_u64,
        "vega_pricing_timeout_seconds": 9_223_372_036_u64,
    }))
    .unwrap();

    data_engine
        .execute_subscribe(SubscribeCommand::Quotes(SubscribeQuotes::new(
            spread_id,
            Some(client_id),
            Some(spread_id.venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            Some(params),
        )))
        .unwrap();

    assert_eq!(clock.borrow().timer_count(), 1);
}

#[rstest]
#[case::trades("1-MINUTE-LAST-INTERNAL", Some("TRADES"))]
#[case::external_bars(
    "5-MINUTE-BID-INTERNAL@1-MINUTE-EXTERNAL",
    Some("1-MINUTE-BID-EXTERNAL")
)]
#[case::internal_bars("5-MINUTE-BID-INTERNAL@1-MINUTE-INTERNAL", None)]
fn test_subscribe_spread_bars_without_aggregated_quotes_ignores_max_quote_age(
    data_engine: Rc<RefCell<DataEngine>>,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    client_id: ClientId,
    venue: Venue,
    #[case] bar_spec: &str,
    #[case] expected_source: Option<&str>,
) {
    let mut data_engine = data_engine.borrow_mut();
    let recorder = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        clock,
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let spread = generic_futures_spread();
    let spread_id = spread.id();
    data_engine.process(&InstrumentAny::FuturesSpread(spread) as &dyn Any);
    let params = serde_json::from_value(json!({
        "aggregate_spread_quotes": true,
        "max_quote_age_ns": 5e8,
    }))
    .unwrap();

    data_engine
        .execute_subscribe(SubscribeCommand::Bars(SubscribeBars::new(
            BarType::from(format!("{spread_id}-{bar_spec}").as_str()),
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            Some(params),
        )))
        .unwrap();

    let sources: Vec<String> = recorder
        .borrow()
        .iter()
        .map(|command| match command {
            DataCommand::Subscribe(SubscribeCommand::Trades(trades)) => {
                format!("{}-TRADES", trades.single_instrument_id().unwrap())
            }
            DataCommand::Subscribe(SubscribeCommand::Bars(bars)) => {
                bars.single_bar_type().unwrap().to_string()
            }
            command => panic!("unexpected command: {command:?}"),
        })
        .collect();
    let expected_sources: Vec<String> = expected_source
        .map(|source| format!("{spread_id}-{source}"))
        .into_iter()
        .collect();
    assert_eq!(sources, expected_sources);
}

#[rstest]
fn test_subscribe_spread_quotes_without_exchange_endpoint_publishes_spread_quote(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    client_id: ClientId,
    venue: Venue,
) {
    let data_engine = create_snapshot_test_engine(Rc::clone(&clock), Rc::clone(&cache));
    let mut data_engine = data_engine.borrow_mut();
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        clock,
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let spread = generic_futures_spread();
    let spread_id = spread.id();
    let (leg_a, leg_b) = generic_futures_spread_legs();
    let spread_any = InstrumentAny::FuturesSpread(spread);
    data_engine.process(&spread_any as &dyn Any);

    let (handler, saver) = get_typed_message_saving_handler::<QuoteTick>(Some(Ustr::from(
        "spread-quotes-no-exchange",
    )));
    let spread_topic = switchboard::get_quotes_topic(spread_id);
    msgbus::subscribe_quotes(spread_topic.into(), handler, None);

    let exchange_endpoint = format!("SimulatedExchange.process_new_quote.{}", spread_id.venue);
    assert!(!msgbus::has_quote_endpoint(
        exchange_endpoint.as_str().into()
    ));

    let sub = SubscribeQuotes::new(
        spread_id,
        Some(client_id),
        Some(venue),
        UUID4::new(),
        UnixNanos::default(),
        None,
        Some(spread_quote_zero_interval_params()),
    );
    data_engine.execute(DataCommand::Subscribe(SubscribeCommand::Quotes(sub)));

    let tap = Rc::new(RecordingSendTap::default());
    msgbus::set_bus_tap(Rc::clone(&tap) as Rc<dyn BusTap>);

    let quote_a = QuoteTick::new(
        leg_a,
        Price::from("101.00"),
        Price::from("102.00"),
        Quantity::from(5),
        Quantity::from(6),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );

    let quote_b = QuoteTick::new(
        leg_b,
        Price::from("99.00"),
        Price::from("100.00"),
        Quantity::from(7),
        Quantity::from(8),
        UnixNanos::from(2),
        UnixNanos::from(2),
    );
    data_engine.process_data(Data::Quote(quote_a));
    data_engine.process_data(Data::Quote(quote_b));

    msgbus::clear_bus_tap();

    let spread_quotes = saver.get_messages();
    assert_eq!(spread_quotes.len(), 1);
    assert_eq!(spread_quotes[0].instrument_id, spread_id);
    assert_eq!(spread_quotes[0].bid_price, Price::from("1.00"));
    assert_eq!(spread_quotes[0].ask_price, Price::from("3.00"));
    assert_eq!(spread_quotes[0].bid_size, Quantity::from(5));
    assert_eq!(spread_quotes[0].ask_size, Quantity::from(6));
    assert!(tap.send_endpoints().is_empty());
}

#[rstest]
fn test_unsubscribe_spread_quotes_stops_default_interval_timer(
    data_engine: Rc<RefCell<DataEngine>>,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    client_id: ClientId,
    venue: Venue,
) {
    let mut data_engine = data_engine.borrow_mut();
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        clock,
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let spread = generic_futures_spread();
    let spread_id = spread.id();
    let spread_any = InstrumentAny::FuturesSpread(spread);
    data_engine.process(&spread_any as &dyn Any);

    let params = spread_quote_default_interval_params();

    let sub = SubscribeQuotes::new(
        spread_id,
        Some(client_id),
        Some(venue),
        UUID4::new(),
        UnixNanos::default(),
        None,
        Some(params.clone()),
    );
    data_engine.execute(DataCommand::Subscribe(SubscribeCommand::Quotes(sub)));

    let timer_name = format!("SPREAD_QUOTE_{spread_id}");
    assert!(
        data_engine
            .clock()
            .borrow()
            .timer_names()
            .iter()
            .any(|name| *name == timer_name)
    );

    let unsub = UnsubscribeQuotes::new(
        spread_id,
        Some(client_id),
        Some(venue),
        UUID4::new(),
        UnixNanos::default(),
        None,
        Some(params),
    );
    data_engine.execute(DataCommand::Unsubscribe(UnsubscribeCommand::Quotes(unsub)));

    let (leg_a, leg_b) = generic_futures_spread_legs();
    assert!(data_engine.clock().borrow().timer_names().is_empty());
    assert_eq!(
        msgbus::exact_subscriber_count_quotes(switchboard::get_quotes_topic(leg_a)),
        0
    );
    assert_eq!(
        msgbus::exact_subscriber_count_quotes(switchboard::get_quotes_topic(leg_b)),
        0
    );
}

#[rstest]
fn test_unsubscribe_spread_quotes_removes_leg_handlers(
    data_engine: Rc<RefCell<DataEngine>>,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    client_id: ClientId,
    venue: Venue,
) {
    let mut data_engine = data_engine.borrow_mut();
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        clock,
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let spread = generic_futures_spread();
    let spread_id = spread.id();
    let (leg_a, leg_b) = generic_futures_spread_legs();
    let spread_any = InstrumentAny::FuturesSpread(spread);
    data_engine.process(&spread_any as &dyn Any);

    let (handler, saver) =
        get_typed_message_saving_handler::<QuoteTick>(Some(Ustr::from("spread-quotes")));
    let spread_topic = switchboard::get_quotes_topic(spread_id);
    msgbus::subscribe_quotes(spread_topic.into(), handler, None);

    let params = spread_quote_params();

    let sub = SubscribeQuotes::new(
        spread_id,
        Some(client_id),
        Some(venue),
        UUID4::new(),
        UnixNanos::default(),
        None,
        Some(params.clone()),
    );
    data_engine.execute(DataCommand::Subscribe(SubscribeCommand::Quotes(sub)));
    recorder.borrow_mut().clear();

    let unsub = UnsubscribeQuotes::new(
        spread_id,
        Some(client_id),
        Some(venue),
        UUID4::new(),
        UnixNanos::default(),
        None,
        Some(params),
    );
    data_engine.execute(DataCommand::Unsubscribe(UnsubscribeCommand::Quotes(unsub)));

    let leg_unsubscriptions: Vec<InstrumentId> = recorder
        .borrow()
        .iter()
        .filter_map(|cmd| match cmd {
            DataCommand::Unsubscribe(UnsubscribeCommand::Quotes(cmd)) => {
                Some(cmd.single_instrument_id().unwrap())
            }
            _ => None,
        })
        .collect();

    assert_eq!(leg_unsubscriptions, vec![leg_a, leg_b]);

    let quote_a = QuoteTick::new(
        leg_a,
        Price::from("101.00"),
        Price::from("102.00"),
        Quantity::from(5),
        Quantity::from(6),
        UnixNanos::from(1),
        UnixNanos::from(1),
    );

    let quote_b = QuoteTick::new(
        leg_b,
        Price::from("99.00"),
        Price::from("100.00"),
        Quantity::from(7),
        Quantity::from(8),
        UnixNanos::from(2),
        UnixNanos::from(2),
    );
    data_engine.process_data(Data::Quote(quote_a));
    data_engine.process_data(Data::Quote(quote_b));

    assert!(saver.get_messages().is_empty());
}

#[rstest]
fn test_unsubscribe_quotes_with_non_boolean_spread_flag_reaches_client(
    data_engine: Rc<RefCell<DataEngine>>,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    client_id: ClientId,
    venue: Venue,
    #[values(serde_json::json!("true"), serde_json::json!(1))] flag: serde_json::Value,
) {
    let mut data_engine = data_engine.borrow_mut();
    let recorder = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        clock,
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );
    let (instrument_id, _) = generic_futures_spread_legs();
    data_engine
        .execute_subscribe(SubscribeCommand::Quotes(SubscribeQuotes::new(
            instrument_id,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        )))
        .unwrap();
    let params: Params = serde_json::from_value(json!({"aggregate_spread_quotes": flag})).unwrap();

    let result =
        data_engine.execute_unsubscribe(&UnsubscribeCommand::Quotes(UnsubscribeQuotes::new(
            instrument_id,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            Some(params),
        )));

    let commands = recorder.borrow();
    let [
        DataCommand::Subscribe(SubscribeCommand::Quotes(_)),
        DataCommand::Unsubscribe(UnsubscribeCommand::Quotes(released)),
    ] = commands.as_slice()
    else {
        panic!("expected the client to receive the release, was {commands:?} after {result:?}");
    };
    assert_eq!(released.instrument_ids, vec![instrument_id]);
    assert_eq!(released.client_id, Some(client_id));
    result.unwrap();
}

#[rstest]
fn test_spread_quotes_release_after_final_owner_with_first_route(
    data_engine: Rc<RefCell<DataEngine>>,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    client_id: ClientId,
    venue: Venue,
) {
    let mut data_engine = data_engine.borrow_mut();
    let recorder = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        clock,
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );
    let spread = generic_futures_spread();
    let spread_id = spread.id();
    let (leg_a, leg_b) = generic_futures_spread_legs();
    data_engine.process(&InstrumentAny::FuturesSpread(spread) as &dyn Any);
    let mut first_params = IndexMap::clone(&spread_quote_params());
    first_params.insert("owner".to_string(), serde_json::json!(1));
    let first_params = Params::new(first_params);
    let mut second_params = IndexMap::clone(&spread_quote_params());
    second_params.insert("owner".to_string(), serde_json::json!(2));
    let second_params = Params::new(second_params);

    for params in [first_params.clone(), second_params.clone()] {
        data_engine.execute(DataCommand::Subscribe(SubscribeCommand::Quotes(
            SubscribeQuotes::new(
                spread_id,
                Some(client_id),
                Some(venue),
                UUID4::new(),
                UnixNanos::default(),
                None,
                Some(params),
            ),
        )));
    }

    assert_eq!(recorder.borrow().len(), 2);

    let unsubscribe = |params| {
        DataCommand::Unsubscribe(UnsubscribeCommand::Quotes(UnsubscribeQuotes::new(
            spread_id,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            Some(params),
        )))
    };

    data_engine.execute(unsubscribe(second_params.clone()));
    assert_eq!(recorder.borrow().len(), 2);
    assert_eq!(
        msgbus::exact_subscriber_count_quotes(switchboard::get_quotes_topic(leg_a)),
        1,
    );
    assert_eq!(
        msgbus::exact_subscriber_count_quotes(switchboard::get_quotes_topic(leg_b)),
        1,
    );

    data_engine.execute(unsubscribe(second_params));

    let recorded = recorder.borrow();

    let released = recorded
        .iter()
        .filter_map(|command| match command {
            DataCommand::Unsubscribe(UnsubscribeCommand::Quotes(command)) => Some(command),
            _ => None,
        })
        .collect::<Vec<_>>();

    assert_eq!(released.len(), 2);
    assert_eq!(released[0].instrument_ids, vec![leg_a]);
    assert_eq!(released[1].instrument_ids, vec![leg_b]);
    assert_eq!(released[0].params.as_ref(), Some(&first_params));
    assert_eq!(released[1].params.as_ref(), Some(&first_params));
    assert_eq!(
        msgbus::exact_subscriber_count_quotes(switchboard::get_quotes_topic(leg_a)),
        0,
    );
    assert_eq!(
        msgbus::exact_subscriber_count_quotes(switchboard::get_quotes_topic(leg_b)),
        0,
    );
}

#[rstest]
fn test_shared_spread_quotes_retry_failed_leg(
    data_engine: Rc<RefCell<DataEngine>>,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    client_id: ClientId,
    venue: Venue,
) {
    let mut data_engine = data_engine.borrow_mut();
    let recorder = Rc::new(RefCell::new(Vec::new()));
    register_failing_subscribe_client(
        clock,
        cache,
        client_id,
        venue,
        &recorder,
        MockSubscribeFailure::Quotes,
        &mut data_engine,
    );
    let spread = generic_futures_spread();
    let spread_id = spread.id();
    let (leg_a, leg_b) = generic_futures_spread_legs();
    data_engine.process(&InstrumentAny::FuturesSpread(spread) as &dyn Any);
    let first_command_id = UUID4::new();

    let subscribe = |command_id| {
        DataCommand::Subscribe(SubscribeCommand::Quotes(SubscribeQuotes::new(
            spread_id,
            Some(client_id),
            Some(venue),
            command_id,
            UnixNanos::from(1),
            None,
            Some(spread_quote_params()),
        )))
    };

    data_engine.execute(subscribe(first_command_id));
    assert_eq!(recorder.borrow().len(), 1);

    data_engine.execute(subscribe(UUID4::new()));

    let recorded = recorder.borrow();

    let commands = recorded
        .iter()
        .map(|command| match command {
            DataCommand::Subscribe(SubscribeCommand::Quotes(command)) => command,
            other => panic!("expected a quote subscription, was {other:?}"),
        })
        .collect::<Vec<_>>();

    assert_eq!(commands.len(), 2);
    assert_eq!(commands[0].instrument_ids, vec![leg_b]);
    assert_eq!(commands[1].instrument_ids, vec![leg_a]);

    for command in commands {
        assert_eq!(command.client_id, Some(client_id));
        assert_eq!(command.venue, Some(venue));
        assert_eq!(command.ts_init, UnixNanos::from(1));
        assert_eq!(command.correlation_id, Some(first_command_id));
        assert_eq!(
            command.params,
            Some(client_subscription_params(spread_quote_params())),
        );
    }

    drop(recorded);

    let unsubscribe = || {
        DataCommand::Unsubscribe(UnsubscribeCommand::Quotes(UnsubscribeQuotes::new(
            spread_id,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::from(2),
            None,
            Some(spread_quote_params()),
        )))
    };

    data_engine.execute(unsubscribe());
    assert_eq!(recorder.borrow().len(), 2);
    data_engine.execute(unsubscribe());

    let recorded = recorder.borrow();

    let commands = recorded
        .iter()
        .filter_map(|command| match command {
            DataCommand::Unsubscribe(UnsubscribeCommand::Quotes(command)) => Some(command),
            _ => None,
        })
        .collect::<Vec<_>>();

    assert_eq!(commands.len(), 2);
    assert_eq!(commands[0].instrument_ids, vec![leg_a]);
    assert_eq!(commands[1].instrument_ids, vec![leg_b]);

    for command in commands {
        assert_eq!(command.client_id, Some(client_id));
        assert_eq!(command.venue, Some(venue));
        assert_eq!(command.ts_init, UnixNanos::from(2));
        assert_eq!(command.correlation_id, Some(first_command_id));
        assert_eq!(command.params, Some(spread_quote_params()));
    }
}

#[rstest]
fn test_spread_quotes_retain_existing_leg_sources(
    data_engine: Rc<RefCell<DataEngine>>,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    client_id: ClientId,
    venue: Venue,
) {
    let mut data_engine = data_engine.borrow_mut();
    let recorder = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        clock,
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );
    let spread = generic_futures_spread();
    let spread_id = spread.id();
    let (leg_a, leg_b) = generic_futures_spread_legs();
    data_engine.process(&InstrumentAny::FuturesSpread(spread) as &dyn Any);
    let params = spread_quote_params();
    let spread_command_id = UUID4::new();

    for leg_id in [leg_a, leg_b] {
        data_engine.execute(DataCommand::Subscribe(SubscribeCommand::Quotes(
            SubscribeQuotes::new(
                leg_id,
                Some(client_id),
                Some(venue),
                UUID4::new(),
                UnixNanos::from(1),
                None,
                Some(params.clone()),
            ),
        )));
    }

    data_engine.execute(DataCommand::Subscribe(SubscribeCommand::Quotes(
        SubscribeQuotes::new(
            spread_id,
            Some(client_id),
            Some(venue),
            spread_command_id,
            UnixNanos::from(2),
            None,
            Some(params.clone()),
        ),
    )));
    assert_eq!(recorder.borrow().len(), 2);

    for leg_id in [leg_a, leg_b] {
        data_engine.execute(DataCommand::Unsubscribe(UnsubscribeCommand::Quotes(
            UnsubscribeQuotes::new(
                leg_id,
                Some(client_id),
                Some(venue),
                UUID4::new(),
                UnixNanos::from(3),
                None,
                Some(params.clone()),
            ),
        )));
    }

    assert_eq!(recorder.borrow().len(), 2);

    data_engine.execute(DataCommand::Unsubscribe(UnsubscribeCommand::Quotes(
        UnsubscribeQuotes::new(
            spread_id,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::from(4),
            None,
            Some(params.clone()),
        ),
    )));

    let recorded = recorder.borrow();

    let commands = recorded
        .iter()
        .filter_map(|command| match command {
            DataCommand::Unsubscribe(UnsubscribeCommand::Quotes(command)) => Some(command),
            _ => None,
        })
        .collect::<Vec<_>>();

    assert_eq!(commands.len(), 2);
    assert_eq!(commands[0].instrument_ids, vec![leg_a]);
    assert_eq!(commands[1].instrument_ids, vec![leg_b]);

    for command in commands {
        assert_eq!(command.client_id, Some(client_id));
        assert_eq!(command.venue, Some(venue));
        assert_eq!(command.ts_init, UnixNanos::from(4));
        assert_eq!(command.correlation_id, Some(spread_command_id));
        assert_eq!(command.params, Some(params.clone()));
    }
}

#[rstest]
fn test_reset_stops_spread_quote_timer_and_removes_leg_handlers(
    data_engine: Rc<RefCell<DataEngine>>,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    client_id: ClientId,
    venue: Venue,
) {
    let mut data_engine = data_engine.borrow_mut();
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        clock,
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let spread = generic_futures_spread();
    let spread_id = spread.id();
    let (leg_a, leg_b) = generic_futures_spread_legs();
    let spread_any = InstrumentAny::FuturesSpread(spread);
    data_engine.process(&spread_any as &dyn Any);

    let sub = SubscribeQuotes::new(
        spread_id,
        Some(client_id),
        Some(venue),
        UUID4::new(),
        UnixNanos::default(),
        None,
        Some(spread_quote_default_interval_params()),
    );
    data_engine.execute(DataCommand::Subscribe(SubscribeCommand::Quotes(sub)));

    let timer_name = format!("SPREAD_QUOTE_{spread_id}");
    assert!(
        data_engine
            .clock()
            .borrow()
            .timer_names()
            .iter()
            .any(|name| *name == timer_name)
    );

    data_engine.reset();

    assert!(data_engine.clock().borrow().timer_names().is_empty());
    assert_eq!(
        msgbus::exact_subscriber_count_quotes(switchboard::get_quotes_topic(leg_a)),
        0
    );
    assert_eq!(
        msgbus::exact_subscriber_count_quotes(switchboard::get_quotes_topic(leg_b)),
        0
    );
}

#[rstest]
fn test_dispose_stops_spread_quotes_and_removes_book_updaters(
    data_engine: Rc<RefCell<DataEngine>>,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    client_id: ClientId,
    venue: Venue,
) {
    let mut data_engine = data_engine.borrow_mut();
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        clock,
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let spread = generic_futures_spread();
    let spread_id = spread.id();
    let (leg_a, leg_b) = generic_futures_spread_legs();
    let spread_any = InstrumentAny::FuturesSpread(spread);
    data_engine.process(&spread_any as &dyn Any);

    let quotes = SubscribeQuotes::new(
        spread_id,
        Some(client_id),
        Some(venue),
        UUID4::new(),
        UnixNanos::default(),
        None,
        Some(spread_quote_default_interval_params()),
    );
    data_engine.execute(DataCommand::Subscribe(SubscribeCommand::Quotes(quotes)));
    let deltas = SubscribeBookDeltas::new(
        leg_a,
        BookType::L2_MBP,
        Some(client_id),
        Some(venue),
        UUID4::new(),
        UnixNanos::default(),
        None,
        true,
        None,
        None,
    );
    data_engine.execute(DataCommand::Subscribe(SubscribeCommand::BookDeltas(deltas)));
    let deltas_topic = switchboard::get_book_deltas_topic(leg_a);
    assert_eq!(msgbus::subscriber_count_deltas(deltas_topic), 1);
    assert_eq!(data_engine.clock().borrow().timer_names().len(), 1);

    data_engine.dispose();

    assert!(data_engine.clock().borrow().timer_names().is_empty());
    assert_eq!(
        msgbus::exact_subscriber_count_quotes(switchboard::get_quotes_topic(leg_a)),
        0
    );
    assert_eq!(
        msgbus::exact_subscriber_count_quotes(switchboard::get_quotes_topic(leg_b)),
        0
    );
    assert_eq!(msgbus::subscriber_count_deltas(deltas_topic), 0);
}

#[rstest]
#[case::on_timer(spread_quote_default_interval_params(), false)]
#[case::on_leg_quote(spread_quote_params(), true)]
fn test_dispose_from_spread_quote_subscriber(
    #[case] params: Params,
    #[case] publishes_on_leg_quote: bool,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    client_id: ClientId,
    venue: Venue,
) {
    let data_engine = create_snapshot_test_engine(Rc::clone(&clock), Rc::clone(&cache));
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        Rc::clone(&clock),
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine.borrow_mut(),
    );

    let spread = generic_futures_spread();
    let spread_id = spread.id();
    let (leg_a, leg_b) = generic_futures_spread_legs();
    let spread_any = InstrumentAny::FuturesSpread(spread);
    data_engine.borrow_mut().process(&spread_any as &dyn Any);

    let disposals = Rc::new(Cell::new(0));
    let handler = TypedHandler::from({
        let data_engine = Rc::clone(&data_engine);
        let disposals = Rc::clone(&disposals);
        move |_: &QuoteTick| {
            disposals.set(disposals.get() + 1);
            data_engine.borrow_mut().dispose();
        }
    });
    msgbus::subscribe_quotes(
        switchboard::get_quotes_topic(spread_id).into(),
        handler,
        None,
    );

    let quotes = SubscribeQuotes::new(
        spread_id,
        Some(client_id),
        Some(venue),
        UUID4::new(),
        UnixNanos::default(),
        None,
        Some(params),
    );
    let deltas = SubscribeBookDeltas::new(
        leg_a,
        BookType::L2_MBP,
        Some(client_id),
        Some(venue),
        UUID4::new(),
        UnixNanos::default(),
        None,
        true,
        None,
        None,
    );
    data_engine
        .borrow_mut()
        .execute(DataCommand::Subscribe(SubscribeCommand::Quotes(quotes)));
    data_engine
        .borrow_mut()
        .execute(DataCommand::Subscribe(SubscribeCommand::BookDeltas(deltas)));

    let leg_quotes =
        [(leg_a, "101.00", "102.00"), (leg_b, "99.00", "100.00")].map(|(leg_id, bid, ask)| {
            QuoteTick::new(
                leg_id,
                Price::from(bid),
                Price::from(ask),
                Quantity::from(5),
                Quantity::from(6),
                UnixNanos::from(1),
                UnixNanos::from(1),
            )
        });

    // The engine is borrowed while it processes a leg quote, so a quote which reaches the
    // subscriber from inside a leg handler is published on the bus
    let publish_leg_quotes = || {
        for quote in &leg_quotes {
            msgbus::publish_quote(switchboard::get_quotes_topic(quote.instrument_id), quote);
        }
    };

    publish_leg_quotes();
    assert_eq!(disposals.get(), usize::from(publishes_on_leg_quote));
    advance_clock_and_dispatch(&clock, 2_000_000_000);

    assert_eq!(disposals.get(), 1);
    assert!(clock.borrow().timer_names().is_empty());

    for leg_id in [leg_a, leg_b] {
        let topic = switchboard::get_quotes_topic(leg_id);
        assert_eq!(msgbus::exact_subscriber_count_quotes(topic), 0);
    }
    let deltas_topic = switchboard::get_book_deltas_topic(leg_a);
    assert_eq!(msgbus::subscriber_count_deltas(deltas_topic), 0);

    publish_leg_quotes();
    advance_clock_and_dispatch(&clock, 2_000_000_000);
    assert_eq!(disposals.get(), 1);
}

pub(super) fn generic_futures_spread() -> FuturesSpread {
    let mut spread = futures_spread_es();
    spread.id = generic_futures_spread_id();
    spread
}

fn generic_futures_spread_id() -> InstrumentId {
    InstrumentId::from("(1)ESM4___((1))ESU4.GLBX")
}

pub(super) fn generic_futures_spread_legs() -> (InstrumentId, InstrumentId) {
    (
        InstrumentId::from("ESM4.GLBX"),
        InstrumentId::from("ESU4.GLBX"),
    )
}

fn spread_quote_params() -> Params {
    serde_json::from_value(json!({
        "aggregate_spread_quotes": true,
        "update_interval_seconds": null,
    }))
    .unwrap()
}

fn spread_quote_default_interval_params() -> Params {
    serde_json::from_value(json!({
        "aggregate_spread_quotes": true,
    }))
    .unwrap()
}

fn spread_quote_zero_interval_params() -> Params {
    serde_json::from_value(json!({
        "aggregate_spread_quotes": true,
        "update_interval_seconds": 0,
    }))
    .unwrap()
}

#[derive(Default)]
struct RecordingSendTap {
    endpoints: Rc<RefCell<Vec<String>>>,
}

impl RecordingSendTap {
    fn send_endpoints(&self) -> Vec<String> {
        self.endpoints.borrow().clone()
    }
}

impl BusTap for RecordingSendTap {
    fn on_publish(&self, _topic: MStr<Topic>, _message: &dyn Any) {}

    fn on_send(&self, endpoint: MStr<Endpoint>, _message: &dyn Any) {
        self.endpoints.borrow_mut().push(endpoint.to_string());
    }
}
