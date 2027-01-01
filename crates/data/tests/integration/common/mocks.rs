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

//! Mock data client implementations.
//!
//! Provides a `MockDataClient` for testing scenarios with an in-memory cache.

// Under development
#![allow(dead_code)]

use std::{cell::RefCell, rc::Rc};

#[cfg(feature = "defi")]
use nautilus_common::messages::defi::{
    DefiRequestCommand, DefiSubscribeCommand, DefiUnsubscribeCommand, RequestPoolSnapshot,
    SubscribeBlocks, SubscribePool, SubscribePoolFeeCollects, SubscribePoolFlashEvents,
    SubscribePoolLiquidityUpdates, SubscribePoolSwaps, UnsubscribeBlocks, UnsubscribePool,
    UnsubscribePoolFeeCollects, UnsubscribePoolFlashEvents, UnsubscribePoolLiquidityUpdates,
    UnsubscribePoolSwaps,
};
use nautilus_common::{
    cache::Cache,
    clients::DataClient,
    clock::Clock,
    messages::data::{
        DataCommand, RequestBars, RequestBookDeltas, RequestBookDepth, RequestBookSnapshot,
        RequestCommand, RequestCustomData, RequestFundingRates, RequestInstrument,
        RequestInstruments, RequestOptionChainReferencePrice, RequestQuotes, RequestTrades,
        SubscribeBars, SubscribeBookDeltas, SubscribeBookDepth, SubscribeCommand,
        SubscribeCustomData, SubscribeFundingRates, SubscribeIndexPrices, SubscribeInstrument,
        SubscribeInstrumentClose, SubscribeInstrumentStatus, SubscribeInstruments,
        SubscribeMarkPrices, SubscribeOptionGreeks, SubscribeQuotes, SubscribeTrades,
        SubscriptionError, UnsubscribeBars, UnsubscribeBookDeltas, UnsubscribeBookDepth,
        UnsubscribeCommand, UnsubscribeCustomData, UnsubscribeFundingRates, UnsubscribeIndexPrices,
        UnsubscribeInstrument, UnsubscribeInstrumentClose, UnsubscribeInstrumentStatus,
        UnsubscribeInstruments, UnsubscribeMarkPrices, UnsubscribeOptionGreeks, UnsubscribeQuotes,
        UnsubscribeTrades,
    },
};
use nautilus_model::{
    data::BarType,
    identifiers::{ClientId, InstrumentId, Venue},
};

/// A mock implementation of [`DataClient`] for testing, with optional generic recorder.
pub(crate) struct MockDataClient {
    pub client_id: ClientId,
    pub venue: Option<Venue>,
    pub recorder: Option<Rc<RefCell<Vec<DataCommand>>>>,
    pub allow_implicit_default_routing: bool,
    fail_next_subscribe: Option<MockSubscribeFailure>,
    fail_next_unsubscribe: Option<MockSubscribeFailure>,
    clock: Rc<RefCell<dyn Clock>>,
    cache: Rc<RefCell<Cache>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MockSubscribeFailure {
    Any,
    BookDeltas,
    BookDepth,
    Quotes,
    Trades,
    InstrumentsPartial([InstrumentId; 3]),
    BarsPartial([BarType; 3]),
}

impl MockDataClient {
    /// Creates a new [`MockDataClient`] instance with the given cache, client ID, and venue.
    #[must_use]
    pub(crate) fn new(
        clock: Rc<RefCell<dyn Clock>>,
        cache: Rc<RefCell<Cache>>,
        client_id: ClientId,
        venue: Option<Venue>,
    ) -> Self {
        Self {
            clock,
            cache,
            client_id,
            venue,
            recorder: None,
            allow_implicit_default_routing: true,
            fail_next_subscribe: None,
            fail_next_unsubscribe: None,
        }
    }

    /// Creates a new [`MockDataClient`] that records all `DataCommands` into the given recorder.
    #[must_use]
    pub(crate) fn new_with_recorder(
        clock: Rc<RefCell<dyn Clock>>,
        cache: Rc<RefCell<Cache>>,
        client_id: ClientId,
        venue: Option<Venue>,
        recorder: Option<Rc<RefCell<Vec<DataCommand>>>>,
    ) -> Self {
        Self {
            client_id,
            venue,
            recorder,
            allow_implicit_default_routing: true,
            fail_next_subscribe: None,
            fail_next_unsubscribe: None,
            clock,
            cache,
        }
    }

    #[must_use]
    pub(crate) fn with_subscribe_failure(mut self, failure: MockSubscribeFailure) -> Self {
        self.fail_next_subscribe = Some(failure);
        self
    }

    pub(crate) fn with_unsubscribe_failure(mut self, failure: MockSubscribeFailure) -> Self {
        self.fail_next_unsubscribe = Some(failure);
        self
    }

    fn record_subscribe(&mut self, command: SubscribeCommand) -> anyhow::Result<()> {
        let is_rejected = matches!(
            (self.fail_next_subscribe, &command),
            (Some(MockSubscribeFailure::Any), _)
                | (
                    Some(MockSubscribeFailure::BookDeltas),
                    SubscribeCommand::BookDeltas(_)
                )
                | (
                    Some(MockSubscribeFailure::BookDepth),
                    SubscribeCommand::BookDepth(_)
                )
                | (
                    Some(MockSubscribeFailure::Quotes),
                    SubscribeCommand::Quotes(_)
                )
                | (
                    Some(MockSubscribeFailure::Trades),
                    SubscribeCommand::Trades(_)
                )
        );

        if is_rejected {
            self.fail_next_subscribe = None;
            anyhow::bail!("test subscribe failure");
        }

        let error = take_partial_failure(
            &mut self.fail_next_subscribe,
            command.instrument_ids().is_some(),
            command.bar_types().is_some(),
        );
        self.record(DataCommand::Subscribe(command));
        error.map_or(Ok(()), |e| Err(e.into()))
    }

    fn record_unsubscribe(&mut self, command: UnsubscribeCommand) -> anyhow::Result<()> {
        if self.fail_next_unsubscribe == Some(MockSubscribeFailure::Any) {
            self.fail_next_unsubscribe = None;
            anyhow::bail!("test unsubscribe failure");
        }

        let error = take_partial_failure(
            &mut self.fail_next_unsubscribe,
            command.instrument_ids().is_some(),
            command.bar_types().is_some(),
        );
        self.record(DataCommand::Unsubscribe(command));
        error.map_or(Ok(()), |e| Err(e.into()))
    }

    fn record(&self, command: DataCommand) {
        if let Some(recorder) = &self.recorder {
            recorder.borrow_mut().push(command);
        }
    }
}

fn take_partial_failure(
    failure: &mut Option<MockSubscribeFailure>,
    has_instrument_ids: bool,
    has_bar_types: bool,
) -> Option<SubscriptionError> {
    let source = anyhow::anyhow!("test partial failure");

    let error = match failure {
        Some(MockSubscribeFailure::InstrumentsPartial(accepted)) if has_instrument_ids => {
            SubscriptionError::instruments(accepted.to_vec(), source)
        }
        Some(MockSubscribeFailure::BarsPartial(accepted)) if has_bar_types => {
            SubscriptionError::bars(accepted.to_vec(), source)
        }
        _ => return None,
    };

    *failure = None;
    Some(error)
}

#[async_trait::async_trait(?Send)]
impl DataClient for MockDataClient {
    fn client_id(&self) -> ClientId {
        self.client_id
    }

    fn venue(&self) -> Option<Venue> {
        self.venue
    }

    fn allows_implicit_default_routing(&self) -> bool {
        self.allow_implicit_default_routing
    }

    fn start(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    fn dispose(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    fn is_connected(&self) -> bool {
        true
    }

    fn is_disconnected(&self) -> bool {
        false
    }

    // -- SUBSCRIPTION HANDLERS -------------------------------------------------------------------

    fn subscribe(&mut self, cmd: SubscribeCustomData) -> anyhow::Result<()> {
        self.record_subscribe(SubscribeCommand::Data(cmd))
    }

    fn subscribe_instruments(&mut self, cmd: SubscribeInstruments) -> anyhow::Result<()> {
        self.record_subscribe(SubscribeCommand::Instruments(cmd))
    }

    fn subscribe_instrument(&mut self, cmd: SubscribeInstrument) -> anyhow::Result<()> {
        self.record_subscribe(SubscribeCommand::Instrument(cmd))
    }

    fn subscribe_book_deltas(&mut self, cmd: SubscribeBookDeltas) -> anyhow::Result<()> {
        self.record_subscribe(SubscribeCommand::BookDeltas(cmd))
    }

    fn subscribe_book_depth(&mut self, cmd: SubscribeBookDepth) -> anyhow::Result<()> {
        self.record_subscribe(SubscribeCommand::BookDepth(cmd))
    }

    fn subscribe_quotes(&mut self, cmd: SubscribeQuotes) -> anyhow::Result<()> {
        self.record_subscribe(SubscribeCommand::Quotes(cmd))
    }

    fn subscribe_trades(&mut self, cmd: SubscribeTrades) -> anyhow::Result<()> {
        self.record_subscribe(SubscribeCommand::Trades(cmd))
    }

    fn subscribe_bars(&mut self, cmd: SubscribeBars) -> anyhow::Result<()> {
        self.record_subscribe(SubscribeCommand::Bars(cmd))
    }

    fn subscribe_mark_prices(&mut self, cmd: SubscribeMarkPrices) -> anyhow::Result<()> {
        self.record_subscribe(SubscribeCommand::MarkPrices(cmd))
    }

    fn subscribe_index_prices(&mut self, cmd: SubscribeIndexPrices) -> anyhow::Result<()> {
        self.record_subscribe(SubscribeCommand::IndexPrices(cmd))
    }

    fn subscribe_funding_rates(&mut self, cmd: SubscribeFundingRates) -> anyhow::Result<()> {
        self.record_subscribe(SubscribeCommand::FundingRates(cmd))
    }

    fn subscribe_instrument_status(
        &mut self,
        cmd: SubscribeInstrumentStatus,
    ) -> anyhow::Result<()> {
        self.record_subscribe(SubscribeCommand::InstrumentStatus(cmd))
    }

    fn subscribe_instrument_close(&mut self, cmd: SubscribeInstrumentClose) -> anyhow::Result<()> {
        self.record_subscribe(SubscribeCommand::InstrumentClose(cmd))
    }

    fn subscribe_option_greeks(&mut self, cmd: SubscribeOptionGreeks) -> anyhow::Result<()> {
        self.record_subscribe(SubscribeCommand::OptionGreeks(cmd))
    }

    #[cfg(feature = "defi")]
    fn subscribe_blocks(&mut self, cmd: SubscribeBlocks) -> anyhow::Result<()> {
        if let Some(rec) = &self.recorder {
            rec.borrow_mut()
                .push(DataCommand::DefiSubscribe(DefiSubscribeCommand::Blocks(
                    cmd,
                )));
        }
        Ok(())
    }

    #[cfg(feature = "defi")]
    fn subscribe_pool(&mut self, cmd: SubscribePool) -> anyhow::Result<()> {
        if let Some(rec) = &self.recorder {
            rec.borrow_mut()
                .push(DataCommand::DefiSubscribe(DefiSubscribeCommand::Pool(cmd)));
        }
        Ok(())
    }

    #[cfg(feature = "defi")]
    fn subscribe_pool_swaps(&mut self, cmd: SubscribePoolSwaps) -> anyhow::Result<()> {
        if let Some(rec) = &self.recorder {
            rec.borrow_mut()
                .push(DataCommand::DefiSubscribe(DefiSubscribeCommand::PoolSwaps(
                    cmd,
                )));
        }
        Ok(())
    }

    #[cfg(feature = "defi")]
    fn subscribe_pool_liquidity_updates(
        &mut self,
        cmd: SubscribePoolLiquidityUpdates,
    ) -> anyhow::Result<()> {
        if let Some(rec) = &self.recorder {
            rec.borrow_mut().push(DataCommand::DefiSubscribe(
                DefiSubscribeCommand::PoolLiquidityUpdates(cmd),
            ));
        }
        Ok(())
    }

    #[cfg(feature = "defi")]
    fn subscribe_pool_fee_collects(&mut self, cmd: SubscribePoolFeeCollects) -> anyhow::Result<()> {
        if let Some(rec) = &self.recorder {
            rec.borrow_mut().push(DataCommand::DefiSubscribe(
                DefiSubscribeCommand::PoolFeeCollects(cmd),
            ));
        }
        Ok(())
    }

    #[cfg(feature = "defi")]
    fn subscribe_pool_flash_events(&mut self, cmd: SubscribePoolFlashEvents) -> anyhow::Result<()> {
        if let Some(rec) = &self.recorder {
            rec.borrow_mut().push(DataCommand::DefiSubscribe(
                DefiSubscribeCommand::PoolFlashEvents(cmd),
            ));
        }
        Ok(())
    }

    fn unsubscribe(&mut self, cmd: &UnsubscribeCustomData) -> anyhow::Result<()> {
        self.record_unsubscribe(UnsubscribeCommand::Data(cmd.clone()))
    }

    fn unsubscribe_instruments(&mut self, cmd: &UnsubscribeInstruments) -> anyhow::Result<()> {
        self.record_unsubscribe(UnsubscribeCommand::Instruments(cmd.clone()))
    }

    fn unsubscribe_instrument(&mut self, cmd: &UnsubscribeInstrument) -> anyhow::Result<()> {
        self.record_unsubscribe(UnsubscribeCommand::Instrument(cmd.clone()))
    }

    fn unsubscribe_book_deltas(&mut self, cmd: &UnsubscribeBookDeltas) -> anyhow::Result<()> {
        self.record_unsubscribe(UnsubscribeCommand::BookDeltas(cmd.clone()))
    }

    fn unsubscribe_book_depth(&mut self, cmd: &UnsubscribeBookDepth) -> anyhow::Result<()> {
        self.record_unsubscribe(UnsubscribeCommand::BookDepth(cmd.clone()))
    }

    fn unsubscribe_quotes(&mut self, cmd: &UnsubscribeQuotes) -> anyhow::Result<()> {
        self.record_unsubscribe(UnsubscribeCommand::Quotes(cmd.clone()))
    }

    fn unsubscribe_trades(&mut self, cmd: &UnsubscribeTrades) -> anyhow::Result<()> {
        self.record_unsubscribe(UnsubscribeCommand::Trades(cmd.clone()))
    }

    fn unsubscribe_bars(&mut self, cmd: &UnsubscribeBars) -> anyhow::Result<()> {
        self.record_unsubscribe(UnsubscribeCommand::Bars(cmd.clone()))
    }

    fn unsubscribe_mark_prices(&mut self, cmd: &UnsubscribeMarkPrices) -> anyhow::Result<()> {
        self.record_unsubscribe(UnsubscribeCommand::MarkPrices(cmd.clone()))
    }

    fn unsubscribe_index_prices(&mut self, cmd: &UnsubscribeIndexPrices) -> anyhow::Result<()> {
        self.record_unsubscribe(UnsubscribeCommand::IndexPrices(cmd.clone()))
    }

    fn unsubscribe_funding_rates(&mut self, cmd: &UnsubscribeFundingRates) -> anyhow::Result<()> {
        self.record_unsubscribe(UnsubscribeCommand::FundingRates(cmd.clone()))
    }

    fn unsubscribe_instrument_status(
        &mut self,
        cmd: &UnsubscribeInstrumentStatus,
    ) -> anyhow::Result<()> {
        self.record_unsubscribe(UnsubscribeCommand::InstrumentStatus(cmd.clone()))
    }

    fn unsubscribe_instrument_close(
        &mut self,
        cmd: &UnsubscribeInstrumentClose,
    ) -> anyhow::Result<()> {
        self.record_unsubscribe(UnsubscribeCommand::InstrumentClose(cmd.clone()))
    }

    fn unsubscribe_option_greeks(&mut self, cmd: &UnsubscribeOptionGreeks) -> anyhow::Result<()> {
        self.record_unsubscribe(UnsubscribeCommand::OptionGreeks(cmd.clone()))
    }

    #[cfg(feature = "defi")]
    fn unsubscribe_blocks(&mut self, cmd: &UnsubscribeBlocks) -> anyhow::Result<()> {
        if let Some(rec) = &self.recorder {
            rec.borrow_mut().push(DataCommand::DefiUnsubscribe(
                DefiUnsubscribeCommand::Blocks(cmd.clone()),
            ));
        }
        Ok(())
    }

    #[cfg(feature = "defi")]
    fn unsubscribe_pool(&mut self, cmd: &UnsubscribePool) -> anyhow::Result<()> {
        if let Some(rec) = &self.recorder {
            rec.borrow_mut()
                .push(DataCommand::DefiUnsubscribe(DefiUnsubscribeCommand::Pool(
                    cmd.clone(),
                )));
        }
        Ok(())
    }

    #[cfg(feature = "defi")]
    fn unsubscribe_pool_swaps(&mut self, cmd: &UnsubscribePoolSwaps) -> anyhow::Result<()> {
        if let Some(rec) = &self.recorder {
            rec.borrow_mut().push(DataCommand::DefiUnsubscribe(
                DefiUnsubscribeCommand::PoolSwaps(cmd.clone()),
            ));
        }
        Ok(())
    }

    #[cfg(feature = "defi")]
    fn unsubscribe_pool_liquidity_updates(
        &mut self,
        cmd: &UnsubscribePoolLiquidityUpdates,
    ) -> anyhow::Result<()> {
        if let Some(rec) = &self.recorder {
            rec.borrow_mut().push(DataCommand::DefiUnsubscribe(
                DefiUnsubscribeCommand::PoolLiquidityUpdates(cmd.clone()),
            ));
        }
        Ok(())
    }

    #[cfg(feature = "defi")]
    fn unsubscribe_pool_fee_collects(
        &mut self,
        cmd: &UnsubscribePoolFeeCollects,
    ) -> anyhow::Result<()> {
        if let Some(rec) = &self.recorder {
            rec.borrow_mut().push(DataCommand::DefiUnsubscribe(
                DefiUnsubscribeCommand::PoolFeeCollects(cmd.clone()),
            ));
        }
        Ok(())
    }

    #[cfg(feature = "defi")]
    fn unsubscribe_pool_flash_events(
        &mut self,
        cmd: &UnsubscribePoolFlashEvents,
    ) -> anyhow::Result<()> {
        if let Some(rec) = &self.recorder {
            rec.borrow_mut().push(DataCommand::DefiUnsubscribe(
                DefiUnsubscribeCommand::PoolFlashEvents(cmd.clone()),
            ));
        }
        Ok(())
    }

    // -- REQUEST HANDLERS ------------------------------------------------------------------------

    fn request_data(&self, request: RequestCustomData) -> anyhow::Result<()> {
        if let Some(rec) = &self.recorder {
            rec.borrow_mut()
                .push(DataCommand::Request(RequestCommand::Data(request)));
        }
        Ok(())
    }

    fn request_instruments(&self, request: RequestInstruments) -> anyhow::Result<()> {
        if let Some(rec) = &self.recorder {
            rec.borrow_mut()
                .push(DataCommand::Request(RequestCommand::Instruments(request)));
        }
        Ok(())
    }

    fn request_instrument(&self, request: RequestInstrument) -> anyhow::Result<()> {
        if let Some(rec) = &self.recorder {
            rec.borrow_mut()
                .push(DataCommand::Request(RequestCommand::Instrument(request)));
        }
        Ok(())
    }

    fn request_book_snapshot(&self, request: RequestBookSnapshot) -> anyhow::Result<()> {
        if let Some(rec) = &self.recorder {
            rec.borrow_mut()
                .push(DataCommand::Request(RequestCommand::BookSnapshot(request)));
        }
        Ok(())
    }

    fn request_quotes(&self, request: RequestQuotes) -> anyhow::Result<()> {
        if let Some(rec) = &self.recorder {
            rec.borrow_mut()
                .push(DataCommand::Request(RequestCommand::Quotes(request)));
        }
        Ok(())
    }

    fn request_trades(&self, request: RequestTrades) -> anyhow::Result<()> {
        if let Some(rec) = &self.recorder {
            rec.borrow_mut()
                .push(DataCommand::Request(RequestCommand::Trades(request)));
        }
        Ok(())
    }

    fn request_funding_rates(&self, request: RequestFundingRates) -> anyhow::Result<()> {
        if let Some(rec) = &self.recorder {
            rec.borrow_mut()
                .push(DataCommand::Request(RequestCommand::FundingRates(request)));
        }
        Ok(())
    }

    fn request_bars(&self, request: RequestBars) -> anyhow::Result<()> {
        if let Some(rec) = &self.recorder {
            rec.borrow_mut()
                .push(DataCommand::Request(RequestCommand::Bars(request)));
        }
        Ok(())
    }

    fn request_book_depth(&self, request: RequestBookDepth) -> anyhow::Result<()> {
        if let Some(rec) = &self.recorder {
            rec.borrow_mut()
                .push(DataCommand::Request(RequestCommand::BookDepth(request)));
        }
        Ok(())
    }

    fn request_book_deltas(&self, request: RequestBookDeltas) -> anyhow::Result<()> {
        if let Some(rec) = &self.recorder {
            rec.borrow_mut()
                .push(DataCommand::Request(RequestCommand::BookDeltas(request)));
        }
        Ok(())
    }

    fn request_option_chain_reference_price(
        &self,
        request: RequestOptionChainReferencePrice,
    ) -> anyhow::Result<()> {
        if let Some(rec) = &self.recorder {
            rec.borrow_mut().push(DataCommand::Request(
                RequestCommand::OptionChainReferencePrice(request),
            ));
        }
        Ok(())
    }

    #[cfg(feature = "defi")]
    fn request_pool_snapshot(&self, request: RequestPoolSnapshot) -> anyhow::Result<()> {
        if let Some(rec) = &self.recorder {
            rec.borrow_mut()
                .push(DataCommand::DefiRequest(DefiRequestCommand::PoolSnapshot(
                    request,
                )));
        }
        Ok(())
    }
}

/// A mock data client that fails on connect for testing error propagation.
pub(crate) struct FailingMockDataClient {
    pub client_id: ClientId,
    pub venue: Option<Venue>,
    pub error_message: String,
}

impl FailingMockDataClient {
    /// Creates a new [`FailingMockDataClient`] that will fail with the given error message.
    #[must_use]
    pub(crate) fn new(
        client_id: ClientId,
        venue: Option<Venue>,
        error_message: impl Into<String>,
    ) -> Self {
        Self {
            client_id,
            venue,
            error_message: error_message.into(),
        }
    }
}

#[async_trait::async_trait(?Send)]
impl DataClient for FailingMockDataClient {
    fn client_id(&self) -> ClientId {
        self.client_id
    }

    fn venue(&self) -> Option<Venue> {
        self.venue
    }

    fn start(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    fn dispose(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        anyhow::bail!("{}", self.error_message)
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    fn is_connected(&self) -> bool {
        false
    }

    fn is_disconnected(&self) -> bool {
        true
    }
}
