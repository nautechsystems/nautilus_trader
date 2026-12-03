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
use nautilus_model::{
    data::order::BookOrder,
    enums::{BookType, OrderSide},
    identifiers::InstrumentId,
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

fn unlimited_liquidity(precision: u8) -> Quantity {
    Quantity::from_mantissa_exponent(UNLIMITED_LIQUIDITY_UNITS, 0, precision)
}

pub trait FillModel {
    /// Restarts explicitly seeded simulation state.
    ///
    /// Custom models retain their state unless they implement this method.
    ///
    /// # Errors
    ///
    /// Returns an error if the model cannot be reset.
    fn reset(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    /// Returns `true` if a limit order should be filled based on the model.
    ///
    /// # Errors
    ///
    /// Returns an error if the model cannot determine whether the order should fill.
    fn is_limit_filled(&mut self) -> anyhow::Result<bool>;

    /// Returns `true` if an order fill should slip by one tick.
    ///
    /// # Errors
    ///
    /// Returns an error if the model cannot determine whether the order should slip.
    fn is_slipped(&mut self) -> anyhow::Result<bool>;

    /// Returns whether limit orders at or inside the spread are fillable.
    ///
    /// When true, the matching core treats a limit order as fillable if its
    /// price is at or better than the current best quote on its own side
    /// (BUY >= bid, SELL <= ask), not just when it crosses the spread.
    ///
    /// # Errors
    ///
    /// Returns an error if the model cannot determine its spread-fill behavior.
    fn fill_limit_inside_spread(&self) -> anyhow::Result<bool> {
        Ok(false)
    }

    /// Returns a simulated `OrderBook` for fill simulation.
    ///
    /// Custom fill models provide their own liquidity simulation by returning an
    /// `OrderBook` that represents expected market liquidity. The matching engine
    /// uses this to determine fills.
    ///
    /// Returns `None` to use the matching engine's standard fill logic.
    /// A returned book supplies the available liquidity, including when it yields no fills.
    /// Missing historical bid or ask prices are passed as `None`.
    ///
    /// # Errors
    ///
    /// Returns an error if the model cannot provide simulated liquidity.
    fn get_orderbook_for_fill_simulation(
        &mut self,
        instrument: &InstrumentAny,
        order: &OrderAny,
        best_bid: Option<Price>,
        best_ask: Option<Price>,
    ) -> anyhow::Result<Option<OrderBook>>;
}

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
        let rng = match random_seed {
            Some(seed) => StdRng::seed_from_u64(seed),
            None => default_std_rng(),
        };
        Ok(Self {
            prob_fill_on_limit,
            prob_slippage,
            random_seed,
            rng,
        })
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
        Self::new(
            self.prob_fill_on_limit,
            self.prob_slippage,
            self.random_seed,
        )
        .expect("ProbabilisticFillState clone should not fail with valid parameters")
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

fn build_l2_book(instrument_id: InstrumentId) -> OrderBook {
    OrderBook::new(instrument_id, BookType::L2_MBP)
}

// Skips a level the instrument cannot trade at, such as a tick-worse level below `min_price`
fn add_order(
    book: &mut OrderBook,
    instrument: &InstrumentAny,
    side: OrderSide,
    price: Price,
    size: Quantity,
    order_id: u64,
) {
    if !is_price_tradable(instrument, price) {
        return;
    }

    let order = BookOrder::new(side, price, size, order_id);
    book.add(order, 0, 0, UnixNanos::default());
}

pub(crate) fn is_price_tradable(instrument: &InstrumentAny, price: Price) -> bool {
    (instrument.allows_negative_price() || price.is_positive())
        && instrument.min_price().is_none_or(|min| price >= min)
        && instrument.max_price().is_none_or(|max| price <= max)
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
        Self::new(1.0, 0.0, None).unwrap()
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

    fn get_orderbook_for_fill_simulation(
        &mut self,
        _instrument: &InstrumentAny,
        _order: &OrderAny,
        _best_bid: Option<Price>,
        _best_ask: Option<Price>,
    ) -> anyhow::Result<Option<OrderBook>> {
        Ok(None)
    }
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
        Self::new(1.0, 0.0, None).unwrap()
    }
}

impl FillModel for BestPriceFillModel {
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

        let mut book = build_l2_book(instrument.id());
        let size_prec = instrument.size_precision();
        add_order(
            &mut book,
            instrument,
            OrderSide::Buy,
            best_bid,
            unlimited_liquidity(size_prec),
            1,
        );
        add_order(
            &mut book,
            instrument,
            OrderSide::Sell,
            best_ask,
            unlimited_liquidity(size_prec),
            2,
        );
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
        Self::new(1.0, 0.0, None).unwrap()
    }
}

impl FillModel for OneTickSlippageFillModel {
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
        let mut book = build_l2_book(instrument.id());

        add_order(
            &mut book,
            instrument,
            OrderSide::Buy,
            best_bid - tick,
            unlimited_liquidity(size_prec),
            1,
        );
        add_order(
            &mut book,
            instrument,
            OrderSide::Sell,
            best_ask + tick,
            unlimited_liquidity(size_prec),
            2,
        );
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
        Self::new(1.0, 0.0, None).unwrap()
    }
}

impl FillModel for ProbabilisticFillModel {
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
        let mut book = build_l2_book(instrument.id());

        let (best_bid, best_ask) = if self.state.random_bool(0.5) {
            (best_bid, best_ask)
        } else {
            (best_bid - tick, best_ask + tick)
        };

        add_order(
            &mut book,
            instrument,
            OrderSide::Buy,
            best_bid,
            unlimited_liquidity(size_prec),
            1,
        );
        add_order(
            &mut book,
            instrument,
            OrderSide::Sell,
            best_ask,
            unlimited_liquidity(size_prec),
            2,
        );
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
        Self::new(1.0, 0.0, None).unwrap()
    }
}

impl FillModel for TwoTierFillModel {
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
        let mut book = build_l2_book(instrument.id());

        add_order(
            &mut book,
            instrument,
            OrderSide::Buy,
            best_bid,
            Quantity::new(10.0, size_prec),
            1,
        );
        add_order(
            &mut book,
            instrument,
            OrderSide::Sell,
            best_ask,
            Quantity::new(10.0, size_prec),
            2,
        );
        add_order(
            &mut book,
            instrument,
            OrderSide::Buy,
            best_bid - tick,
            unlimited_liquidity(size_prec),
            3,
        );
        add_order(
            &mut book,
            instrument,
            OrderSide::Sell,
            best_ask + tick,
            unlimited_liquidity(size_prec),
            4,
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
        Self::new(1.0, 0.0, None).unwrap()
    }
}

impl FillModel for ThreeTierFillModel {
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
        let mut book = build_l2_book(instrument.id());

        add_order(
            &mut book,
            instrument,
            OrderSide::Buy,
            best_bid,
            Quantity::new(50.0, size_prec),
            1,
        );
        add_order(
            &mut book,
            instrument,
            OrderSide::Sell,
            best_ask,
            Quantity::new(50.0, size_prec),
            2,
        );
        add_order(
            &mut book,
            instrument,
            OrderSide::Buy,
            best_bid - tick,
            Quantity::new(30.0, size_prec),
            3,
        );
        add_order(
            &mut book,
            instrument,
            OrderSide::Sell,
            best_ask + tick,
            Quantity::new(30.0, size_prec),
            4,
        );
        add_order(
            &mut book,
            instrument,
            OrderSide::Buy,
            best_bid - two_ticks,
            Quantity::new(20.0, size_prec),
            5,
        );
        add_order(
            &mut book,
            instrument,
            OrderSide::Sell,
            best_ask + two_ticks,
            Quantity::new(20.0, size_prec),
            6,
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
        Self::new(1.0, 0.0, None).unwrap()
    }
}

impl FillModel for LimitOrderPartialFillModel {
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
        let mut book = build_l2_book(instrument.id());

        add_order(
            &mut book,
            instrument,
            OrderSide::Buy,
            best_bid,
            Quantity::new(5.0, size_prec),
            1,
        );
        add_order(
            &mut book,
            instrument,
            OrderSide::Sell,
            best_ask,
            Quantity::new(5.0, size_prec),
            2,
        );
        add_order(
            &mut book,
            instrument,
            OrderSide::Buy,
            best_bid - tick,
            unlimited_liquidity(size_prec),
            3,
        );
        add_order(
            &mut book,
            instrument,
            OrderSide::Sell,
            best_ask + tick,
            unlimited_liquidity(size_prec),
            4,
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
        Self::new(1.0, 0.0, None).unwrap()
    }
}

impl FillModel for SizeAwareFillModel {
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

        let tick = instrument.price_increment();
        let size_prec = instrument.size_precision();
        let mut book = build_l2_book(instrument.id());

        let threshold = Quantity::new(10.0, size_prec);
        if order.quantity() <= threshold {
            // Small orders: good liquidity at best
            add_order(
                &mut book,
                instrument,
                OrderSide::Buy,
                best_bid,
                Quantity::new(50.0, size_prec),
                1,
            );
            add_order(
                &mut book,
                instrument,
                OrderSide::Sell,
                best_ask,
                Quantity::new(50.0, size_prec),
                2,
            );
        } else {
            // Large orders: price impact
            let remaining = order.quantity() - threshold;
            add_order(
                &mut book,
                instrument,
                OrderSide::Buy,
                best_bid,
                threshold,
                1,
            );
            add_order(
                &mut book,
                instrument,
                OrderSide::Sell,
                best_ask,
                threshold,
                2,
            );
            add_order(
                &mut book,
                instrument,
                OrderSide::Buy,
                best_bid - tick,
                remaining,
                3,
            );
            add_order(
                &mut book,
                instrument,
                OrderSide::Sell,
                best_ask + tick,
                remaining,
                4,
            );
        }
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
        Self::new(1.0, 0.0, None, 0.3).unwrap()
    }
}

impl FillModel for CompetitionAwareFillModel {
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
        let mut book = build_l2_book(instrument.id());

        // Minimum 1 to avoid zero-size orders
        let available = Quantity::from_decimal_dp(
            (dec!(1000) * self.liquidity_factor).max(Decimal::ONE),
            size_prec,
        )?;

        add_order(
            &mut book,
            instrument,
            OrderSide::Buy,
            best_bid,
            available,
            1,
        );
        add_order(
            &mut book,
            instrument,
            OrderSide::Sell,
            best_ask,
            available,
            2,
        );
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
            recent_volume: 1000.0,
        })
    }

    pub fn set_recent_volume(&mut self, volume: f64) {
        self.recent_volume = volume;
    }
}

impl Default for VolumeSensitiveFillModel {
    fn default() -> Self {
        Self::new(1.0, 0.0, None).unwrap()
    }
}

impl FillModel for VolumeSensitiveFillModel {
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
        let mut book = build_l2_book(instrument.id());

        check_non_negative_f64(self.recent_volume, "recent_volume")?;
        let recent_volume = Decimal::try_from(self.recent_volume)?;

        // Minimum 1 to avoid zero-size orders
        let available =
            Quantity::from_decimal_dp((recent_volume * dec!(0.25)).max(Decimal::ONE), size_prec)?;

        add_order(
            &mut book,
            instrument,
            OrderSide::Buy,
            best_bid,
            available,
            1,
        );
        add_order(
            &mut book,
            instrument,
            OrderSide::Sell,
            best_ask,
            available,
            2,
        );
        add_order(
            &mut book,
            instrument,
            OrderSide::Buy,
            best_bid - tick,
            unlimited_liquidity(size_prec),
            3,
        );
        add_order(
            &mut book,
            instrument,
            OrderSide::Sell,
            best_ask + tick,
            unlimited_liquidity(size_prec),
            4,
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
        Self::new(1.0, 0.0, None).unwrap()
    }
}

impl FillModel for MarketHoursFillModel {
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
        let mut book = build_l2_book(instrument.id());
        let normal_volume = 500.0;

        let (best_bid, best_ask) = if self.is_low_liquidity {
            (best_bid - tick, best_ask + tick)
        } else {
            (best_bid, best_ask)
        };

        add_order(
            &mut book,
            instrument,
            OrderSide::Buy,
            best_bid,
            Quantity::new(normal_volume, size_prec),
            1,
        );
        add_order(
            &mut book,
            instrument,
            OrderSide::Sell,
            best_ask,
            Quantity::new(normal_volume, size_prec),
            2,
        );
        Ok(Some(book))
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

impl FillModel for FillModelAny {
    fn reset(&mut self) -> anyhow::Result<()> {
        match self {
            Self::Default(m) => m.reset(),
            Self::BestPrice(m) => m.reset(),
            Self::OneTickSlippage(m) => m.reset(),
            Self::Probabilistic(m) => m.reset(),
            Self::TwoTier(m) => m.reset(),
            Self::ThreeTier(m) => m.reset(),
            Self::LimitOrderPartialFill(m) => m.reset(),
            Self::SizeAware(m) => m.reset(),
            Self::CompetitionAware(m) => m.reset(),
            Self::VolumeSensitive(m) => m.reset(),
            Self::MarketHours(m) => m.reset(),
            #[cfg(feature = "python")]
            Self::Python(m) => m.reset(),
        }
    }

    fn is_limit_filled(&mut self) -> anyhow::Result<bool> {
        match self {
            Self::Default(m) => m.is_limit_filled(),
            Self::BestPrice(m) => m.is_limit_filled(),
            Self::OneTickSlippage(m) => m.is_limit_filled(),
            Self::Probabilistic(m) => m.is_limit_filled(),
            Self::TwoTier(m) => m.is_limit_filled(),
            Self::ThreeTier(m) => m.is_limit_filled(),
            Self::LimitOrderPartialFill(m) => m.is_limit_filled(),
            Self::SizeAware(m) => m.is_limit_filled(),
            Self::CompetitionAware(m) => m.is_limit_filled(),
            Self::VolumeSensitive(m) => m.is_limit_filled(),
            Self::MarketHours(m) => m.is_limit_filled(),
            #[cfg(feature = "python")]
            Self::Python(m) => m.is_limit_filled(),
        }
    }

    fn fill_limit_inside_spread(&self) -> anyhow::Result<bool> {
        match self {
            Self::Default(m) => m.fill_limit_inside_spread(),
            Self::BestPrice(m) => m.fill_limit_inside_spread(),
            Self::OneTickSlippage(m) => m.fill_limit_inside_spread(),
            Self::Probabilistic(m) => m.fill_limit_inside_spread(),
            Self::TwoTier(m) => m.fill_limit_inside_spread(),
            Self::ThreeTier(m) => m.fill_limit_inside_spread(),
            Self::LimitOrderPartialFill(m) => m.fill_limit_inside_spread(),
            Self::SizeAware(m) => m.fill_limit_inside_spread(),
            Self::CompetitionAware(m) => m.fill_limit_inside_spread(),
            Self::VolumeSensitive(m) => m.fill_limit_inside_spread(),
            Self::MarketHours(m) => m.fill_limit_inside_spread(),
            #[cfg(feature = "python")]
            Self::Python(m) => m.fill_limit_inside_spread(),
        }
    }

    fn is_slipped(&mut self) -> anyhow::Result<bool> {
        match self {
            Self::Default(m) => m.is_slipped(),
            Self::BestPrice(m) => m.is_slipped(),
            Self::OneTickSlippage(m) => m.is_slipped(),
            Self::Probabilistic(m) => m.is_slipped(),
            Self::TwoTier(m) => m.is_slipped(),
            Self::ThreeTier(m) => m.is_slipped(),
            Self::LimitOrderPartialFill(m) => m.is_slipped(),
            Self::SizeAware(m) => m.is_slipped(),
            Self::CompetitionAware(m) => m.is_slipped(),
            Self::VolumeSensitive(m) => m.is_slipped(),
            Self::MarketHours(m) => m.is_slipped(),
            #[cfg(feature = "python")]
            Self::Python(m) => m.is_slipped(),
        }
    }

    #[rustfmt::skip]
    fn get_orderbook_for_fill_simulation(
        &mut self,
        instrument: &InstrumentAny,
        order: &OrderAny,
        best_bid: Option<Price>,
        best_ask: Option<Price>,
    ) -> anyhow::Result<Option<OrderBook>> {
        match self {
            Self::Default(m) => m.get_orderbook_for_fill_simulation(instrument, order, best_bid, best_ask),
            Self::BestPrice(m) => m.get_orderbook_for_fill_simulation(instrument, order, best_bid, best_ask),
            Self::OneTickSlippage(m) => m.get_orderbook_for_fill_simulation(instrument, order, best_bid, best_ask),
            Self::Probabilistic(m) => m.get_orderbook_for_fill_simulation(instrument, order, best_bid, best_ask),
            Self::TwoTier(m) => m.get_orderbook_for_fill_simulation(instrument, order, best_bid, best_ask),
            Self::ThreeTier(m) => m.get_orderbook_for_fill_simulation(instrument, order, best_bid, best_ask),
            Self::LimitOrderPartialFill(m) => m.get_orderbook_for_fill_simulation(instrument, order, best_bid, best_ask),
            Self::SizeAware(m) => m.get_orderbook_for_fill_simulation(instrument, order, best_bid, best_ask),
            Self::CompetitionAware(m) => m.get_orderbook_for_fill_simulation(instrument, order, best_bid, best_ask),
            Self::VolumeSensitive(m) => m.get_orderbook_for_fill_simulation(instrument, order, best_bid, best_ask),
            Self::MarketHours(m) => m.get_orderbook_for_fill_simulation(instrument, order, best_bid, best_ask),
            #[cfg(feature = "python")]
            Self::Python(m) => m.get_orderbook_for_fill_simulation(instrument, order, best_bid, best_ask),
        }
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

#[cfg(test)]
mod tests {
    use nautilus_core::correctness::CorrectnessError;
    use nautilus_model::{
        enums::OrderType,
        instruments::stubs::{
            audusd_sim, binary_option, crypto_perpetual_ethusdt, futures_contract_es,
            futures_spread_es,
        },
        orders::builder::OrderTestBuilder,
    };
    use rstest::{fixture, rstest};

    use super::*;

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
        let mut model =
            DefaultFillModel::new(1.0 + f64::EPSILON, 0.3 - 0.1 - 0.2, Some(1)).unwrap();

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
}
