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

use std::{fmt::Debug, rc::Rc};

pub use nautilus_model::fees::FeeModel;
use nautilus_model::{
    enums::LiquiditySide,
    fees::{MakerTakerFeeRates, MakerTakerFeeSchedule, calculate_maker_taker_commission},
    identifiers::{GENERIC_SPREAD_ID_SEPARATOR, InstrumentId, parse_generic_spread_id_legs},
    instruments::{Instrument, InstrumentAny},
    orders::{Order, OrderAny},
    types::{Currency, Money, Price, Quantity},
};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

#[cfg(feature = "python")]
use crate::python::fee::{PyFeeModel, PythonFeeModel};

/// Shared runtime handle for a fee model.
#[derive(Clone)]
pub struct FeeModelHandle(Rc<dyn FeeModel>);

impl FeeModelHandle {
    /// Creates a new [`FeeModelHandle`] from a fee model.
    #[must_use]
    pub fn new<T>(model: T) -> Self
    where
        T: FeeModel + 'static,
    {
        Self(Rc::new(model))
    }

    /// Creates a new [`FeeModelHandle`] from an existing reference-counted model.
    #[must_use]
    pub fn from_rc(model: Rc<dyn FeeModel>) -> Self {
        Self(model)
    }
}

impl Debug for FeeModelHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple(stringify!(FeeModelHandle))
            .field(&"<dyn FeeModel>")
            .finish()
    }
}

impl FeeModel for FeeModelHandle {
    fn get_commission(
        &self,
        order: &OrderAny,
        fill_quantity: Quantity,
        fill_px: Price,
        instrument: &InstrumentAny,
        underlying_px: Option<Price>,
    ) -> anyhow::Result<Money> {
        self.0
            .get_commission(order, fill_quantity, fill_px, instrument, underlying_px)
    }

    fn validate_commission_context(
        &self,
        instrument: &InstrumentAny,
        underlying_px: Option<Price>,
    ) -> anyhow::Result<()> {
        self.0
            .validate_commission_context(instrument, underlying_px)
    }
}

impl From<FeeModelAny> for FeeModelHandle {
    fn from(model: FeeModelAny) -> Self {
        Self::new(model)
    }
}

#[derive(Clone, Debug)]
pub enum FeeModelAny {
    Fixed(FixedFeeModel),
    MakerTaker(MakerTakerFeeModel),
    PerContract(PerContractFeeModel),
    ProbabilityPrice(ProbabilityPriceFeeModel),
    CappedOption(CappedOptionFeeModel),
    TieredNotionalOption(TieredNotionalOptionFeeModel),
    #[cfg(feature = "python")]
    Python(PythonFeeModel),
}

impl FeeModel for FeeModelAny {
    #[rustfmt::skip]
    fn get_commission(
        &self,
        order: &OrderAny,
        fill_quantity: Quantity,
        fill_px: Price,
        instrument: &InstrumentAny,
        underlying_px: Option<Price>,
    ) -> anyhow::Result<Money> {
        match self {
            Self::Fixed(model) => model.get_commission(order, fill_quantity, fill_px, instrument, underlying_px),
            Self::MakerTaker(model) => model.get_commission(order, fill_quantity, fill_px, instrument, underlying_px),
            Self::PerContract(model) => model.get_commission(order, fill_quantity, fill_px, instrument, underlying_px),
            Self::ProbabilityPrice(model) => model.get_commission(order, fill_quantity, fill_px, instrument, underlying_px),
            Self::CappedOption(model) => model.get_commission(order, fill_quantity, fill_px, instrument, underlying_px),
            Self::TieredNotionalOption(model) => model.get_commission(order, fill_quantity, fill_px, instrument, underlying_px),
            #[cfg(feature = "python")]
            Self::Python(model) => model.get_commission(order, fill_quantity, fill_px, instrument, underlying_px),
        }
    }

    fn validate_commission_context(
        &self,
        instrument: &InstrumentAny,
        underlying_px: Option<Price>,
    ) -> anyhow::Result<()> {
        match self {
            Self::CappedOption(model) => {
                model.validate_commission_context(instrument, underlying_px)
            }
            _ => Ok(()),
        }
    }
}

#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.execution")
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        module = "nautilus_trader.execution",
        extends = PyFeeModel,
    )
)]
pub struct FixedFeeModel {
    commission: Money,
    zero_commission: Money,
    charge_commission_once: bool,
}

impl FixedFeeModel {
    /// Creates a new [`FixedFeeModel`] instance.
    ///
    /// # Errors
    ///
    /// Returns an error if `commission` is negative.
    pub fn new(commission: Money, charge_commission_once: Option<bool>) -> anyhow::Result<Self> {
        if commission.is_negative() {
            anyhow::bail!("Commission must be greater than or equal to zero")
        }
        let zero_commission = Money::zero(commission.currency);
        Ok(Self {
            commission,
            zero_commission,
            charge_commission_once: charge_commission_once.unwrap_or(true),
        })
    }
}

impl FeeModel for FixedFeeModel {
    fn get_commission(
        &self,
        order: &OrderAny,
        _fill_quantity: Quantity,
        _fill_px: Price,
        _instrument: &InstrumentAny,
        _underlying_px: Option<Price>,
    ) -> anyhow::Result<Money> {
        if !self.charge_commission_once || order.filled_qty().is_zero() {
            Ok(self.commission)
        } else {
            Ok(self.zero_commission)
        }
    }
}

#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.execution")
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        module = "nautilus_trader.execution",
        extends = PyFeeModel,
    )
)]
pub struct PerContractFeeModel {
    commission: Money,
}

impl PerContractFeeModel {
    /// Creates a new [`PerContractFeeModel`] instance.
    ///
    /// # Errors
    ///
    /// Returns an error if `commission` is negative.
    pub fn new(commission: Money) -> anyhow::Result<Self> {
        if commission.is_negative() {
            anyhow::bail!("Commission must be greater than or equal to zero")
        }
        Ok(Self { commission })
    }
}

fn mul_checked(lhs: Decimal, rhs: Decimal) -> anyhow::Result<Decimal> {
    lhs.checked_mul(rhs)
        .ok_or_else(|| anyhow::anyhow!("commission calculation overflow"))
}

impl FeeModel for PerContractFeeModel {
    fn get_commission(
        &self,
        _order: &OrderAny,
        fill_quantity: Quantity,
        _fill_px: Price,
        instrument: &InstrumentAny,
        _underlying_px: Option<Price>,
    ) -> anyhow::Result<Money> {
        let contracts = spread_contract_count(instrument)?;
        let total = mul_checked(self.commission.as_decimal(), fill_quantity.as_decimal())
            .and_then(|v| mul_checked(v, contracts))?;
        Money::from_decimal(total, self.commission.currency).map_err(Into::into)
    }
}

fn spread_contract_count(instrument: &InstrumentAny) -> anyhow::Result<Decimal> {
    let instrument_id = instrument.id();
    let symbol = instrument_id.symbol.as_str();
    if !instrument.is_spread() || !symbol.contains(GENERIC_SPREAD_ID_SEPARATOR) {
        return Ok(Decimal::ONE);
    }

    let mut total = 0_i64;

    for (_, ratio) in parse_generic_spread_id_legs(&instrument_id)? {
        total = total.checked_add(ratio.abs()).ok_or_else(|| {
            anyhow::anyhow!("Generic spread contract count overflowed for {symbol}")
        })?;
    }

    Ok(total.into())
}

#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.execution")
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        module = "nautilus_trader.execution",
        extends = PyFeeModel,
    )
)]
pub struct MakerTakerFeeModel {
    schedule: MakerTakerFeeSchedule,
}

impl MakerTakerFeeModel {
    /// Creates a new [`MakerTakerFeeModel`] with explicit default rates.
    ///
    /// Negative maker rates represent rebates where the venue supports them.
    /// Use [`Self::set_override`] for exact per-instrument rates.
    #[must_use]
    pub fn new(maker_rate: Decimal, taker_rate: Decimal) -> Self {
        Self {
            schedule: MakerTakerFeeSchedule::new(maker_rate, taker_rate),
        }
    }

    /// Creates a new explicit zero-fee [`MakerTakerFeeModel`].
    #[must_use]
    pub fn zero() -> Self {
        Self {
            schedule: MakerTakerFeeSchedule::zero(),
        }
    }

    /// Adds or replaces an exact instrument override.
    pub fn set_override(&mut self, instrument_id: InstrumentId, rates: MakerTakerFeeRates) {
        self.schedule.set_override(instrument_id, rates);
    }

    /// Returns the owned fee schedule.
    #[must_use]
    pub fn schedule(&self) -> &MakerTakerFeeSchedule {
        &self.schedule
    }
}

impl FeeModel for MakerTakerFeeModel {
    fn get_commission(
        &self,
        order: &OrderAny,
        fill_quantity: Quantity,
        fill_px: Price,
        instrument: &InstrumentAny,
        _underlying_px: Option<Price>,
    ) -> anyhow::Result<Money> {
        let liquidity_side = order
            .liquidity_side()
            .ok_or_else(|| anyhow::anyhow!("Liquidity side not set"))?;
        if liquidity_side == LiquiditySide::NoLiquiditySide {
            anyhow::bail!("Liquidity side not set");
        }

        let rate = self.schedule.rate_for(instrument.id(), liquidity_side)?;
        calculate_maker_taker_commission(instrument, fill_quantity, fill_px, rate, Some(false))
    }
}

/// Fee model for probability-priced outcome shares.
///
/// Applies `qty * fee_rate * p * (1 - p)` using the account-owned maker or
/// taker fee rate. This matches venues that represent outcome shares as
/// [`InstrumentAny::BinaryOption`] instruments quoted on a `[0, 1]`
/// probability scale.
///
/// This model covers quote-currency match-time exchange fees only.
/// Venue-specific rebate programs or non-quote fee assets remain outside the
/// core execution layer.
#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.execution")
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        module = "nautilus_trader.execution",
        extends = PyFeeModel,
    )
)]
pub struct ProbabilityPriceFeeModel {
    schedule: MakerTakerFeeSchedule,
}

impl ProbabilityPriceFeeModel {
    /// Creates a new [`ProbabilityPriceFeeModel`] with explicit default rates.
    #[must_use]
    pub fn new(maker_rate: Decimal, taker_rate: Decimal) -> Self {
        Self {
            schedule: MakerTakerFeeSchedule::new(maker_rate, taker_rate),
        }
    }

    /// Adds or replaces an exact instrument override.
    pub fn set_override(&mut self, instrument_id: InstrumentId, rates: MakerTakerFeeRates) {
        self.schedule.set_override(instrument_id, rates);
    }

    /// Returns the owned fee schedule.
    #[must_use]
    pub fn schedule(&self) -> &MakerTakerFeeSchedule {
        &self.schedule
    }
}

impl FeeModel for ProbabilityPriceFeeModel {
    fn get_commission(
        &self,
        order: &OrderAny,
        fill_quantity: Quantity,
        fill_px: Price,
        instrument: &InstrumentAny,
        _underlying_px: Option<Price>,
    ) -> anyhow::Result<Money> {
        if !matches!(instrument, InstrumentAny::BinaryOption(_)) {
            anyhow::bail!("ProbabilityPriceFeeModel requires a binary option instrument");
        }

        let fill_price = fill_px.as_decimal();
        if !(Decimal::ZERO..=Decimal::ONE).contains(&fill_price) {
            anyhow::bail!("ProbabilityPriceFeeModel requires a fill price in [0, 1]");
        }

        let liquidity_side = order
            .liquidity_side()
            .ok_or_else(|| anyhow::anyhow!("Liquidity side not set"))?;
        if liquidity_side == LiquiditySide::NoLiquiditySide {
            anyhow::bail!("Liquidity side not set");
        }

        let fee_rate = self.schedule.rate_for(instrument.id(), liquidity_side)?;

        let one_minus_p = Decimal::ONE - fill_price;
        let commission = mul_checked(fill_quantity.as_decimal(), fee_rate)
            .and_then(|v| mul_checked(v, fill_price))
            .and_then(|v| mul_checked(v, one_minus_p))
            .map(|v| v.round_dp(5))?;

        Money::from_decimal(commission, instrument.quote_currency()).map_err(Into::into)
    }
}

#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.execution")
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        module = "nautilus_trader.execution",
        extends = PyFeeModel,
    )
)]
pub struct CappedOptionFeeModel {
    schedule: MakerTakerFeeSchedule,
    cap: Decimal,
}

impl CappedOptionFeeModel {
    /// Creates a new [`CappedOptionFeeModel`] instance with explicit rates.
    ///
    /// # Errors
    ///
    /// Returns an error if any supplied rate is negative.
    pub fn new(
        maker_rate: Decimal,
        taker_rate: Decimal,
        cap_rate: Option<Decimal>,
    ) -> anyhow::Result<Self> {
        check_fee_rate(maker_rate, "maker_rate")?;
        check_fee_rate(taker_rate, "taker_rate")?;

        let cap_rate = cap_rate.unwrap_or(dec!(0.125));
        check_fee_rate(cap_rate, "cap_rate")?;

        Ok(Self {
            schedule: MakerTakerFeeSchedule::new(maker_rate, taker_rate),
            cap: cap_rate,
        })
    }

    /// Adds or replaces an exact instrument override.
    ///
    /// # Errors
    ///
    /// Returns an error if any override rate is negative.
    pub fn set_override(
        &mut self,
        instrument_id: InstrumentId,
        rates: MakerTakerFeeRates,
    ) -> anyhow::Result<()> {
        check_fee_rate(rates.maker, "maker_rate")?;
        check_fee_rate(rates.taker, "taker_rate")?;
        self.schedule.set_override(instrument_id, rates);
        Ok(())
    }

    /// Returns the owned fee schedule.
    #[must_use]
    pub fn schedule(&self) -> &MakerTakerFeeSchedule {
        &self.schedule
    }
}

impl FeeModel for CappedOptionFeeModel {
    fn get_commission(
        &self,
        order: &OrderAny,
        fill_quantity: Quantity,
        fill_px: Price,
        instrument: &InstrumentAny,
        underlying_px: Option<Price>,
    ) -> anyhow::Result<Money> {
        check_option_instrument(instrument, "CappedOptionFeeModel")?;
        let liquidity_side = order
            .liquidity_side()
            .ok_or_else(|| anyhow::anyhow!("Liquidity side not set"))?;
        if liquidity_side == LiquiditySide::NoLiquiditySide {
            anyhow::bail!("Liquidity side not set");
        }

        let rate = self.schedule.rate_for(instrument.id(), liquidity_side)?;
        check_fee_rate(rate, "fee_rate")?;
        let multiplier = instrument.multiplier().as_decimal();
        let rate_fee = if instrument.is_inverse() {
            rate
        } else {
            mul_checked(
                rate,
                capped_option_underlying_price(underlying_px)?.as_decimal(),
            )?
        };
        let cap_fee = mul_checked(self.cap, fill_px.as_decimal())?;
        let fee_per_contract = mul_checked(rate_fee.min(cap_fee), multiplier)?;
        let total = mul_checked(fee_per_contract, fill_quantity.as_decimal())?;
        Money::from_decimal(total, commission_currency(instrument)).map_err(Into::into)
    }

    fn validate_commission_context(
        &self,
        instrument: &InstrumentAny,
        underlying_px: Option<Price>,
    ) -> anyhow::Result<()> {
        if !instrument.is_inverse() {
            capped_option_underlying_price(underlying_px)?;
        }

        Ok(())
    }
}

fn capped_option_underlying_price(underlying_px: Option<Price>) -> anyhow::Result<Price> {
    let price = underlying_px.ok_or_else(|| anyhow::anyhow!("Underlying price is required"))?;
    anyhow::ensure!(!price.is_sentinel(), "Underlying price must be defined");
    anyhow::ensure!(
        !price.is_negative(),
        "Underlying price must be non-negative"
    );
    Ok(price)
}

#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.execution")
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        module = "nautilus_trader.execution",
        extends = PyFeeModel,
    )
)]
pub struct TieredNotionalOptionFeeModel {
    schedule: MakerTakerFeeSchedule,
}

impl TieredNotionalOptionFeeModel {
    /// Creates a new [`TieredNotionalOptionFeeModel`] instance with explicit rates.
    ///
    /// # Errors
    ///
    /// Returns an error if any supplied rate is negative.
    pub fn new(maker_rate: Decimal, taker_rate: Decimal) -> anyhow::Result<Self> {
        check_fee_rate(maker_rate, "maker_rate")?;
        check_fee_rate(taker_rate, "taker_rate")?;

        Ok(Self {
            schedule: MakerTakerFeeSchedule::new(maker_rate, taker_rate),
        })
    }

    /// Adds or replaces an exact instrument override.
    ///
    /// # Errors
    ///
    /// Returns an error if any override rate is negative.
    pub fn set_override(
        &mut self,
        instrument_id: InstrumentId,
        rates: MakerTakerFeeRates,
    ) -> anyhow::Result<()> {
        check_fee_rate(rates.maker, "maker_rate")?;
        check_fee_rate(rates.taker, "taker_rate")?;
        self.schedule.set_override(instrument_id, rates);
        Ok(())
    }

    /// Returns the owned fee schedule.
    #[must_use]
    pub fn schedule(&self) -> &MakerTakerFeeSchedule {
        &self.schedule
    }
}

impl FeeModel for TieredNotionalOptionFeeModel {
    fn get_commission(
        &self,
        order: &OrderAny,
        fill_quantity: Quantity,
        fill_px: Price,
        instrument: &InstrumentAny,
        _underlying_px: Option<Price>,
    ) -> anyhow::Result<Money> {
        check_option_instrument(instrument, "TieredNotionalOptionFeeModel")?;
        let liquidity_side = order
            .liquidity_side()
            .ok_or_else(|| anyhow::anyhow!("Liquidity side not set"))?;
        if liquidity_side == LiquiditySide::NoLiquiditySide {
            anyhow::bail!("Liquidity side not set");
        }

        let rate = self.schedule.rate_for(instrument.id(), liquidity_side)?;
        check_fee_rate(rate, "fee_rate")?;
        let notional =
            instrument.try_calculate_notional_value(fill_quantity, fill_px, Some(false))?;
        let total = mul_checked(notional.as_decimal(), rate)?;
        Money::from_decimal(total, notional.currency).map_err(Into::into)
    }
}

fn check_fee_rate(rate: Decimal, name: &str) -> anyhow::Result<()> {
    if rate < Decimal::ZERO {
        anyhow::bail!("`{name}` must be greater than or equal to zero");
    }
    Ok(())
}

fn check_option_instrument(instrument: &InstrumentAny, model_name: &str) -> anyhow::Result<()> {
    if !matches!(
        instrument,
        InstrumentAny::CryptoOption(_) | InstrumentAny::OptionContract(_)
    ) {
        anyhow::bail!("{model_name} requires an option instrument");
    }
    Ok(())
}

fn commission_currency(instrument: &InstrumentAny) -> Currency {
    if instrument.is_inverse() {
        instrument.settlement_currency()
    } else {
        instrument.quote_currency()
    }
}
