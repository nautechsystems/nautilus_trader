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

use std::sync::{Arc, OnceLock, Weak};

use ahash::AHashMap;
use nautilus_common::{live::sender::EventSender, messages::DataEvent};
use nautilus_core::UUID4;
use nautilus_model::{
    data::{Data, InstrumentClose},
    identifiers::InstrumentId,
};
use parking_lot::Mutex;
use rust_decimal::Decimal;

static SCOPES: OnceLock<Mutex<Vec<CloseBarrierScope>>> = OnceLock::new();

struct CloseBarrierScope {
    id: UUID4,
    sender: EventSender<DataEvent>,
    barrier: Weak<Mutex<BinaryOptionCloseBarrier>>,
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
        barrier: &Arc<Mutex<BinaryOptionCloseBarrier>>,
    ) -> Self {
        let id = UUID4::new();
        let mut scopes = SCOPES.get_or_init(Default::default).lock();
        scopes.retain(|scope| !scope.sender.is_closed());
        scopes.push(CloseBarrierScope {
            id,
            sender,
            barrier: Arc::downgrade(barrier),
        });

        Self(id)
    }
}

impl Drop for CloseBarrierRegistration {
    fn drop(&mut self) {
        let scopes = SCOPES.get_or_init(Default::default).lock();
        if let Some(barrier) = scopes
            .iter()
            .find(|scope| scope.id == self.0)
            .and_then(|scope| scope.barrier.upgrade())
        {
            barrier.lock().block();
        }
    }
}

#[derive(Debug, Default)]
struct CloseBarrierEntry {
    authorized_price: Option<Decimal>,
    pending: Option<InstrumentClose>,
    released: bool,
}

/// Per-execution-client coordination state gating binary option
/// [`InstrumentClose`] publication on matching execution reconciliation.
#[derive(Debug, Default)]
pub(crate) struct BinaryOptionCloseBarrier {
    blocked: bool,
    entries: AHashMap<InstrumentId, CloseBarrierEntry>,
}

impl BinaryOptionCloseBarrier {
    pub(crate) fn block(&mut self) {
        self.blocked = true;
    }

    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "called by execution settlement reconciliation in follow-up work"
        )
    )]
    pub(crate) fn is_blocked(&self) -> bool {
        self.blocked
    }

    /// Authorizes publication of `instrument_id`'s close at `close_price`.
    ///
    /// Returns any held [`InstrumentClose`] waiting on this authorization.
    ///
    /// # Errors
    ///
    /// Returns an error if the barrier is blocked or if `close_price`
    /// contradicts an existing authorization or held close.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "called by execution settlement reconciliation in follow-up work"
        )
    )]
    pub(crate) fn authorize_close(
        &mut self,
        instrument_id: InstrumentId,
        close_price: Decimal,
    ) -> anyhow::Result<Option<InstrumentClose>> {
        anyhow::ensure!(
            !self.blocked,
            "Lighter binary option close barrier is blocked"
        );

        let entry = self.entries.entry(instrument_id).or_default();
        if let Some(existing) = entry.authorized_price
            && existing != close_price
        {
            self.blocked = true;
            anyhow::bail!(
                "Lighter close authorization for {instrument_id} contradicts prior price: \
                 prior={existing}, new={close_price}",
            );
        }

        if let Some(pending) = entry.pending
            && pending.close_price.as_decimal() != close_price
        {
            self.blocked = true;
            anyhow::bail!(
                "Lighter close authorization for {instrument_id} contradicts pending close: \
                 pending={}, authorized={close_price}",
                pending.close_price,
            );
        }

        entry.authorized_price = Some(close_price);

        Ok((!entry.released).then_some(entry.pending).flatten())
    }

    fn request(&mut self, close: InstrumentClose) -> anyhow::Result<bool> {
        let entry = self.entries.entry(close.instrument_id).or_default();
        if let Some(existing) = entry.pending
            && existing.close_price != close.close_price
        {
            self.blocked = true;
            anyhow::bail!(
                "Lighter final close for {} contradicts prior pending close: \
                 prior={}, new={}",
                close.instrument_id,
                existing.close_price,
                close.close_price,
            );
        }

        if let Some(authorized) = entry.authorized_price
            && authorized != close.close_price.as_decimal()
        {
            self.blocked = true;
            anyhow::bail!(
                "Lighter final close for {} contradicts execution settlement: \
                 authorized={authorized}, close={}",
                close.instrument_id,
                close.close_price,
            );
        }

        if entry.released {
            return Ok(false);
        }

        entry.pending = Some(close);

        Ok(!self.blocked && entry.authorized_price == Some(close.close_price.as_decimal()))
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

    let barriers: Option<Vec<_>> = matching
        .iter()
        .map(|scope| scope.barrier.upgrade())
        .collect();

    let Some(barriers) = barriers else {
        return Ok(false);
    };

    let mut guards: Vec<_> = barriers.iter().map(|barrier| barrier.lock()).collect();
    let mut allowed = true;
    for state in &mut guards {
        allowed &= state.request(close)?;
    }

    if !allowed {
        return Ok(false);
    }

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

/// Authorizes `instrument_id` on `barrier` and publishes any held close once
/// all barriers on `sender` agree.
///
/// # Errors
///
/// Returns an error if authorization or publication fails.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "called by execution settlement reconciliation in follow-up work"
    )
)]
pub(crate) fn authorize_and_publish_close(
    sender: &EventSender<DataEvent>,
    barrier: &Arc<Mutex<BinaryOptionCloseBarrier>>,
    instrument_id: InstrumentId,
    close_price: Decimal,
) -> anyhow::Result<bool> {
    let pending = barrier.lock().authorize_close(instrument_id, close_price)?;
    match pending {
        Some(close) => publish_instrument_close(sender, close),
        None => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use nautilus_core::UnixNanos;
    use nautilus_model::{enums::InstrumentCloseType, types::Price};
    use rstest::rstest;
    use rust_decimal_macros::dec;

    use super::*;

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
        let _first_reg = CloseBarrierRegistration::new(sender.clone(), &first);
        let _second_reg = CloseBarrierRegistration::new(sender.clone(), &second);
        let close = test_close("0.393");

        assert!(!publish_instrument_close(&sender, close).unwrap());
        assert!(rx.try_recv().is_err());

        assert!(
            !authorize_and_publish_close(&sender, &first, close.instrument_id, dec!(0.393))
                .unwrap()
        );
        assert!(rx.try_recv().is_err());

        assert!(
            authorize_and_publish_close(&sender, &second, close.instrument_id, dec!(0.393))
                .unwrap()
        );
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
        let _reg = CloseBarrierRegistration::new(sender.clone(), &barrier);
        let close = test_close("0.00");

        assert!(
            !authorize_and_publish_close(&sender, &barrier, close.instrument_id, dec!(0)).unwrap()
        );
        assert!(rx.try_recv().is_err());

        assert!(publish_instrument_close(&sender, close).unwrap());
        assert!(matches!(
            rx.try_recv().unwrap(),
            DataEvent::Data(Data::InstrumentClose(actual)) if actual == close
        ));
    }

    #[rstest]
    fn test_contradicting_close_price_blocks_barrier() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sender: EventSender<DataEvent> = tx.into();
        let barrier = Arc::new(Mutex::new(BinaryOptionCloseBarrier::default()));
        let _reg = CloseBarrierRegistration::new(sender.clone(), &barrier);
        let close = test_close("1.00");

        assert!(!publish_instrument_close(&sender, close).unwrap());
        let err = authorize_and_publish_close(&sender, &barrier, close.instrument_id, dec!(0.00))
            .unwrap_err();
        assert!(err.to_string().contains("contradicts"));
        assert!(barrier.lock().is_blocked());
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_dropping_registration_blocks_unreconciled_close() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sender: EventSender<DataEvent> = tx.into();
        let barrier = Arc::new(Mutex::new(BinaryOptionCloseBarrier::default()));
        let reg = CloseBarrierRegistration::new(sender.clone(), &barrier);
        let close = test_close("1.00");

        drop(reg);
        assert!(barrier.lock().is_blocked());
        assert!(!publish_instrument_close(&sender, close).unwrap());
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    fn test_unrelated_channel_is_not_blocked_by_other_channels_barrier() {
        let (first_tx, _first_rx) = tokio::sync::mpsc::unbounded_channel();
        let first_sender: EventSender<DataEvent> = first_tx.into();
        let barrier = Arc::new(Mutex::new(BinaryOptionCloseBarrier::default()));
        let _reg = CloseBarrierRegistration::new(first_sender, &barrier);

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
