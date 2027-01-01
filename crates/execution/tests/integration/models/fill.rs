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

use nautilus_core::correctness::CorrectnessError;
use nautilus_execution::models::fill::{
    BestPriceFillModel, CompetitionAwareFillModel, DefaultFillModel, FillModel, FillModelAny,
    FillModelHandle, LimitOrderPartialFillModel, MarketHoursFillModel, OneTickSlippageFillModel,
    ProbabilisticFillModel, SizeAwareFillModel, ThreeTierFillModel, TwoTierFillModel,
    VolumeSensitiveFillModel,
};
use nautilus_model::{
    enums::{OrderSide, OrderType},
    instruments::{
        Instrument, InstrumentAny,
        stubs::{audusd_sim, binary_option, crypto_perpetual_ethusdt},
    },
    orders::builder::OrderTestBuilder,
    types::{Price, Quantity},
};
use rstest::{fixture, rstest};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

#[fixture]
fn fill_model() -> DefaultFillModel {
    let seed = 42;
    DefaultFillModel::new(0.5, 0.1, Some(seed)).unwrap()
}

#[rstest]
fn test_fill_model_display(fill_model: DefaultFillModel) {
    assert_eq!(
        format!("{fill_model}"),
        "DefaultFillModel(prob_fill_on_limit=0.5, prob_slippage=0.1)"
    );
}

#[rstest]
fn test_fill_model_param_prob_fill_on_limit_error() {
    let error = DefaultFillModel::new(1.1, 0.1, None).unwrap_err();

    assert_eq!(
        error.downcast_ref::<CorrectnessError>(),
        Some(&CorrectnessError::OutOfRange {
            param: "prob_fill_on_limit".to_string(),
            min: "0".to_string(),
            max: "1".to_string(),
            value: "1.1".to_string(),
            type_name: "f64",
        })
    );
    assert_eq!(
        error.to_string(),
        "invalid f64 for 'prob_fill_on_limit' not in range [0, 1], was 1.1"
    );
}

#[rstest]
fn test_fill_model_param_prob_slippage_error() {
    let error = DefaultFillModel::new(0.5, 1.1, None).unwrap_err();

    assert_eq!(
        error.downcast_ref::<CorrectnessError>(),
        Some(&CorrectnessError::OutOfRange {
            param: "prob_slippage".to_string(),
            min: "0".to_string(),
            max: "1".to_string(),
            value: "1.1".to_string(),
            type_name: "f64",
        })
    );
    assert_eq!(
        error.to_string(),
        "invalid f64 for 'prob_slippage' not in range [0, 1], was 1.1"
    );
}

#[rstest]
#[case(f64::NAN, "NaN")]
#[case(f64::INFINITY, "inf")]
#[case(f64::NEG_INFINITY, "-inf")]
fn test_competition_aware_fill_model_rejects_non_finite_liquidity_factor(
    #[case] value: f64,
    #[case] expected_value: &str,
) {
    let error = CompetitionAwareFillModel::new(1.0, 0.0, None, value).unwrap_err();

    assert_eq!(
        error.downcast_ref::<CorrectnessError>(),
        Some(&CorrectnessError::InvalidValue {
            param: "liquidity_factor".to_string(),
            value: expected_value.to_string(),
            type_name: "f64",
        })
    );
}

#[rstest]
#[case(-0.1, "-0.1")]
#[case(1.1, "1.1")]
fn test_competition_aware_fill_model_rejects_out_of_range_liquidity_factor(
    #[case] value: f64,
    #[case] expected_value: &str,
) {
    let error = CompetitionAwareFillModel::new(1.0, 0.0, None, value).unwrap_err();

    assert_eq!(
        error.downcast_ref::<CorrectnessError>(),
        Some(&CorrectnessError::OutOfRange {
            param: "liquidity_factor".to_string(),
            min: "0".to_string(),
            max: "1".to_string(),
            value: expected_value.to_string(),
            type_name: "f64",
        })
    );
}

#[rstest]
#[case(f64::NAN, "NaN")]
#[case(f64::INFINITY, "inf")]
#[case(f64::NEG_INFINITY, "-inf")]
fn test_volume_sensitive_fill_model_rejects_non_finite_volume(
    #[case] volume: f64,
    #[case] expected_value: &str,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let mut model = VolumeSensitiveFillModel::default();
    model.set_recent_volume(volume);

    let error = model
        .get_orderbook_for_fill_simulation(
            &instrument,
            &order,
            Some(Price::from("0.80000")),
            Some(Price::from("0.80010")),
        )
        .unwrap_err();

    assert_eq!(
        error.downcast_ref::<CorrectnessError>(),
        Some(&CorrectnessError::InvalidValue {
            param: "recent_volume".to_string(),
            value: expected_value.to_string(),
            type_name: "f64",
        })
    );
}

#[rstest]
fn test_volume_sensitive_fill_model_rejects_negative_volume() {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let mut model = VolumeSensitiveFillModel::default();
    model.set_recent_volume(-1.0);

    let error = model
        .get_orderbook_for_fill_simulation(
            &instrument,
            &order,
            Some(Price::from("0.80000")),
            Some(Price::from("0.80010")),
        )
        .unwrap_err();

    assert_eq!(
        error.downcast_ref::<CorrectnessError>(),
        Some(&CorrectnessError::NegativeValue {
            param: "recent_volume".to_string(),
            value: "-1".to_string(),
            type_name: "f64",
        })
    );
}

#[rstest]
fn test_volume_sensitive_fill_model_rejects_volume_above_quantity_range() {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let mut model = VolumeSensitiveFillModel::default();
    model.set_recent_volume(100_000_000_000_000_000.0);

    let error = model
        .get_orderbook_for_fill_simulation(
            &instrument,
            &order,
            Some(Price::from("0.80000")),
            Some(Price::from("0.80010")),
        )
        .unwrap_err();

    assert!(matches!(
        error.downcast_ref::<CorrectnessError>(),
        Some(CorrectnessError::PredicateViolation { message })
            if message.contains("QuantityRaw") || message.contains("QUANTITY_RAW_MAX")
    ));
}

#[rstest]
#[case(0.0, Quantity::from(1))]
#[case(0.5, Quantity::from(500))]
#[case(1.0, Quantity::from(1_000))]
fn test_competition_aware_fill_model_builds_expected_liquidity(
    #[case] liquidity_factor: f64,
    #[case] expected_size: Quantity,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let best_bid = Price::from("0.80000");
    let best_ask = Price::from("0.80010");
    let mut model = CompetitionAwareFillModel::new(1.0, 0.0, None, liquidity_factor).unwrap();

    let book = model
        .get_orderbook_for_fill_simulation(&instrument, &order, Some(best_bid), Some(best_ask))
        .unwrap()
        .unwrap();

    assert_eq!(book.best_bid_price(), Some(best_bid));
    assert_eq!(book.best_ask_price(), Some(best_ask));
    assert_eq!(book.best_bid_size(), Some(expected_size));
    assert_eq!(book.best_ask_size(), Some(expected_size));
}

#[rstest]
fn test_competition_aware_fill_model_preserves_instrument_size_precision() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let best_bid = Price::from("2000.00");
    let best_ask = Price::from("2000.01");
    let mut model = CompetitionAwareFillModel::new(1.0, 0.0, None, 0.001234).unwrap();

    let book = model
        .get_orderbook_for_fill_simulation(&instrument, &order, Some(best_bid), Some(best_ask))
        .unwrap()
        .unwrap();

    assert_eq!(book.best_bid_price(), Some(best_bid));
    assert_eq!(book.best_ask_price(), Some(best_ask));
    assert_eq!(book.best_bid_size(), Some(Quantity::from("1.234")));
    assert_eq!(book.best_ask_size(), Some(Quantity::from("1.234")));
}

#[rstest]
fn test_volume_sensitive_fill_model_builds_expected_liquidity() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let best_bid = Price::from("2000.00");
    let best_ask = Price::from("2000.01");
    let mut model = VolumeSensitiveFillModel::default();
    model.set_recent_volume(5.678);

    let book = model
        .get_orderbook_for_fill_simulation(&instrument, &order, Some(best_bid), Some(best_ask))
        .unwrap()
        .unwrap();

    assert_eq!(book.best_bid_price(), Some(best_bid));
    assert_eq!(book.best_ask_price(), Some(best_ask));
    assert_eq!(book.best_bid_size(), Some(Quantity::from("1.420")));
    assert_eq!(book.best_ask_size(), Some(Quantity::from("1.420")));
}

#[rstest]
fn test_fill_model_is_limit_filled(mut fill_model: DefaultFillModel) {
    // Fixed seed makes this deterministic
    let result = fill_model.is_limit_filled().unwrap();
    assert!(!result);
}

#[rstest]
fn test_fill_model_is_slipped(mut fill_model: DefaultFillModel) {
    // Fixed seed makes this deterministic
    let result = fill_model.is_slipped().unwrap();
    assert!(!result);
}

#[rstest]
fn test_default_fill_model_returns_none() {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    let mut model = DefaultFillModel::default();
    let result = model
        .get_orderbook_for_fill_simulation(
            &instrument,
            &order,
            Some(Price::from("0.80000")),
            Some(Price::from("0.80010")),
        )
        .unwrap();
    assert!(result.is_none());
}

#[rstest]
fn test_best_price_fill_model_returns_book() {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    let mut model = BestPriceFillModel::default();
    let result = model
        .get_orderbook_for_fill_simulation(
            &instrument,
            &order,
            Some(Price::from("0.80000")),
            Some(Price::from("0.80010")),
        )
        .unwrap();
    assert!(result.is_some());
    let book = result.unwrap();
    assert_eq!(book.best_bid_price().unwrap(), Price::from("0.80000"));
    assert_eq!(book.best_ask_price().unwrap(), Price::from("0.80010"));
}

#[rstest]
#[case::buy_inside_spread(OrderSide::Buy, "0.80005", Some(("0.80000", "0.80005")))]
#[case::buy_at_bid(OrderSide::Buy, "0.80000", Some(("0.80000", "0.80000")))]
#[case::buy_crossing(OrderSide::Buy, "0.80020", Some(("0.80000", "0.80010")))]
#[case::buy_passive(OrderSide::Buy, "0.79990", None)]
#[case::sell_inside_spread(OrderSide::Sell, "0.80005", Some(("0.80005", "0.80010")))]
#[case::sell_at_ask(OrderSide::Sell, "0.80010", Some(("0.80010", "0.80010")))]
#[case::sell_crossing(OrderSide::Sell, "0.79990", Some(("0.80000", "0.80010")))]
#[case::sell_passive(OrderSide::Sell, "0.80020", None)]
fn test_best_price_fill_model_limit_book(
    #[case] side: OrderSide,
    #[case] limit_price: &str,
    #[case] expected_touch: Option<(&str, &str)>,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(side)
        .price(Price::from(limit_price))
        .quantity(Quantity::from(100_000))
        .build();

    let mut model = BestPriceFillModel::default();
    let book = model
        .get_orderbook_for_fill_simulation(
            &instrument,
            &order,
            Some(Price::from("0.80000")),
            Some(Price::from("0.80010")),
        )
        .unwrap();

    let touch = book.map(|book| {
        (
            book.best_bid_price().unwrap(),
            book.best_ask_price().unwrap(),
        )
    });

    let expected_touch = expected_touch.map(|(bid, ask)| (Price::from(bid), Price::from(ask)));
    assert_eq!(touch, expected_touch);
}

#[rstest]
fn test_one_tick_slippage_fill_model_skips_levels_outside_price_limits() {
    let mut option = binary_option();
    option.min_price = Some(Price::from("0.001"));
    option.max_price = Some(Price::from("0.999"));
    let instrument = InstrumentAny::BinaryOption(option);
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("10.00"))
        .build();

    let mut model = OneTickSlippageFillModel::default();
    let book = model
        .get_orderbook_for_fill_simulation(
            &instrument,
            &order,
            Some(Price::from("0.001")),
            Some(Price::from("0.999")),
        )
        .unwrap()
        .unwrap();

    assert_eq!(book.best_bid_price(), None);
    assert_eq!(book.best_ask_price(), None);
}

#[rstest]
fn test_fill_model_tolerates_probabilities_within_validation_epsilon() {
    let mut model = DefaultFillModel::new(1.0 + f64::EPSILON, 0.3 - 0.1 - 0.2, Some(1)).unwrap();

    assert!(model.is_limit_filled().unwrap());
    assert!(!model.is_slipped().unwrap());
}

#[rstest]
fn test_one_tick_slippage_fill_model() {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    let tick = instrument.price_increment();
    let best_bid = Price::from("0.80000");
    let best_ask = Price::from("0.80010");

    let mut model = OneTickSlippageFillModel::default();
    let result = model
        .get_orderbook_for_fill_simulation(&instrument, &order, Some(best_bid), Some(best_ask))
        .unwrap();
    assert!(result.is_some());
    let book = result.unwrap();

    assert_eq!(book.best_bid_price().unwrap(), best_bid - tick);
    assert_eq!(book.best_ask_price().unwrap(), best_ask + tick);
}

#[rstest]
fn test_probabilistic_fill_model_seeded_books() {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(17))
        .build();
    let mut model = ProbabilisticFillModel::new(0.5, 0.1, Some(42)).unwrap();
    for (bid, ask) in [
        (dec!(0.79999), dec!(0.80011)),
        (dec!(0.79999), dec!(0.80011)),
        (dec!(0.79999), dec!(0.80011)),
        (dec!(0.80000), dec!(0.80010)),
        (dec!(0.80000), dec!(0.80010)),
        (dec!(0.80000), dec!(0.80010)),
        (dec!(0.79999), dec!(0.80011)),
        (dec!(0.79999), dec!(0.80011)),
    ] {
        let book = model
            .get_orderbook_for_fill_simulation(
                &instrument,
                &order,
                Some(Price::from("0.80000")),
                Some(Price::from("0.80010")),
            )
            .unwrap()
            .unwrap();

        assert_eq!(
            book.bids_as_map(None).into_iter().collect::<Vec<_>>(),
            vec![(bid, dec!(10_000_000_000))]
        );
        assert_eq!(
            book.asks_as_map(None).into_iter().collect::<Vec<_>>(),
            vec![(ask, dec!(10_000_000_000))]
        );
    }
}

#[rstest]
fn test_fill_model_any_dispatch() {
    let model = FillModelAny::default();
    assert!(matches!(model, FillModelAny::Default(_)));
}

#[rstest]
#[case::two_tier(
    FillModelAny::TwoTier(TwoTierFillModel::default()),
    Quantity::from(10),
    vec![(dec!(0.80000), dec!(10)), (dec!(0.79999), dec!(10_000_000_000))],
    vec![(dec!(0.80010), dec!(10)), (dec!(0.80011), dec!(10_000_000_000))]
)]
#[case::three_tier(
    FillModelAny::ThreeTier(ThreeTierFillModel::default()),
    Quantity::from(10),
    vec![
        (dec!(0.80000), dec!(50)),
        (dec!(0.79999), dec!(30)),
        (dec!(0.79998), dec!(20)),
    ],
    vec![
        (dec!(0.80010), dec!(50)),
        (dec!(0.80011), dec!(30)),
        (dec!(0.80012), dec!(20)),
    ]
)]
#[case::limit_order_partial_fill(
    FillModelAny::LimitOrderPartialFill(LimitOrderPartialFillModel::default()),
    Quantity::from(10),
    vec![(dec!(0.80000), dec!(5)), (dec!(0.79999), dec!(10_000_000_000))],
    vec![(dec!(0.80010), dec!(5)), (dec!(0.80011), dec!(10_000_000_000))]
)]
#[case::size_aware_at_threshold(
    FillModelAny::SizeAware(SizeAwareFillModel::default()),
    Quantity::from(10),
    vec![(dec!(0.80000), dec!(50))],
    vec![(dec!(0.80010), dec!(50))]
)]
#[case::size_aware_above_threshold(
    FillModelAny::SizeAware(SizeAwareFillModel::default()),
    Quantity::from(11),
    vec![(dec!(0.80000), dec!(10)), (dec!(0.79999), dec!(1))],
    vec![(dec!(0.80010), dec!(10)), (dec!(0.80011), dec!(1))]
)]
fn test_fill_model_any_builds_expected_books(
    #[case] mut model: FillModelAny,
    #[case] order_qty: Quantity,
    #[case] expected_bids: Vec<(Decimal, Decimal)>,
    #[case] expected_asks: Vec<(Decimal, Decimal)>,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(order_qty)
        .build();

    let book = model
        .get_orderbook_for_fill_simulation(
            &instrument,
            &order,
            Some(Price::from("0.80000")),
            Some(Price::from("0.80010")),
        )
        .unwrap()
        .unwrap();

    assert_eq!(
        book.bids_as_map(None).into_iter().collect::<Vec<_>>(),
        expected_bids
    );
    assert_eq!(
        book.asks_as_map(None).into_iter().collect::<Vec<_>>(),
        expected_asks
    );
}

#[rstest]
fn test_fill_model_any_is_limit_filled() {
    let mut model = FillModelAny::Default(DefaultFillModel::new(0.5, 0.1, Some(42)).unwrap());
    let result = model.is_limit_filled().unwrap();
    assert!(!result);
}

#[rstest]
fn test_fill_model_handle_from_any_owns_state_per_conversion() {
    let model = FillModelAny::Default(DefaultFillModel::new(0.5, 0.0, Some(42)).unwrap());
    let mut expected_model = model.clone();
    let mut first: FillModelHandle = model.clone().into();
    let mut second: FillModelHandle = model.into();

    let expected: Vec<_> = (0..16)
        .map(|_| expected_model.is_limit_filled().unwrap())
        .collect();
    let first_results: Vec<_> = (0..16).map(|_| first.is_limit_filled().unwrap()).collect();
    let second_results: Vec<_> = (0..16).map(|_| second.is_limit_filled().unwrap()).collect();
    let has_variation = expected.windows(2).any(|window| window[0] != window[1]);

    assert!(has_variation);
    assert_eq!(first_results, expected);
    assert_eq!(second_results, expected);
}

#[rstest]
#[expect(clippy::redundant_clone, reason = "Clone is the behavior under test")]
fn test_fill_model_clone_restarts_seeded_sequence() {
    let mut model = DefaultFillModel::new(0.5, 0.25, Some(42)).unwrap();

    let expected: Vec<_> = (0..16)
        .map(|_| {
            (
                model.is_limit_filled().unwrap(),
                model.is_slipped().unwrap(),
            )
        })
        .collect();

    let mut cloned = model.clone();

    let actual: Vec<_> = (0..16)
        .map(|_| {
            (
                cloned.is_limit_filled().unwrap(),
                cloned.is_slipped().unwrap(),
            )
        })
        .collect();

    assert_eq!(actual, expected);
}

#[rstest]
fn test_default_fill_model_fill_limit_inside_spread_is_false() {
    let model = DefaultFillModel::default();
    assert!(!model.fill_limit_inside_spread().unwrap());
}

#[rstest]
#[case(None, None)]
#[case(None, Some(Price::from("0.80010")))]
#[case(Some(Price::from("0.80000")), None)]
fn test_builtin_fill_models_delegate_when_quotes_are_missing(
    #[case] best_bid: Option<Price>,
    #[case] best_ask: Option<Price>,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(10))
        .build();
    let models: Vec<FillModelAny> = vec![
        FillModelAny::Default(DefaultFillModel::default()),
        FillModelAny::BestPrice(BestPriceFillModel::default()),
        FillModelAny::OneTickSlippage(OneTickSlippageFillModel::default()),
        FillModelAny::Probabilistic(ProbabilisticFillModel::default()),
        FillModelAny::TwoTier(TwoTierFillModel::default()),
        FillModelAny::ThreeTier(ThreeTierFillModel::default()),
        FillModelAny::LimitOrderPartialFill(LimitOrderPartialFillModel::default()),
        FillModelAny::SizeAware(SizeAwareFillModel::default()),
        FillModelAny::CompetitionAware(CompetitionAwareFillModel::default()),
        FillModelAny::VolumeSensitive(VolumeSensitiveFillModel::default()),
        FillModelAny::MarketHours(MarketHoursFillModel::default()),
    ];

    for mut model in models {
        assert!(
            model
                .get_orderbook_for_fill_simulation(&instrument, &order, best_bid, best_ask)
                .unwrap()
                .is_none()
        );
    }
}

#[rstest]
fn test_best_price_fill_model_fill_limit_inside_spread_is_true() {
    let model = BestPriceFillModel::default();
    assert!(model.fill_limit_inside_spread().unwrap());
}

#[rstest]
fn test_one_tick_slippage_fill_model_fill_limit_inside_spread_is_false() {
    let model = OneTickSlippageFillModel::default();
    assert!(!model.fill_limit_inside_spread().unwrap());
}

#[rstest]
fn test_fill_model_any_fill_limit_inside_spread_dispatch() {
    let models: Vec<FillModelAny> = vec![
        FillModelAny::Default(DefaultFillModel::default()),
        FillModelAny::BestPrice(BestPriceFillModel::default()),
        FillModelAny::OneTickSlippage(OneTickSlippageFillModel::default()),
        FillModelAny::Probabilistic(ProbabilisticFillModel::default()),
        FillModelAny::TwoTier(TwoTierFillModel::default()),
        FillModelAny::ThreeTier(ThreeTierFillModel::default()),
        FillModelAny::LimitOrderPartialFill(LimitOrderPartialFillModel::default()),
        FillModelAny::SizeAware(SizeAwareFillModel::default()),
        FillModelAny::CompetitionAware(CompetitionAwareFillModel::default()),
        FillModelAny::VolumeSensitive(VolumeSensitiveFillModel::default()),
        FillModelAny::MarketHours(MarketHoursFillModel::default()),
    ];

    let expected_policies = [
        false, true, false, false, false, false, false, false, false, false, false,
    ];

    for (model, expected) in models.into_iter().zip(expected_policies) {
        assert_eq!(model.fill_limit_inside_spread().unwrap(), expected);
    }
}

#[rstest]
fn test_market_hours_fill_model_switches_liquidity_and_preserves_clone_state() {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(17))
        .build();
    let mut model = MarketHoursFillModel::default();
    for (low_liquidity, bid, ask) in [
        (false, dec!(0.80000), dec!(0.80010)),
        (true, dec!(0.79999), dec!(0.80011)),
        (false, dec!(0.80000), dec!(0.80010)),
    ] {
        model.set_low_liquidity_period(low_liquidity);
        let mut cloned = model.clone();
        let book = cloned
            .get_orderbook_for_fill_simulation(
                &instrument,
                &order,
                Some(Price::from("0.80000")),
                Some(Price::from("0.80010")),
            )
            .unwrap()
            .unwrap();

        assert_eq!(model.is_low_liquidity_period(), low_liquidity);
        assert_eq!(cloned.is_low_liquidity_period(), low_liquidity);
        assert_eq!(
            book.bids_as_map(None).into_iter().collect::<Vec<_>>(),
            vec![(bid, dec!(500))]
        );
        assert_eq!(
            book.asks_as_map(None).into_iter().collect::<Vec<_>>(),
            vec![(ask, dec!(500))]
        );
    }
}

#[rstest]
fn test_default_fill_model_defaults_to_always_fill_without_slippage() {
    let mut model = DefaultFillModel::default();

    assert!(model.is_limit_filled().unwrap());
    assert!(!model.is_slipped().unwrap());
}

#[rstest]
fn test_competition_aware_fill_model_default_uses_default_liquidity_factor() {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .build();
    let best_bid = Price::from("0.80000");
    let best_ask = Price::from("0.80010");
    let mut model = CompetitionAwareFillModel::default();

    let book = model
        .get_orderbook_for_fill_simulation(&instrument, &order, Some(best_bid), Some(best_ask))
        .unwrap()
        .unwrap();

    assert_eq!(
        book.bids_as_map(None).into_iter().collect::<Vec<_>>(),
        vec![(dec!(0.80000), dec!(300))]
    );
    assert_eq!(
        book.asks_as_map(None).into_iter().collect::<Vec<_>>(),
        vec![(dec!(0.80010), dec!(300))]
    );
}

#[rstest]
fn test_volume_sensitive_fill_model_default_uses_default_recent_volume() {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .build();
    let best_bid = Price::from("0.80000");
    let best_ask = Price::from("0.80010");
    let mut model = VolumeSensitiveFillModel::default();

    let book = model
        .get_orderbook_for_fill_simulation(&instrument, &order, Some(best_bid), Some(best_ask))
        .unwrap()
        .unwrap();

    assert_eq!(
        book.bids_as_map(None).into_iter().collect::<Vec<_>>(),
        vec![
            (dec!(0.80000), dec!(250)),
            (dec!(0.79999), dec!(10_000_000_000)),
        ]
    );
    assert_eq!(
        book.asks_as_map(None).into_iter().collect::<Vec<_>>(),
        vec![
            (dec!(0.80010), dec!(250)),
            (dec!(0.80011), dec!(10_000_000_000)),
        ]
    );
}

#[rstest]
fn test_fill_model_any_reset_restarts_seeded_sequence() {
    let mut model = FillModelAny::Default(DefaultFillModel::new(0.5, 0.25, Some(42)).unwrap());

    let expected: Vec<_> = (0..16)
        .map(|_| {
            (
                model.is_limit_filled().unwrap(),
                model.is_slipped().unwrap(),
            )
        })
        .collect();

    assert!(expected.windows(2).any(|window| window[0] != window[1]));

    model.reset().unwrap();

    let actual: Vec<_> = (0..16)
        .map(|_| {
            (
                model.is_limit_filled().unwrap(),
                model.is_slipped().unwrap(),
            )
        })
        .collect();

    assert_eq!(actual, expected);
}

#[rstest]
fn test_fill_model_any_is_slipped_dispatches_to_model() {
    let mut model = FillModelAny::Default(DefaultFillModel::new(0.0, 1.0, Some(42)).unwrap());

    assert!(!model.is_limit_filled().unwrap());
    assert!(model.is_slipped().unwrap());
}
