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

//! Python bindings from [PyO3](https://pyo3.rs).

#![expect(
    clippy::missing_errors_doc,
    reason = "errors documented on underlying Rust methods"
)]

use nautilus_core::{python::to_pyvalue_err, register_pyo3_constants};
use pyo3::{PyErr, prelude::*};

pub mod account;
pub mod common;
pub mod data;
pub mod enums;
pub mod events;
pub mod identifiers;
pub mod instruments;
pub mod macros;
pub mod orderbook;
pub mod orders;
pub mod position;
pub mod reports;
pub mod types;

#[cfg(feature = "defi")]
pub mod defi;

use crate::{
    data::{
        CustomDataTrait, ensure_py_extractor_registered, ensure_rust_extractor_registered,
        get_rust_extractor,
        greeks::{GreeksData, PortfolioGreeks, YieldCurve},
    },
    identifiers::{InstrumentIdError, OptionSeriesIdError},
    types::{
        CurrencyLookupError,
        fixed::{FIXED_PRECISION, FIXED_SCALAR, HIGH_PRECISION_MODE, PRECISION_BYTES},
    },
};

/// Converts an instrument ID validation failure to a Python `ValueError`.
#[must_use]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Result::map_err passes owned errors to conversion functions"
)]
pub fn instrument_id_error_to_pyvalue_err(e: InstrumentIdError) -> PyErr {
    to_pyvalue_err(e)
}

/// Converts an option series ID validation failure to a Python `ValueError`.
#[must_use]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Result::map_err passes owned errors to conversion functions"
)]
pub fn option_series_id_error_to_pyvalue_err(e: OptionSeriesIdError) -> PyErr {
    to_pyvalue_err(e)
}

/// Converts a currency lookup failure to a Python `ValueError`.
#[must_use]
#[allow(
    clippy::needless_pass_by_value,
    reason = "Result::map_err passes owned errors to conversion functions"
)]
pub fn currency_lookup_error_to_pyvalue_err(e: CurrencyLookupError) -> PyErr {
    to_pyvalue_err(e)
}

/// Exposed through `nautilus_trader.model`.
///
/// # Errors
///
/// Returns an error if registering any module components fails.
#[pymodule]
pub fn model(_: Python<'_>, m: &Bound<'_, PyModule>) -> PyResult<()> {
    let _result = ensure_rust_extractor_registered::<GreeksData>();
    let _result = ensure_rust_extractor_registered::<PortfolioGreeks>();
    let _result = ensure_rust_extractor_registered::<YieldCurve>();

    for type_name in [
        GreeksData::type_name_static(),
        PortfolioGreeks::type_name_static(),
        YieldCurve::type_name_static(),
    ] {
        if let Some(extractor) = get_rust_extractor(type_name) {
            let _result = ensure_py_extractor_registered(type_name, extractor);
        }
    }

    // Types
    register_pyo3_constants!(
        "nautilus_trader.model",
        m,
        HIGH_PRECISION = HIGH_PRECISION_MODE,
        FIXED_SCALAR,
        FIXED_PRECISION,
        PRECISION_BYTES,
    );
    m.add_class::<crate::types::currency::Currency>()?;
    m.add_class::<crate::types::money::Money>()?;
    m.add_class::<crate::types::price::Price>()?;
    m.add_class::<crate::types::quantity::Quantity>()?;
    m.add_class::<crate::types::balance::AccountBalance>()?;
    m.add_class::<crate::types::balance::MarginBalance>()?;
    m.add_class::<crate::python::common::EnumIterator>()?;
    // Data
    m.add_class::<data::PyNautilusDataType>()?;
    m.add_class::<data::PyNautilusRecordType>()?;
    m.add_class::<instruments::PyNautilusInstrumentType>()?;
    for record_type in <crate::data::NautilusRecordType as strum::IntoEnumIterator>::iter() {
        m.getattr("NautilusRecordType")?.setattr(
            record_type.to_string(),
            Py::new(m.py(), data::PyNautilusRecordType::new(record_type))?,
        )?;
    }

    for instrument_type in
        <crate::instruments::NautilusInstrumentType as strum::IntoEnumIterator>::iter()
    {
        m.getattr("NautilusInstrumentType")?.setattr(
            instrument_type.to_string(),
            Py::new(
                m.py(),
                instruments::PyNautilusInstrumentType::new(instrument_type),
            )?,
        )?;
    }

    m.add_class::<crate::data::DataType>()?;
    m.add_class::<crate::data::CustomData>()?;
    m.add_function(pyo3::wrap_pyfunction!(
        crate::python::data::deserialize_custom_from_json,
        m
    )?)?;
    m.add_function(pyo3::wrap_pyfunction!(
        crate::python::data::register_custom_data_class,
        m
    )?)?;
    m.add_function(pyo3::wrap_pyfunction!(
        crate::python::data::custom::custom_data_backend_kind,
        m
    )?)?;
    m.add_class::<crate::data::bar::BarSpecification>()?;
    m.add_class::<crate::data::bar::BarType>()?;
    m.add_class::<crate::data::bar::Bar>()?;
    m.add_class::<crate::data::bet::Bet>()?;
    m.add_class::<crate::data::bet::BetPosition>()?;
    m.add_class::<crate::data::order::BookOrder>()?;
    m.add_class::<crate::data::mark::MarkPriceUpdate>()?;
    m.add_class::<crate::data::index::IndexPriceUpdate>()?;
    m.add_class::<crate::data::delta::OrderBookDelta>()?;
    m.add_class::<crate::data::deltas::OrderBookDeltas>()?;
    m.add_class::<crate::data::depth::OrderBookDepth>()?;
    m.add_class::<crate::data::quote::QuoteTick>()?;
    m.add_class::<crate::data::status::InstrumentStatus>()?;
    m.add_class::<crate::data::trade::TradeTick>()?;
    m.add_class::<crate::data::close::InstrumentClose>()?;
    m.add_class::<crate::data::funding::FundingRateUpdate>()?;
    m.add_class::<crate::data::greeks::OptionGreekValues>()?;
    m.add_class::<crate::data::greeks::BlackScholesGreeksResult>()?;
    m.add_class::<crate::data::greeks::GreeksData>()?;
    m.add_class::<crate::data::greeks::PortfolioGreeks>()?;
    m.add_class::<crate::data::greeks::YieldCurve>()?;
    m.add_class::<crate::data::option_chain::OptionGreeks>()?;
    m.add_class::<crate::data::option_chain::OptionChainLegSource>()?;
    m.add_class::<crate::data::option_chain::OptionChainReference>()?;
    m.add_class::<crate::data::option_chain::OptionChainSlice>()?;
    m.add_class::<crate::data::option_chain::OptionStrikeData>()?;
    m.add_class::<crate::python::data::option_chain::PyStrikeRange>()?;
    m.add_function(wrap_pyfunction!(
        crate::python::data::greeks::py_black_scholes_greeks,
        m
    )?)?;
    m.add_function(wrap_pyfunction!(
        crate::python::data::greeks::py_imply_vol,
        m
    )?)?;
    m.add_function(wrap_pyfunction!(
        crate::python::data::greeks::py_imply_vol_and_greeks,
        m
    )?)?;
    m.add_function(wrap_pyfunction!(
        crate::python::data::greeks::py_refine_vol_and_greeks,
        m
    )?)?;
    // Enums
    m.add_class::<crate::enums::AccountType>()?;
    m.add_class::<crate::enums::AggregationSource>()?;
    m.add_class::<crate::enums::AggressorSide>()?;
    m.add_class::<crate::enums::AssetClass>()?;
    m.add_class::<crate::enums::AvgPxReconciliation>()?;
    m.add_class::<crate::enums::BarAggregation>()?;
    m.add_class::<crate::enums::BarIntervalType>()?;
    m.add_class::<crate::enums::BetSide>()?;
    m.add_class::<crate::enums::BookAction>()?;
    m.add_class::<crate::enums::BookType>()?;
    m.add_class::<crate::enums::ContingencyType>()?;
    m.add_class::<crate::enums::ContinuousFutureAdjustmentType>()?;
    m.add_class::<crate::enums::CurrencyType>()?;
    m.add_class::<crate::enums::ExerciseStyle>()?;
    m.add_class::<crate::enums::GreeksConvention>()?;
    m.add_class::<crate::enums::InstrumentClass>()?;
    m.add_class::<crate::enums::InstrumentCloseType>()?;
    m.add_class::<crate::enums::LiquiditySide>()?;
    m.add_class::<crate::enums::MarketStatus>()?;
    m.add_class::<crate::enums::MarketStatusAction>()?;
    m.add_class::<crate::enums::OmsType>()?;
    m.add_class::<crate::enums::OptionKind>()?;
    m.add_class::<crate::enums::OptionPremiumStyle>()?;
    m.add_class::<crate::enums::OptionSideFilter>()?;
    m.add_class::<crate::enums::OtoTriggerMode>()?;
    m.add_class::<crate::enums::OrderSide>()?;
    m.add_class::<crate::enums::OrderStatus>()?;
    m.add_class::<crate::enums::OrderType>()?;
    m.add_class::<crate::enums::PositionAdjustmentType>()?;
    m.add_class::<crate::enums::PositionSide>()?;
    m.add_class::<crate::enums::PriceType>()?;
    m.add_class::<crate::enums::RecordFlag>()?;
    m.add_class::<crate::enums::SettlementType>()?;
    m.add_class::<crate::enums::TimeInForce>()?;
    m.add_class::<crate::enums::TradingState>()?;
    m.add_class::<crate::enums::TrailingOffsetType>()?;
    m.add_class::<crate::enums::TriggerType>()?;
    // Identifiers
    m.add_class::<crate::identifiers::AccountId>()?;
    m.add_class::<crate::identifiers::ActorId>()?;
    m.add_class::<crate::identifiers::ClientId>()?;
    m.add_class::<crate::identifiers::ClientOrderId>()?;
    m.add_class::<crate::identifiers::ComponentId>()?;
    m.add_class::<crate::identifiers::ExecAlgorithmId>()?;
    m.add_class::<crate::identifiers::InstrumentId>()?;
    m.add_class::<crate::identifiers::OrderListId>()?;
    m.add_class::<crate::identifiers::PositionId>()?;
    m.add_class::<crate::identifiers::StrategyId>()?;
    m.add_class::<crate::identifiers::Symbol>()?;
    m.add_class::<crate::identifiers::TradeId>()?;
    m.add_class::<crate::identifiers::TraderId>()?;
    m.add_class::<crate::identifiers::Venue>()?;
    m.add_class::<crate::identifiers::VenueOrderId>()?;
    m.add_class::<crate::identifiers::OptionSeriesId>()?;
    m.add_function(wrap_pyfunction!(
        crate::python::identifiers::py_new_generic_spread_id,
        m
    )?)?;
    m.add_function(wrap_pyfunction!(
        crate::python::identifiers::py_generic_spread_id_to_list,
        m
    )?)?;
    // Orders
    m.add_class::<crate::orders::LimitOrder>()?;
    m.add_class::<crate::orders::LimitIfTouchedOrder>()?;
    m.add_class::<crate::orders::MarketIfTouchedOrder>()?;
    m.add_class::<crate::orders::MarketOrder>()?;
    m.add_class::<crate::orders::MarketToLimitOrder>()?;
    m.add_class::<crate::orders::OrderList>()?;
    m.add_class::<crate::orders::StopLimitOrder>()?;
    m.add_class::<crate::orders::StopMarketOrder>()?;
    m.add_class::<crate::orders::TrailingStopLimitOrder>()?;
    m.add_class::<crate::orders::TrailingStopMarketOrder>()?;
    // Reports
    m.add_class::<crate::reports::fill::FillReport>()?;
    m.add_class::<crate::reports::order::OrderStatusReport>()?;
    m.add_class::<crate::reports::position::PositionStatusReport>()?;
    m.add_class::<crate::reports::mass_status::ExecutionMassStatus>()?;
    // Position
    m.add_class::<crate::position::Position>()?;
    m.add_function(wrap_pyfunction!(
        crate::python::position::py_fold_net_position,
        m
    )?)?;
    // Instruments
    m.add_class::<instruments::tick_scheme::PyFixedTickScheme>()?;
    m.add_class::<instruments::tick_scheme::PyTieredTickScheme>()?;
    m.add_class::<instruments::tick_scheme::PySignificantFiguresTickScheme>()?;
    m.add_function(wrap_pyfunction!(
        instruments::tick_scheme::py_register_tick_scheme,
        m
    )?)?;
    m.add_function(wrap_pyfunction!(
        instruments::tick_scheme::py_get_tick_scheme,
        m
    )?)?;
    m.add_function(wrap_pyfunction!(
        instruments::tick_scheme::py_list_tick_schemes,
        m
    )?)?;
    m.add_class::<crate::instruments::BettingInstrument>()?;
    m.add_class::<crate::instruments::BinaryOption>()?;
    m.add_class::<crate::instruments::Cfd>()?;
    m.add_class::<crate::instruments::Commodity>()?;
    m.add_class::<crate::instruments::CryptoFuture>()?;
    m.add_class::<crate::instruments::CryptoFuturesSpread>()?;
    m.add_class::<crate::instruments::CryptoOption>()?;
    m.add_class::<crate::instruments::CryptoOptionSpread>()?;
    m.add_class::<crate::instruments::CryptoPerpetual>()?;
    m.add_class::<crate::instruments::CurrencyPair>()?;
    m.add_class::<crate::instruments::Equity>()?;
    m.add_class::<crate::instruments::FuturesContract>()?;
    m.add_class::<crate::instruments::FuturesSpread>()?;
    m.add_class::<crate::instruments::IndexInstrument>()?;
    m.add_class::<crate::instruments::OptionContract>()?;
    m.add_class::<crate::instruments::OptionSpread>()?;
    m.add_class::<crate::instruments::PerpetualContract>()?;
    m.add_class::<crate::instruments::SyntheticInstrument>()?;
    m.add_class::<crate::instruments::TokenizedAsset>()?;
    // Order book
    m.add_class::<crate::orderbook::book::OrderBook>()?;
    m.add_class::<crate::orderbook::level::BookLevel>()?;
    m.add_function(wrap_pyfunction!(
        crate::python::orderbook::book::py_update_book_with_quote_tick,
        m
    )?)?;
    m.add_function(wrap_pyfunction!(
        crate::python::orderbook::book::py_update_book_with_trade_tick,
        m
    )?)?;
    m.add_class::<crate::orderbook::own::OwnOrderBook>()?;
    m.add_class::<crate::orderbook::own::OwnBookOrder>()?;
    // Events
    m.add_class::<crate::events::AccountState>()?;
    m.add_class::<crate::events::OrderDenied>()?;
    m.add_class::<crate::events::OrderFilled>()?;
    m.add_class::<crate::events::OrderFillVoided>()?;
    m.add_class::<crate::events::OrderInitialized>()?;
    m.add_class::<crate::events::OrderRejected>()?;
    m.add_class::<crate::events::OrderTriggered>()?;
    m.add_class::<crate::events::OrderSubmitted>()?;
    m.add_class::<crate::events::OrderEmulated>()?;
    m.add_class::<crate::events::OrderReleased>()?;
    m.add_class::<crate::events::OrderUpdated>()?;
    m.add_class::<crate::events::OrderPendingUpdate>()?;
    m.add_class::<crate::events::OrderPendingCancel>()?;
    m.add_class::<crate::events::OrderModifyDenied>()?;
    m.add_class::<crate::events::OrderModifyRejected>()?;
    m.add_class::<crate::events::OrderAccepted>()?;
    m.add_class::<crate::events::OrderCancelDenied>()?;
    m.add_class::<crate::events::OrderCancelRejected>()?;
    m.add_class::<crate::events::OrderCanceled>()?;
    m.add_class::<crate::events::OrderExpired>()?;
    m.add_class::<crate::events::OrderSnapshot>()?;
    m.add_class::<crate::events::PositionOpened>()?;
    m.add_class::<crate::events::PositionChanged>()?;
    m.add_class::<crate::events::PositionClosed>()?;
    m.add_class::<crate::events::PositionAdjusted>()?;
    m.add_class::<crate::events::PositionSnapshot>()?;
    m.add_class::<crate::events::PortfolioSnapshot>()?;
    // Accounts
    m.add_class::<crate::accounts::BettingAccount>()?;
    m.add_class::<crate::accounts::CashAccount>()?;
    m.add_class::<crate::accounts::MarginAccount>()?;
    m.add_class::<crate::accounts::WalletAccount>()?;
    m.add_class::<account::margin_model::PyMarginModel>()?;
    m.add_class::<crate::accounts::margin_model::StandardMarginModel>()?;
    m.add_class::<crate::accounts::margin_model::LeveragedMarginModel>()?;
    m.add_function(wrap_pyfunction!(
        crate::python::account::transformer::betting_account_from_account_events,
        m
    )?)?;
    m.add_function(wrap_pyfunction!(
        crate::python::account::transformer::cash_account_from_account_events,
        m
    )?)?;
    m.add_function(wrap_pyfunction!(
        crate::python::account::transformer::margin_account_from_account_events,
        m
    )?)?;
    m.add_function(wrap_pyfunction!(
        crate::python::account::transformer::wallet_account_from_account_events,
        m
    )?)?;
    m.add_function(wrap_pyfunction!(
        crate::python::data::bet::py_calc_bets_pnl,
        m
    )?)?;
    m.add_function(wrap_pyfunction!(
        crate::python::data::bet::py_probability_to_bet,
        m
    )?)?;
    m.add_function(wrap_pyfunction!(
        crate::python::data::bet::py_inverse_probability_to_bet,
        m
    )?)?;

    // DeFi
    #[cfg(feature = "defi")]
    {
        m.add_class::<crate::defi::chain::Blockchain>()?;
        m.add_class::<crate::defi::chain::Chain>()?;
        m.add_class::<crate::defi::token::Token>()?;
        m.add_class::<crate::defi::dex::AmmType>()?;
        m.add_class::<crate::defi::dex::Dex>()?;
        m.add_class::<crate::defi::amm::Pool>()?;
        m.add_class::<crate::defi::data::PoolSwap>()?;
        m.add_class::<crate::defi::data::PoolLiquidityUpdateType>()?;
        m.add_class::<crate::defi::data::PoolLiquidityUpdate>()?;
        m.add_class::<crate::defi::data::PoolFeeCollect>()?;
        m.add_class::<crate::defi::data::PoolFeeProtocolUpdate>()?;
        m.add_class::<crate::defi::data::PoolFeeProtocolCollect>()?;
        m.add_class::<crate::defi::data::PoolFlash>()?;
        m.add_class::<crate::defi::data::Transaction>()?;
        m.add_class::<crate::defi::data::Block>()?;
        m.add_class::<crate::defi::data::DefiData>()?;
        m.add_class::<crate::defi::dex::DexType>()?;
        m.add_class::<crate::defi::pool_analysis::PoolSnapshot>()?;
        m.add_class::<crate::defi::pool_analysis::PoolProfiler>()?;
        m.add_class::<crate::defi::pool_analysis::position::PoolPosition>()?;
        m.add_class::<crate::defi::pool_analysis::quote::SwapQuote>()?;
        m.add_class::<crate::defi::pool_analysis::size_estimator::SizeForImpactResult>()?;
        m.add_class::<crate::defi::pool_analysis::snapshot::PoolAnalytics>()?;
        m.add_class::<crate::defi::pool_analysis::snapshot::PoolState>()?;
        m.add_class::<crate::defi::tick_map::tick::PoolTick>()?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Once;

    use pyo3::{Python, exceptions::PyValueError};
    use rstest::rstest;

    use super::*;

    fn ensure_python_initialized() {
        static INIT: Once = Once::new();
        INIT.call_once(|| {
            Python::initialize();
        });
    }

    #[rstest]
    fn test_instrument_id_error_to_pyvalue_err_preserves_display_text() {
        ensure_python_initialized();

        let error = "BTCUSDT"
            .parse::<crate::identifiers::InstrumentId>()
            .unwrap_err();

        Python::attach(|py| {
            let py_err = instrument_id_error_to_pyvalue_err(error);

            assert!(py_err.is_instance_of::<PyValueError>(py));
            assert_eq!(
                py_err.value(py).to_string(),
                "invalid `InstrumentId` value 'BTCUSDT': missing '.' separator between symbol and venue components"
            );
        });
    }

    #[rstest]
    fn test_option_series_id_error_to_pyvalue_err_preserves_display_text() {
        ensure_python_initialized();

        let error = "DERIBIT:BTC:USD"
            .parse::<crate::identifiers::OptionSeriesId>()
            .unwrap_err();

        Python::attach(|py| {
            let py_err = option_series_id_error_to_pyvalue_err(error);

            assert!(py_err.is_instance_of::<PyValueError>(py));
            assert_eq!(
                py_err.value(py).to_string(),
                "invalid `OptionSeriesId` value 'DERIBIT:BTC:USD': expected format 'VENUE:UNDERLYING:[REFERENCE:]SETTLEMENT:EXPIRY'"
            );
        });
    }

    #[rstest]
    fn test_currency_lookup_error_to_pyvalue_err_preserves_display_text() {
        ensure_python_initialized();

        let error = "UNKNOWN_CURRENCY"
            .parse::<crate::types::Currency>()
            .unwrap_err();

        Python::attach(|py| {
            let py_err = currency_lookup_error_to_pyvalue_err(error);

            assert!(py_err.is_instance_of::<PyValueError>(py));
            assert_eq!(
                py_err.value(py).to_string(),
                "Unknown currency: UNKNOWN_CURRENCY"
            );
        });
    }
}
