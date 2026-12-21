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

//! Coordination barrier between binary option market-data close events and
//! execution settlement reconciliation.

use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicU64, Ordering},
};

use ahash::AHashMap;
use nautilus_common::{cache::fifo::FifoCacheMap, live::sender::EventSender, messages::DataEvent};
use nautilus_core::UUID4;
use nautilus_model::{
    data::{Data, InstrumentClose},
    identifiers::{AccountId, InstrumentId, TradeId},
    types::Price,
};
use parking_lot::Mutex;
use rust_decimal::Decimal;

use super::symbol::binary_option_market_id_from_instrument_id;
use crate::http::models::LighterTrade;

static SCOPES: OnceLock<Mutex<Vec<CloseBarrierScope>>> = OnceLock::new();
const SETTLEMENT_RECEIPT_CAPACITY: usize = 100_000;

struct CloseBarrierScope {
    id: UUID4,
    account_id: AccountId,
    sender: EventSender<DataEvent>,
    barrier: Arc<Mutex<BinaryOptionCloseBarrier>>,
    active: bool,
}

/// Active registration tying an execution client's settlement barrier to a
/// specific [`EventSender<DataEvent>`] channel.
#[derive(Debug)]
pub(crate) struct CloseBarrierRegistration(UUID4);

impl CloseBarrierRegistration {
    /// Registers `barrier` on `sender` so binary option closes on that channel
    /// wait for execution settlement authorization.
    #[must_use]
    pub(crate) fn new(
        sender: EventSender<DataEvent>,
        account_id: AccountId,
        barrier: &Arc<Mutex<BinaryOptionCloseBarrier>>,
    ) -> Self {
        let id = UUID4::new();
        let mut scopes = SCOPES.get_or_init(Default::default).lock();
        scopes.retain(|scope| !scope.sender.is_closed());
        if let Some(index) = scopes.iter().position(|scope| {
            !scope.active && scope.account_id == account_id && scope.sender.same_channel(&sender)
        }) {
            let previous = scopes.swap_remove(index);
            if !Arc::ptr_eq(&previous.barrier, barrier) {
                let mut previous = previous.barrier.lock();
                let mut next = barrier.lock();

                for (id, mut entry) in previous.entries.drain() {
                    entry.authorization = None;
                    next.entries.insert(id, entry);
                }
            }
        }

        scopes.push(CloseBarrierScope {
            id,
            account_id,
            sender,
            barrier: Arc::clone(barrier),
            active: true,
        });

        Self(id)
    }
}

impl Drop for CloseBarrierRegistration {
    fn drop(&mut self) {
        let mut scopes = SCOPES.get_or_init(Default::default).lock();
        if let Some(scope) = scopes.iter_mut().find(|scope| scope.id == self.0) {
            scope.active = false;
            scope.barrier.lock().block();
        }
    }
}

#[derive(Debug, Default)]
struct CloseBarrierEntry {
    price: Option<Decimal>,
    authorization: Option<(u64, u64)>,
    pending: Option<InstrumentClose>,
    released: bool,
    conflicted: bool,
}

impl CloseBarrierEntry {
    fn confirm_price(&mut self, id: InstrumentId, price: Decimal) -> anyhow::Result<()> {
        if let Some(prior) = self.price
            && prior != price
        {
            self.conflicted = true;
            anyhow::bail!(
                "Lighter final close for {id} contradicts prior price: prior={prior}, new={price}",
            );
        }

        self.price = Some(price);
        Ok(())
    }
}

#[derive(Debug, Default)]
struct SettlementReceipts {
    trades: FifoCacheMap<TradeId, LighterTrade, SETTLEMENT_RECEIPT_CAPACITY>,
    markets: FifoCacheMap<i64, (u64, bool), SETTLEMENT_RECEIPT_CAPACITY>,
    revision: u64,
}

impl SettlementReceipts {
    fn record(&mut self, id: TradeId, trade: &LighterTrade) -> bool {
        if let Some(prior) = self.trades.get(&id) {
            if (
                prior.market_id,
                prior.ask_account_id,
                prior.bid_account_id,
                prior.size,
                prior.price,
                prior.usd_amount,
                prior.timestamp,
            ) != (
                trade.market_id,
                trade.ask_account_id,
                trade.bid_account_id,
                trade.size,
                trade.price,
                trade.usd_amount,
                trade.timestamp,
            ) {
                let prior_market_id = prior.market_id;
                self.mark_market(prior_market_id, true);
                self.mark_market(trade.market_id, true);
            }

            return false;
        }

        self.trades.insert(id, trade.clone());
        self.mark_market(trade.market_id, false);
        true
    }

    fn mark_market(&mut self, market_id: i64, conflicted: bool) {
        self.revision += 1;
        let conflicted = conflicted
            || self
                .markets
                .get(&market_id)
                .is_some_and(|(_, conflict)| *conflict);
        self.markets.insert(market_id, (self.revision, conflicted));
    }
}

/// Per-execution-client coordination state gating binary option
/// [`InstrumentClose`] publication on matching execution reconciliation.
#[derive(Debug, Default)]
pub(crate) struct BinaryOptionCloseBarrier {
    blocked: bool,
    entries: AHashMap<InstrumentId, CloseBarrierEntry>,
    receipts: Option<Box<SettlementReceipts>>,
    connection_epoch: Option<Arc<AtomicU64>>,
}

impl BinaryOptionCloseBarrier {
    pub(crate) fn set_connection_epoch(&mut self, epoch: Arc<AtomicU64>) {
        self.invalidate_authorizations();
        self.connection_epoch = Some(epoch);
    }

    fn connection_epoch(&self) -> u64 {
        self.connection_epoch
            .as_ref()
            .map_or(0, |epoch| epoch.load(Ordering::Acquire))
    }

    pub(crate) fn block(&mut self) {
        self.blocked = true;
        self.receipts = None;
        self.connection_epoch = None;
    }

    pub(crate) fn pending_instruments(&self) -> impl Iterator<Item = InstrumentId> + '_ {
        self.entries.iter().filter_map(|(id, entry)| {
            (entry.pending.is_some() && self.needs_reconciliation(*id)).then_some(*id)
        })
    }

    pub(crate) fn needs_reconciliation(&self, instrument_id: InstrumentId) -> bool {
        let (revision, conflict) = self.instrument_receipt_revision(instrument_id);
        !self.blocked
            && !conflict
            && self.entries.get(&instrument_id).is_none_or(|entry| {
                !entry.released
                    && !entry.conflicted
                    && entry.authorization.is_none_or(|(authorized, epoch)| {
                        authorized != revision || epoch != self.connection_epoch()
                    })
            })
    }

    pub(crate) fn record_receipt(&mut self, id: TradeId, trade: &LighterTrade) -> bool {
        !self.blocked
            && self
                .receipts
                .get_or_insert_with(Box::default)
                .record(id, trade)
    }

    pub(crate) fn clear_receipts(&mut self) {
        if let Some(receipts) = &mut self.receipts {
            receipts.markets.clear();
            receipts.trades.clear();
        }

        self.invalidate_authorizations();
    }

    pub(crate) fn receipt_markets(&self) -> impl Iterator<Item = i64> + '_ {
        self.receipts.iter().flat_map(|receipts| {
            receipts
                .markets
                .iter()
                .filter_map(|(id, (_, conflict))| (!conflict).then_some(*id))
        })
    }

    pub(crate) fn has_receipt(&self, market_id: i64) -> bool {
        self.receipts
            .as_ref()
            .is_some_and(|receipts| receipts.markets.contains_key(&market_id))
    }

    pub(crate) fn settlement_receipts(
        &self,
        market_id: i64,
    ) -> anyhow::Result<(u64, Vec<LighterTrade>)> {
        let (revision, conflict) = self.receipt_revision(market_id);
        anyhow::ensure!(
            !conflict,
            "conflicting Lighter settlement receipts for market {market_id}"
        );

        let trades = self
            .receipts
            .iter()
            .flat_map(|receipts| receipts.trades.iter())
            .filter(|(_, trade)| trade.market_id == market_id)
            .map(|(_, trade)| trade.clone())
            .collect();
        Ok((revision, trades))
    }

    fn instrument_receipt_revision(&self, instrument_id: InstrumentId) -> (u64, bool) {
        binary_option_market_id_from_instrument_id(&instrument_id)
            .map_or((0, false), |market_id| self.receipt_revision(market_id))
    }

    pub(crate) fn check_settlement(
        &mut self,
        close: InstrumentClose,
        revision: u64,
    ) -> anyhow::Result<bool> {
        Ok(
            self.check_close_price(close.instrument_id, close.close_price)?
                && self.instrument_receipt_revision(close.instrument_id) == (revision, false),
        )
    }

    pub(crate) fn check_close_price(
        &mut self,
        id: InstrumentId,
        price: Price,
    ) -> anyhow::Result<bool> {
        if self.blocked {
            return Ok(false);
        }

        if let Some(entry) = self.entries.get_mut(&id) {
            if entry.released || entry.conflicted {
                return Ok(false);
            }

            entry.confirm_price(id, price.as_decimal())?;
        }

        Ok(true)
    }

    fn receipt_revision(&self, market_id: i64) -> (u64, bool) {
        self.receipts
            .as_ref()
            .and_then(|receipts| receipts.markets.get(&market_id))
            .copied()
            .unwrap_or_default()
    }

    pub(crate) fn invalidate_authorizations(&mut self) {
        for entry in self.entries.values_mut() {
            if !entry.released {
                entry.authorization = None;
            }
        }
    }

    pub(crate) fn invalidate_authorization(&mut self, id: InstrumentId) {
        if let Some(entry) = self.entries.get_mut(&id)
            && !entry.released
        {
            entry.authorization = None;
        }
    }

    /// Authorizes publication of `instrument_id`'s close at `close_price`.
    ///
    /// Returns any held [`InstrumentClose`] waiting on this authorization.
    ///
    /// # Errors
    ///
    /// Returns an error if the barrier is blocked or if `close_price`
    /// contradicts an existing authorization or held close.
    pub(crate) fn authorize_close(
        &mut self,
        instrument_id: InstrumentId,
        close_price: Decimal,
        receipt_revision: u64,
        connection_epoch: u64,
    ) -> anyhow::Result<Option<InstrumentClose>> {
        anyhow::ensure!(
            !self.blocked,
            "Lighter binary option close barrier is blocked"
        );
        anyhow::ensure!(
            self.connection_epoch() == connection_epoch,
            "Lighter settlement connection changed for {instrument_id}",
        );

        let (current_revision, conflict) = self.instrument_receipt_revision(instrument_id);
        anyhow::ensure!(
            !conflict && receipt_revision == current_revision,
            "Lighter settlement receipts changed for {instrument_id}",
        );

        let entry = self.entries.entry(instrument_id).or_default();
        if entry.released {
            return Ok(None);
        }

        anyhow::ensure!(
            !entry.conflicted,
            "Lighter settlement terms conflict for {instrument_id}"
        );

        entry.confirm_price(instrument_id, close_price)?;
        entry.authorization = Some((receipt_revision, connection_epoch));

        Ok(entry.pending)
    }

    fn request(&mut self, close: InstrumentClose) -> anyhow::Result<bool> {
        let (receipt_revision, receipt_conflict) =
            self.instrument_receipt_revision(close.instrument_id);
        let connection_epoch = self.connection_epoch();
        let entry = self.entries.entry(close.instrument_id).or_default();
        if entry.released || entry.conflicted || receipt_conflict {
            return Ok(false);
        }

        entry.confirm_price(close.instrument_id, close.close_price.as_decimal())?;
        entry.pending.get_or_insert(close);

        Ok(!self.blocked && entry.authorization == Some((receipt_revision, connection_epoch)))
    }
}

pub(crate) fn observe_close_price(sender: &EventSender<DataEvent>, id: InstrumentId, price: Price) {
    let scopes = SCOPES.get_or_init(Default::default).lock();
    for scope in scopes
        .iter()
        .filter(|scope| scope.sender.same_channel(sender))
    {
        let mut barrier = scope.barrier.lock();
        let entry = barrier.entries.entry(id).or_default();
        if !entry.released
            && !entry.conflicted
            && let Err(e) = entry.confirm_price(id, price.as_decimal())
        {
            log::error!("{e}");
        }
    }
}

/// Publishes a confirmed binary option [`InstrumentClose`] when every
/// execution close barrier registered on `sender` has authorized the same
/// close price.
///
/// Data-only channels (no registered barriers) publish immediately.
///
/// # Errors
///
/// Returns an error if the close price contradicts an execution barrier or if
/// `sender` is closed.
pub(crate) fn publish_instrument_close(
    sender: &EventSender<DataEvent>,
    close: InstrumentClose,
) -> anyhow::Result<bool> {
    let scopes = SCOPES.get_or_init(Default::default).lock();
    let matching: Vec<_> = scopes
        .iter()
        .filter(|scope| scope.sender.same_channel(sender))
        .collect();

    if matching.is_empty() {
        sender
            .send(DataEvent::Data(Data::InstrumentClose(close)))
            .map_err(|_| anyhow::anyhow!("close event receiver closed"))?;
        return Ok(true);
    }

    let mut guards: Vec<_> = matching.iter().map(|scope| scope.barrier.lock()).collect();
    let mut allowed = true;
    for state in &mut guards {
        allowed &= state.request(close)?;
    }

    if !allowed {
        return Ok(false);
    }

    let close = guards
        .iter()
        .find_map(|state| {
            state
                .entries
                .get(&close.instrument_id)
                .and_then(|entry| entry.pending)
        })
        .unwrap_or(close);

    sender
        .send(DataEvent::Data(Data::InstrumentClose(close)))
        .map_err(|_| anyhow::anyhow!("close event receiver closed"))?;

    for state in &mut guards {
        let entry = state
            .entries
            .get_mut(&close.instrument_id)
            .expect("requested close entry");
        entry.released = true;
        entry.pending = None;
    }

    Ok(true)
}

/// Authorizes `close` on `barrier` and publishes the first confirmed close
/// once all barriers on `sender` agree.
///
/// # Errors
///
/// Returns an error if authorization or publication fails.
pub(crate) fn authorize_and_publish_close(
    sender: &EventSender<DataEvent>,
    barrier: &Arc<Mutex<BinaryOptionCloseBarrier>>,
    close: InstrumentClose,
    receipt_revision: u64,
    connection_epoch: u64,
) -> anyhow::Result<bool> {
    let pending = barrier.lock().authorize_close(
        close.instrument_id,
        close.close_price.as_decimal(),
        receipt_revision,
        connection_epoch,
    )?;
    publish_instrument_close(sender, pending.unwrap_or(close))
}

#[cfg(test)]
mod tests {
    use nautilus_core::UnixNanos;
    use nautilus_model::{enums::InstrumentCloseType, types::Price};
    use rstest::rstest;
    use rust_decimal_macros::dec;

    use super::*;

    fn test_account() -> AccountId {
        AccountId::from("LIGHTER-001")
    }

    fn test_close(price: &str) -> InstrumentClose {
        InstrumentClose::new(
            InstrumentId::from("BTC-UPDOWN-1H-18954-BO.LIGHTER"),
            Price::from(price),
            InstrumentCloseType::ContractExpired,
            UnixNanos::from(1_000),
            UnixNanos::from(2_000),
        )
    }

    #[rstest]
    fn test_data_only_channel_publishes_close_immediately() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sender: EventSender<DataEvent> = tx.into();
        let close = test_close("1.00");

        assert!(publish_instrument_close(&sender, close).unwrap());
        assert!(matches!(
            rx.try_recv().unwrap(),
            DataEvent::Data(Data::InstrumentClose(actual)) if actual == close
        ));
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_barrier_holds_close_until_all_execution_scopes_authorize() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sender: EventSender<DataEvent> = tx.into();
        let first = Arc::new(Mutex::new(BinaryOptionCloseBarrier::default()));
        let second = Arc::new(Mutex::new(BinaryOptionCloseBarrier::default()));
        let _first_reg = CloseBarrierRegistration::new(sender.clone(), test_account(), &first);
        let _second_reg =
            CloseBarrierRegistration::new(sender.clone(), AccountId::from("LIGHTER-002"), &second);
        let close = test_close("0.393");

        assert!(!publish_instrument_close(&sender, close).unwrap());
        assert!(rx.try_recv().is_err());

        assert!(!authorize_and_publish_close(&sender, &first, close, 0, 0).unwrap());
        assert!(rx.try_recv().is_err());

        assert!(authorize_and_publish_close(&sender, &second, close, 0, 0).unwrap());
        assert!(matches!(
            rx.try_recv().unwrap(),
            DataEvent::Data(Data::InstrumentClose(actual)) if actual == close
        ));

        // Second publish is deduplicated once released.
        assert!(!publish_instrument_close(&sender, close).unwrap());
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_pre_authorization_releases_close_on_arrival() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sender: EventSender<DataEvent> = tx.into();
        let barrier = Arc::new(Mutex::new(BinaryOptionCloseBarrier::default()));
        let _reg = CloseBarrierRegistration::new(sender.clone(), test_account(), &barrier);
        let close = test_close("0.00");

        assert!(
            barrier
                .lock()
                .authorize_close(close.instrument_id, dec!(0), 0, 0)
                .unwrap()
                .is_none()
        );
        assert!(rx.try_recv().is_err());

        assert!(publish_instrument_close(&sender, close).unwrap());
        assert!(matches!(
            rx.try_recv().unwrap(),
            DataEvent::Data(Data::InstrumentClose(actual)) if actual == close
        ));
    }

    #[rstest]
    #[case::before_replay(true, 0)]
    #[case::before_replay_with_stale_receipts(true, 1)]
    #[case::at_authorization(false, 0)]
    fn test_contradicting_close_price_blocks_barrier(
        #[case] before_replay: bool,
        #[case] receipt_revision: u64,
    ) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sender: EventSender<DataEvent> = tx.into();
        let barrier = Arc::new(Mutex::new(BinaryOptionCloseBarrier::default()));
        let _reg = CloseBarrierRegistration::new(sender.clone(), test_account(), &barrier);
        let close = test_close("1.00");

        assert!(!publish_instrument_close(&sender, close).unwrap());
        let conflicting = test_close("0.00");

        let err = if before_replay {
            barrier
                .lock()
                .check_settlement(conflicting, receipt_revision)
                .unwrap_err()
        } else {
            authorize_and_publish_close(&sender, &barrier, conflicting, 0, 0).unwrap_err()
        };

        assert!(err.to_string().contains("contradicts"));
        assert!(!barrier.lock().blocked);
        assert!(!barrier.lock().needs_reconciliation(close.instrument_id));
        assert!(!publish_instrument_close(&sender, close).unwrap());
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_dropping_registration_blocks_unreconciled_close() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sender: EventSender<DataEvent> = tx.into();
        let barrier = Arc::new(Mutex::new(BinaryOptionCloseBarrier::default()));
        let reg = CloseBarrierRegistration::new(sender.clone(), test_account(), &barrier);
        let close = test_close("1.00");

        drop(reg);
        assert!(barrier.lock().blocked);
        assert!(!publish_instrument_close(&sender, close).unwrap());
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_replacement_preserves_held_close_until_the_same_account_authorizes() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sender: EventSender<DataEvent> = tx.into();
        let first = Arc::new(Mutex::new(BinaryOptionCloseBarrier::default()));
        let other = Arc::new(Mutex::new(BinaryOptionCloseBarrier::default()));
        let replacement = Arc::new(Mutex::new(BinaryOptionCloseBarrier::default()));
        let first_registration =
            CloseBarrierRegistration::new(sender.clone(), test_account(), &first);
        let close = test_close("0.393");

        assert!(!publish_instrument_close(&sender, close).unwrap());
        drop(first_registration);
        drop(first);

        let _other_registration =
            CloseBarrierRegistration::new(sender.clone(), AccountId::from("LIGHTER-002"), &other);
        assert!(!publish_instrument_close(&sender, close).unwrap());
        assert!(!authorize_and_publish_close(&sender, &other, close, 0, 0).unwrap());
        assert!(rx.try_recv().is_err());

        let _replacement_registration =
            CloseBarrierRegistration::new(sender.clone(), test_account(), &replacement);
        assert!(authorize_and_publish_close(&sender, &replacement, close, 0, 0).unwrap());
        assert!(matches!(
            rx.try_recv().unwrap(),
            DataEvent::Data(Data::InstrumentClose(actual)) if actual == close
        ));
        assert!(!publish_instrument_close(&sender, close).unwrap());
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_conflicting_receipt_invalidates_a_shared_channel_authorization() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sender: EventSender<DataEvent> = tx.into();
        let first = Arc::new(Mutex::new(BinaryOptionCloseBarrier::default()));
        let second = Arc::new(Mutex::new(BinaryOptionCloseBarrier::default()));
        let _first_reg = CloseBarrierRegistration::new(sender.clone(), test_account(), &first);
        let _second_reg =
            CloseBarrierRegistration::new(sender.clone(), AccountId::from("LIGHTER-002"), &second);
        let close = test_close("0.393");
        let trades: serde_json::Value = serde_json::from_str(include_str!(
            "../../test_data/http_binary_option_trades.json"
        ))
        .unwrap();
        let mut receipt: LighterTrade =
            serde_json::from_value(trades["trades"][1].clone()).unwrap();
        receipt.market_id = 18_954;
        let id = TradeId::new("101");

        let revision = {
            let mut barrier = first.lock();
            assert!(barrier.record_receipt(id, &receipt));
            barrier.settlement_receipts(receipt.market_id).unwrap().0
        };

        assert!(!authorize_and_publish_close(&sender, &first, close, revision, 0).unwrap());
        receipt.usd_amount = dec!(0.123456);
        assert!(!first.lock().record_receipt(id, &receipt));

        assert!(!authorize_and_publish_close(&sender, &second, close, 0, 0).unwrap());
        assert!(!first.lock().needs_reconciliation(close.instrument_id));
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_reconnect_epoch_invalidates_a_shared_channel_authorization() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sender: EventSender<DataEvent> = tx.into();
        let first = Arc::new(Mutex::new(BinaryOptionCloseBarrier::default()));
        let second = Arc::new(Mutex::new(BinaryOptionCloseBarrier::default()));
        let _first_reg = CloseBarrierRegistration::new(sender.clone(), test_account(), &first);
        let _second_reg =
            CloseBarrierRegistration::new(sender.clone(), AccountId::from("LIGHTER-002"), &second);
        let epoch = Arc::new(AtomicU64::new(7));
        first.lock().set_connection_epoch(Arc::clone(&epoch));
        let close = test_close("0.393");

        assert!(!authorize_and_publish_close(&sender, &first, close, 0, 7).unwrap());
        epoch.store(8, Ordering::Release);
        assert!(!authorize_and_publish_close(&sender, &second, close, 0, 0).unwrap());
        assert!(authorize_and_publish_close(&sender, &first, close, 0, 7).is_err());
        assert!(rx.try_recv().is_err());
        assert!(authorize_and_publish_close(&sender, &first, close, 0, 8).unwrap());
        assert!(matches!(
            rx.try_recv().unwrap(),
            DataEvent::Data(Data::InstrumentClose(actual)) if actual == close
        ));
    }

    #[rstest]
    fn test_unrelated_channel_is_not_blocked_by_other_channels_barrier() {
        let (first_tx, _first_rx) = tokio::sync::mpsc::unbounded_channel();
        let first_sender: EventSender<DataEvent> = first_tx.into();
        let barrier = Arc::new(Mutex::new(BinaryOptionCloseBarrier::default()));
        let _reg = CloseBarrierRegistration::new(first_sender, test_account(), &barrier);

        let (second_tx, mut second_rx) = tokio::sync::mpsc::unbounded_channel();
        let second_sender: EventSender<DataEvent> = second_tx.into();
        let close = test_close("0.50");

        assert!(publish_instrument_close(&second_sender, close).unwrap());
        assert!(matches!(
            second_rx.try_recv().unwrap(),
            DataEvent::Data(Data::InstrumentClose(actual)) if actual == close
        ));
    }
}
