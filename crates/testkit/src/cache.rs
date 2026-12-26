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

//! Stateful cache database test double.

use std::sync::Arc;

use ahash::AHashMap;
use bytes::Bytes;
use indexmap::IndexMap;
use nautilus_common::{
    cache::database::{CacheDatabaseAdapter, CacheMap},
    signal::Signal,
};
use nautilus_core::UnixNanos;
use nautilus_model::{
    accounts::AccountAny,
    data::{
        Bar, CustomData, DataType, FundingRateUpdate, InstrumentClose, QuoteTick, TradeTick,
        greeks::{GreeksData, YieldCurve},
    },
    events::{OrderEventAny, OrderSnapshot, position::snapshot::PositionSnapshot},
    identifiers::{
        AccountId, ActorId, ClientId, ClientOrderId, InstrumentId, PositionId, StrategyId,
        VenueOrderId,
    },
    instruments::{InstrumentAny, SyntheticInstrument},
    orderbook::OrderBook,
    orders::{Order, OrderAny},
    position::Position,
    types::{Currency, Money},
};
use parking_lot::Mutex;
use ustr::Ustr;

#[expect(
    clippy::struct_excessive_bools,
    reason = "independent switches cover lifecycle persistence failure modes"
)]
#[derive(Debug, Default)]
struct TestCacheDatabaseState {
    actors: AHashMap<ActorId, AHashMap<String, Bytes>>,
    strategies: AHashMap<StrategyId, AHashMap<String, Bytes>>,
    instrument_closes: AHashMap<InstrumentId, InstrumentClose>,
    events: Vec<String>,
    order_writes: Vec<String>,
    fail_load_actor: bool,
    fail_load_strategy: bool,
    fail_update_actor: bool,
    fail_update_strategy: bool,
    fail_update_position: bool,
    fail_update_position_id: Option<PositionId>,
    updated_positions: Vec<Position>,
}

/// Shared control and observation handle for [`TestCacheDatabase`].
#[derive(Clone, Debug, Default)]
pub struct TestCacheDatabaseControl {
    state: Arc<Mutex<TestCacheDatabaseState>>,
}

impl TestCacheDatabaseControl {
    /// Creates an adapter and its shared control handle.
    #[must_use]
    pub fn create() -> (TestCacheDatabase, Self) {
        let control = Self::default();
        (
            TestCacheDatabase {
                control: control.clone(),
            },
            control,
        )
    }

    /// Records an event in the shared lifecycle log.
    pub fn record(&self, event: impl Into<String>) {
        self.state.lock().events.push(event.into());
    }

    /// Returns the recorded lifecycle events.
    #[must_use]
    pub fn events(&self) -> Vec<String> {
        self.state.lock().events.clone()
    }

    /// Returns order additions and quantity updates in persistence order.
    #[must_use]
    pub fn order_writes(&self) -> Vec<String> {
        self.state.lock().order_writes.clone()
    }

    /// Seeds actor state for a later load.
    pub fn set_actor_state(&self, actor_id: ActorId, state: &IndexMap<String, Vec<u8>>) {
        self.state
            .lock()
            .actors
            .insert(actor_id, encode_state(state));
    }

    /// Seeds strategy state for a later load.
    pub fn set_strategy_state(&self, strategy_id: StrategyId, state: &IndexMap<String, Vec<u8>>) {
        self.state
            .lock()
            .strategies
            .insert(strategy_id, encode_state(state));
    }

    /// Returns persisted actor state.
    #[must_use]
    pub fn actor_state(&self, actor_id: &ActorId) -> Option<IndexMap<String, Vec<u8>>> {
        self.state
            .lock()
            .actors
            .get(actor_id)
            .cloned()
            .map(decode_state)
    }

    /// Returns persisted strategy state.
    #[must_use]
    pub fn strategy_state(&self, strategy_id: &StrategyId) -> Option<IndexMap<String, Vec<u8>>> {
        self.state
            .lock()
            .strategies
            .get(strategy_id)
            .cloned()
            .map(decode_state)
    }

    /// Configures actor loads to fail.
    pub fn set_fail_load_actor(&self, fail: bool) {
        self.state.lock().fail_load_actor = fail;
    }

    /// Configures strategy loads to fail.
    pub fn set_fail_load_strategy(&self, fail: bool) {
        self.state.lock().fail_load_strategy = fail;
    }

    /// Configures actor updates to fail.
    pub fn set_fail_update_actor(&self, fail: bool) {
        self.state.lock().fail_update_actor = fail;
    }

    /// Configures strategy updates to fail.
    pub fn set_fail_update_strategy(&self, fail: bool) {
        self.state.lock().fail_update_strategy = fail;
    }

    /// Configures position updates to fail.
    pub fn set_fail_update_position(&self, fail: bool) {
        self.state.lock().fail_update_position = fail;
    }

    /// Configures updates of a single position to fail.
    pub fn set_fail_update_position_id(&self, position_id: Option<PositionId>) {
        self.state.lock().fail_update_position_id = position_id;
    }

    /// Returns the positions persisted by successful updates, in update order.
    #[must_use]
    pub fn updated_positions(&self) -> Vec<Position> {
        self.state.lock().updated_positions.clone()
    }
}

/// Stateful cache database adapter for lifecycle tests.
#[derive(Debug)]
pub struct TestCacheDatabase {
    control: TestCacheDatabaseControl,
}

#[async_trait::async_trait]
impl CacheDatabaseAdapter for TestCacheDatabase {
    fn close(&mut self) -> anyhow::Result<()> {
        self.control.record("database.close");
        Ok(())
    }

    fn flush(&mut self) -> anyhow::Result<()> {
        self.control.record("database.flush");
        Ok(())
    }

    async fn load_all(&self) -> anyhow::Result<CacheMap> {
        Ok(CacheMap {
            instrument_closes: self.control.state.lock().instrument_closes.clone(),
            ..Default::default()
        })
    }

    fn load(&self) -> anyhow::Result<AHashMap<String, Bytes>> {
        Ok(AHashMap::new())
    }

    async fn load_currencies(&self) -> anyhow::Result<AHashMap<Ustr, Currency>> {
        Ok(AHashMap::new())
    }

    async fn load_instruments(&self) -> anyhow::Result<AHashMap<InstrumentId, InstrumentAny>> {
        Ok(AHashMap::new())
    }

    async fn load_instrument_closes(
        &self,
    ) -> anyhow::Result<AHashMap<InstrumentId, InstrumentClose>> {
        Ok(self.control.state.lock().instrument_closes.clone())
    }

    async fn load_synthetics(&self) -> anyhow::Result<AHashMap<InstrumentId, SyntheticInstrument>> {
        Ok(AHashMap::new())
    }

    async fn load_accounts(&self) -> anyhow::Result<AHashMap<AccountId, AccountAny>> {
        Ok(AHashMap::new())
    }

    async fn load_orders(&self) -> anyhow::Result<AHashMap<ClientOrderId, OrderAny>> {
        Ok(AHashMap::new())
    }

    async fn load_positions(&self) -> anyhow::Result<AHashMap<PositionId, Position>> {
        Ok(AHashMap::new())
    }

    fn load_index_order_position(&self) -> anyhow::Result<AHashMap<ClientOrderId, PositionId>> {
        Ok(AHashMap::new())
    }

    fn load_index_order_client(&self) -> anyhow::Result<AHashMap<ClientOrderId, ClientId>> {
        Ok(AHashMap::new())
    }

    async fn load_currency(&self, _code: &Ustr) -> anyhow::Result<Option<Currency>> {
        Ok(None)
    }

    async fn load_instrument(
        &self,
        _instrument_id: &InstrumentId,
    ) -> anyhow::Result<Option<InstrumentAny>> {
        Ok(None)
    }

    async fn load_synthetic(
        &self,
        _instrument_id: &InstrumentId,
    ) -> anyhow::Result<Option<SyntheticInstrument>> {
        Ok(None)
    }

    async fn load_account(&self, _account_id: &AccountId) -> anyhow::Result<Option<AccountAny>> {
        Ok(None)
    }

    async fn load_order(
        &self,
        _client_order_id: &ClientOrderId,
    ) -> anyhow::Result<Option<OrderAny>> {
        Ok(None)
    }

    async fn load_position(&self, _position_id: &PositionId) -> anyhow::Result<Option<Position>> {
        Ok(None)
    }

    fn load_actor(&self, actor_id: &ActorId) -> anyhow::Result<AHashMap<String, Bytes>> {
        self.control.record(format!("actor.load:{actor_id}"));
        let state = self.control.state.lock();
        if state.fail_load_actor {
            anyhow::bail!("test actor load failure");
        }
        Ok(state.actors.get(actor_id).cloned().unwrap_or_default())
    }

    fn load_strategy(&self, strategy_id: &StrategyId) -> anyhow::Result<AHashMap<String, Bytes>> {
        self.control.record(format!("strategy.load:{strategy_id}"));
        let state = self.control.state.lock();
        if state.fail_load_strategy {
            anyhow::bail!("test strategy load failure");
        }
        Ok(state
            .strategies
            .get(strategy_id)
            .cloned()
            .unwrap_or_default())
    }

    fn load_signals(&self, _name: &str) -> anyhow::Result<Vec<Signal>> {
        Ok(Vec::new())
    }

    fn load_custom_data(&self, _data_type: &DataType) -> anyhow::Result<Vec<CustomData>> {
        Ok(Vec::new())
    }

    fn load_order_snapshot(
        &self,
        _client_order_id: &ClientOrderId,
    ) -> anyhow::Result<Option<OrderSnapshot>> {
        Ok(None)
    }

    fn load_position_snapshot(
        &self,
        _position_id: &PositionId,
    ) -> anyhow::Result<Option<PositionSnapshot>> {
        Ok(None)
    }

    fn load_quotes(&self, _instrument_id: &InstrumentId) -> anyhow::Result<Vec<QuoteTick>> {
        Ok(Vec::new())
    }

    fn load_trades(&self, _instrument_id: &InstrumentId) -> anyhow::Result<Vec<TradeTick>> {
        Ok(Vec::new())
    }

    fn load_funding_rates(
        &self,
        _instrument_id: &InstrumentId,
    ) -> anyhow::Result<Vec<FundingRateUpdate>> {
        Ok(Vec::new())
    }

    fn load_bars(&self, _instrument_id: &InstrumentId) -> anyhow::Result<Vec<Bar>> {
        Ok(Vec::new())
    }

    fn add(&self, _key: String, _value: Bytes) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_currency(&self, _currency: &Currency) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_instrument(&self, _instrument: &InstrumentAny) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_instrument_close(&self, close: &InstrumentClose) -> anyhow::Result<()> {
        let mut state = self.control.state.lock();
        state.instrument_closes.insert(close.instrument_id, *close);
        Ok(())
    }

    fn add_synthetic(&self, _synthetic: &SyntheticInstrument) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_account(&self, _account: &AccountAny) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_order(&self, order: &OrderAny, _client_id: Option<ClientId>) -> anyhow::Result<()> {
        self.control.state.lock().order_writes.push(format!(
            "add_order:{}:{}",
            order.client_order_id(),
            order.init_event().quantity
        ));
        Ok(())
    }

    fn add_order_snapshot(&self, _snapshot: &OrderSnapshot) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_position(&self, _position: &Position) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_position_snapshot(&self, _snapshot: &PositionSnapshot) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_order_book(&self, _order_book: &OrderBook) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_signal(&self, _signal: &Signal) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_custom_data(&self, _data: &CustomData) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_quote(&self, _quote: &QuoteTick) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_trade(&self, _trade: &TradeTick) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_funding_rate(&self, _funding_rate: &FundingRateUpdate) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_bar(&self, _bar: &Bar) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_greeks(&self, _greeks: &GreeksData) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_yield_curve(&self, _yield_curve: &YieldCurve) -> anyhow::Result<()> {
        Ok(())
    }

    fn delete_actor(&self, _actor_id: &ActorId) -> anyhow::Result<()> {
        Ok(())
    }

    fn delete_strategy(&self, _component_id: &StrategyId) -> anyhow::Result<()> {
        Ok(())
    }

    fn delete_order(&self, client_order_id: &ClientOrderId) -> anyhow::Result<()> {
        self.control
            .record(format!("delete_order:{client_order_id}"));
        Ok(())
    }

    fn delete_position(&self, position_id: &PositionId) -> anyhow::Result<()> {
        self.control
            .record(format!("delete_position:{position_id}"));
        Ok(())
    }

    fn delete_account_event(&self, account_id: &AccountId, event_id: &str) -> anyhow::Result<()> {
        self.control
            .record(format!("delete_account_event:{account_id}:{event_id}"));
        Ok(())
    }

    fn index_venue_order_id(
        &self,
        _client_order_id: ClientOrderId,
        _venue_order_id: VenueOrderId,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    fn index_order_position(
        &self,
        _client_order_id: ClientOrderId,
        _position_id: PositionId,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    fn update_actor(
        &self,
        actor_id: &ActorId,
        actor_state: &AHashMap<String, Bytes>,
    ) -> anyhow::Result<()> {
        self.control.record(format!("actor.update:{actor_id}"));
        let mut state = self.control.state.lock();
        if state.fail_update_actor {
            anyhow::bail!("test actor update failure");
        }
        state.actors.insert(*actor_id, actor_state.clone());
        Ok(())
    }

    fn update_strategy(
        &self,
        strategy_id: &StrategyId,
        strategy_state: &AHashMap<String, Bytes>,
    ) -> anyhow::Result<()> {
        self.control
            .record(format!("strategy.update:{strategy_id}"));
        let mut state = self.control.state.lock();
        if state.fail_update_strategy {
            anyhow::bail!("test strategy update failure");
        }
        state
            .strategies
            .insert(*strategy_id, strategy_state.clone());
        Ok(())
    }

    fn update_account(&self, _account: &AccountAny) -> anyhow::Result<()> {
        Ok(())
    }

    fn update_order(&self, order_event: &OrderEventAny) -> anyhow::Result<()> {
        if let OrderEventAny::Updated(update) = order_event {
            self.control.state.lock().order_writes.push(format!(
                "update_order:{}:{}",
                update.client_order_id, update.quantity
            ));
        }

        Ok(())
    }

    fn update_position(&self, position: &Position) -> anyhow::Result<()> {
        let mut state = self.control.state.lock();
        if state.fail_update_position || state.fail_update_position_id == Some(position.id) {
            anyhow::bail!("test position update failure");
        }
        state.updated_positions.push(position.clone());
        Ok(())
    }

    fn snapshot_order_state(&self, _order: &OrderAny) -> anyhow::Result<()> {
        Ok(())
    }

    fn snapshot_position_state(
        &self,
        _position: &Position,
        _ts_snapshot: UnixNanos,
        _unrealized_pnl: Option<Money>,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    fn heartbeat(&self, _timestamp: UnixNanos) -> anyhow::Result<()> {
        Ok(())
    }
}

fn decode_state(state: AHashMap<String, Bytes>) -> IndexMap<String, Vec<u8>> {
    state
        .into_iter()
        .map(|(key, value)| (key, value.to_vec()))
        .collect()
}

fn encode_state(state: &IndexMap<String, Vec<u8>>) -> AHashMap<String, Bytes> {
    state
        .iter()
        .map(|(key, value)| (key.clone(), Bytes::copy_from_slice(value)))
        .collect()
}

#[cfg(test)]
mod tests {
    use nautilus_model::{data::InstrumentClose, enums::InstrumentCloseType, types::Price};
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[tokio::test]
    async fn test_instrument_close_persistence_stores_latest_value() {
        let instrument_id = InstrumentId::from("BINARY-1.POLYMARKET");
        let first = InstrumentClose::new(
            instrument_id,
            Price::from("1.00000"),
            InstrumentCloseType::ContractExpired,
            UnixNanos::from(10),
            UnixNanos::from(11),
        );
        let replacement = InstrumentClose::new(
            instrument_id,
            Price::from("0.00000"),
            InstrumentCloseType::EndOfSession,
            UnixNanos::from(20),
            UnixNanos::from(21),
        );
        let (database, _) = TestCacheDatabaseControl::create();

        database.add_instrument_close(&first).unwrap();
        database.add_instrument_close(&replacement).unwrap();
        let loaded = database.load_instrument_closes().await.unwrap();
        let loaded_all = database.load_all().await.unwrap();

        assert_eq!(loaded, AHashMap::from([(instrument_id, replacement)]));
        assert_eq!(loaded_all.instrument_closes, loaded);
    }
}
