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

//! Data client trait definition.

use async_trait::async_trait;
use nautilus_model::{
    data::BarType,
    identifiers::{ClientId, InstrumentId, Venue},
};

use super::log_not_implemented;
use crate::messages::data::{
    RequestBars, RequestBookDeltas, RequestBookDepth, RequestBookSnapshot, RequestCustomData,
    RequestFundingRates, RequestInstrument, RequestInstruments, RequestOptionChainReferencePrice,
    RequestQuotes, RequestTrades, SubscribeBars, SubscribeBookDeltas, SubscribeBookDepth,
    SubscribeCustomData, SubscribeFundingRates, SubscribeIndexPrices, SubscribeInstrument,
    SubscribeInstrumentClose, SubscribeInstrumentStatus, SubscribeInstruments, SubscribeMarkPrices,
    SubscribeOptionGreeks, SubscribeQuotes, SubscribeTrades, SubscriptionError, UnsubscribeBars,
    UnsubscribeBookDeltas, UnsubscribeBookDepth, UnsubscribeCustomData, UnsubscribeFundingRates,
    UnsubscribeIndexPrices, UnsubscribeInstrument, UnsubscribeInstrumentClose,
    UnsubscribeInstrumentStatus, UnsubscribeInstruments, UnsubscribeMarkPrices,
    UnsubscribeOptionGreeks, UnsubscribeQuotes, UnsubscribeTrades,
};
#[cfg(feature = "defi")]
use crate::messages::defi::{
    RequestPoolSnapshot, SubscribeBlocks, SubscribePool, SubscribePoolFeeCollects,
    SubscribePoolFlashEvents, SubscribePoolLiquidityUpdates, SubscribePoolSwaps, UnsubscribeBlocks,
    UnsubscribePool, UnsubscribePoolFeeCollects, UnsubscribePoolFlashEvents,
    UnsubscribePoolLiquidityUpdates, UnsubscribePoolSwaps,
};

/// Defines the interface for a data client, managing connections, subscriptions, and requests.
///
/// Instrument and bar commands carry ordered member lists in both directions. A hook limited to
/// one member rejects a larger list before effects. Supported lists execute best effort without
/// rolling back accepted members. Validate command-wide settings before effects.
///
/// `Ok(())` accepts every member. [`SubscriptionError`] lists the accepted members exactly.
/// Acceptance is synchronous; other errors accept none. Bar outcomes use full bar types, and
/// unsubscribe acceptance means successful release. Venue acknowledgements remain asynchronous.
/// Adapters can batch wire requests or iterate locally.
///
/// # Thread Safety
///
/// Client instances are not intended to be sent across threads. The `?Send` bound
/// allows implementations to hold non-Send state for any Python interop.
#[async_trait(?Send)]
pub trait DataClient {
    /// Returns the unique identifier for this data client.
    fn client_id(&self) -> ClientId;

    /// Returns the optional venue this client is associated with.
    fn venue(&self) -> Option<Venue>;

    /// Returns whether a venue-less client can become the default without explicit routing.
    fn allows_implicit_default_routing(&self) -> bool {
        true
    }

    /// Starts the data client.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    fn start(&mut self) -> anyhow::Result<()>;

    /// Stops the data client.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    fn stop(&mut self) -> anyhow::Result<()>;

    /// Resets the data client to its initial state.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    fn reset(&mut self) -> anyhow::Result<()>;

    /// Disposes of client resources and cleans up.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    fn dispose(&mut self) -> anyhow::Result<()>;

    /// Reports connection status for the configured data client.
    ///
    /// Live clients report `true` only after establishing a session and `false` after a
    /// successful disconnect. When the client tracks transport readiness, it reports `false`
    /// while a required transport is down or recovering.
    fn is_connected(&self) -> bool;

    /// Returns the inverse of [`Self::is_connected`].
    ///
    /// This can return `true` during a reconnect while the client still owns resources. Await a
    /// successful [`Self::disconnect`] to confirm teardown.
    fn is_disconnected(&self) -> bool;

    /// Connects the client to the data provider.
    ///
    /// For live clients, this triggers the actual connection to external APIs.
    /// For backtest clients, this is a no-op.
    ///
    /// # Errors
    ///
    /// Returns an error if the connection fails.
    async fn connect(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    /// Disconnects the client from the data provider.
    ///
    /// Live clients close owned transports, release shared handles, and finish session tasks
    /// before returning success.
    /// For backtest clients, this is a no-op.
    ///
    /// # Errors
    ///
    /// Returns an error if the disconnection fails.
    async fn disconnect(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    /// Subscribes to custom data types according to the command.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscribe operation fails.
    fn subscribe(&mut self, cmd: SubscribeCustomData) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), &cmd);
        Ok(())
    }

    /// Subscribes to instruments list for the specified venue.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscribe operation fails.
    fn subscribe_instruments(&mut self, cmd: SubscribeInstruments) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), &cmd);
        Ok(())
    }

    /// Subscribes to definitions for the specified instruments.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscribe operation fails.
    fn subscribe_instrument(&mut self, cmd: SubscribeInstrument) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), &cmd);
        Ok(())
    }

    /// Subscribes to order book delta updates for the specified instruments.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscribe operation fails.
    fn subscribe_book_deltas(&mut self, cmd: SubscribeBookDeltas) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), &cmd);
        Ok(())
    }

    /// Subscribes to order book depth snapshot updates for the specified instruments.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscribe operation fails.
    fn subscribe_book_depth(&mut self, cmd: SubscribeBookDepth) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), &cmd);
        Ok(())
    }

    /// Subscribes to quote updates for the specified instruments.
    ///
    /// If a failed dispatch accepted any IDs, the client returns
    /// [`SubscriptionError`](crate::messages::data::SubscriptionError) with exactly those IDs.
    /// Accepted IDs must belong to the command. Acceptance records client dispatch;
    /// venue acknowledgements arrive asynchronously.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscribe operation fails.
    fn subscribe_quotes(&mut self, cmd: SubscribeQuotes) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), &cmd);
        Ok(())
    }

    /// Subscribes to trade updates for the specified instruments.
    ///
    /// If a failed dispatch accepted any IDs, the client returns
    /// [`SubscriptionError`](crate::messages::data::SubscriptionError) with exactly those IDs.
    /// Accepted IDs must belong to the command. Acceptance records client dispatch;
    /// venue acknowledgements arrive asynchronously.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscribe operation fails.
    fn subscribe_trades(&mut self, cmd: SubscribeTrades) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), &cmd);
        Ok(())
    }

    /// Subscribes to mark price updates for the specified instruments.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscribe operation fails.
    fn subscribe_mark_prices(&mut self, cmd: SubscribeMarkPrices) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), &cmd);
        Ok(())
    }

    /// Subscribes to index price updates for the specified instruments.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscribe operation fails.
    fn subscribe_index_prices(&mut self, cmd: SubscribeIndexPrices) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), &cmd);
        Ok(())
    }

    /// Subscribes to funding rate updates for the specified instruments.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscribe operation fails.
    fn subscribe_funding_rates(&mut self, cmd: SubscribeFundingRates) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), &cmd);
        Ok(())
    }

    /// Subscribes to bar updates of the specified full bar types.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscribe operation fails.
    fn subscribe_bars(&mut self, cmd: SubscribeBars) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), &cmd);
        Ok(())
    }

    /// Subscribes to status updates for the specified instruments.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscribe operation fails.
    fn subscribe_instrument_status(
        &mut self,
        cmd: SubscribeInstrumentStatus,
    ) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), &cmd);
        Ok(())
    }

    /// Subscribes to instrument close events for the specified instruments.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscription operation fails.
    fn subscribe_instrument_close(&mut self, cmd: SubscribeInstrumentClose) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), &cmd);
        Ok(())
    }

    /// Subscribes to exchange-provided option greeks for the specified instruments.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscription operation fails.
    fn subscribe_option_greeks(&mut self, cmd: SubscribeOptionGreeks) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), &cmd);
        Ok(())
    }

    #[cfg(feature = "defi")]
    /// Subscribes to blocks for a specified blockchain.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscription operation fails.
    fn subscribe_blocks(&mut self, cmd: SubscribeBlocks) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), &cmd);
        Ok(())
    }

    #[cfg(feature = "defi")]
    /// Subscribes to pool definition updates for a specified AMM pool.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscription operation fails.
    fn subscribe_pool(&mut self, cmd: SubscribePool) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), &cmd);
        Ok(())
    }

    #[cfg(feature = "defi")]
    /// Subscribes to pool swaps for a specified AMM pool.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscription operation fails.
    fn subscribe_pool_swaps(&mut self, cmd: SubscribePoolSwaps) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), &cmd);
        Ok(())
    }

    #[cfg(feature = "defi")]
    /// Subscribes to pool liquidity updates for a specified AMM pool.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscription operation fails.
    fn subscribe_pool_liquidity_updates(
        &mut self,
        cmd: SubscribePoolLiquidityUpdates,
    ) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), &cmd);
        Ok(())
    }

    #[cfg(feature = "defi")]
    /// Subscribes to pool fee collects for a specified AMM pool.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscription operation fails.
    fn subscribe_pool_fee_collects(&mut self, cmd: SubscribePoolFeeCollects) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), &cmd);
        Ok(())
    }

    #[cfg(feature = "defi")]
    /// Subscribes to pool flash loan events for a specified AMM pool.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscription operation fails.
    fn subscribe_pool_flash_events(&mut self, cmd: SubscribePoolFlashEvents) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), &cmd);
        Ok(())
    }

    /// Unsubscribes from custom data types according to the command.
    ///
    /// # Errors
    ///
    /// Returns an error if the unsubscribe operation fails.
    fn unsubscribe(&mut self, cmd: &UnsubscribeCustomData) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), cmd);
        Ok(())
    }

    /// Unsubscribes from instruments list for the specified venue.
    ///
    /// # Errors
    ///
    /// Returns an error if the unsubscribe operation fails.
    fn unsubscribe_instruments(&mut self, cmd: &UnsubscribeInstruments) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), cmd);
        Ok(())
    }

    /// Unsubscribes from data for the specified instruments.
    ///
    /// # Errors
    ///
    /// Returns an error if the unsubscribe operation fails.
    fn unsubscribe_instrument(&mut self, cmd: &UnsubscribeInstrument) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), cmd);
        Ok(())
    }

    /// Unsubscribes from order book delta updates for the specified instruments.
    ///
    /// # Errors
    ///
    /// Returns an error if the unsubscribe operation fails.
    fn unsubscribe_book_deltas(&mut self, cmd: &UnsubscribeBookDeltas) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), cmd);
        Ok(())
    }

    /// Unsubscribes from order book depth snapshot updates for the specified instruments.
    ///
    /// # Errors
    ///
    /// Returns an error if the unsubscribe operation fails.
    fn unsubscribe_book_depth(&mut self, cmd: &UnsubscribeBookDepth) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), cmd);
        Ok(())
    }

    /// Unsubscribes from quote updates for the specified instruments.
    ///
    /// # Errors
    ///
    /// Returns an error if the unsubscribe operation fails.
    fn unsubscribe_quotes(&mut self, cmd: &UnsubscribeQuotes) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), cmd);
        Ok(())
    }

    /// Unsubscribes from trade updates for the specified instruments.
    ///
    /// # Errors
    ///
    /// Returns an error if the unsubscribe operation fails.
    fn unsubscribe_trades(&mut self, cmd: &UnsubscribeTrades) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), cmd);
        Ok(())
    }

    /// Unsubscribes from mark price updates for the specified instruments.
    ///
    /// # Errors
    ///
    /// Returns an error if the unsubscribe operation fails.
    fn unsubscribe_mark_prices(&mut self, cmd: &UnsubscribeMarkPrices) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), cmd);
        Ok(())
    }

    /// Unsubscribes from index price updates for the specified instruments.
    ///
    /// # Errors
    ///
    /// Returns an error if the unsubscribe operation fails.
    fn unsubscribe_index_prices(&mut self, cmd: &UnsubscribeIndexPrices) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), cmd);
        Ok(())
    }

    /// Unsubscribes from funding rate updates for the specified instruments.
    ///
    /// # Errors
    ///
    /// Returns an error if the unsubscribe operation fails.
    fn unsubscribe_funding_rates(&mut self, cmd: &UnsubscribeFundingRates) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), cmd);
        Ok(())
    }

    /// Unsubscribes from bar updates of the specified full bar types.
    ///
    /// # Errors
    ///
    /// Returns an error if the unsubscribe operation fails.
    fn unsubscribe_bars(&mut self, cmd: &UnsubscribeBars) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), cmd);
        Ok(())
    }

    /// Unsubscribes from instrument status updates for the specified instruments.
    ///
    /// # Errors
    ///
    /// Returns an error if the unsubscribe operation fails.
    fn unsubscribe_instrument_status(
        &mut self,
        cmd: &UnsubscribeInstrumentStatus,
    ) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), cmd);
        Ok(())
    }

    /// Unsubscribes from instrument close events for the specified instruments.
    ///
    /// # Errors
    ///
    /// Returns an error if the unsubscribe operation fails.
    fn unsubscribe_instrument_close(
        &mut self,
        cmd: &UnsubscribeInstrumentClose,
    ) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), cmd);
        Ok(())
    }

    /// Unsubscribes from exchange-provided option greeks for the specified instruments.
    ///
    /// # Errors
    ///
    /// Returns an error if the unsubscribe operation fails.
    fn unsubscribe_option_greeks(&mut self, cmd: &UnsubscribeOptionGreeks) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), cmd);
        Ok(())
    }

    #[cfg(feature = "defi")]
    /// Unsubscribes from blocks for a specified blockchain.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscription operation fails.
    fn unsubscribe_blocks(&mut self, cmd: &UnsubscribeBlocks) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), cmd);
        Ok(())
    }

    #[cfg(feature = "defi")]
    /// Unsubscribes from pool definition updates for a specified AMM pool.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscription operation fails.
    fn unsubscribe_pool(&mut self, cmd: &UnsubscribePool) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), cmd);
        Ok(())
    }

    #[cfg(feature = "defi")]
    /// Unsubscribes from swaps for a specified AMM pool.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscription operation fails.
    fn unsubscribe_pool_swaps(&mut self, cmd: &UnsubscribePoolSwaps) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), cmd);
        Ok(())
    }

    #[cfg(feature = "defi")]
    /// Unsubscribes from pool liquidity updates for a specified AMM pool.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscription operation fails.
    fn unsubscribe_pool_liquidity_updates(
        &mut self,
        cmd: &UnsubscribePoolLiquidityUpdates,
    ) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), cmd);
        Ok(())
    }

    #[cfg(feature = "defi")]
    /// Unsubscribes from pool fee collects for a specified AMM pool.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscription operation fails.
    fn unsubscribe_pool_fee_collects(
        &mut self,
        cmd: &UnsubscribePoolFeeCollects,
    ) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), cmd);
        Ok(())
    }

    #[cfg(feature = "defi")]
    /// Unsubscribes from pool flash loan events for a specified AMM pool.
    ///
    /// # Errors
    ///
    /// Returns an error if the subscription operation fails.
    fn unsubscribe_pool_flash_events(
        &mut self,
        cmd: &UnsubscribePoolFlashEvents,
    ) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), cmd);
        Ok(())
    }

    /// Sends a custom data request to the provider.
    ///
    /// # Errors
    ///
    /// Returns an error if the data request fails.
    fn request_data(&self, _request: RequestCustomData) -> anyhow::Result<()> {
        anyhow::bail!(
            "Data client {} does not support RequestCustomData",
            self.client_id()
        )
    }

    /// Requests a list of instruments from the provider for a given venue.
    ///
    /// # Errors
    ///
    /// Returns an error if the instruments request fails.
    fn request_instruments(&self, _request: RequestInstruments) -> anyhow::Result<()> {
        anyhow::bail!(
            "Data client {} does not support RequestInstruments",
            self.client_id()
        )
    }

    /// Requests detailed data for a single instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if the instrument request fails.
    fn request_instrument(&self, _request: RequestInstrument) -> anyhow::Result<()> {
        anyhow::bail!(
            "Data client {} does not support RequestInstrument",
            self.client_id()
        )
    }

    /// Requests a snapshot of the order book for a specified instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if the book snapshot request fails.
    fn request_book_snapshot(&self, _request: RequestBookSnapshot) -> anyhow::Result<()> {
        anyhow::bail!(
            "Data client {} does not support RequestBookSnapshot",
            self.client_id()
        )
    }

    /// Requests historical or streaming quote data for a specified instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if the quotes request fails.
    fn request_quotes(&self, _request: RequestQuotes) -> anyhow::Result<()> {
        anyhow::bail!(
            "Data client {} does not support RequestQuotes",
            self.client_id()
        )
    }

    /// Requests historical or streaming trade data for a specified instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if the trades request fails.
    fn request_trades(&self, _request: RequestTrades) -> anyhow::Result<()> {
        anyhow::bail!(
            "Data client {} does not support RequestTrades",
            self.client_id()
        )
    }

    /// Requests historical or streaming funding rate data for a specified instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if the trades request fails.
    fn request_funding_rates(&self, _request: RequestFundingRates) -> anyhow::Result<()> {
        anyhow::bail!(
            "Data client {} does not support RequestFundingRates",
            self.client_id()
        )
    }

    /// Requests a reference price for an option-chain bootstrap.
    ///
    /// # Errors
    ///
    /// Returns an error if the option-chain reference price request fails.
    fn request_option_chain_reference_price(
        &self,
        request: RequestOptionChainReferencePrice,
    ) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), &request);
        anyhow::bail!("option-chain reference price requests are not supported")
    }

    /// Requests historical or streaming bar data for a specified instrument and bar type.
    ///
    /// # Errors
    ///
    /// Returns an error if the bars request fails.
    fn request_bars(&self, _request: RequestBars) -> anyhow::Result<()> {
        anyhow::bail!(
            "Data client {} does not support RequestBars",
            self.client_id()
        )
    }

    /// Requests historical order book depth data for a specified instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if the order book depths request fails.
    fn request_book_depth(&self, _request: RequestBookDepth) -> anyhow::Result<()> {
        anyhow::bail!(
            "Data client {} does not support RequestBookDepth",
            self.client_id()
        )
    }

    /// Requests historical order book delta data for a specified instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if the order book deltas request fails.
    fn request_book_deltas(&self, _request: RequestBookDeltas) -> anyhow::Result<()> {
        anyhow::bail!(
            "Data client {} does not support RequestBookDeltas",
            self.client_id()
        )
    }

    #[cfg(feature = "defi")]
    /// Requests a snapshot of a specific AMM pool.
    ///
    /// # Errors
    ///
    /// Returns an error if the pool snapshot request fails.
    fn request_pool_snapshot(&self, request: RequestPoolSnapshot) -> anyhow::Result<()> {
        log_not_implemented(self.client_id(), &request);
        Ok(())
    }
}

/// Executes each instrument operation in order and reports synchronous acceptance.
///
/// Validate command-wide settings before calling this function. A member failure does not stop
/// later members; the returned error preserves the first failure and lists only accepted members.
///
/// # Errors
///
/// Returns an error if any member fails, with a [`SubscriptionError`] listing accepted members.
pub fn execute_instrument_subscriptions(
    members: &[InstrumentId],
    execute: impl FnMut(InstrumentId) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    execute_members(members, execute)
        .map_err(|(accepted, source)| SubscriptionError::instruments(accepted, source).into())
}

/// Executes each full bar type operation in order and reports synchronous acceptance.
///
/// Validate command-wide settings before calling this function. A member failure does not stop
/// later members; acceptance uses full bar types, including types on the same instrument.
///
/// # Errors
///
/// Returns an error if any member fails, with a [`SubscriptionError`] listing accepted members.
pub fn execute_bar_subscriptions(
    members: &[BarType],
    execute: impl FnMut(BarType) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    execute_members(members, execute)
        .map_err(|(accepted, source)| SubscriptionError::bars(accepted, source).into())
}

fn execute_members<T: Copy>(
    members: &[T],
    mut execute: impl FnMut(T) -> anyhow::Result<()>,
) -> Result<(), (Vec<T>, anyhow::Error)> {
    let mut accepted = Vec::new();
    let mut failure = None;

    for &member in members {
        match execute(member) {
            Ok(()) => accepted.push(member),
            Err(e) if failure.is_none() => failure = Some(e),
            Err(_) => {}
        }
    }

    match failure {
        Some(e) => Err((accepted, e)),
        None => Ok(()),
    }
}
