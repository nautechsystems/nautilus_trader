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

//! Python bindings from [PyO3](https://pyo3.rs).

#![expect(
    clippy::missing_errors_doc,
    reason = "errors documented on underlying Rust methods"
)]

pub mod algorithm;
pub mod controller;
pub mod sessions;
pub mod strategy;

mod delivery;

#[cfg(feature = "examples")]
pub mod examples;

use pyo3::{prelude::*, pymodule};

/// Exposed through `nautilus_trader.trading`.
///
/// # Errors
///
/// Returns an error if registering any module components fails.
#[pymodule]
pub fn trading(_: Python<'_>, m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<crate::sessions::ForexSession>()?;
    m.add_function(wrap_pyfunction!(sessions::py_fx_local_from_utc, m)?)?;
    m.add_function(wrap_pyfunction!(sessions::py_fx_next_start, m)?)?;
    m.add_function(wrap_pyfunction!(sessions::py_fx_prev_start, m)?)?;
    m.add_function(wrap_pyfunction!(sessions::py_fx_next_end, m)?)?;
    m.add_function(wrap_pyfunction!(sessions::py_fx_prev_end, m)?)?;
    m.add_class::<strategy::PyStrategy>()?;
    m.add_class::<crate::controller::ImportableControllerConfig>()?;
    m.add_class::<crate::strategy::StrategyConfig>()?;
    m.add_class::<crate::strategy::ImportableStrategyConfig>()?;
    m.add_class::<algorithm::PyExecutionAlgorithm>()?;
    m.add_class::<crate::algorithm::ExecutionAlgorithmConfig>()?;
    m.add_class::<crate::algorithm::ImportableExecutionAlgorithmConfig>()?;
    m.add_class::<algorithm::PySplitAlgorithm>()?;
    m.add_class::<algorithm::PyTwapAlgorithm>()?;
    #[cfg(feature = "examples")]
    m.add_class::<examples::PyCompositeMarketMaker>()?;
    #[cfg(feature = "examples")]
    m.add_class::<crate::examples::strategies::CompositeMarketMakerConfig>()?;
    #[cfg(feature = "examples")]
    m.add_class::<examples::PyEmaCross>()?;
    #[cfg(feature = "examples")]
    m.add_class::<crate::examples::strategies::EmaCrossConfig>()?;
    #[cfg(feature = "examples")]
    m.add_class::<examples::PyGridMarketMaker>()?;
    #[cfg(feature = "examples")]
    m.add_class::<crate::examples::strategies::GridMarketMakerConfig>()?;
    #[cfg(feature = "examples")]
    m.add_class::<examples::PyDeltaNeutralVol>()?;
    #[cfg(feature = "examples")]
    m.add_class::<crate::examples::strategies::DeltaNeutralVolConfig>()?;
    #[cfg(feature = "examples")]
    m.add_class::<examples::PyHurstVpinDirectional>()?;
    #[cfg(feature = "examples")]
    m.add_class::<crate::examples::strategies::HurstVpinDirectionalConfig>()?;
    #[cfg(feature = "examples")]
    m.add_class::<examples::PyOrderBookImbalance>()?;
    #[cfg(feature = "examples")]
    m.add_class::<crate::examples::strategies::OrderBookImbalanceConfig>()?;
    Ok(())
}
