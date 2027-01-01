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

use nautilus_model::{
    enums::{OrderType, TimeInForce, TriggerType},
    events::OrderDeniedReason,
    instruments::{Instrument, InstrumentAny},
    orders::Order,
    types::Currency,
};

pub(crate) const IS_CBE_ROUTED: &str = "is_cbe_routed";
pub(crate) const IS_CSR: &str = "is_csr";

const DERIBIT_SUPPORTED_ORDER_TYPES: &[OrderType] = &[
    OrderType::Market,
    OrderType::Limit,
    OrderType::StopMarket,
    OrderType::StopLimit,
    OrderType::MarketIfTouched,
    OrderType::LimitIfTouched,
];

pub(crate) fn validate_order(instrument: &InstrumentAny, order: &dyn Order) -> anyhow::Result<()> {
    let order_type = order.order_type();
    let unsupported_type = OrderDeniedReason::UnsupportedOrderType { order_type };
    anyhow::ensure!(
        DERIBIT_SUPPORTED_ORDER_TYPES.contains(&order_type),
        unsupported_type
    );

    let supported = match instrument {
        InstrumentAny::CryptoOption(_) => {
            matches!(order_type, OrderType::Market | OrderType::Limit)
        }
        InstrumentAny::CryptoOptionSpread(_) => order_type == OrderType::Limit,
        _ => true,
    };

    anyhow::ensure!(supported, unsupported_type);

    let time_in_force = order.time_in_force();

    if !matches!(instrument, InstrumentAny::CurrencyPair(_)) {
        validate_order_qty(instrument, order)?;

        // Deribit refuses immediate_or_cancel and fill_or_kill on these order types
        anyhow::ensure!(
            !is_market_style_order(order_type)
                || matches!(time_in_force, TimeInForce::Gtc | TimeInForce::Gtd),
            OrderDeniedReason::UnsupportedTimeInForce(time_in_force)
        );

        return Ok(());
    }

    anyhow::ensure!(
        time_in_force != TimeInForce::Gtd,
        "Deribit spot instruments do not support good_til_day"
    );

    let routed_spot = is_routed_spot(instrument);
    anyhow::ensure!(
        !routed_spot
            || matches!(
                order_type,
                OrderType::Limit | OrderType::Market | OrderType::StopLimit
            ),
        unsupported_type
    );

    validate_order_qty(instrument, order)?;

    anyhow::ensure!(
        !routed_spot
            || matches!(
                time_in_force,
                TimeInForce::Gtc | TimeInForce::Ioc | TimeInForce::Fok
            ),
        "Deribit routed spot does not support time in force {time_in_force}"
    );
    anyhow::ensure!(
        !is_market_style_order(order_type)
            || matches!(time_in_force, TimeInForce::Gtc | TimeInForce::Ioc),
        OrderDeniedReason::UnsupportedTimeInForce(time_in_force)
    );
    anyhow::ensure!(
        !order.is_reduce_only(),
        OrderDeniedReason::UnsupportedReduceOnly
    );

    if !routed_spot {
        return Ok(());
    }

    anyhow::ensure!(
        order.contingency_type().is_none()
            && order.linked_order_ids().is_none_or(|ids| ids.is_empty()),
        "Deribit routed spot does not support linked orders"
    );

    if order_type == OrderType::StopLimit {
        anyhow::ensure!(
            matches!(
                order.trigger_type(),
                Some(TriggerType::Default | TriggerType::LastPrice)
            ),
            "Deribit routed spot stop-limit orders require last_price triggers"
        );
    }

    Ok(())
}

fn validate_order_qty(instrument: &InstrumentAny, order: &dyn Order) -> anyhow::Result<()> {
    anyhow::ensure!(
        !order.is_quote_quantity()
            || (matches!(
                instrument,
                InstrumentAny::CryptoFuture(_)
                    | InstrumentAny::CryptoFuturesSpread(_)
                    | InstrumentAny::CryptoPerpetual(_)
            ) && instrument.is_inverse()
                && instrument.quote_currency() == Currency::USD()),
        OrderDeniedReason::unsupported_quote_quantity()
    );
    anyhow::ensure!(
        order.display_qty().is_none(),
        OrderDeniedReason::ValidationFailed {
            detail: "Deribit does not support display_qty".to_string(),
        }
    );

    Ok(())
}

pub(crate) fn validate_public_trades(instrument: &InstrumentAny) -> anyhow::Result<()> {
    anyhow::ensure!(
        !is_routed_spot(instrument),
        "Deribit routed spot does not support public trades or charts for {}",
        instrument.id()
    );
    Ok(())
}

fn is_routed_spot(instrument: &InstrumentAny) -> bool {
    matches!(instrument, InstrumentAny::CurrencyPair(_))
        && instrument
            .info()
            .is_some_and(|info| info.contains_key(IS_CBE_ROUTED) || info.contains_key(IS_CSR))
}

pub(crate) fn is_market_style_order(order_type: OrderType) -> bool {
    matches!(
        order_type,
        OrderType::Market | OrderType::StopMarket | OrderType::MarketIfTouched
    )
}

#[cfg(test)]
mod tests {
    use nautilus_core::UnixNanos;
    use nautilus_model::{
        enums::ContingencyType,
        identifiers::{ClientOrderId, InstrumentId},
        orders::{OrderAny, OrderTestBuilder},
        types::{Price, Quantity},
    };
    use rstest::rstest;
    use serde_json::Value;

    use super::*;
    use crate::{
        common::{
            parse::parse_deribit_instrument_any,
            testing::{load_test_json, routed_spot_instrument},
        },
        http::models::DeribitInstrument,
    };

    #[rstest]
    #[case::inverse_perpetual("http_get_instruments.json", "/result/0", None, true)]
    #[case::inverse_future("http_get_instruments.json", "/result/1", None, true)]
    #[case::linear_future("http_get_instruments.json", "/result/1", Some(("linear", "USD")), false)]
    #[case::inverse_non_usd("http_get_instruments.json", "/result/1", Some(("reversed", "USDC")), false)]
    #[case::inverse_option("http_get_instruments.json", "/result/2", None, false)]
    #[case::inverse_usd_option(
        "http_get_instruments.json",
        "/result/2",
        Some(("reversed", "USD")),
        false
    )]
    #[case::inverse_future_combo("http_get_instruments_future_combo.json", "/result/0", None, true)]
    #[case::inverse_option_combo(
        "http_get_instruments_option_combo.json",
        "/result/0",
        None,
        false
    )]
    #[case::inverse_usd_option_combo(
        "http_get_instruments_option_combo.json",
        "/result/0",
        Some(("reversed", "USD")),
        false
    )]
    #[case::spot("http_get_instrument_routed_spot.json", "", None, false)]
    fn quote_qty_requires_usd_amount(
        #[case] fixture: &str,
        #[case] instrument_path: &str,
        #[case] units: Option<(&str, &str)>,
        #[case] quote_supported: bool,
    ) {
        let json: Value = serde_json::from_str(&load_test_json(fixture)).unwrap();
        let json = json.pointer(instrument_path).unwrap().to_string();
        let mut definition: DeribitInstrument = serde_json::from_str(&json).unwrap();
        if let Some((instrument_type, quote_currency)) = units {
            definition.instrument_type = Some(instrument_type.to_string());
            definition.quote_currency = quote_currency.into();
        }

        let instrument =
            parse_deribit_instrument_any(&definition, UnixNanos::default(), UnixNanos::default())
                .unwrap()
                .unwrap();
        let mut builder = OrderTestBuilder::new(OrderType::Limit);
        builder
            .instrument_id(instrument.id())
            .quantity(Quantity::from("20"))
            .price(Price::from("4500.25"));
        let native_order = builder.build();
        let quote_order = builder.quote_quantity(true).build();

        let expected = if quote_supported {
            Ok(())
        } else {
            Err(OrderDeniedReason::unsupported_quote_quantity())
        };

        validate_order(&instrument, &native_order).unwrap();
        assert_eq!(
            validate_order(&instrument, &quote_order)
                .map_err(|e| e.downcast::<OrderDeniedReason>().unwrap()),
            expected
        );
    }

    #[rstest]
    #[case(true, true)]
    #[case(true, false)]
    #[case(false, true)]
    #[case(false, false)]
    fn routed_spot_metadata_survives_parsing(#[case] cbe: bool, #[case] csr: bool) {
        let mut value: Value = serde_json::from_str(include_str!(
            "../../test_data/http_get_instrument_routed_spot.json"
        ))
        .unwrap();

        if !cbe {
            value.as_object_mut().unwrap().remove("is_cbe_routed");
        }

        if !csr {
            value.as_object_mut().unwrap().remove("is_csr");
        }

        let json = value.to_string();
        let definition: DeribitInstrument = serde_json::from_str(&json).unwrap();
        let instrument =
            parse_deribit_instrument_any(&definition, UnixNanos::from(31), UnixNanos::from(29))
                .unwrap()
                .unwrap();

        assert_eq!(definition.is_cbe_routed, cbe.then_some(true));
        assert_eq!(definition.is_csr, csr.then_some(true));
        assert_eq!(definition.block_trade_commission, None);
        assert_eq!(definition.block_trade_min_trade_amount, None);
        assert_eq!(definition.block_trade_tick_size, None);
        assert_eq!(instrument.id(), InstrumentId::from("BTC_USDC.DERIBIT"));
        assert_eq!(instrument.price_increment(), Price::from("0.01"));
        assert_eq!(instrument.size_increment(), Quantity::from("0.0001"));
        assert_eq!(is_routed_spot(&instrument), cbe || csr);
        assert_eq!(
            instrument.info().map(|info| info.len()),
            (cbe || csr).then_some(usize::from(cbe) + usize::from(csr))
        );

        if let Some(info) = instrument.info() {
            assert_eq!(info.get("is_cbe_routed"), cbe.then_some(&Value::Bool(true)));
            assert_eq!(info.get("is_csr"), csr.then_some(&Value::Bool(true)));
        }
    }

    #[rstest]
    #[case(OrderType::StopMarket)]
    #[case(OrderType::MarketIfTouched)]
    #[case(OrderType::LimitIfTouched)]
    fn routed_spot_rejects_unsupported_order_types(#[case] order_type: OrderType) {
        let instrument = routed_spot_instrument();
        let order = OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .quantity(Quantity::from("0.0042"))
            .price(Price::from("45000.25"))
            .trigger_price(Price::from("44000.50"))
            .trigger_type(TriggerType::LastPrice)
            .build();

        assert_eq!(
            validate_order(&instrument, &order)
                .unwrap_err()
                .downcast_ref::<OrderDeniedReason>(),
            Some(&OrderDeniedReason::UnsupportedOrderType { order_type })
        );
    }

    #[rstest]
    #[case("reduce_only", "UNSUPPORTED_REDUCE_ONLY")]
    #[case("iceberg", "VALIDATION_FAILED: Deribit does not support display_qty")]
    #[case("hidden", "VALIDATION_FAILED: Deribit does not support display_qty")]
    #[case(
        "full_display",
        "VALIDATION_FAILED: Deribit does not support display_qty"
    )]
    #[case("oco", "Deribit routed spot does not support linked orders")]
    #[case("oto", "Deribit routed spot does not support linked orders")]
    #[case("linked_ids", "Deribit routed spot does not support linked orders")]
    fn routed_spot_rejects_order_features(#[case] feature: &str, #[case] expected: &str) {
        let instrument = routed_spot_instrument();
        let mut builder = OrderTestBuilder::new(OrderType::Limit);
        builder
            .instrument_id(instrument.id())
            .quantity(Quantity::from("0.0042"))
            .price(Price::from("45000.25"));

        match feature {
            "reduce_only" => {
                builder.reduce_only(true);
            }
            "iceberg" => {
                builder.display_qty(Quantity::from("0.0011"));
            }
            "hidden" => {
                builder.display_qty(Quantity::from("0.0000"));
            }
            "full_display" => {
                builder.display_qty(Quantity::from("0.0042"));
            }
            "oco" => {
                builder
                    .contingency_type(ContingencyType::Oco)
                    .linked_order_ids(vec![ClientOrderId::from("linked-001")]);
            }
            "oto" => {
                builder
                    .contingency_type(ContingencyType::Oto)
                    .linked_order_ids(vec![ClientOrderId::from("linked-001")]);
            }
            "linked_ids" => {
                builder.linked_order_ids(vec![ClientOrderId::from("linked-001")]);
            }
            _ => unreachable!(),
        }

        let order = builder.build();
        assert_eq!(
            validate_order(&instrument, &order).unwrap_err().to_string(),
            expected
        );
    }

    #[rstest]
    #[case(TriggerType::Default, true)]
    #[case(TriggerType::LastPrice, true)]
    #[case(TriggerType::MarkPrice, false)]
    #[case(TriggerType::IndexPrice, false)]
    fn routed_spot_stop_limit_triggers(#[case] trigger: TriggerType, #[case] supported: bool) {
        let instrument = routed_spot_instrument();
        let order = OrderTestBuilder::new(OrderType::StopLimit)
            .instrument_id(instrument.id())
            .quantity(Quantity::from("0.0042"))
            .price(Price::from("45000.25"))
            .trigger_price(Price::from("46000.50"))
            .trigger_type(trigger)
            .build();

        assert_eq!(validate_order(&instrument, &order).is_ok(), supported);
    }

    #[rstest]
    #[case(OrderType::Limit, TimeInForce::Gtc, None)]
    #[case(OrderType::Market, TimeInForce::Gtc, None)]
    #[case(OrderType::Limit, TimeInForce::Ioc, None)]
    #[case(OrderType::Market, TimeInForce::Ioc, None)]
    #[case(OrderType::Limit, TimeInForce::Fok, None)]
    #[case(
        OrderType::Market,
        TimeInForce::Fok,
        Some("UNSUPPORTED_TIME_IN_FORCE: FOK")
    )]
    #[case(
        OrderType::Limit,
        TimeInForce::Gtd,
        Some("Deribit spot instruments do not support good_til_day")
    )]
    #[case(
        OrderType::Limit,
        TimeInForce::Day,
        Some("Deribit routed spot does not support time in force DAY")
    )]
    #[case(
        OrderType::Market,
        TimeInForce::Day,
        Some("Deribit routed spot does not support time in force DAY")
    )]
    #[case(
        OrderType::Market,
        TimeInForce::AtTheOpen,
        Some("Deribit routed spot does not support time in force AT_THE_OPEN")
    )]
    #[case(
        OrderType::Market,
        TimeInForce::AtTheClose,
        Some("Deribit routed spot does not support time in force AT_THE_CLOSE")
    )]
    fn routed_spot_time_in_force(
        #[case] order_type: OrderType,
        #[case] tif: TimeInForce,
        #[case] expected: Option<&str>,
    ) {
        let instrument = routed_spot_instrument();
        let order = OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .quantity(Quantity::from("0.0042"))
            .price(Price::from("45000.25"))
            .time_in_force(tif)
            .expire_time(UnixNanos::from(1_800_000_000_000_000_000))
            .build();

        assert_eq!(
            validate_order(&instrument, &order)
                .err()
                .map(|e| e.to_string()),
            expected.map(str::to_string)
        );
    }

    #[rstest]
    #[case(TimeInForce::Gtc, true)]
    #[case(TimeInForce::Ioc, true)]
    #[case(TimeInForce::Fok, false)]
    #[case(TimeInForce::Day, false)]
    #[case(TimeInForce::AtTheOpen, false)]
    #[case(TimeInForce::AtTheClose, false)]
    fn native_spot_market_style_time_in_force(
        #[case] tif: TimeInForce,
        #[case] supported: bool,
        #[values(OrderType::Market, OrderType::StopMarket, OrderType::MarketIfTouched)]
        order_type: OrderType,
    ) {
        let instrument = fixture_instrument("http_get_instrument_spot.json", "/result");
        let order = market_style_order(&instrument, order_type, tif, false);

        assert_eq!(
            denied_reason(&instrument, &order),
            (!supported).then_some(OrderDeniedReason::UnsupportedTimeInForce(tif))
        );
    }

    #[rstest]
    #[case(TimeInForce::Gtc, true)]
    #[case(TimeInForce::Gtd, true)]
    #[case(TimeInForce::Ioc, false)]
    #[case(TimeInForce::Fok, false)]
    #[case(TimeInForce::Day, false)]
    #[case(TimeInForce::AtTheOpen, false)]
    #[case(TimeInForce::AtTheClose, false)]
    fn derivative_market_style_time_in_force(
        #[case] tif: TimeInForce,
        #[case] supported: bool,
        #[values(
            ("http_get_instruments.json", "/result/0"),
            ("http_get_instruments.json", "/result/1"),
            ("http_get_instruments_future_combo.json", "/result/0")
        )]
        source: (&str, &str),
        #[values(OrderType::StopMarket, OrderType::MarketIfTouched)] order_type: OrderType,
    ) {
        let instrument = fixture_instrument(source.0, source.1);
        let order = market_style_order(&instrument, order_type, tif, false);

        assert_eq!(
            denied_reason(&instrument, &order),
            (!supported).then_some(OrderDeniedReason::UnsupportedTimeInForce(tif))
        );
    }

    #[rstest]
    #[case(TimeInForce::Gtc, true)]
    #[case(TimeInForce::Ioc, false)]
    #[case(TimeInForce::Fok, false)]
    #[case(TimeInForce::Day, false)]
    fn derivative_market_time_in_force(
        #[case] tif: TimeInForce,
        #[case] supported: bool,
        #[values("/result/0", "/result/1", "/result/2")] pointer: &str,
    ) {
        let instrument = fixture_instrument("http_get_instruments.json", pointer);
        let order = market_style_order(&instrument, OrderType::Market, tif, false);

        assert_eq!(
            denied_reason(&instrument, &order),
            (!supported).then_some(OrderDeniedReason::UnsupportedTimeInForce(tif))
        );
    }

    #[rstest]
    #[case::order_type(
        OrderType::StopMarket,
        false,
        OrderDeniedReason::UnsupportedOrderType { order_type: OrderType::StopMarket }
    )]
    #[case::quote_qty(
        OrderType::Market,
        true,
        OrderDeniedReason::unsupported_quote_quantity()
    )]
    fn option_denials_precede_time_in_force(
        #[case] order_type: OrderType,
        #[case] quote_qty: bool,
        #[case] expected: OrderDeniedReason,
    ) {
        let instrument = fixture_instrument("http_get_instruments.json", "/result/2");
        let order = market_style_order(&instrument, order_type, TimeInForce::Ioc, quote_qty);

        assert_eq!(denied_reason(&instrument, &order), Some(expected));
    }

    #[rstest]
    fn ordinary_spot_preserves_order_and_public_data_features() {
        let mut instrument = routed_spot_instrument();

        let InstrumentAny::CurrencyPair(pair) = &mut instrument else {
            unreachable!()
        };

        pair.info = None;
        let order = OrderTestBuilder::new(OrderType::StopMarket)
            .instrument_id(instrument.id())
            .quantity(Quantity::from("0.0042"))
            .trigger_price(Price::from("46000.50"))
            .trigger_type(TriggerType::MarkPrice)
            .build();

        assert_eq!(
            validate_order(&instrument, &order).map_err(|e| e.to_string()),
            Ok(())
        );
        assert_eq!(
            validate_public_trades(&instrument).map_err(|e| e.to_string()),
            Ok(())
        );
    }

    fn fixture_instrument(fixture: &str, pointer: &str) -> InstrumentAny {
        let json: Value = serde_json::from_str(&load_test_json(fixture)).unwrap();
        let json = json.pointer(pointer).unwrap().to_string();
        let definition: DeribitInstrument = serde_json::from_str(&json).unwrap();

        parse_deribit_instrument_any(&definition, UnixNanos::default(), UnixNanos::default())
            .unwrap()
            .unwrap()
    }

    fn market_style_order(
        instrument: &InstrumentAny,
        order_type: OrderType,
        tif: TimeInForce,
        quote_qty: bool,
    ) -> OrderAny {
        OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .quantity(Quantity::from("20"))
            .trigger_price(Price::from("4500"))
            .trigger_type(TriggerType::MarkPrice)
            .time_in_force(tif)
            .expire_time(UnixNanos::from(1_800_000_000_000_000_000))
            .quote_quantity(quote_qty)
            .build()
    }

    fn denied_reason(instrument: &InstrumentAny, order: &OrderAny) -> Option<OrderDeniedReason> {
        validate_order(instrument, order)
            .err()
            .map(|e| e.downcast::<OrderDeniedReason>().unwrap())
    }
}
