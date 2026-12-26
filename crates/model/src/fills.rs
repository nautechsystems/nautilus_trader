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

//! Fill decisions and simulated liquidity for order matching.

use crate::{instruments::InstrumentAny, orderbook::OrderBook, orders::OrderAny, types::Price};

/// Determines whether an order fills, the slippage, and the available liquidity.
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

    /// Returns a simulated order book to supply liquidity for a fill.
    ///
    /// The default returns `None`, so the matching engine uses its standard fill logic.
    /// When a model returns a book, the engine uses only its liquidity, even if no orders fill.
    /// The engine passes `None` for each missing historical bid or ask price.
    ///
    /// # Errors
    ///
    /// Returns an error if the model cannot provide simulated liquidity.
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
