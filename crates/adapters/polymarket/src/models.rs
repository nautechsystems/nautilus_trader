// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2026 Nautech Systems Pty Ltd. All rights reserved.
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

//! Polymarket simulation models.

use anyhow::Context;
use nautilus_execution::models::fee::FeeModel;
#[cfg(feature = "python")]
use nautilus_execution::python::fee::PyFeeModel;
use nautilus_model::{
    enums::LiquiditySide,
    instruments::{Instrument, InstrumentAny},
    orders::{Order, OrderAny},
    types::{Money, Price, Quantity},
};
use rust_decimal::{Decimal, RoundingStrategy};

use crate::http::models::FeeSchedule;

/// Polymarket fee model for binary-option backtests.
///
/// Taker fills pay the instrument's fee-equivalent amount. Maker fills have
/// zero commission with schedules loaded from Gamma. With a historical pool
/// schedule, the model estimates the maker rebate as negative commission.
#[derive(Clone, Copy, Debug, Default)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.polymarket")
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        module = "nautilus_trader.adapters.polymarket",
        extends = PyFeeModel,
    )
)]
pub struct PolymarketFeeModel;

impl FeeModel for PolymarketFeeModel {
    fn get_commission(
        &self,
        order: &OrderAny,
        fill_quantity: Quantity,
        fill_px: Price,
        instrument: &InstrumentAny,
        _underlying_px: Option<Price>,
    ) -> anyhow::Result<Money> {
        let InstrumentAny::BinaryOption(binary) = instrument else {
            anyhow::bail!("PolymarketFeeModel requires a binary option instrument");
        };

        let liquidity_side = match order.liquidity_side() {
            Some(LiquiditySide::Maker) => LiquiditySide::Maker,
            Some(LiquiditySide::Taker) => LiquiditySide::Taker,
            Some(LiquiditySide::NoLiquiditySide) | None => {
                anyhow::bail!("Liquidity side not set")
            }
        };

        let Some(schedule) = binary
            .info
            .as_ref()
            .and_then(|info| info.get("fee_schedule"))
            .map(|value| serde_json::from_value::<FeeSchedule>(value.clone()))
            .transpose()
            .context("invalid Polymarket fee schedule")?
        else {
            return Ok(Money::zero(instrument.quote_currency()));
        };

        validate_schedule(&schedule)?;

        let fill_price = fill_px.as_decimal();
        if !(Decimal::ZERO..=Decimal::ONE).contains(&fill_price) {
            anyhow::bail!("PolymarketFeeModel requires a fill price in [0, 1]");
        }

        let fee_equivalent = fill_quantity
            .as_decimal()
            .checked_mul(schedule.rate)
            .and_then(|value| value.checked_mul(fill_price))
            .and_then(|value| value.checked_mul(Decimal::ONE - fill_price))
            .context("commission calculation overflow")?;

        let commission = match liquidity_side {
            LiquiditySide::Maker => -fee_equivalent
                .checked_mul(schedule.rebate_rate)
                .context("commission calculation overflow")?
                .round_dp(5),
            LiquiditySide::Taker => {
                fee_equivalent.round_dp_with_strategy(5, RoundingStrategy::ToZero)
            }
            LiquiditySide::NoLiquiditySide => unreachable!(),
        };

        Money::from_decimal(commission, instrument.quote_currency()).map_err(Into::into)
    }
}

fn validate_schedule(schedule: &FeeSchedule) -> anyhow::Result<()> {
    if schedule.exponent != Decimal::ONE {
        anyhow::bail!(
            "PolymarketFeeModel requires fee schedule exponent 1, was {}",
            schedule.exponent
        );
    }

    if schedule.rate < Decimal::ZERO {
        anyhow::bail!("Polymarket fee rate must be greater than or equal to zero");
    }

    if !(Decimal::ZERO..=Decimal::ONE).contains(&schedule.rebate_rate) {
        anyhow::bail!("Polymarket rebate rate must be in [0, 1]");
    }

    if !schedule.taker_only {
        anyhow::bail!("PolymarketFeeModel requires a taker-only fee schedule");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use nautilus_core::UnixNanos;
    use nautilus_execution::models::fee::{FeeModel, FeeModelHandle};
    use nautilus_model::{
        enums::{LiquiditySide, OrderSide, OrderType},
        instruments::{Instrument, InstrumentAny, stubs::audusd_sim},
        orders::{OrderAny, builder::OrderTestBuilder, stubs::TestOrderStubs},
        types::{Price, Quantity},
    };
    use rstest::rstest;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;

    use super::PolymarketFeeModel;
    use crate::http::{
        models::{FeeSchedule, GammaMarket},
        parse::{create_instrument_from_def, parse_gamma_market},
    };

    #[rstest]
    #[case::historical_politics("2026-11-20T23:58:59Z", "politics_fees", dec!(0.04), Some(dec!(0.25)), dec!(-0.25), dec!(1))]
    #[case::historical_sports("2026-11-20T23:58:59Z", "sports_fees_v2", dec!(0.05), Some(dec!(0.15)), dec!(-0.1875), dec!(1.25))]
    #[case::current_sports("2026-11-20T23:59:00Z", "sports_fees_v2", dec!(0.05), None, Decimal::ZERO, dec!(1.25))]
    #[case::current_politics("2026-11-20T23:59:00Z", "politics_fees", dec!(0.01), None, Decimal::ZERO, dec!(0.25))]
    #[case::current_fee_free(
        "2026-11-20T23:59:00Z",
        "zero_fees",
        Decimal::ZERO,
        None,
        Decimal::ZERO,
        Decimal::ZERO
    )]
    #[case::current_combo("2026-11-20T23:59:00Z", "combo_fees", dec!(0.05), None, Decimal::ZERO, dec!(1.25))]
    fn test_commission_uses_effective_schedule(
        #[case] effective_at: &str,
        #[case] fee_type: &str,
        #[case] rate: Decimal,
        #[case] historical_rebate_rate: Option<Decimal>,
        #[case] maker_commission: Decimal,
        #[case] taker_commission: Decimal,
    ) {
        const COMBO_YES_POSITION: &str =
            "1356938545749799165119972480570561420155507632800475359837393562592731987968";

        let schedule = fee_schedule(rate, dec!(0.25));

        let market: GammaMarket = if fee_type == "combo_fees" {
            // The V2 position IDs use the Combo tag checked by execution admission
            serde_json::from_value(serde_json::json!({
                "id": "combo-fee-case",
                "conditionId": "0x0300000000000000000000000000000000000000000000000000000000000000",
                "question": "Do both legs win?",
                "version": "v2",
                "positionIds": [
                    COMBO_YES_POSITION,
                    "1356938545749799165119972480570561420155507632800475359837393562592731987969",
                ],
                "outcomes": "[\"Yes\", \"No\"]",
                "orderPriceMinTickSize": 0.01,
                "feeType": fee_type,
                "feesEnabled": true,
                "feeSchedule": schedule,
            }))
            .unwrap()
        } else {
            let mut market: GammaMarket =
                serde_json::from_str(include_str!("../test_data/gamma_market_fee_politics.json"))
                    .unwrap();
            market.fee_type = Some(fee_type.to_string());
            market.fees_enabled = Some(!rate.is_zero());
            market.fee_schedule = Some(schedule);
            market
        };

        let mut def = parse_gamma_market(&market).unwrap().remove(0);
        if let Some(rebate_rate) = historical_rebate_rate {
            def.fee_schedule = Some(fee_schedule(rate, rebate_rate));
        }

        let instrument = create_instrument_from_def(&def, effective_at.into()).unwrap();
        let instrument: InstrumentAny =
            serde_json::from_value(serde_json::to_value(instrument).unwrap()).unwrap();

        if fee_type == "combo_fees" {
            assert_eq!(instrument.raw_symbol().as_str(), COMBO_YES_POSITION);
            assert_eq!(
                instrument.info().unwrap().get_str("market_version"),
                Some("v2")
            );
        }

        for (side, expected) in [
            (LiquiditySide::Maker, maker_commission),
            (LiquiditySide::Taker, taker_commission),
        ] {
            let commission = PolymarketFeeModel
                .get_commission(
                    &fill_order(&instrument, side),
                    Quantity::from("100"),
                    Price::from("0.50"),
                    &instrument,
                    None,
                )
                .unwrap();

            assert_eq!(commission.as_decimal(), expected);
            assert_eq!(commission.currency, instrument.quote_currency());
        }
    }

    #[rstest]
    fn test_fee_model_preserves_instrument_metadata_precision() {
        let rate = dec!(0.1234567890123456789012345678);
        let instrument = instrument_with_schedule(Some(fee_schedule(
            rate,
            dec!(0.2345678901234567890123456789),
        )));
        let order = fill_order(&instrument, LiquiditySide::Taker);
        let commission = PolymarketFeeModel
            .get_commission(
                &order,
                Quantity::from("30000000000000"),
                Price::from("0.50"),
                &instrument,
                None,
            )
            .unwrap();
        assert_eq!(commission.as_decimal(), dec!(925925917592.59259));

        let InstrumentAny::BinaryOption(binary) = &instrument else {
            unreachable!()
        };

        let restored: FeeSchedule = serde_json::from_value(
            binary
                .info
                .as_ref()
                .unwrap()
                .get("fee_schedule")
                .unwrap()
                .clone(),
        )
        .unwrap();
        assert_eq!(restored.rate, rate);
        assert_eq!(restored.rebate_rate, dec!(0.2345678901234567890123456789));
        assert_eq!(restored.exponent, Decimal::ONE);
        assert!(restored.taker_only);
    }

    #[rstest]
    #[case(dec!(0.07), dec!(0.20), dec!(-0.35))]
    #[case(dec!(0.05), dec!(0.15), dec!(-0.1875))]
    #[case(dec!(0.04), dec!(0.25), dec!(-0.25))]
    #[case(Decimal::ZERO, Decimal::ZERO, Decimal::ZERO)]
    fn test_maker_rebate_rates(
        #[case] fee_rate: Decimal,
        #[case] rebate_rate: Decimal,
        #[case] expected: Decimal,
    ) {
        let instrument = instrument_with_schedule(Some(fee_schedule(fee_rate, rebate_rate)));
        let order = fill_order(&instrument, LiquiditySide::Maker);

        let commission = PolymarketFeeModel
            .get_commission(
                &order,
                Quantity::from("100"),
                Price::from("0.50"),
                &instrument,
                None,
            )
            .unwrap();

        assert_eq!(commission.as_decimal(), expected);
        assert_eq!(commission.currency, instrument.quote_currency());
    }

    #[rstest]
    fn test_taker_fee() {
        let instrument = instrument_with_schedule(Some(fee_schedule(dec!(0.05), dec!(0.15))));
        let order = fill_order(&instrument, LiquiditySide::Taker);

        let commission = PolymarketFeeModel
            .get_commission(
                &order,
                Quantity::from("100"),
                Price::from("0.50"),
                &instrument,
                None,
            )
            .unwrap();

        assert_eq!(commission.as_decimal(), dec!(1.25));
        assert_eq!(commission.currency, instrument.quote_currency());
    }

    #[rstest]
    #[case("0.01", dec!(0.00000))]
    #[case("0.02", dec!(0.00000))]
    #[case("0.03", dec!(0.00001))]
    #[case("0.04", dec!(0.00001))]
    #[case("2.00", dec!(0.00099))]
    fn test_taker_fee_floors_to_five_decimal_places(
        #[case] fill_quantity: &str,
        #[case] expected: Decimal,
    ) {
        let instrument = instrument_with_schedule(Some(fee_schedule(dec!(0.05), dec!(0.15))));
        let order = fill_order(&instrument, LiquiditySide::Taker);

        let commission = PolymarketFeeModel
            .get_commission(
                &order,
                Quantity::from(fill_quantity),
                Price::from("0.01"),
                &instrument,
                None,
            )
            .unwrap();

        assert_eq!(commission.as_decimal(), expected);
        assert_eq!(commission.currency, instrument.quote_currency());
    }

    #[rstest]
    #[case("0.06", dec!(0.00000))]
    #[case("0.07", dec!(-0.00001))]
    fn test_maker_rebate_rounds_to_five_decimal_places(
        #[case] fill_quantity: &str,
        #[case] expected: Decimal,
    ) {
        let instrument = instrument_with_schedule(Some(fee_schedule(dec!(0.05), dec!(0.15))));
        let order = fill_order(&instrument, LiquiditySide::Maker);

        let commission = PolymarketFeeModel
            .get_commission(
                &order,
                Quantity::from(fill_quantity),
                Price::from("0.01"),
                &instrument,
                None,
            )
            .unwrap();

        assert_eq!(commission.as_decimal(), expected);
    }

    #[rstest]
    fn test_missing_fee_schedule_returns_zero() {
        let instrument = instrument_with_schedule(None);
        let order = fill_order(&instrument, LiquiditySide::Maker);

        let commission = PolymarketFeeModel
            .get_commission(
                &order,
                Quantity::from("100"),
                Price::from("0.50"),
                &instrument,
                None,
            )
            .unwrap();

        assert_eq!(commission.as_decimal(), Decimal::ZERO);
        assert_eq!(commission.currency, instrument.quote_currency());
    }

    #[rstest]
    fn test_runtime_handle_dispatches_polymarket_model() {
        let instrument = instrument_with_schedule(Some(fee_schedule(dec!(0.07), dec!(0.20))));
        let order = fill_order(&instrument, LiquiditySide::Maker);
        let model = FeeModelHandle::new(PolymarketFeeModel);

        let commission = model
            .get_commission(
                &order,
                Quantity::from("100"),
                Price::from("0.50"),
                &instrument,
                None,
            )
            .unwrap();

        assert_eq!(commission.as_decimal(), dec!(-0.35));
    }

    #[rstest]
    fn test_requires_binary_option() {
        let instrument = InstrumentAny::CurrencyPair(audusd_sim());
        let order = fill_order(&instrument, LiquiditySide::Taker);

        let result = PolymarketFeeModel.get_commission(
            &order,
            Quantity::from("100"),
            Price::from("0.50"),
            &instrument,
            None,
        );

        assert_eq!(
            result.unwrap_err().to_string(),
            "PolymarketFeeModel requires a binary option instrument"
        );
    }

    #[rstest]
    fn test_requires_liquidity_side() {
        let instrument = instrument_with_schedule(Some(fee_schedule(dec!(0.05), dec!(0.15))));
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .price(Price::from("0.50"))
            .quantity(Quantity::from("100"))
            .build();
        let order = TestOrderStubs::make_accepted_order(&order);

        let result = PolymarketFeeModel.get_commission(
            &order,
            Quantity::from("100"),
            Price::from("0.50"),
            &instrument,
            None,
        );

        assert_eq!(result.unwrap_err().to_string(), "Liquidity side not set");
    }

    #[rstest]
    #[case(
        dec!(2),
        dec!(0.05),
        dec!(0.15),
        true,
        "PolymarketFeeModel requires fee schedule exponent 1, was 2"
    )]
    #[case(
        dec!(1),
        dec!(-0.01),
        dec!(0.15),
        true,
        "Polymarket fee rate must be greater than or equal to zero"
    )]
    #[case(
        dec!(1),
        dec!(0.05),
        dec!(-0.01),
        true,
        "Polymarket rebate rate must be in [0, 1]"
    )]
    #[case(
        dec!(1),
        dec!(0.05),
        dec!(1.01),
        true,
        "Polymarket rebate rate must be in [0, 1]"
    )]
    #[case(
        dec!(1),
        dec!(0.05),
        dec!(0.15),
        false,
        "PolymarketFeeModel requires a taker-only fee schedule"
    )]
    fn test_requires_supported_schedule(
        #[case] exponent: Decimal,
        #[case] rate: Decimal,
        #[case] rebate_rate: Decimal,
        #[case] taker_only: bool,
        #[case] expected: &str,
    ) {
        let schedule = FeeSchedule {
            exponent,
            rate,
            taker_only,
            rebate_rate,
        };

        let instrument = instrument_with_schedule(Some(schedule));
        let order = fill_order(&instrument, LiquiditySide::Taker);

        let result = PolymarketFeeModel.get_commission(
            &order,
            Quantity::from("100"),
            Price::from("0.50"),
            &instrument,
            None,
        );

        assert_eq!(result.unwrap_err().to_string(), expected);
    }

    fn fee_schedule(rate: Decimal, rebate_rate: Decimal) -> FeeSchedule {
        FeeSchedule {
            exponent: Decimal::ONE,
            rate,
            taker_only: true,
            rebate_rate,
        }
    }

    fn instrument_with_schedule(schedule: Option<FeeSchedule>) -> InstrumentAny {
        let market: GammaMarket = serde_json::from_str(include_str!(
            "../test_data/gamma_market_sports_market_money_line.json"
        ))
        .unwrap();
        let mut def = parse_gamma_market(&market).unwrap().remove(0);
        def.fee_schedule = schedule;
        create_instrument_from_def(&def, UnixNanos::default()).unwrap()
    }

    fn fill_order(instrument: &InstrumentAny, liquidity_side: LiquiditySide) -> OrderAny {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .price(Price::from("0.50"))
            .quantity(Quantity::from("100"))
            .build();
        TestOrderStubs::make_filled_order(&order, instrument, liquidity_side)
    }
}
