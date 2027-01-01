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

use std::{
    cell::RefCell,
    fmt::{Debug, Display},
    rc::Rc,
};

#[cfg(all(feature = "simulation", madsim))]
use madsim::rand::RngCore;
use nautilus_core::{
    UnixNanos,
    correctness::{check_in_range_inclusive_f64, check_non_negative_f64},
};
pub use nautilus_model::fills::FillModel;
use nautilus_model::{
    data::order::BookOrder,
    enums::{BookType, OrderSide},
    instruments::{Instrument, InstrumentAny},
    orderbook::OrderBook,
    orders::{Order, OrderAny},
    types::{Price, Quantity},
};
use rand::{RngExt, SeedableRng, rngs::StdRng};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

#[cfg(feature = "python")]
use crate::python::fill::PythonFillModel;

// Sentinel size used as "unlimited" liquidity in the synthetic fill book.
const UNLIMITED_LIQUIDITY_UNITS: u64 = 10_000_000_000;
const DEFAULT_RECENT_VOLUME: f64 = 1000.0;

/// Shared runtime handle for a fill model.
#[derive(Clone)]
pub struct FillModelHandle(Rc<RefCell<dyn FillModel>>);

impl FillModelHandle {
    /// Creates a new [`FillModelHandle`] from a fill model.
    #[must_use]
    pub fn new<T>(model: T) -> Self
    where
        T: FillModel + 'static,
    {
        Self(Rc::new(RefCell::new(model)))
    }

    /// Creates a new [`FillModelHandle`] from an existing reference-counted model.
    #[must_use]
    pub fn from_rc(model: Rc<RefCell<dyn FillModel>>) -> Self {
        Self(model)
    }
}

impl Debug for FillModelHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple(stringify!(FillModelHandle))
            .field(&"<dyn FillModel>")
            .finish()
    }
}

impl FillModel for FillModelHandle {
    fn reset(&mut self) -> anyhow::Result<()> {
        self.0
            .try_borrow_mut()
            .map_err(|e| anyhow::anyhow!("Cannot reset fill model: {e}"))?
            .reset()
    }

    fn is_limit_filled(&mut self) -> anyhow::Result<bool> {
        self.0.borrow_mut().is_limit_filled()
    }

    fn is_slipped(&mut self) -> anyhow::Result<bool> {
        self.0.borrow_mut().is_slipped()
    }

    fn fill_limit_inside_spread(&self) -> anyhow::Result<bool> {
        self.0.borrow().fill_limit_inside_spread()
    }

    fn get_orderbook_for_fill_simulation(
        &mut self,
        instrument: &InstrumentAny,
        order: &OrderAny,
        best_bid: Option<Price>,
        best_ask: Option<Price>,
    ) -> anyhow::Result<Option<OrderBook>> {
        self.0
            .borrow_mut()
            .get_orderbook_for_fill_simulation(instrument, order, best_bid, best_ask)
    }
}

impl Default for FillModelHandle {
    fn default() -> Self {
        FillModelAny::default().into()
    }
}

impl From<FillModelAny> for FillModelHandle {
    fn from(model: FillModelAny) -> Self {
        Self::new(model)
    }
}

#[derive(Clone, Debug)]
pub enum FillModelAny {
    Default(DefaultFillModel),
    BestPrice(BestPriceFillModel),
    OneTickSlippage(OneTickSlippageFillModel),
    Probabilistic(ProbabilisticFillModel),
    TwoTier(TwoTierFillModel),
    ThreeTier(ThreeTierFillModel),
    LimitOrderPartialFill(LimitOrderPartialFillModel),
    SizeAware(SizeAwareFillModel),
    CompetitionAware(CompetitionAwareFillModel),
    VolumeSensitive(VolumeSensitiveFillModel),
    MarketHours(MarketHoursFillModel),
    #[cfg(feature = "python")]
    Python(PythonFillModel),
}

macro_rules! dispatch_fill_model {
    ($self:expr, $method:ident ( $($arg:expr),* $(,)? )) => {
        match $self {
            Self::Default(m) => m.$method($($arg),*),
            Self::BestPrice(m) => m.$method($($arg),*),
            Self::OneTickSlippage(m) => m.$method($($arg),*),
            Self::Probabilistic(m) => m.$method($($arg),*),
            Self::TwoTier(m) => m.$method($($arg),*),
            Self::ThreeTier(m) => m.$method($($arg),*),
            Self::LimitOrderPartialFill(m) => m.$method($($arg),*),
            Self::SizeAware(m) => m.$method($($arg),*),
            Self::CompetitionAware(m) => m.$method($($arg),*),
            Self::VolumeSensitive(m) => m.$method($($arg),*),
            Self::MarketHours(m) => m.$method($($arg),*),
            #[cfg(feature = "python")]
            Self::Python(m) => m.$method($($arg),*),
        }
    };
}

impl FillModel for FillModelAny {
    fn reset(&mut self) -> anyhow::Result<()> {
        dispatch_fill_model!(self, reset())
    }

    fn is_limit_filled(&mut self) -> anyhow::Result<bool> {
        dispatch_fill_model!(self, is_limit_filled())
    }

    fn is_slipped(&mut self) -> anyhow::Result<bool> {
        dispatch_fill_model!(self, is_slipped())
    }

    fn fill_limit_inside_spread(&self) -> anyhow::Result<bool> {
        dispatch_fill_model!(self, fill_limit_inside_spread())
    }

    fn get_orderbook_for_fill_simulation(
        &mut self,
        instrument: &InstrumentAny,
        order: &OrderAny,
        best_bid: Option<Price>,
        best_ask: Option<Price>,
    ) -> anyhow::Result<Option<OrderBook>> {
        dispatch_fill_model!(
            self,
            get_orderbook_for_fill_simulation(instrument, order, best_bid, best_ask)
        )
    }
}

impl Default for FillModelAny {
    fn default() -> Self {
        Self::Default(DefaultFillModel::default())
    }
}

impl Display for FillModelAny {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Default(m) => write!(f, "{m}"),
            Self::BestPrice(_) => write!(f, "BestPriceFillModel"),
            Self::OneTickSlippage(_) => write!(f, "OneTickSlippageFillModel"),
            Self::Probabilistic(_) => write!(f, "ProbabilisticFillModel"),
            Self::TwoTier(_) => write!(f, "TwoTierFillModel"),
            Self::ThreeTier(_) => write!(f, "ThreeTierFillModel"),
            Self::LimitOrderPartialFill(_) => write!(f, "LimitOrderPartialFillModel"),
            Self::SizeAware(_) => write!(f, "SizeAwareFillModel"),
            Self::CompetitionAware(_) => write!(f, "CompetitionAwareFillModel"),
            Self::VolumeSensitive(_) => write!(f, "VolumeSensitiveFillModel"),
            Self::MarketHours(_) => write!(f, "MarketHoursFillModel"),
            #[cfg(feature = "python")]
            Self::Python(_) => write!(f, "PythonFillModel"),
        }
    }
}

#[derive(Debug)]
pub struct ProbabilisticFillState {
    prob_fill_on_limit: f64,
    prob_slippage: f64,
    random_seed: Option<u64>,
    rng: StdRng,
}

impl ProbabilisticFillState {
    /// Creates a new [`ProbabilisticFillState`] instance.
    ///
    /// # Errors
    ///
    /// Returns an error if probability parameters are not in range [0, 1].
    pub fn new(
        prob_fill_on_limit: f64,
        prob_slippage: f64,
        random_seed: Option<u64>,
    ) -> anyhow::Result<Self> {
        check_in_range_inclusive_f64(prob_fill_on_limit, 0.0, 1.0, "prob_fill_on_limit")?;
        check_in_range_inclusive_f64(prob_slippage, 0.0, 1.0, "prob_slippage")?;
        let rng = rng_for_seed(random_seed);
        Ok(Self {
            prob_fill_on_limit,
            prob_slippage,
            random_seed,
            rng,
        })
    }

    fn default_state() -> Self {
        Self {
            prob_fill_on_limit: 1.0,
            prob_slippage: 0.0,
            random_seed: None,
            rng: default_std_rng(),
        }
    }

    fn reset(&mut self) {
        if let Some(seed) = self.random_seed {
            self.rng = StdRng::seed_from_u64(seed);
        }
    }

    pub fn is_limit_filled(&mut self) -> bool {
        self.event_success(self.prob_fill_on_limit)
    }

    pub fn is_slipped(&mut self) -> bool {
        self.event_success(self.prob_slippage)
    }

    pub fn random_bool(&mut self, probability: f64) -> bool {
        self.event_success(probability)
    }

    // Range validation tolerates float error just outside [0, 1], which `random_bool` rejects
    fn event_success(&mut self, probability: f64) -> bool {
        if probability <= 0.0 {
            false
        } else if probability >= 1.0 {
            true
        } else {
            self.rng.random_bool(probability)
        }
    }
}

impl Clone for ProbabilisticFillState {
    fn clone(&self) -> Self {
        Self {
            prob_fill_on_limit: self.prob_fill_on_limit,
            prob_slippage: self.prob_slippage,
            random_seed: self.random_seed,
            rng: rng_for_seed(self.random_seed),
        }
    }
}

macro_rules! impl_probabilistic_fill_methods {
    () => {
        fn reset(&mut self) -> anyhow::Result<()> {
            self.state.reset();
            Ok(())
        }

        fn is_limit_filled(&mut self) -> anyhow::Result<bool> {
            Ok(self.state.is_limit_filled())
        }

        fn is_slipped(&mut self) -> anyhow::Result<bool> {
            Ok(self.state.is_slipped())
        }
    };
}

/// Fill model that uses fill and slippage probabilities with standard matching-engine liquidity.
#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.execution", unsendable, from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.execution")
)]
pub struct DefaultFillModel {
    state: ProbabilisticFillState,
}

impl DefaultFillModel {
    /// Creates a new [`DefaultFillModel`] instance.
    ///
    /// # Errors
    ///
    /// Returns an error if probability parameters are not in range [0, 1].
    pub fn new(
        prob_fill_on_limit: f64,
        prob_slippage: f64,
        random_seed: Option<u64>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            state: ProbabilisticFillState::new(prob_fill_on_limit, prob_slippage, random_seed)?,
        })
    }
}

impl Default for DefaultFillModel {
    fn default() -> Self {
        Self {
            state: ProbabilisticFillState::default_state(),
        }
    }
}

impl Display for DefaultFillModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "DefaultFillModel(prob_fill_on_limit={}, prob_slippage={})",
            self.state.prob_fill_on_limit, self.state.prob_slippage
        )
    }
}

impl FillModel for DefaultFillModel {
    impl_probabilistic_fill_methods!();
}

/// Fill model that executes all orders at the best available price with unlimited liquidity.
#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.execution", unsendable, from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.execution")
)]
pub struct BestPriceFillModel {
    state: ProbabilisticFillState,
}

impl BestPriceFillModel {
    /// Creates a new [`BestPriceFillModel`] instance.
    ///
    /// # Errors
    ///
    /// Returns an error if probability parameters are not in range [0, 1].
    pub fn new(
        prob_fill_on_limit: f64,
        prob_slippage: f64,
        random_seed: Option<u64>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            state: ProbabilisticFillState::new(prob_fill_on_limit, prob_slippage, random_seed)?,
        })
    }
}

impl Default for BestPriceFillModel {
    fn default() -> Self {
        Self {
            state: ProbabilisticFillState::default_state(),
        }
    }
}

impl FillModel for BestPriceFillModel {
    impl_probabilistic_fill_methods!();

    fn fill_limit_inside_spread(&self) -> anyhow::Result<bool> {
        Ok(true)
    }

    fn get_orderbook_for_fill_simulation(
        &mut self,
        instrument: &InstrumentAny,
        order: &OrderAny,
        best_bid: Option<Price>,
        best_ask: Option<Price>,
    ) -> anyhow::Result<Option<OrderBook>> {
        let (Some(mut best_bid), Some(mut best_ask)) = (best_bid, best_ask) else {
            return Ok(None);
        };

        // A limit at or inside the spread fills at its own price; a passive limit uses the
        // standard fill logic.
        if let Some(price) = order.price() {
            match order.order_side() {
                OrderSide::Buy if price < best_ask => {
                    if price < best_bid {
                        return Ok(None);
                    }

                    best_ask = price;
                }
                OrderSide::Sell if price > best_bid => {
                    if price > best_ask {
                        return Ok(None);
                    }

                    best_bid = price;
                }
                _ => {}
            }
        }

        let size = unlimited_liquidity(instrument.size_precision());
        let book = build_fill_book(instrument, &[(best_bid, best_ask, size)]);
        Ok(Some(book))
    }
}

/// Fill model that forces exactly one tick of slippage for all orders.
#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.execution", unsendable, from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.execution")
)]
pub struct OneTickSlippageFillModel {
    state: ProbabilisticFillState,
}

impl OneTickSlippageFillModel {
    /// Creates a new [`OneTickSlippageFillModel`] instance.
    ///
    /// # Errors
    ///
    /// Returns an error if probability parameters are not in range [0, 1].
    pub fn new(
        prob_fill_on_limit: f64,
        prob_slippage: f64,
        random_seed: Option<u64>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            state: ProbabilisticFillState::new(prob_fill_on_limit, prob_slippage, random_seed)?,
        })
    }
}

impl Default for OneTickSlippageFillModel {
    fn default() -> Self {
        Self {
            state: ProbabilisticFillState::default_state(),
        }
    }
}

impl FillModel for OneTickSlippageFillModel {
    impl_probabilistic_fill_methods!();

    fn get_orderbook_for_fill_simulation(
        &mut self,
        instrument: &InstrumentAny,
        _order: &OrderAny,
        best_bid: Option<Price>,
        best_ask: Option<Price>,
    ) -> anyhow::Result<Option<OrderBook>> {
        let (Some(best_bid), Some(best_ask)) = (best_bid, best_ask) else {
            return Ok(None);
        };

        let tick = instrument.price_increment();
        let size = unlimited_liquidity(instrument.size_precision());
        let book = build_fill_book(instrument, &[(best_bid - tick, best_ask + tick, size)]);
        Ok(Some(book))
    }
}

/// Fill model with 50/50 chance of best price fill or one tick slippage.
#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.execution", unsendable, from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.execution")
)]
pub struct ProbabilisticFillModel {
    state: ProbabilisticFillState,
}

impl ProbabilisticFillModel {
    /// Creates a new [`ProbabilisticFillModel`] instance.
    ///
    /// # Errors
    ///
    /// Returns an error if probability parameters are not in range [0, 1].
    pub fn new(
        prob_fill_on_limit: f64,
        prob_slippage: f64,
        random_seed: Option<u64>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            state: ProbabilisticFillState::new(prob_fill_on_limit, prob_slippage, random_seed)?,
        })
    }
}

impl Default for ProbabilisticFillModel {
    fn default() -> Self {
        Self {
            state: ProbabilisticFillState::default_state(),
        }
    }
}

impl FillModel for ProbabilisticFillModel {
    impl_probabilistic_fill_methods!();

    fn get_orderbook_for_fill_simulation(
        &mut self,
        instrument: &InstrumentAny,
        _order: &OrderAny,
        best_bid: Option<Price>,
        best_ask: Option<Price>,
    ) -> anyhow::Result<Option<OrderBook>> {
        let (Some(best_bid), Some(best_ask)) = (best_bid, best_ask) else {
            return Ok(None);
        };

        let tick = instrument.price_increment();
        let size = unlimited_liquidity(instrument.size_precision());

        let (best_bid, best_ask) = if self.state.random_bool(0.5) {
            (best_bid, best_ask)
        } else {
            (best_bid - tick, best_ask + tick)
        };

        let book = build_fill_book(instrument, &[(best_bid, best_ask, size)]);
        Ok(Some(book))
    }
}

/// Fill model with two tiers: first 10 contracts at best price, remainder one tick worse.
#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.execution", unsendable, from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.execution")
)]
pub struct TwoTierFillModel {
    state: ProbabilisticFillState,
}

impl TwoTierFillModel {
    /// Creates a new [`TwoTierFillModel`] instance.
    ///
    /// # Errors
    ///
    /// Returns an error if probability parameters are not in range [0, 1].
    pub fn new(
        prob_fill_on_limit: f64,
        prob_slippage: f64,
        random_seed: Option<u64>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            state: ProbabilisticFillState::new(prob_fill_on_limit, prob_slippage, random_seed)?,
        })
    }
}

impl Default for TwoTierFillModel {
    fn default() -> Self {
        Self {
            state: ProbabilisticFillState::default_state(),
        }
    }
}

impl FillModel for TwoTierFillModel {
    impl_probabilistic_fill_methods!();

    fn get_orderbook_for_fill_simulation(
        &mut self,
        instrument: &InstrumentAny,
        _order: &OrderAny,
        best_bid: Option<Price>,
        best_ask: Option<Price>,
    ) -> anyhow::Result<Option<OrderBook>> {
        let (Some(best_bid), Some(best_ask)) = (best_bid, best_ask) else {
            return Ok(None);
        };

        let tick = instrument.price_increment();
        let size_prec = instrument.size_precision();
        let book = build_fill_book(
            instrument,
            &[
                (best_bid, best_ask, Quantity::new(10.0, size_prec)),
                (
                    best_bid - tick,
                    best_ask + tick,
                    unlimited_liquidity(size_prec),
                ),
            ],
        );
        Ok(Some(book))
    }
}

/// Fill model with three tiers: 50 at best, 30 at +1 tick, 20 at +2 ticks.
#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.execution", unsendable, from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.execution")
)]
pub struct ThreeTierFillModel {
    state: ProbabilisticFillState,
}

impl ThreeTierFillModel {
    /// Creates a new [`ThreeTierFillModel`] instance.
    ///
    /// # Errors
    ///
    /// Returns an error if probability parameters are not in range [0, 1].
    pub fn new(
        prob_fill_on_limit: f64,
        prob_slippage: f64,
        random_seed: Option<u64>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            state: ProbabilisticFillState::new(prob_fill_on_limit, prob_slippage, random_seed)?,
        })
    }
}

impl Default for ThreeTierFillModel {
    fn default() -> Self {
        Self {
            state: ProbabilisticFillState::default_state(),
        }
    }
}

impl FillModel for ThreeTierFillModel {
    impl_probabilistic_fill_methods!();

    fn get_orderbook_for_fill_simulation(
        &mut self,
        instrument: &InstrumentAny,
        _order: &OrderAny,
        best_bid: Option<Price>,
        best_ask: Option<Price>,
    ) -> anyhow::Result<Option<OrderBook>> {
        let (Some(best_bid), Some(best_ask)) = (best_bid, best_ask) else {
            return Ok(None);
        };

        let tick = instrument.price_increment();
        let two_ticks = tick + tick;
        let size_prec = instrument.size_precision();
        let book = build_fill_book(
            instrument,
            &[
                (best_bid, best_ask, Quantity::new(50.0, size_prec)),
                (
                    best_bid - tick,
                    best_ask + tick,
                    Quantity::new(30.0, size_prec),
                ),
                (
                    best_bid - two_ticks,
                    best_ask + two_ticks,
                    Quantity::new(20.0, size_prec),
                ),
            ],
        );
        Ok(Some(book))
    }
}

/// Fill model that simulates partial fills: max 5 contracts at best, unlimited one tick worse.
#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.execution", unsendable, from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.execution")
)]
pub struct LimitOrderPartialFillModel {
    state: ProbabilisticFillState,
}

impl LimitOrderPartialFillModel {
    /// Creates a new [`LimitOrderPartialFillModel`] instance.
    ///
    /// # Errors
    ///
    /// Returns an error if probability parameters are not in range [0, 1].
    pub fn new(
        prob_fill_on_limit: f64,
        prob_slippage: f64,
        random_seed: Option<u64>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            state: ProbabilisticFillState::new(prob_fill_on_limit, prob_slippage, random_seed)?,
        })
    }
}

impl Default for LimitOrderPartialFillModel {
    fn default() -> Self {
        Self {
            state: ProbabilisticFillState::default_state(),
        }
    }
}

impl FillModel for LimitOrderPartialFillModel {
    impl_probabilistic_fill_methods!();

    fn get_orderbook_for_fill_simulation(
        &mut self,
        instrument: &InstrumentAny,
        _order: &OrderAny,
        best_bid: Option<Price>,
        best_ask: Option<Price>,
    ) -> anyhow::Result<Option<OrderBook>> {
        let (Some(best_bid), Some(best_ask)) = (best_bid, best_ask) else {
            return Ok(None);
        };

        let tick = instrument.price_increment();
        let size_prec = instrument.size_precision();
        let book = build_fill_book(
            instrument,
            &[
                (best_bid, best_ask, Quantity::new(5.0, size_prec)),
                (
                    best_bid - tick,
                    best_ask + tick,
                    unlimited_liquidity(size_prec),
                ),
            ],
        );
        Ok(Some(book))
    }
}

/// Fill model that applies different execution based on order size.
/// Small orders (<=10) get 50 contracts at best. Large orders get 10 at best, remainder at +1 tick.
#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.execution", unsendable, from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.execution")
)]
pub struct SizeAwareFillModel {
    state: ProbabilisticFillState,
}

impl SizeAwareFillModel {
    /// Creates a new [`SizeAwareFillModel`] instance.
    ///
    /// # Errors
    ///
    /// Returns an error if probability parameters are not in range [0, 1].
    pub fn new(
        prob_fill_on_limit: f64,
        prob_slippage: f64,
        random_seed: Option<u64>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            state: ProbabilisticFillState::new(prob_fill_on_limit, prob_slippage, random_seed)?,
        })
    }
}

impl Default for SizeAwareFillModel {
    fn default() -> Self {
        Self {
            state: ProbabilisticFillState::default_state(),
        }
    }
}

impl FillModel for SizeAwareFillModel {
    impl_probabilistic_fill_methods!();

    fn get_orderbook_for_fill_simulation(
        &mut self,
        instrument: &InstrumentAny,
        order: &OrderAny,
        best_bid: Option<Price>,
        best_ask: Option<Price>,
    ) -> anyhow::Result<Option<OrderBook>> {
        let (Some(best_bid), Some(best_ask)) = (best_bid, best_ask) else {
            return Ok(None);
        };

        let size_prec = instrument.size_precision();
        let threshold = Quantity::new(10.0, size_prec);
        let book = if order.quantity() <= threshold {
            // Small orders: good liquidity at best
            build_fill_book(
                instrument,
                &[(best_bid, best_ask, Quantity::new(50.0, size_prec))],
            )
        } else {
            // Large orders: price impact
            let tick = instrument.price_increment();
            let remaining = order.quantity() - threshold;
            build_fill_book(
                instrument,
                &[
                    (best_bid, best_ask, threshold),
                    (best_bid - tick, best_ask + tick, remaining),
                ],
            )
        };

        Ok(Some(book))
    }
}

/// Fill model that reduces available liquidity by a factor to simulate market competition.
#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.execution", unsendable, from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.execution")
)]
pub struct CompetitionAwareFillModel {
    state: ProbabilisticFillState,
    liquidity_factor: Decimal,
}

impl CompetitionAwareFillModel {
    /// Creates a new [`CompetitionAwareFillModel`] instance.
    ///
    /// # Errors
    ///
    /// Returns an error if probability parameters or `liquidity_factor` are not in range [0, 1].
    pub fn new(
        prob_fill_on_limit: f64,
        prob_slippage: f64,
        random_seed: Option<u64>,
        liquidity_factor: f64,
    ) -> anyhow::Result<Self> {
        let state = ProbabilisticFillState::new(prob_fill_on_limit, prob_slippage, random_seed)?;
        check_in_range_inclusive_f64(liquidity_factor, 0.0, 1.0, "liquidity_factor")?;
        let liquidity_factor = Decimal::try_from(liquidity_factor)?;

        Ok(Self {
            state,
            liquidity_factor,
        })
    }
}

impl Default for CompetitionAwareFillModel {
    fn default() -> Self {
        Self {
            state: ProbabilisticFillState::default_state(),
            liquidity_factor: dec!(0.3),
        }
    }
}

impl FillModel for CompetitionAwareFillModel {
    impl_probabilistic_fill_methods!();

    fn get_orderbook_for_fill_simulation(
        &mut self,
        instrument: &InstrumentAny,
        _order: &OrderAny,
        best_bid: Option<Price>,
        best_ask: Option<Price>,
    ) -> anyhow::Result<Option<OrderBook>> {
        let (Some(best_bid), Some(best_ask)) = (best_bid, best_ask) else {
            return Ok(None);
        };

        let size_prec = instrument.size_precision();

        // Minimum 1 to avoid zero-size orders
        let available = Quantity::from_decimal_dp(
            (dec!(1000) * self.liquidity_factor).max(Decimal::ONE),
            size_prec,
        )?;

        let book = build_fill_book(instrument, &[(best_bid, best_ask, available)]);
        Ok(Some(book))
    }
}

/// Fill model that adjusts liquidity based on recent trading volume.
/// Uses 25% of recent volume at best price, unlimited one tick worse.
#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.execution", unsendable, from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.execution")
)]
pub struct VolumeSensitiveFillModel {
    state: ProbabilisticFillState,
    recent_volume: f64,
}

impl VolumeSensitiveFillModel {
    /// Creates a new [`VolumeSensitiveFillModel`] instance.
    ///
    /// # Errors
    ///
    /// Returns an error if probability parameters are not in range [0, 1].
    pub fn new(
        prob_fill_on_limit: f64,
        prob_slippage: f64,
        random_seed: Option<u64>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            state: ProbabilisticFillState::new(prob_fill_on_limit, prob_slippage, random_seed)?,
            recent_volume: DEFAULT_RECENT_VOLUME,
        })
    }

    pub fn set_recent_volume(&mut self, volume: f64) {
        self.recent_volume = volume;
    }
}

impl Default for VolumeSensitiveFillModel {
    fn default() -> Self {
        Self {
            state: ProbabilisticFillState::default_state(),
            recent_volume: DEFAULT_RECENT_VOLUME,
        }
    }
}

impl FillModel for VolumeSensitiveFillModel {
    impl_probabilistic_fill_methods!();

    fn get_orderbook_for_fill_simulation(
        &mut self,
        instrument: &InstrumentAny,
        _order: &OrderAny,
        best_bid: Option<Price>,
        best_ask: Option<Price>,
    ) -> anyhow::Result<Option<OrderBook>> {
        let (Some(best_bid), Some(best_ask)) = (best_bid, best_ask) else {
            return Ok(None);
        };

        check_non_negative_f64(self.recent_volume, "recent_volume")?;
        let recent_volume = Decimal::try_from(self.recent_volume)?;
        let size_prec = instrument.size_precision();

        // Minimum 1 to avoid zero-size orders
        let available =
            Quantity::from_decimal_dp((recent_volume * dec!(0.25)).max(Decimal::ONE), size_prec)?;
        let tick = instrument.price_increment();
        let book = build_fill_book(
            instrument,
            &[
                (best_bid, best_ask, available),
                (
                    best_bid - tick,
                    best_ask + tick,
                    unlimited_liquidity(size_prec),
                ),
            ],
        );
        Ok(Some(book))
    }
}

/// Fill model that simulates varying conditions based on market hours.
/// During low liquidity: wider spreads (one tick worse). Normal hours: standard liquidity.
#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.execution", unsendable, from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.execution")
)]
pub struct MarketHoursFillModel {
    state: ProbabilisticFillState,
    is_low_liquidity: bool,
}

impl MarketHoursFillModel {
    /// Creates a new [`MarketHoursFillModel`] instance.
    ///
    /// # Errors
    ///
    /// Returns an error if probability parameters are not in range [0, 1].
    pub fn new(
        prob_fill_on_limit: f64,
        prob_slippage: f64,
        random_seed: Option<u64>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            state: ProbabilisticFillState::new(prob_fill_on_limit, prob_slippage, random_seed)?,
            is_low_liquidity: false,
        })
    }

    pub fn set_low_liquidity_period(&mut self, is_low_liquidity: bool) {
        self.is_low_liquidity = is_low_liquidity;
    }

    pub fn is_low_liquidity_period(&self) -> bool {
        self.is_low_liquidity
    }
}

impl Default for MarketHoursFillModel {
    fn default() -> Self {
        Self {
            state: ProbabilisticFillState::default_state(),
            is_low_liquidity: false,
        }
    }
}

impl FillModel for MarketHoursFillModel {
    impl_probabilistic_fill_methods!();

    fn get_orderbook_for_fill_simulation(
        &mut self,
        instrument: &InstrumentAny,
        _order: &OrderAny,
        best_bid: Option<Price>,
        best_ask: Option<Price>,
    ) -> anyhow::Result<Option<OrderBook>> {
        let (Some(best_bid), Some(best_ask)) = (best_bid, best_ask) else {
            return Ok(None);
        };

        let tick = instrument.price_increment();
        let size = Quantity::new(500.0, instrument.size_precision());

        let (best_bid, best_ask) = if self.is_low_liquidity {
            (best_bid - tick, best_ask + tick)
        } else {
            (best_bid, best_ask)
        };

        let book = build_fill_book(instrument, &[(best_bid, best_ask, size)]);
        Ok(Some(book))
    }
}

fn rng_for_seed(random_seed: Option<u64>) -> StdRng {
    match random_seed {
        Some(seed) => StdRng::seed_from_u64(seed),
        None => default_std_rng(),
    }
}

fn default_std_rng() -> StdRng {
    #[cfg(all(feature = "simulation", madsim))]
    {
        // Deterministic RNG when running inside a madsim runtime; otherwise
        // (e.g. plain `#[rstest]` tests under `cfg(madsim)`) fall back to the
        // host RNG. Production paths under simulation always run inside a
        // runtime, so they continue to consume seeded bytes.
        if madsim::runtime::Handle::try_current().is_ok() {
            let mut seed = [0_u8; 32];
            madsim::rand::thread_rng().fill_bytes(&mut seed);
            return StdRng::from_seed(seed);
        }
    }

    StdRng::from_rng(&mut rand::rng()) // dst-ok: outside madsim runtime
}

fn unlimited_liquidity(precision: u8) -> Quantity {
    Quantity::from_mantissa_exponent(UNLIMITED_LIQUIDITY_UNITS, 0, precision)
}

// Skips levels the instrument cannot trade at, such as a tick-worse level below `min_price`
fn build_fill_book(instrument: &InstrumentAny, levels: &[(Price, Price, Quantity)]) -> OrderBook {
    let mut book = OrderBook::new(instrument.id(), BookType::L2_MBP);
    let mut next_order_id = 1_u64;

    for &(bid_px, ask_px, size) in levels {
        for (side, price) in [(OrderSide::Buy, bid_px), (OrderSide::Sell, ask_px)] {
            let order_id = next_order_id;
            next_order_id += 1;

            if is_price_tradable(instrument, price) {
                let order = BookOrder::new(side, price, size, order_id);
                book.add(order, 0, 0, UnixNanos::default());
            }
        }
    }

    book
}

pub(crate) fn is_price_tradable(instrument: &InstrumentAny, price: Price) -> bool {
    (instrument.allows_negative_price() || price.is_positive())
        && instrument.min_price().is_none_or(|min| price >= min)
        && instrument.max_price().is_none_or(|max| price <= max)
}

#[cfg(test)]
mod tests {

    use nautilus_model::instruments::stubs::{
        binary_option, futures_contract_es, futures_spread_es,
    };
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::at_min("0.001", true)]
    #[case::at_max("0.999", true)]
    #[case::below_min("0.000", false)]
    #[case::above_max("1.000", false)]
    fn test_is_price_tradable_respects_price_limits(#[case] price: &str, #[case] expected: bool) {
        let mut option = binary_option();
        option.min_price = Some(Price::from("0.001"));
        option.max_price = Some(Price::from("0.999"));
        let instrument = InstrumentAny::BinaryOption(option);

        assert_eq!(is_price_tradable(&instrument, Price::from(price)), expected);
    }

    #[rstest]
    #[case::zero_disallowed(InstrumentAny::BinaryOption(binary_option()), "0.000", false)]
    #[case::negative_disallowed(InstrumentAny::BinaryOption(binary_option()), "-0.001", false)]
    #[case::negative_allowed(InstrumentAny::FuturesSpread(futures_spread_es()), "-1.00", true)]
    #[case::negative_allowed_futures(
        InstrumentAny::FuturesContract(futures_contract_es(None, None)),
        "-1.00",
        true
    )]
    fn test_is_price_tradable_respects_price_sign(
        #[case] instrument: InstrumentAny,
        #[case] price: &str,
        #[case] expected: bool,
    ) {
        assert_eq!(is_price_tradable(&instrument, Price::from(price)), expected);
    }
}
