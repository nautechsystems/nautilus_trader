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
    cell::{Cell, RefCell},
    rc::Rc,
};

use async_trait::async_trait;
use nautilus_common::{
    cache::{Cache, CacheView},
    clients::ExecutionClient,
    clock::{Clock, VirtualClock},
    messages::execution::{
        BatchCancelOrders, BatchModifyOrders, CancelAllOrders, CancelOrder, ModifyOrder,
        QueryAccount, QueryOrder, SubmitOrder, SubmitOrderList,
    },
    msgbus::{InstrumentSubscription, TypedHandler},
};
use nautilus_core::{Params, UnixNanos};
use nautilus_model::{
    accounts::AccountAny,
    enums::OmsType,
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, StrategyId, Venue, VenueOrderId,
    },
    instruments::{Instrument, InstrumentAny},
    orders::OrderAny,
    reports::FillReport,
    types::{AccountBalance, MarginBalance},
};

/// A stub execution client for testing purposes.
///
/// This client provides a minimal implementation of the `ExecutionClient` trait
/// that can be used in unit tests without requiring actual venue connectivity.
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct StubExecutionClient {
    client_id: ClientId,
    account_id: AccountId,
    venue: Venue,
    oms_type: OmsType,
    is_connected: bool,
    clock: Rc<RefCell<dyn Clock>>,
    cache: Rc<RefCell<Cache>>,
    received_instruments: Rc<RefCell<Vec<InstrumentAny>>>,
    instrument_subscription: Option<Rc<InstrumentSubscription>>,
    start_count: Rc<Cell<usize>>,
    stop_count: Rc<Cell<usize>>,
    reset_count: Rc<Cell<usize>>,
    dispose_count: Rc<Cell<usize>>,
    submitted_order_ids: Rc<RefCell<Vec<ClientOrderId>>>,
    modified_order_ids: Rc<RefCell<Vec<ClientOrderId>>>,
    cancel_all_commands: Rc<RefCell<Vec<CancelAllOrders>>>,
    queried_account_ids: Rc<RefCell<Vec<AccountId>>>,
    registered_external_order_ids: Rc<RefCell<Vec<ClientOrderId>>>,
    handles_all_order_venues: bool,
    settles_contract_expirations: bool,
    allows_reconciliation_overfill: bool,
    submit_order_error: Option<String>,
    submit_order_list_error: Option<String>,
}

impl StubExecutionClient {
    /// Creates a new [`StubExecutionClient`] instance.
    #[allow(dead_code)]
    pub fn new(
        client_id: ClientId,
        account_id: AccountId,
        venue: Venue,
        oms_type: OmsType,
        clock: Option<Rc<RefCell<dyn Clock>>>,
    ) -> Self {
        Self {
            client_id,
            account_id,
            venue,
            oms_type,
            is_connected: false,
            clock: clock.unwrap_or_else(|| Rc::new(RefCell::new(VirtualClock::new()))),
            cache: Rc::new(RefCell::new(Cache::new(None, None))),
            received_instruments: Rc::new(RefCell::new(Vec::new())),
            instrument_subscription: None,
            start_count: Rc::new(Cell::new(0)),
            stop_count: Rc::new(Cell::new(0)),
            reset_count: Rc::new(Cell::new(0)),
            dispose_count: Rc::new(Cell::new(0)),
            submitted_order_ids: Rc::new(RefCell::new(Vec::new())),
            modified_order_ids: Rc::new(RefCell::new(Vec::new())),
            cancel_all_commands: Rc::new(RefCell::new(Vec::new())),
            queried_account_ids: Rc::new(RefCell::new(Vec::new())),
            registered_external_order_ids: Rc::new(RefCell::new(Vec::new())),
            handles_all_order_venues: false,
            settles_contract_expirations: false,
            allows_reconciliation_overfill: false,
            submit_order_error: None,
            submit_order_list_error: None,
        }
    }

    /// Configures this stub to accept orders for any instrument venue.
    #[must_use]
    pub fn with_handles_all_order_venues(mut self) -> Self {
        self.handles_all_order_venues = true;
        self
    }

    /// Subscribes the stub to instrument updates for its live routing tests.
    #[must_use]
    pub fn with_instrument_subscription(mut self, cache: CacheView) -> Self {
        let received = Rc::clone(&self.received_instruments);
        let client_id = self.client_id;
        let native_venue = self.venue;
        let handles_all = self.handles_all_order_venues;

        let handler = TypedHandler::from(move |instrument: &InstrumentAny| {
            let venue = instrument.id().venue;
            if venue == native_venue || {
                let cache = cache.borrow();
                cache.client_id_for_venue(&venue) == Some(&client_id)
                    && (handles_all || cache.client_route_for_venue(&venue).is_some())
            } {
                received.borrow_mut().push(instrument.clone());
            }
        });

        self.instrument_subscription = Some(Rc::new(InstrumentSubscription::new(
            "data.instrument.*".into(),
            handler,
        )));
        self
    }

    /// Configures this stub as a client that settles expiring contracts itself.
    #[must_use]
    pub fn with_settles_contract_expirations(mut self) -> Self {
        self.settles_contract_expirations = true;
        self
    }

    /// Configures this stub to allow a reconciliation quantity raise before an overfill.
    #[must_use]
    pub fn with_allows_reconciliation_overfill(mut self) -> Self {
        self.allows_reconciliation_overfill = true;
        self
    }

    /// Configures this stub to fail single-order submissions.
    #[must_use]
    pub fn with_submit_order_error(mut self, error: impl Into<String>) -> Self {
        self.submit_order_error = Some(error.into());
        self
    }

    /// Configures this stub to fail order-list submissions.
    #[must_use]
    pub fn with_submit_order_list_error(mut self, error: impl Into<String>) -> Self {
        self.submit_order_list_error = Some(error.into());
        self
    }

    /// Returns a shared handle to the order IDs registered via
    /// [`ExecutionClient::register_external_order`].
    #[must_use]
    pub fn registered_external_order_ids(&self) -> Rc<RefCell<Vec<ClientOrderId>>> {
        self.registered_external_order_ids.clone()
    }

    /// Returns a shared handle to the instruments delivered via [`ExecutionClient::on_instrument`].
    #[must_use]
    pub fn received_instruments(&self) -> Rc<RefCell<Vec<InstrumentAny>>> {
        self.received_instruments.clone()
    }

    /// Returns a shared handle to the submitted order IDs.
    #[must_use]
    pub fn submitted_order_ids(&self) -> Rc<RefCell<Vec<ClientOrderId>>> {
        self.submitted_order_ids.clone()
    }

    /// Returns a shared handle to the modified order IDs.
    #[must_use]
    pub fn modified_order_ids(&self) -> Rc<RefCell<Vec<ClientOrderId>>> {
        self.modified_order_ids.clone()
    }

    /// Returns a shared handle to the received cancel-all commands.
    #[must_use]
    pub fn cancel_all_commands(&self) -> Rc<RefCell<Vec<CancelAllOrders>>> {
        self.cancel_all_commands.clone()
    }

    /// Returns a shared handle to the queried account IDs.
    #[must_use]
    pub fn queried_account_ids(&self) -> Rc<RefCell<Vec<AccountId>>> {
        self.queried_account_ids.clone()
    }

    /// Returns the number of times [`ExecutionClient::start`] was invoked.
    #[must_use]
    pub fn start_count(&self) -> usize {
        self.start_count.get()
    }

    /// Returns the number of times [`ExecutionClient::stop`] was invoked.
    #[must_use]
    pub fn stop_count(&self) -> usize {
        self.stop_count.get()
    }

    /// Returns the number of times [`ExecutionClient::reset`] was invoked.
    #[must_use]
    pub fn reset_count(&self) -> usize {
        self.reset_count.get()
    }

    /// Returns the number of times [`ExecutionClient::dispose`] was invoked.
    #[must_use]
    pub fn dispose_count(&self) -> usize {
        self.dispose_count.get()
    }
}

#[async_trait(?Send)]
impl ExecutionClient for StubExecutionClient {
    fn is_connected(&self) -> bool {
        self.is_connected
    }

    fn client_id(&self) -> ClientId {
        self.client_id
    }

    fn account_id(&self) -> AccountId {
        self.account_id
    }

    fn venue(&self) -> Venue {
        self.venue
    }

    fn handles_order_venue(&self, venue: Venue) -> bool {
        self.handles_all_order_venues || self.venue == venue
    }

    fn settles_contract_expirations(&self) -> bool {
        self.settles_contract_expirations
    }

    fn allows_reconciliation_overfill(&self, _order: &OrderAny, _report: &FillReport) -> bool {
        self.allows_reconciliation_overfill
    }

    fn oms_type(&self) -> OmsType {
        self.oms_type
    }

    fn get_account(&self) -> Option<AccountAny> {
        None // Stub implementation returns None
    }

    fn generate_account_state(
        &self,
        _balances: Vec<AccountBalance>,
        _margins: Vec<MarginBalance>,
        _reported: bool,
        _ts_event: UnixNanos,
        _info: Option<Params>,
    ) -> anyhow::Result<()> {
        Ok(()) // Stub implementation always succeeds
    }

    fn start(&mut self) -> anyhow::Result<()> {
        self.is_connected = true;
        self.start_count.set(self.start_count.get() + 1);
        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        self.is_connected = false;
        self.stop_count.set(self.stop_count.get() + 1);
        Ok(())
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        self.reset_count.set(self.reset_count.get() + 1);
        Ok(())
    }

    fn dispose(&mut self) -> anyhow::Result<()> {
        self.dispose_count.set(self.dispose_count.get() + 1);
        Ok(())
    }

    fn submit_order(&self, cmd: SubmitOrder) -> anyhow::Result<()> {
        if let Some(error) = &self.submit_order_error {
            anyhow::bail!("{error}");
        }

        self.submitted_order_ids
            .borrow_mut()
            .push(cmd.client_order_id);

        Ok(()) // Stub implementation always succeeds
    }

    fn submit_order_list(&self, cmd: SubmitOrderList) -> anyhow::Result<()> {
        if let Some(error) = &self.submit_order_list_error {
            anyhow::bail!("{error}");
        }

        self.submitted_order_ids
            .borrow_mut()
            .extend(cmd.order_list.client_order_ids);

        Ok(()) // Stub implementation always succeeds
    }

    fn modify_order(&self, cmd: ModifyOrder) -> anyhow::Result<()> {
        self.modified_order_ids
            .borrow_mut()
            .push(cmd.client_order_id);

        Ok(()) // Stub implementation always succeeds
    }

    fn batch_modify_orders(&self, cmd: BatchModifyOrders) -> anyhow::Result<()> {
        self.modified_order_ids.borrow_mut().extend(
            cmd.modifies
                .into_iter()
                .map(|modify| modify.client_order_id),
        );

        Ok(()) // Stub implementation always succeeds
    }

    fn cancel_order(&self, _cmd: CancelOrder) -> anyhow::Result<()> {
        Ok(()) // Stub implementation always succeeds
    }

    fn cancel_all_orders(&self, cmd: CancelAllOrders) -> anyhow::Result<()> {
        self.cancel_all_commands.borrow_mut().push(cmd);
        Ok(()) // Stub implementation always succeeds
    }

    fn batch_cancel_orders(&self, _cmd: BatchCancelOrders) -> anyhow::Result<()> {
        Ok(()) // Stub implementation always succeeds
    }

    fn query_account(&self, cmd: QueryAccount) -> anyhow::Result<()> {
        self.queried_account_ids.borrow_mut().push(cmd.account_id);

        Ok(()) // Stub implementation always succeeds
    }

    fn query_order(&self, _cmd: QueryOrder) -> anyhow::Result<()> {
        Ok(()) // Stub implementation always succeeds
    }

    fn register_external_order(
        &self,
        client_order_id: ClientOrderId,
        _venue_order_id: VenueOrderId,
        _instrument_id: InstrumentId,
        _strategy_id: StrategyId,
        _ts_init: UnixNanos,
    ) {
        self.registered_external_order_ids
            .borrow_mut()
            .push(client_order_id);
    }

    fn on_instrument(&mut self, instrument: InstrumentAny) {
        self.received_instruments.borrow_mut().push(instrument);
    }
}
